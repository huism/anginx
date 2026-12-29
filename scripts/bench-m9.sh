#!/bin/sh
# Benchmarks: anginx vs nginx 1.27.4 (runs directly on Linux).
#
# Prerequisites:
# - nginx 1.27.4 built inside vendor/nginx-1.27.4:
#     ./configure --prefix=/tmp/nginx-bench --with-http_sub_module \
#         [--without-http_rewrite_module] && make -j
#   (the rewrite module may be disabled when PCRE dev files are absent —
#   the bench configs use no rewrite/regex directives)
# - anginx release: `cargo build --release -p ngx-main`
#   (artifact target/release/anginx; binary name keeps the product name)
# - ab (apache2-utils) on PATH, or AB=/path/to/ab (root-less hosts may
#   extract the official .deb locally and export AB + LD_LIBRARY_PATH;
#   the wrk/wrk2 route is blocked by the external-repo build security
#   policy — the official-repo ab is used instead; both sides share the
#   same load generator, fair comparison)
# - curl for the readiness checks; taskset optional (CPU pinning below)
#
# Reproducibility / resource limits (stable cross-machine reproduction):
# - CPU pinning via taskset (affinity is inherited by worker forks):
#     subject servers (nginx-test :8082, anginx-test :8083) → BENCH_SERVER_CPUS
#     origin (:8081)                                        → BENCH_ORIGIN_CPUS
#     load generator (ab)                                   → BENCH_AB_CPUS
#   Auto-plan when unset: >=12 CPUs → 0-3 / 4-7 / 8-11; 8–11 CPUs → 0-3 /
#   4-7 / 4-7 (ab shares the origin set — symmetric for both sides); <8 →
#   pinning skipped with a warning. Pinning is skipped (warning) when
#   taskset is unavailable.
# - worker_processes 4 fixed on both subjects (matches the 4-CPU server set).
# - Per-scenario warmup (round 1, before the measured runs): substantial
#   unmeasured load at the measured concurrency (per-scenario request count
#   in the table) — page cache + connection/allocator/kernel-timer warm
#   state; sub-second warmups leave a first-round cold bias.
# - Multi-round median (ROUNDS rounds, default 3 — the median removes
#   single-round outliers) + scheduling hedging (odd rounds nginx first,
#   even rounds tested first — order bias symmetrized) + 1s inter-scenario
#   cooldown; no inter-round cooldown (loopback load is light).
# - Stability metric: per-scenario RPS coefficient of variation (CV%)
#   across rounds — the cross-machine drift indicator.
# - Environment snapshot (host/CPU/kernel/memory/tool versions/pinning
#   plan/rounds) → stdout + $RESULTS/env.txt (reproduction context).
#
# Topology: origin(8081, nginx static origin) ← two tested servers proxy /p/ to origin;
#       nginx tested(8082) vs anginx tested(8083); both sides worker_processes 4.
# Scenarios: A static small files (no keep-alive) / B static small files (keep-alive) /
#       C static large file 1MB / D proxied small files (keep-alive) /
#       E concat merged delivery (session-9 feature — the vendor snapshot has no concat
#       module, tested-side absolute values only) / F sub_filter replacement (session-9
#       feature, both sides compared) / G static large file 1MB with `sendfile on`
#       (both sides — the zero-copy path; nginx sendfile/tcp_nopush default off and
#       anginx mirrors the defaults, so G opts in explicitly and symmetrically)
# Fairness notes (methodology): same-machine loopback, same load generator, same
#       worker count, same CPU pinning plan, same warmup; defaults verified
#       symmetric (sendfile off / tcp_nopush off on both sides).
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

# ab resolution: AB env override (path or name) → PATH lookup
AB=${AB:-ab}

[ -x "$NGX" ] || { echo "nginx 未构建: $NGX 不存在"; exit 1; }
[ -x "$OUR" ] || { echo "release 未构建: $OUR 不存在"; exit 1; }
command -v "$AB" >/dev/null 2>&1 || { echo "ab 缺失: 安装 apache2-utils 或设 AB=/path/to/ab"; exit 1; }
command -v curl >/dev/null 2>&1 || { echo "curl 缺失"; exit 1; }

# ---- CPU pinning plan (resource limits for reproducibility) ----

PIN_SERVER=${BENCH_SERVER_CPUS:-}
PIN_ORIGIN=${BENCH_ORIGIN_CPUS:-}
PIN_AB=${BENCH_AB_CPUS:-}
if [ -z "$PIN_SERVER$PIN_ORIGIN$PIN_AB" ]; then
    if command -v taskset >/dev/null 2>&1; then
        NP=$(nproc)
        if [ "$NP" -ge 12 ]; then
            PIN_SERVER=0-3; PIN_ORIGIN=4-7; PIN_AB=8-11
        elif [ "$NP" -ge 8 ]; then
            PIN_SERVER=0-3; PIN_ORIGIN=4-7; PIN_AB=4-7
            echo "提示: CPU < 12，ab 与 origin 共享 4-7（两侧对称）"
        else
            echo "警告: CPU < 8，跳过固定（漂移风险上升）"
        fi
    else
        echo "警告: 无 taskset，跳过 CPU 固定（漂移风险上升）"
    fi
fi

# "-" = explicit no-pinning marker (normalized to empty so the startup
# checks and run_pinned agree)
if [ "$PIN_SERVER" = "-" ]; then PIN_SERVER=""; fi
if [ "$PIN_ORIGIN" = "-" ]; then PIN_ORIGIN=""; fi
if [ "$PIN_AB" = "-" ]; then PIN_AB=""; fi

# run_pinned <cpus> <cmd...>: execute under taskset when a cpu list is given
run_pinned() {
    cpus=$1; shift
    if [ -n "$cpus" ] && command -v taskset >/dev/null 2>&1; then
        taskset -c "$cpus" "$@"
    else
        "$@"
    fi
}

rm -rf "$BENCH"
mkdir -p "$WWW" "$RESULTS" "$BENCH/logs"
printf 'hello world\n' > "$WWW/hello.txt"
dd if=/dev/urandom of="$WWW/big.bin" bs=1M count=1 2>/dev/null
# E/F scenario material (concat source files + sub_filter page)
printf 'part-a-content\n' > "$WWW/a.txt"
printf 'part-b-content\n' > "$WWW/b.txt"
printf '<html><body>hello sub_filter target page for bench</body></html>\n' > "$WWW/page.html"

# ---- environment snapshot (reproduction context) ----

{
    echo "date:        $(date -u +%FT%TZ)"
    echo "kernel:      $(uname -srmo)"
    echo "cpus:        $(nproc) ($(grep -m1 'model name' /proc/cpuinfo 2>/dev/null | cut -d: -f2- | sed 's/^ //'))"
    echo "memory:      $(free -m 2>/dev/null | awk '/Mem:/{print $2}') MB"
    echo "governor:    $(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo n/a)"
    echo "nginx:       $("$NGX" -v 2>&1)"
    echo "rustc:       $(rustc -V 2>/dev/null || echo n/a)"
    echo "repo HEAD:   $(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo n/a)"
    echo "ab:          $(command -v "$AB")"
    echo "pinning:     server=${PIN_SERVER:--} origin=${PIN_ORIGIN:--} ab=${PIN_AB:--}"
    echo "rounds:      ${ROUNDS:-3}"
} | tee "$RESULTS/env.txt"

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
        location /sf/ {
            sendfile on;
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
        location /sf/ {
            sendfile on;
        }
    }
}
EOF

# ---- startup (nginx daemon mode self-detaches; tested foreground + nohup) ----

run_pinned "$PIN_ORIGIN" "$NGX" -p "$BENCH" -c origin.conf
run_pinned "$PIN_SERVER" "$NGX" -p "$BENCH" -c nginx-test.conf
if [ -n "$PIN_SERVER" ]; then
    nohup taskset -c "$PIN_SERVER" "$OUR" -c "$BENCH/our.conf" > "$BENCH/our-stdout.log" 2>&1 &
else
    nohup "$OUR" -c "$BENCH/our.conf" > "$BENCH/our-stdout.log" 2>&1 &
fi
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

# ---- scenario execution (warmup + multi-round + scheduling hedging) ----

# round count (median sample size; odd/even rounds swap order to hedge scheduling bias)
ROUNDS=${ROUNDS:-3}

run_ab() {
    name=$1; url=$2; shift 2
    f="$RESULTS/${name}-r${ROUND}.txt"
    attempt=1
    while :; do
        run_pinned "$PIN_AB" "$AB" "$@" "$url" > "$f" 2>&1
        # sanity filter: negative metrics mean the wall clock jumped during
        # the run (WSL2 resyncs the guest clock with the host) and ab's
        # elapsed-time math went negative; zero completions mean the run
        # died early. Retry the round (bounded) instead of poisoning the
        # median.
        bad=0
        if grep -qE "Requests per second:[[:space:]]+-" "$f"; then bad=1; fi
        if grep -qE "Complete requests:[[:space:]]+0$" "$f"; then bad=1; fi
        if [ "$bad" -eq 0 ] || [ "$attempt" -ge 3 ]; then break; fi
        echo "  round ${ROUND}/${ROUNDS}: ${name} — 无效样本（时钟跳变?），重试 ${attempt}"
        attempt=$((attempt + 1))
        sleep 1
    done
    echo "  round ${ROUND}/${ROUNDS}: ${name}"
}

warmup_ab() {
    # substantial unmeasured load (round 1 only): page cache + connection/
    # allocator/kernel-timer warm state at the measured concurrency —
    # sub-second warmups leave a first-round cold bias (measured: the first
    # measured round ran 10-30% below later rounds on the tested side)
    run_pinned "$PIN_AB" "$AB" -n "${2:-20000}" -c 50 "$1" > /dev/null 2>&1 || true
}

# scenario table: id | nginx URL | tested URL | ab params | warmup requests
# (scenario E: vendor has no concat module — tested-side absolute values
# only, nginx URL placeholder "-"). Run lengths target ≥ ~3s per side:
# sub-second runs are dominated by connection-setup transients on this
# platform (measured: the same binary swings ±8pp RPS between 0.7s runs).
# Warmup column: substantial unmeasured load before round 1 (large-file
# scenarios use a smaller count — each request moves ~1MB).
SCENARIOS="
A|http://127.0.0.1:8082/hello.txt|http://127.0.0.1:8083/hello.txt|-n 50000 -c 50|20000
B|http://127.0.0.1:8082/hello.txt|http://127.0.0.1:8083/hello.txt|-k -n 300000 -c 50|20000
C|http://127.0.0.1:8082/big.bin|http://127.0.0.1:8083/big.bin|-n 6000 -c 20|2000
D|http://127.0.0.1:8082/p/hello.txt|http://127.0.0.1:8083/p/hello.txt|-k -n 100000 -c 50|20000
E|-|http://127.0.0.1:8083/c/merged.txt|-n 30000 -c 50|20000
F|http://127.0.0.1:8082/s/page.html|http://127.0.0.1:8083/s/page.html|-n 50000 -c 50|20000
G|http://127.0.0.1:8082/sf/big.bin|http://127.0.0.1:8083/sf/big.bin|-n 30000 -c 20|2000
"

echo "== 场景执行（${ROUNDS} 轮，奇偶轮顺序对冲，首轮前预热）=="
r=1
while [ $r -le "$ROUNDS" ]; do
    ROUND=$r
    echo "$SCENARIOS" | while IFS='|' read -r sid nurl oururl args wnum; do
        [ -n "$sid" ] || continue
        if [ "$ROUND" -eq 1 ]; then
            [ "$nurl" != "-" ] && warmup_ab "$nurl" "$wnum"
            warmup_ab "$oururl" "$wnum"
        fi
        # scheduling hedge: odd rounds nginx first / even rounds tested first (order bias symmetrized)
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

# ---- summary (multi-round median + CV drift metric) ----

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

# cv <vals...>: coefficient of variation (%) of the numeric samples — the
# cross-round drift indicator (single sample → "-")
cv() {
    printf '%s\n' "$@" | awk '
        $1 != "-" { v[++n] = $1; s += $1; ss += $1 * $1 }
        END {
            if (n < 2) { print "-"; exit }
            m = s / n; var = ss / n - m * m
            if (var < 0) var = 0
            printf "%.1f", sqrt(var) / m * 100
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
echo "== 汇总（${ROUNDS} 轮中位数：RPS / CV%漂移 / 时延ms / 吞吐KB/s / 失败）=="
printf '%-4s %-8s %14s %8s %14s %16s %8s\n' "场景" "侧" "RPS(中位)" "CV%" "时延ms(中位)" "吞吐KB/s(中位)" "失败(中位)"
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
        printf '%-4s %-8s %14s %8s %14s %16s %8s\n' \
            "$sid" "$side" "$(median $rps_vals)" "$(cv $rps_vals)" "$(median $lat_vals)" \
            "$(median $thr_vals)" "$(median $fail_vals)"
    done
done
echo
echo "环境快照: $RESULTS/env.txt"
echo "原始输出: $RESULTS/（每场景每轮一份）"