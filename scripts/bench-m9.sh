#!/bin/sh
# Benchmarks: anginx vs nginx 1.27.4 (runs directly on Linux).
#
# Prerequisites (result report: docs/benchmarks/m9-report.md):
# - nginx 1.27.4 built: inside vendor/nginx-1.27.4
#   `./configure --prefix=/tmp/nginx-bench && make -j4` (objs/nginx exists)
# - release binary: `cargo build --release -p ngx-main`
#   (artifact target/release/anginx; binary name keeps the product name)
# - ab installed: `sudo apt-get install apache2-utils`
#   (the wrk/wrk2 route is blocked by external-repo build security policy —
#   use the official-repo ab instead; both sides use the same load generator, fair comparison)
#
# Topology: origin(8081, nginx static origin) ← two tested servers proxy /p/ to origin;
#       nginx tested(8082) vs anginx tested(8083); both sides worker_processes 4.
# Scenarios: A static small files (no keep-alive) / B static small files (keep-alive) /
#       C static large file 1MB / D proxied small files (keep-alive) /
#       E concat merged delivery (session-9 feature — the vendor snapshot has no concat
#       module, tested-side absolute values only) / F sub_filter replacement (session-9 feature, both sides compared)
# Fairness notes (methodology): same-machine loopback, same load generator, same worker count;
#       **multi-round median** (ROUNDS rounds, default 3 — the median removes single-round
#       outliers) + **scheduling hedging** (odd rounds nginx first, even rounds tested
#       first — order bias symmetrized); no inter-round cooldown (loopback load is light, thermal drift negligible).
#
# Usage (Linux):
#   bash scripts/bench-m9.sh          # default 3 rounds
#   ROUNDS=5 bash scripts/bench-m9.sh # custom round count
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
# E/F scenario material (concat source files + sub_filter page)
printf 'part-a-content\n' > "$WWW/a.txt"
printf 'part-b-content\n' > "$WWW/b.txt"
printf '<html><body>hello sub_filter target page for bench</body></html>\n' > "$WWW/page.html"

# ---- configuration (both sides isomorphic: worker_processes 4 + /p/ proxy to origin) ----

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
        # note: the vendor snapshot is trimmed without the concat module — scenario E has tested-side absolute values only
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

# ---- startup (nginx daemon mode self-detaches; tested foreground + nohup) ----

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

# readiness wait (three ports connectable, ≤10s)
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

# ---- scenario execution (multi-round + scheduling hedging) ----

# round count (median sample size; odd/even rounds swap order to hedge scheduling bias)
ROUNDS=${ROUNDS:-3}

run_ab() {
    name=$1; url=$2; shift 2
    ab "$@" "$url" > "$RESULTS/${name}-r${ROUND}.txt" 2>&1
    echo "  round ${ROUND}/${ROUNDS}: ${name}"
}

# scenario table: id | nginx URL | tested URL | ab params (scenario E: vendor has no
# concat module — tested-side absolute values only, nginx URL placeholder "-")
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
    # scheduling hedge: odd rounds nginx first / even rounds tested first (order bias symmetrized)
    echo "$SCENARIOS" | while IFS='|' read -r sid nurl oururl args; do
        [ -n "$sid" ] || continue
        if [ $((ROUND % 2)) -eq 1 ]; then
            if [ "$nurl" != "-" ]; then run_ab "${sid}-nginx" "$nurl" $args; fi
            run_ab "${sid}-our" "$oururl" $args
        else
            run_ab "${sid}-our" "$oururl" $args
            if [ "$nurl" != "-" ]; then run_ab "${sid}-nginx" "$nurl" $args; fi
        fi
        # inter-scenario silence (let the previous scenario's load aftermath settle — light cooldown)
        sleep 1
    done
    r=$((r + 1))
done

# ---- summary (multi-round median — middle sample after sort) ----

# median <vals...>: numeric median (odd samples take the middle; even samples average the
# middle two — awk implementation)
median() {
    printf '%s\n' "$@" | sort -n | awk '
        $1 != "-" { v[++n] = $1 }
        END {
            if (n == 0) { print "-"; exit }
            if (n % 2 == 1) printf "%g", v[(n + 1) / 2]
            else printf "%g", (v[n / 2] + v[n / 2 + 1]) / 2
        }'
}

# extract single-file metrics (missing → "-")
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
