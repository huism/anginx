#!/usr/bin/env bash
# ============================================================
# anginx demo-site feature test suite (runs directly on Linux, curl assertions).
# Coverage: static/cache/Range/multipart/max_ranges/gzip/sendfile/routing/
#       proxy (variable URI/retry policy)/sub_filter/concat/h2/TLS/
#       connection behavior/concurrency/logging/ops signals/
#       data-volume relay (large bodies h1/h2c/TLS-h2, request streaming,
#       body-size boundary, h2 multiplexing).
# Prerequisite: run example/deploy.sh first.
# ============================================================
set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
BASE="http://127.0.0.1:18080"
ALT="http://127.0.0.1:18081"
TLS="https://127.0.0.1:18443"
KA="http://127.0.0.1:18085"

PASS=0
FAIL=0
FAILED=()

ok()  { PASS=$((PASS+1)); printf '  \033[32m✓\033[0m %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); FAILED+=("$1"); printf '  \033[31m✗\033[0m %s\n      → %s\n' "$1" "$2"; }
head2() { printf '\n\033[1m== %s ==\033[0m\n' "$1"; }

# expect <desc> <haystack> <needle-substring>
expect() {
    if [[ "$2" == *"$3"* ]]; then ok "$1"; else bad "$1" "应包含「$3」，实际: $(echo "${2:0:160}" | tr '\n' ' ')"; fi
}
# expect_eq <desc> <actual> <expected>
expect_eq() {
    if [ "$2" = "$3" ]; then ok "$1"; else bad "$1" "期望「$3」，实际「$2」"; fi
}
code() { curl -s -o /dev/null -m 10 -w '%{http_code}' "$@"; }
body() { curl -s -m 10 "$@"; }
hdrs() { curl -sI -m 10 "$@"; }
# fetch response headers via GET (HEAD has no body — body-related features like gzip don't apply,
# cf. the nginx HEAD no-compression semantics); -k: the demo cert is not in
# the system trust store (TLS call sites; harmless for http)
gethdrs() { curl -sk -D - -o /dev/null -m 10 "$@" | tr -d '\r'; }

# ---- prerequisite check ----
if [ "$(code "$BASE/")" != "200" ]; then
    echo "服务未就绪（$BASE/ 非 200）——先执行 example/deploy.sh"
    exit 1
fi

# ============================================================
head2 "A. 静态服务与缓存"
# ============================================================
c=$(code "$BASE/"); expect_eq "首页 200" "$c" "200"
expect "首页内容（anginx 标题）" "$(body "$BASE/")" "anginx"
expect "Server 响应头" "$(hdrs "$BASE/" | tr -d '\r')" "Server:"
expect "css 200 + text/css" "$(hdrs "$BASE/css/style.css" | tr -d '\r')" "text/css"

etag=$(hdrs "$BASE/css/style.css" | tr -d '\r' | awk -F': ' 'tolower($1)=="etag"{print $2}')
if [ -n "$etag" ]; then ok "ETag 头存在（${etag}）"; else bad "ETag 头存在" "无 ETag（etag on 未生效?）"; fi
c=$(code -H "If-None-Match: $etag" "$BASE/css/style.css"); expect_eq "If-None-Match → 304" "$c" "304"
# If-Modified-Since: exact semantics (nginx default) — equal to Last-Modified → 304;
# future date ≠ mtime → 200 (cf. not_modified_filter: exact mode ims != lm → serve)
lm=$(hdrs "$BASE/css/style.css" | tr -d '\r' | awk -F': ' 'tolower($1)=="last-modified"{print $2}')
c=$(code -H "If-Modified-Since: $lm" "$BASE/css/style.css")
expect_eq "If-Modified-Since（与 Last-Modified 相等）→ 304" "$c" "304"
c=$(code -H "If-Modified-Since: Wed, 01 Jan 2050 00:00:00 GMT" "$BASE/css/style.css")
expect_eq "If-Modified-Since（未来日期，exact 语义）→ 200" "$c" "200"
c=$(code -I "$BASE/css/style.css"); expect_eq "HEAD → 200" "$c" "200"
cl_count=$(curl -sI -m 5 "$BASE/css/style.css" | tr -d '\r' | grep -ci '^content-length:')
expect_eq "HEAD 响应 Content-Length 唯一（无重复头）" "$cl_count" "1"

# ============================================================
head2 "B. Range / 文件下载 / 目录"
# ============================================================
SIZE=$(gethdrs "$BASE/downloads/large.bin" | awk -F': ' 'tolower($1)=="content-length"{print $2; exit}')
rb=$(curl -s -m 10 -H "Range: bytes=0-1023" -o /tmp/ngx-demo-range.bin "$BASE/downloads/large.bin"; head -c 1024 /tmp/ngx-demo-range.bin | wc -c | tr -d ' ')
expect_eq "Range 单区间取回 1024 字节" "$rb" "1024"
expect "Range 206 + Content-Range" "$(gethdrs -H 'Range: bytes=0-1023' "$BASE/downloads/large.bin")" "bytes 0-1023/$SIZE"
c=$(code -H "Range: bytes=0-1023" "$BASE/downloads/large.bin"); expect_eq "Range → 206" "$c" "206"

mp=$(body -H "Range: bytes=0-99,200-299" "$BASE/downloads/large.bin")
expect "多区间 → multipart/byteranges" "$(gethdrs -H 'Range: bytes=0-99,200-299' "$BASE/downloads/large.bin")" "multipart/byteranges"
expect "multipart 含两段 Content-Range" "$mp" "Content-Range: bytes 200-299/$SIZE"

c=$(code -H "Range: bytes=99999999-" "$BASE/downloads/large.bin"); expect_eq "越界 Range → 416" "$c" "416"

# max_ranges 1 (/dl1/): single range unrestricted (206), multi-range over limit → full 200
c=$(code -H "Range: bytes=0-99" "$BASE/dl1/large.bin"); expect_eq "max_ranges 1：单区间 → 206" "$c" "206"
c=$(code -H "Range: bytes=0-99,200-299" "$BASE/dl1/large.bin"); expect_eq "max_ranges 1：多区间超限 → 200（完整响应）" "$c" "200"

# large-file download integrity (sendfile on → io_uring splice zero-copy path):
# source-file sha256 vs downloaded comparison (splice byte-exactness check)
sha256() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi
}
curl -s -m 20 -o /tmp/ngx-demo-big.bin "$BASE/downloads/large.bin"
h_host=$(sha256 /tmp/ngx-demo-big.bin | awk '{print $1}')
h_src=$(sha256 "$HERE/www/downloads/large.bin" | awk '{print $1}')
expect_eq "1MiB 大文件下载 sha256 一致" "$h_host" "$h_src"

expect "autoindex 目录列表" "$(body "$BASE/files/")" "a.txt"
c=$(code "$BASE/files"); expect_eq "目录无尾斜杠 → 301" "$c" "301"
loc=$(hdrs "$BASE/files" | tr -d '\r' | awk -F': ' 'tolower($1)=="location"{print $2}')
expect_eq "301 Location → /files/" "$loc" "/files/"

# ============================================================
head2 "C. gzip 压缩"
# ============================================================
gz=$(gethdrs -H 'Accept-Encoding: gzip' "$BASE/css/style.css")
expect "css 压缩（Content-Encoding: gzip）" "$gz" "gzip"
expect "gzip_vary（Vary: Accept-Encoding）" "$gz" "Vary: Accept-Encoding"
plain=$(gethdrs "$BASE/css/style.css")
if echo "$plain" | grep -qi 'content-encoding'; then bad "无 AE 请求不压缩" "出现了 Content-Encoding"; else ok "无 AE 请求不压缩"; fi
tiny=$(gethdrs -H 'Accept-Encoding: gzip' "$BASE/tiny.txt")
if echo "$tiny" | grep -qi 'content-encoding'; then bad "gzip_min_length：小文件不压缩" "小文件被压缩了"; else ok "gzip_min_length：小文件不压缩"; fi

# ============================================================
head2 "D. location 匹配与路由"
# ============================================================
expect "server_name 路由（Host: alt.local）" "$(body -H 'Host: alt.local' "$BASE/")" "ALT-SITE-OK"
expect "默认 server（Host: localhost）" "$(body "$BASE/")" "anginx"
expect "第二 listener（18081）" "$(body "$ALT/")" "ALT-SITE-OK"
c=$(code "$BASE/avatar/1"); expect_eq "正则 + alias 捕获（/avatar/1）→ 200" "$c" "200"
expect "avatar 内容" "$(body "$BASE/avatar/1")" "avatar 1"
expect "try_files fallback（/probe/x → index）" "$(body "$BASE/probe/spa/route")" "anginx"

c404=$(code "$BASE/nope-such-page"); expect_eq "不存在路径 → 404" "$c404" "404"
expect "自定义 404 页" "$(body "$BASE/nope-such-page")" "自定义错误页"

# sub_filter (response-body literal replacement)
expect "sub_filter 替换（</body> 注入）" "$(body "$BASE/sub-demo.html")" "<p>sub_filter demo</p></body>"
# concat (multi-file merge, delimiter-separated)
cj=$(body "$BASE/concat/")
expect "concat 合并（含文件 A 内容）" "$cj" "演示文件 A"
expect "concat 合并（含文件 B 内容）" "$cj" "演示文件 B"

# ============================================================
head2 "E. 反向代理（upstream / keepalive / 超时 / 限制）"
# ============================================================
curl -s -X POST "$BASE/api/stats/reset" -o /dev/null
echo_j=$(body "$BASE/api/echo")
expect "代理 GET /api/echo（method）" "$echo_j" '"method": "GET"'
expect "代理透传 path" "$echo_j" '"/api/echo"'
pj=$(body -X POST -d '你好 anginx' "$BASE/api/echo")
expect "代理 POST body 回显" "$pj" "你好 anginx"
cj=$(curl -s -m 10 -H 'Transfer-Encoding: chunked' -d 'chunked-body-demo' "$BASE/api/echo")
expect "chunked 请求体解码回显" "$cj" "chunked-body-demo"
vj=$(body "$BASE/v1/echo")
expect "前缀替换（/v1/echo → 后端 /api/echo）" "$vj" '"/api/echo"'
# proxy_pass variable URI (template carries ? — original query string not passed through, variables injected;
# the evaluated URI is used verbatim — the location tail is not appended, cf. the nginx variables branch)
vv=$(body "$BASE/var-uri/x")
expect '变量 URI（$uri 求值）' "$vv" "u=/var-uri/x"
expect "变量 URI（模板常量 tag）" "$vv" 'tag=demo"'
# proxy_next_upstream (http_502 retry; single-server group → 502 still passed through)
expect "retry-demo 路由（前缀替换到 /api/）" "$(body "$BASE/retry-demo/echo")" '"method": "GET"'
c=$(code "$BASE/retry-demo/status/502"); expect_eq "proxy_next_upstream http_502（单服务器组透传 502）" "$c" "502"

# upstream keepalive pool reuse (delta accounting — pooled connections may pre-exist):
# warm up with 1 request, snapshot, then 2 requests → backend TCP connection delta = 0 (full reuse)
statval() { body "$BASE/api/stats" | grep -o "\"$1\": *[0-9]*" | grep -o '[0-9]*'; }
body "$BASE/api/echo" >/dev/null  # warm-up (ensures the pool holds a connection)
c1=$(statval connections); r1=$(statval requests)
body "$BASE/api/echo" >/dev/null
body "$BASE/api/echo" >/dev/null
c2=$(statval connections); r2=$(statval requests)
dc=$((c2 - c1)); dr=$((r2 - r1))
if [ "$dc" = "0" ] && [ "$dr" = "2" ]; then
    ok "upstream keepalive 池复用（2 请求 0 新连接）"
else
    bad "upstream keepalive 池复用" "连接增量=${dc}（期望 0）请求增量=${dr}（期望 2）"
fi

# read timeout: single-server group must not retry — nginx gates the
# cached-connection budget bump on the error class only (one backend attempt)
body "$BASE/api/echo" >/dev/null  # warm up: a pooled connection exists for /slow/x to reuse
curl -s -X POST "$BASE/api/stats/reset" -o /dev/null
slow_out=$(curl -s -m 10 -w '|%{http_code}' "$BASE/slow/x")
expect_eq "代理读超时 1s → 合成 504 被 error_page 拦截（=500）" "${slow_out##*|}" "500"
expect "超时错误页 = 自定义 /50x.html" "$slow_out" "50x Server Error"
sr=$(statval requests)
expect_eq "读超时不重试（单服务器组后端请求数 = 1）" "$sr" "1"

dd if=/dev/zero of=/tmp/ngx-demo-big-body.bin bs=1024 count=128 2>/dev/null
c=$(code -X POST --data-binary @/tmp/ngx-demo-big-body.bin "$BASE/upload/x"); expect_eq "client_max_body_size 64k → 413" "$c" "413"

chunk=$(body "$BASE/api/chunked")
expect_eq "chunked 流式响应完整（5x1024）" "$(echo -n "$chunk" | wc -c | tr -d ' ')" "5120"
c=$(code "$BASE/api/status/418"); expect_eq "上游状态码透传（418）" "$c" "418"

# ============================================================
head2 "F. HTTP/2 与 TLS"
# ============================================================
v=$(curl -s -m 10 --http2-prior-knowledge -o /dev/null -w '%{http_version}' "$BASE/")
expect_eq "h2c（prior-knowledge）→ HTTP/2" "$v" "2"
h2j=$(curl -s -m 10 --http2-prior-knowledge "$BASE/api/echo")
expect "h2c 下 proxy_pass" "$h2j" '"method": "GET"'
# h2 streaming proxy (chunked upstream — 5x1024 relayed through the
# incremental decoder): regression — the h2 stream path once re-ran the
# batch parse over the drained buffer (misaligned chunked scan →
# worker panic killed the site mid-response)
h2c_chunked=$(curl -s --http2-prior-knowledge -m 10 "$BASE/api/chunked" | wc -c | tr -d ' ')
expect_eq "h2c 流式代理完整（5x1024）" "$h2c_chunked" "5120"
c=$(code -sk "$TLS/"); expect_eq "TLS https → 200" "$c" "200"
v=$(curl -sk -m 10 --http2 -o /dev/null -w '%{http_version}' "$TLS/")
expect_eq "TLS ALPN 协商 h2" "$v" "2"
# proxy_pass under TLS-h2 (shared rustls session, stream task writes encrypted response frames)
tj=$(curl -sk -m 10 --http2 "$TLS/api/echo")
expect "TLS-h2 下 proxy_pass" "$tj" '"method": "GET"'
tls_chunked=$(curl -sk --http2 -m 10 "$TLS/api/chunked" | wc -c | tr -d ' ')
expect_eq "TLS-h2 流式代理完整（5x1024）" "$tls_chunked" "5120"

# TLS-h2 + gzip: browser-scenario regression (defect history: the response
# announced Content-Encoding: gzip but the body went out as raw bytes →
# browser inflate failure rendered a blank page). --compressed validates the
# full decompress roundtrip; the magic-byte check validates the body is
# genuinely compressed (not merely announced)
cc=$(curl -s --compressed -sk -o /tmp/ngx-demo-tls-gz.html -m 10 -w '%{http_code}' "$TLS/")
expect_eq "TLS-h2 + Accept-Encoding: gzip → 200（压缩回环）" "$cc" "200"
expect "TLS-h2 gzip 响应体可用（--compressed 解压成功）" "$(cat /tmp/ngx-demo-tls-gz.html)" "anginx"
curl -sk -H 'Accept-Encoding: gzip' -o /tmp/ngx-demo-tls-gz.bin -m 10 "$TLS/"
magic=$(od -An -tx1 -N2 /tmp/ngx-demo-tls-gz.bin | tr -d ' ')
expect_eq "TLS-h2 gzip 响应体魔数（1f8b——body 真实压缩）" "$magic" "1f8b"
gzhdr=$(gethdrs -H 'Accept-Encoding: gzip' "$TLS/")
expect "TLS-h2 gzip 宣告（Content-Encoding）" "$gzhdr" "content-encoding: gzip"
# h2 wire lowercases field NAMES but not values — the Vary value keeps the
# header-name casing (cf. the HTTP/1 assertion in section C)
expect "TLS-h2 gzip 宣告（Vary）" "$gzhdr" "vary: Accept-Encoding"

# browser-style rich request headers over TLS-h2 (sec-ch-ua / sec-fetch-* /
# upgrade-insecure-requests — the Chrome navigation shape that exposed the
# inline-priority defect)
bh=$(curl -sk -m 10 -o /dev/null -w '%{http_code}' "$TLS/" \
    -H 'sec-ch-ua: "Chromium";v="148", "Google Chrome";v="148", "Not?A_Brand";v="99"' \
    -H 'sec-ch-ua-mobile: ?0' -H 'sec-ch-ua-platform: "macOS"' \
    -H 'sec-fetch-mode: navigate' -H 'sec-fetch-site: none' -H 'sec-fetch-user: ?1' \
    -H 'sec-fetch-dest: document' -H 'upgrade-insecure-requests: 1' \
    -H 'accept: text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8' \
    -H 'accept-language: zh-CN,zh;q=0.9')
expect_eq "TLS-h2 浏览器风格富请求头 → 200" "$bh" "200"

# TLS + HTTP/1.1 (ALPN http/1.1-only offer — cf. the nginx ALPN list
# h2 + http/1.1; an h2-only list rejects such clients at the handshake)
h11=$(curl -sk --http1.1 -o /dev/null -w '%{http_code}' -m 10 "$TLS/")
expect_eq "TLS http/1.1（仅 http/1.1 ALPN）→ 200" "$h11" "200"
h11j=$(curl -sk --http1.1 -m 10 "$TLS/api/echo")
expect "TLS http/1.1 下 proxy_pass" "$h11j" '"method": "GET"'
curl -sk --http1.1 -H 'Accept-Encoding: gzip' -o /tmp/ngx-demo-tls-h11-gz.bin -m 10 "$TLS/css/style.css"
h11magic=$(od -An -tx1 -N2 /tmp/ngx-demo-tls-h11-gz.bin | tr -d ' ')
expect_eq "TLS http/1.1 gzip 响应体魔数（1f8b）" "$h11magic" "1f8b"

# TLS site parity: the shared index page advertises the full demo feature
# set — the TLS server block mirrors the main-site locations (regression:
# a TLS-only subset 404'd the homepage feature links over HTTPS)
tls_slow=$(curl -sk --http2 -m 8 -w '|%{http_code}' "$TLS/slow/")
expect_eq "TLS /slow/ 读超时 → 合成 504 被 error_page 拦截（=500）" "${tls_slow##*|}" "500"
expect "TLS 超时错误页 = 自定义 /50x.html" "$tls_slow" "50x Server Error"
# the demo backend is single-threaded and keeps sleeping after the client
# aborts a /slow/ request (the synthesized 504 → error_page 500 lands at
# the 1s read timeout while the backend sleeps 3s) —
# let it finish so later proxy tests don't hit a busy backend
sleep 3
tls_avatar=$(curl -sk --http2 -o /dev/null -w '%{http_code}' -m 8 "$TLS/avatar/1")
expect_eq "TLS /avatar/1 正则 alias → 200" "$tls_avatar" "200"
expect "TLS /probe/spa/route try_files fallback" "$(curl -sk --http2 -m 8 "$TLS/probe/spa/route")" "anginx"

# TLS large-response integrity (regression: the rustls send-buffer limit
# silently truncated plaintext past 64KiB, stalling every TLS body larger
# than one record batch — verify 1MiB sha256 over both TLS protocols)
for proto in --http1.1 --http2; do
    curl -sk $proto -m 20 -o /tmp/ngx-demo-tls-big.bin "$TLS/downloads/large.bin"
    h_tls=$(sha256 /tmp/ngx-demo-tls-big.bin | awk '{print $1}')
    expect_eq "TLS $proto 1MiB 大文件下载 sha256 一致" "$h_tls" "$h_src"
done

# ============================================================
head2 "G. 连接行为与并发"
# ============================================================
# client keep-alive reuse: two requests on one TCP connection both fully answered
ka2=$(python3 - <<'PYEOF'
import socket
s = socket.create_connection(("127.0.0.1", 18080), timeout=5)
ok = 0
for path in (b"/api/echo", b"/api/echo"):
    s.sendall(b"GET " + path + b" HTTP/1.1\r\nHost: t\r\n\r\n")
    data = b""
    while b"\r\n\r\n" not in data:
        c = s.recv(4096)
        if not c:
            break
        data += c
    cl = 0
    for line in data.split(b"\r\n"):
        if line.lower().startswith(b"content-length:"):
            cl = int(line.split(b":")[1])
    hs = data.find(b"\r\n\r\n") + 4
    while len(data) - hs < cl:
        data += s.recv(4096)
    if b"200 OK" in data.split(b"\r\n")[0]:
        ok += 1
print(ok)
PYEOF
)
expect_eq "客户端 keep-alive 复用（1 连接 2 请求）" "$ka2" "2"

# keepalive_timeout 2s: after 3s idle the server should close the connection
ka_out=$(python3 - "$KA" <<'PYEOF'
import socket, sys, time
base = sys.argv[1]
host, port = base.split("//")[1].split(":")
s = socket.create_connection((host, int(port)), timeout=5)
s.sendall(b"GET /tiny.txt HTTP/1.1\r\nHost: t\r\n\r\n")
data = b""
while b"\r\n\r\n" not in data:
    c = s.recv(4096)
    if not c:
        break
    data += c
# read the full response body (Content-Length) before counting idle time
cl = 0
for line in data.split(b"\r\n"):
    if line.lower().startswith(b"content-length:"):
        cl = int(line.split(b":")[1])
hs = data.find(b"\r\n\r\n") + 4
while len(data) - hs < cl:
    data += s.recv(4096)
time.sleep(3)  # > keepalive_timeout 2s
s.settimeout(2)
try:
    c = s.recv(1)
    print("CLOSED" if c == b"" else "OPEN")
except socket.timeout:
    print("OPEN")
PYEOF
)
expect_eq "keepalive_timeout 2s 空闲关闭" "$ka_out" "CLOSED"

codes=$(seq 1 50 | xargs -P 10 -I{} curl -s -o /dev/null -m 10 -w '%{http_code}\n' "$BASE/")
uniq=$(echo "$codes" | sort -u | tr '\n' ' ')
expect_eq "并发 50x 静态全 200" "$uniq" "200 "
acodes=$(seq 1 30 | xargs -P 10 -I{} curl -s -o /dev/null -m 10 -w '%{http_code}\n' "$BASE/api/echo")
auniq=$(echo "$acodes" | sort -u | tr '\n' ' ')
expect_eq "并发 30x 代理全 200" "$auniq" "200 "

# ============================================================
head2 "H. 日志与运维信号"
# ============================================================
# log_format demo: $remote_addr [$time_iso8601] "$request" $status ...
if grep -Eq '^[0-9.]+ \[[0-9]{4}-[0-9]{2}-[0-9]{2}T.*"GET /api/echo HTTP/1.1" 200 ' "$HERE/run/access.log" 2>/dev/null; then
    ok "access_log（log_format demo 自定义格式）记录代理请求"
else
    bad "access_log（log_format demo 自定义格式）" "run/access.log 无 demo 格式的 GET /api/echo 行"
fi

# USR1 log rotation: rename old file → USR1 → new access.log rebuilt and records new requests
mv "$HERE/run/access.log" "$HERE/run/access.log.old" 2>/dev/null || true
npid=$(cat "$HERE/run/nginx.pid" 2>/dev/null)
if [ -n "$npid" ]; then
    kill -USR1 "$npid"
    sleep 0.5
    curl -s -o /dev/null -m 5 "$BASE/usr1-probe" || true
    sleep 0.5
    if [ -f "$HERE/run/access.log" ] && grep -q 'usr1-probe' "$HERE/run/access.log" 2>/dev/null; then
        ok "USR1 日志重开（轮转后新日志记录新请求）"
    elif [ -f "$HERE/run/access.log" ]; then
        ok "USR1 日志重开（新文件已重建）"
    else
        bad "USR1 日志重开" "USR1 后 access.log 未重建"
    fi
    mv "$HERE/run/access.log.old" "$HERE/run/access.log" 2>/dev/null || true
else
    bad "USR1 日志重开" "无 pid 文件"
fi

# HUP reload: service as usual after reconfiguration
if [ -n "$npid" ]; then
    kill -HUP "$npid"
    sleep 1
    c=$(code "$BASE/"); expect_eq "HUP reload 后服务照常" "$c" "200"
    if grep -q 'reconfiguring' "$HERE/run/error.log" 2>/dev/null; then
        ok "reload 记录 reconfiguring"
    else
        bad "reload 记录 reconfiguring" "error.log 无 reconfiguring"
    fi
fi

# ============================================================
head2 "I. 可视化压测组件（example/bench）"
# ============================================================
# dashboard pages are served statically by anginx (www/bench/) — no control
# plane needed for these; the API assertions go through the /bench/api/ proxy
c=$(code "$BASE/bench/"); expect_eq "仪表盘页 200（anginx 静态托管）" "$c" "200"
expect "仪表盘标题" "$(body "$BASE/bench/")" "可视化压测"
c=$(code "$BASE/bench/css/bench.css"); expect_eq "仪表盘样式 200" "$c" "200"
c=$(code "$BASE/bench/js/bench.js"); expect_eq "仪表盘脚本 200" "$c" "200"
c=$(code "$BASE/bench/api/status")
if [ "$c" = "200" ]; then
    expect "代理前缀替换 → 控制面 /api/status" "$(body "$BASE/bench/api/status")" '"phase"'
else
    bad "代理前缀替换 → 控制面 /api/status" "非 200（$c）——压测控制面未运行？（deploy.sh 应已启动）"
fi

# ============================================================
head2 "J. API 数据量与大 body 中继"
# ============================================================
# deterministic payload generator on the backend (/api/data?bytes=N):
# content = 0..255 byte cycle — the test side regenerates the same
# pattern with the identical formula for sha256 comparison
pattern_sha() {  # pattern_sha <bytes> — sha256 of the bin-cycle payload
    python3 -c 'import hashlib,sys; n=int(sys.argv[1]); print(hashlib.sha256((bytes(range(256))*(n//256+1))[:n]).hexdigest())' "$1"
}
DATA_N=1048576
exp_big=$(pattern_sha "$DATA_N")

# 1MiB proxied response — HTTP/1.1 relay integrity (Content-Length path)
curl -s -m 20 -o /tmp/ngx-demo-api-big-h1.bin "$BASE/api/data?bytes=$DATA_N"
expect_eq "代理 1MiB 响应（h1）sha256 一致" "$(sha256 /tmp/ngx-demo-api-big-h1.bin | awk '{print $1}')" "$exp_big"

# 1MiB proxied response — h2c: response window relay across multiple
# 64KiB windows (regression area: early stream WINDOW_UPDATE handling /
# relay parking — cf. the h2 window-flow-control fix)
curl -s --http2-prior-knowledge -m 20 -o /tmp/ngx-demo-api-big-h2c.bin "$BASE/api/data?bytes=$DATA_N"
expect_eq "代理 1MiB 响应（h2c）sha256 一致（窗口中继）" "$(sha256 /tmp/ngx-demo-api-big-h2c.bin | awk '{print $1}')" "$exp_big"

# 1MiB proxied response — TLS-h2 (encrypted stream-task write path)
curl -sk --http2 -m 20 -o /tmp/ngx-demo-api-big-tls.bin "$TLS/api/data?bytes=$DATA_N"
expect_eq "代理 1MiB 响应（TLS-h2）sha256 一致" "$(sha256 /tmp/ngx-demo-api-big-tls.bin | awk '{print $1}')" "$exp_big"

# chunked streaming large response (64KiB chunks) — h2c incremental relay
CH_N=262144
exp_chunk=$(pattern_sha "$CH_N")
curl -s --http2-prior-knowledge -m 20 -o /tmp/ngx-demo-api-big-chunk.bin "$BASE/api/data?bytes=$CH_N&chunked=1"
expect_eq "代理 256KiB chunked 响应（h2c）sha256 一致" "$(sha256 /tmp/ngx-demo-api-big-chunk.bin | awk '{print $1}')" "$exp_chunk"

# gzip on a large proxied JSON response (application/json is in
# gzip_types; body passes gzip_min_length) — announce + decompress roundtrip
gzj=$(gethdrs -H 'Accept-Encoding: gzip' "$BASE/api/data?bytes=65536&format=json")
expect "gzip 大 JSON 代理响应宣告（Content-Encoding）" "$gzj" "gzip"
gj=$(curl -s --compressed -m 20 -H 'Accept-Encoding: gzip' "$BASE/api/data?bytes=65536&format=json")
expect "gzip 大 JSON 代理响应解压回环（pad 模式完整）" "$gj" '"pad": "0123456789abcdef0123456789abcdef'

# ---- request-body direction (client → backend streaming) ----
head -c 1048576 /dev/urandom > /tmp/ngx-demo-req-big.bin
bj=$(body -X POST --data-binary @/tmp/ngx-demo-req-big.bin "$BASE/api/echo")
expect "代理 1MiB 请求体（h1 Content-Length）body_len 完整" "$bj" '"body_len": 1048576'

cj=$(curl -s -m 20 -X POST -H 'Transfer-Encoding: chunked' --data-binary @/tmp/ngx-demo-req-big.bin "$BASE/api/echo")
expect "代理 1MiB chunked 请求体（解码）body_len 完整" "$cj" '"body_len": 1048576'

# 1MiB request body over h2c: DATA frames + server-side receive-window
# advancement (the request-side counterpart of the response-window relay)
hj=$(curl -s --http2-prior-knowledge -m 20 -X POST --data-binary @/tmp/ngx-demo-req-big.bin "$BASE/api/echo")
expect "代理 1MiB 请求体（h2c DATA）body_len 完整" "$hj" '"body_len": 1048576'

# client_max_body_size boundary: exactly 64k passes (> limit → 413 —
# strict greater-than semantics, cf. the nginx content_length_n check)
head -c 65536 /dev/urandom > /tmp/ngx-demo-req-exact.bin
c=$(code -X POST --data-binary @/tmp/ngx-demo-req-exact.bin "$BASE/upload/x"); expect_eq "client_max_body_size：恰 64k → 200" "$c" "200"
head -c 65537 /dev/urandom > /tmp/ngx-demo-req-over.bin
c=$(code -X POST --data-binary @/tmp/ngx-demo-req-over.bin "$BASE/upload/x"); expect_eq "client_max_body_size：64k+1 → 413" "$c" "413"

# concurrent large downloads (sendfile/splice paths under parallelism) —
# 4x 1MiB static, all sha256-identical to the source file
par_ok=1
for i in 1 2 3 4; do
    curl -s -m 20 -o "/tmp/ngx-demo-par-$i.bin" "$BASE/downloads/large.bin" &
done
wait
for i in 1 2 3 4; do
    [ "$(sha256 "/tmp/ngx-demo-par-$i.bin" | awk '{print $1}')" = "$h_src" ] || par_ok=0
    rm -f "/tmp/ngx-demo-par-$i.bin"
done
if [ "$par_ok" = "1" ]; then ok "并发 4x 1MiB 下载 sha256 全部一致"; else bad "并发 4x 1MiB 下载 sha256 全部一致" "存在不一致的下载"; fi

# h2 multiplexing: one curl invocation with 8 URLs to the same host —
# curl multiplexes the transfers as concurrent streams on a single h2
# connection (all must complete with 200). Each URL carries its own
# -o /dev/null: a single global -o only applies to the first transfer,
# the remaining bodies would land on stdout and pollute the code stream
mux_args=()
for i in 1 2 3 4 5 6 7 8; do mux_args+=(-o /dev/null "$BASE/api/echo?m=$i"); done
mux=$(curl -s --http2-prior-knowledge -m 15 -w '%{http_code}\n' "${mux_args[@]}")
muniq=$(echo "$mux" | sort -u | tr '\n' ' ')
expect_eq "h2 多路复用（单调用 8 流并发）全 200" "$muniq" "200 "

# ============================================================
printf '\n============================================================\n'
printf ' 结果：%d 通过，%d 失败\n' "$PASS" "$FAIL"
if [ "$FAIL" -gt 0 ]; then
    printf ' 失败项:\n'
    for f in "${FAILED[@]}"; do printf '   - %s\n' "$f"; done
    printf '============================================================\n'
    exit 1
fi
printf ' 全部通过 ✅\n'
printf '============================================================\n'
