#!/bin/sh
# 基准测试：anginx vs nginx 1.27.4（Linux 直接运行）。
#
# 前提（结果报告见 docs/benchmarks/m9-report.md）：
# - nginx 1.27.4 已构建：vendor/nginx-1.27.4 内
#   `./configure --prefix=/tmp/nginx-bench && make -j4`（objs/nginx 存在）
# - release 二进制：`cargo build --release -p ngx-main`
#   （产物 target/release/anginx，二进制名保持产品名）
# - ab 已装：`sudo apt-get install apache2-utils`
#   （wrk/wrk2 路线因外部仓库构建安全策略受阻——用官方仓库 ab 替代；
#   两侧同一压测器，对比公平）
#
# 拓扑：origin(8081, nginx 静态源站) ← 两被测服务器 /p/ 代理至 origin；
#       nginx 被测(8082) vs anginx 被测(8083)；两侧 worker_processes 4。
# 场景：A 静态小文件（无 keep-alive）/ B 静态小文件（keep-alive）/
#       C 静态大文件 1MB / D 代理小文件（keep-alive）/
#       E concat 合并交付（会话 9 特性——vendor 快照无 concat 模块，
#       仅被测侧绝对值）/ F sub_filter 替换（会话 9 特性，两侧对比）
# 公平性说明（方法学）：同机回环、同压测器、同 worker 数；
#       **多轮取中位**（ROUNDS 轮，默认 3——中位数剔除单轮离群）+
#       **调度对冲**（奇数轮 nginx 先、偶数轮被测先——顺序偏置对称
#       化）；轮间无冷却（回环负载轻，热漂移可忽略）。
#
# 用法（Linux）：
#   bash scripts/bench-m9.sh          # 默认 3 轮
#   ROUNDS=5 bash scripts/bench-m9.sh # 自定义轮数
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
NGX="$ROOT/vendor/nginx-1.27.4/objs/nginx"
OUR="$ROOT/target/release/anginx"
BENCH=/tmp/bench-m9
WWW=$BENCH/www
RESULTS=$BENCH/results

[ -x "$NGX" ] || { echo "nginx 未构建: $NGX 不存在"; exit 1; }
[ -x "$OUR" ] || { echo "release 未构建: $OUR 不存在"; exit 1; }
command -v ab >/dev/null 2>&1 || { echo "ab 缺失: sudo apt-get install apache2-utils"; exit 1; }
command -v curl >/dev/null 2>&1 || { echo "curl 缺失"; exit 1; }

rm -rf "$BENCH"
mkdir -p "$WWW" "$RESULTS" "$BENCH/logs"
printf 'hello world\n' > "$WWW/hello.txt"
dd if=/dev/urandom of="$WWW/big.bin" bs=1M count=1 2>/dev/null
# E/F 场景素材（concat 源文件 + sub_filter 页面）
printf 'part-a-content\n' > "$WWW/a.txt"
printf 'part-b-content\n' > "$WWW/b.txt"
printf '<html><body>hello sub_filter target page for bench</body></html>\n' > "$WWW/page.html"

# ---- 配置（两侧同构：worker_processes 4 + /p/ 代理 origin） ----

cat > "$BENCH/origin.conf" <<EOF
worker_processes 4;
pid $BENCH/origin.pid;
error_log $BENCH/origin-error.log warn;
events { worker_connections 1024; }
http {
    access_log off;
    server {
        listen 127.0.0.1:8081;
        root $WWW;
    }
}
EOF

cat > "$BENCH/nginx-test.conf" <<EOF
worker_processes 4;
pid $BENCH/nginx-test.pid;
error_log $BENCH/nginx-test-error.log warn;
events { worker_connections 1024; }
http {
    access_log off;
    server {
        listen 127.0.0.1:8082;
        root $WWW;
        location /p/ { proxy_pass http://127.0.0.1:8081/; }
        # 注：vendor 快照裁剪无 concat 模块——E 场景仅被测侧绝对值
        location /s/ {
            sub_filter hello world;
            sub_filter_once off;
        }
    }
}
EOF

cat > "$BENCH/our.conf" <<EOF
worker_processes 4;
pid $BENCH/our.pid;
events { }
http {
    access_log off;
    server {
        listen 127.0.0.1:8083;
        root $WWW;
        location /p/ { proxy_pass http://127.0.0.1:8081/; }
        location /c/ {
            concat on;
            concat_files /a.txt /b.txt;
        }
        location /s/ {
            sub_filter hello world;
            sub_filter_once off;
        }
    }
}
EOF

# ---- 启动（nginx daemon 模式自 detach；被测 foreground + nohup） ----

"$NGX" -p "$BENCH" -c origin.conf
"$NGX" -p "$BENCH" -c nginx-test.conf
nohup "$OUR" -c "$BENCH/our.conf" > "$BENCH/our-stdout.log" 2>&1 &
OUR_PID=$!

cleanup() {
    for pf in "$BENCH/our.pid" "$BENCH/nginx-test.pid" "$BENCH/origin.pid"; do
        if [ -f "$pf" ]; then
            kill "$(cat "$pf")" 2>/dev/null || true
        fi
    done
    kill "$OUR_PID" 2>/dev/null || true
}
trap cleanup EXIT

# 就绪等待（三端口可连，≤10s）
i=0
while [ $i -lt 100 ]; do
    ok=1
    for p in 8081 8082 8083; do
        curl -s -o /dev/null --max-time 1 "http://127.0.0.1:$p/hello.txt" || ok=0
    done
    [ $ok -eq 1 ] && break
    i=$((i + 1))
    sleep 0.1
done
[ $i -lt 100 ] || { echo "服务未就绪"; cat "$BENCH/our-stdout.log"; exit 1; }

# ---- 场景执行（多轮 + 调度对冲） ----

# 轮数（中位数样本量；奇偶轮交换先后顺序对冲调度偏置）
ROUNDS=${ROUNDS:-3}

run_ab() {
    name=$1; url=$2; shift 2
    ab "$@" "$url" > "$RESULTS/${name}-r${ROUND}.txt" 2>&1
    echo "  round ${ROUND}/${ROUNDS}: ${name}"
}

# 场景表：id | nginx URL | 被测 URL | ab 参数（E 场景 vendor 无
# concat 模块——仅被测侧绝对值，nginx URL 占位 "-"）
SCENARIOS="
A|http://127.0.0.1:8082/hello.txt|http://127.0.0.1:8083/hello.txt|-n 50000 -c 50
B|http://127.0.0.1:8082/hello.txt|http://127.0.0.1:8083/hello.txt|-k -n 50000 -c 50
C|http://127.0.0.1:8082/big.bin|http://127.0.0.1:8083/big.bin|-n 2000 -c 20
D|http://127.0.0.1:8082/p/hello.txt|http://127.0.0.1:8083/p/hello.txt|-k -n 20000 -c 50
E|-|http://127.0.0.1:8083/c/merged.txt|-n 30000 -c 50
F|http://127.0.0.1:8082/s/page.html|http://127.0.0.1:8083/s/page.html|-n 50000 -c 50
"

echo "== 场景执行（${ROUNDS} 轮，奇偶轮顺序对冲） =="
r=1
while [ $r -le "$ROUNDS" ]; do
    ROUND=$r
    # 调度对冲：奇数轮 nginx 先 / 偶数轮被测先（顺序偏置对称化）
    echo "$SCENARIOS" | while IFS='|' read -r sid nurl oururl args; do
        [ -n "$sid" ] || continue
        if [ $((ROUND % 2)) -eq 1 ]; then
            if [ "$nurl" != "-" ]; then run_ab "${sid}-nginx" "$nurl" $args; fi
            run_ab "${sid}-our" "$oururl" $args
        else
            run_ab "${sid}-our" "$oururl" $args
            if [ "$nurl" != "-" ]; then run_ab "${sid}-nginx" "$nurl" $args; fi
        fi
        # 场景间静默（上一场景负载余波落定——轻量冷却）
        sleep 1
    done
    r=$((r + 1))
done

# ---- 汇总（多轮中位数——sort 后取中间样本） ----

# median <vals...>：数值中位数（奇数样本取中间；偶数取中间两均值——
# awk 实现）
median() {
    printf '%s\n' "$@" | sort -n | awk '
        $1 != "-" { v[++n] = $1 }
        END {
            if (n == 0) { print "-"; exit }
            if (n % 2 == 1) printf "%g", v[(n + 1) / 2]
            else printf "%g", (v[n / 2] + v[n / 2 + 1]) / 2
        }'
}

# 提取单文件指标（缺失 → "-"）
metric() {
    f=$1; field=$2; pat=$3
    [ -f "$f" ] || { echo "-"; return; }
    val=$(grep "$pat" "$f" | head -1 | awk -v n="$field" '{print $n}')
    echo "${val:--}"
}

echo
echo "== 汇总（${ROUNDS} 轮中位数：RPS / 时延ms / 吞吐KB/s / 失败） =="
printf '%-4s %-8s %14s %14s %16s %8s\n' "场景" "侧" "RPS(中位)" "时延ms(中位)" "吞吐KB/s(中位)" "失败(中位)"
echo "$SCENARIOS" | while IFS='|' read -r sid nurl oururl args; do
    [ -n "$sid" ] || continue
    for side in nginx our; do
        if [ "$side" = nginx ] && [ "$nurl" = "-" ]; then continue; fi
        rps_vals=""; lat_vals=""; thr_vals=""; fail_vals=""
        r=1
        while [ $r -le "$ROUNDS" ]; do
            f="$RESULTS/${sid}-${side}-r${r}.txt"
            rps_vals="$rps_vals $(metric "$f" 4 "Requests per second")"
            lat_vals="$lat_vals $(metric "$f" 4 "Time per request")"
            thr_vals="$thr_vals $(metric "$f" 3 "Transfer rate")"
            fail_vals="$fail_vals $(metric "$f" 3 "Failed requests")"
            r=$((r + 1))
        done
        printf '%-4s %-8s %14s %14s %16s %8s\n' \
            "$sid" "$side" "$(median $rps_vals)" "$(median $lat_vals)" \
            "$(median $thr_vals)" "$(median $fail_vals)"
    done
done
echo
echo "原始输出: $RESULTS/（每场景每轮一份）"