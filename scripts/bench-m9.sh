#!/bin/sh
# M9 基准测试：iouring-nginx vs nginx 1.27.4（colima VM 内运行）。
#
# 前提（见 docs/PROGRESS.md M9 记录与宿主机 ~/Desktop/README.md 安装记录）：
# - nginx 1.27.4 已构建：vendor/nginx-1.27.4 内
#   `./configure --prefix=/tmp/nginx-bench && make -j4`（objs/nginx 存在）
# - release 二进制：宿主机 `scripts/dev.sh build --release -p ngx-main`
#   （产物 target/release/iouring-nginx，二进制名保持产品名）
# - ab 已装：`sudo apt-get install apache2-utils`
#   （wrk/wrk2 路线因外部仓库构建安全策略受阻——用官方仓库 ab 替代；
#   两侧同一压测器，对比公平）
#
# 拓扑：origin(8081, nginx 静态源站) ← 两被测服务器 /p/ 代理至 origin；
#       nginx 被测(8082) vs iouring-nginx 被测(8083)；两侧 worker_processes 4。
# 场景：A 静态小文件（无 keep-alive）/ B 静态小文件（keep-alive）/
#       C 静态大文件 1MB / D 代理小文件（keep-alive）/
#       E concat 合并交付（会话 9 特性——vendor 快照无 concat 模块，
#       仅被测侧绝对值）/ F sub_filter 替换（会话 9 特性，两侧对比）
# 公平性说明：同机回环、同压测器、同 worker 数；顺序执行（先 nginx 后
#       被测），未做温度/调度对冲——报告注明。
#
# 用法（宿主机）：
#   colima ssh -- bash /Users/huism/code/ioring_nginx/scripts/bench-m9.sh
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
NGX="$ROOT/vendor/nginx-1.27.4/objs/nginx"
OUR="$ROOT/target/release/iouring-nginx"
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

# ---- 场景执行 ----

run_ab() {
    name=$1; url=$2; shift 2
    ab "$@" "$url" > "$RESULTS/$name.txt" 2>&1
    echo "  完成: $name"
}

echo "== 场景执行 =="
run_ab A-nginx-small-nokeep http://127.0.0.1:8082/hello.txt -n 50000 -c 50
run_ab A-our-small-nokeep   http://127.0.0.1:8083/hello.txt -n 50000 -c 50
run_ab B-nginx-small-keep   http://127.0.0.1:8082/hello.txt -k -n 50000 -c 50
run_ab B-our-small-keep     http://127.0.0.1:8083/hello.txt -k -n 50000 -c 50
run_ab C-nginx-big          http://127.0.0.1:8082/big.bin   -n 2000  -c 20
run_ab C-our-big            http://127.0.0.1:8083/big.bin   -n 2000  -c 20
run_ab D-nginx-proxy-keep   http://127.0.0.1:8082/p/hello.txt -k -n 20000 -c 50
run_ab D-our-proxy-keep     http://127.0.0.1:8083/p/hello.txt -k -n 20000 -c 50
run_ab E-our-concat         http://127.0.0.1:8083/c/merged.txt -n 30000 -c 50
run_ab F-nginx-subfilter    http://127.0.0.1:8082/s/page.html -n 50000 -c 50
run_ab F-our-subfilter      http://127.0.0.1:8083/s/page.html -n 50000 -c 50

# ---- 汇总 ----

echo
echo "== 汇总（ab 输出提取） =="
printf '%-22s %14s %14s %16s %8s\n' "场景" "RPS" "时延ms(均)" "吞吐KB/s" "失败"
for f in "$RESULTS"/*.txt; do
    name=$(basename "$f" .txt)
    rps=$(grep "Requests per second" "$f" | awk '{print $4}')
    lat=$(grep "Time per request" "$f" | head -1 | awk '{print $4}')
    thr=$(grep "Transfer rate" "$f" | awk '{print $3}')
    fail=$(grep "Failed requests" "$f" | awk '{print $3}')
    printf '%-22s %14s %14s %16s %8s\n' "$name" "$rps" "$lat" "$thr" "$fail"
done
echo
echo "原始输出: $RESULTS/"