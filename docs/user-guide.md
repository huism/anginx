# anginx user guide

> 🌐 **English** (default) | [中文](user-guide.zh.md)

> Version target: repository main (all development milestones and
> the long-term backlog complete). Semantics contrast nginx 1.27.4; see
> [§8](#8-known-deviations-and-limitations) for deviations and
> limitations.

## 1. Overview

anginx is an asynchronous HTTP server reimplementing nginx with Rust +
io_uring (Linux only): master/worker multi-process model, HTTP/1.1 and
HTTP/2 (h2c prior-knowledge + TLS ALPN), static file serving, reverse
proxy with upstreams, TLS (rustls).

**Platform requirements**: Linux (kernel ≥ 5.x, io_uring; developed
and verified on 6.8). Non-Linux platforms can only run the pure-logic
tests (h2 frames/HPACK/parsers); the server itself must be built and
run on Linux (see `docs/development.md`).

## 2. Build and run

```bash
# run directly on Linux
cargo build --release          # artifact: target/release/anginx
./target/release/anginx -t -c conf/nginx.conf   # config test
./target/release/anginx -c conf/nginx.conf      # foreground start
```

Default config file `conf/nginx.conf` (relative to the current
directory; nginx uses prefix/conf/nginx.conf — simplification note).

### Installation and packaging

```bash
sudo PREFIX=/usr/local scripts/install.sh    # binary + conf + logs/html + systemd unit
scripts/package-deb.sh                        # minimal .deb (dpkg-deb route, dist/)
scripts/package-rpm.sh                        # minimal .rpm (rpmbuild; skipped when absent)
sudo PREFIX=/usr/local scripts/install.sh --uninstall
```

The install layout mirrors nginx's prefix convention (`$PREFIX/bin/
anginx`, `$PREFIX/conf/nginx.conf` — never overwritten, `$PREFIX/
logs/`, `$PREFIX/html/`); the systemd unit runs `anginx -g "daemon
off;"` with `WorkingDirectory=$PREFIX` (relative `logs/`/`html/`
paths resolve against it), `Type=simple`, `LimitNOFILE=65535`.

## 3. Command line

Mirrors nginx.c getopt (option string `hv?Vtqde:c:p:s:`; merged short
options supported, e.g. `-tq`, `-cfile`, `-tc file`, `-g"value"`):

| Option | Description |
|---|---|
| `-c file` | configuration file |
| `-p prefix` | prefix (relative roots are based on it) |
| `-e file` | error log file (default stderr) |
| `-t` | test the configuration (syntax + load) without starting |
| `-q` | suppress non-error messages while testing |
| `-v` / `-V` | version / version with build info |
| `-d` | daemon mode: fork → setsid → second fork → stdio to /dev/null (mirrors ngx_daemon) |
| `-h` / `-?` | help |
| `-g directives` | global directive string (mirrors ngx_conf_params → ngx_conf_param: the in-memory string goes through the same parser, before the config file; the merged `-g"v"` form is supported; reused on reload re-read). Deviations: for same-named scalar directives the file value wins (mirroring nginx's later-parse-wins — same semantics); duplicate block directives do not report "duplicate" (the -g block is ignored by first-hit lookup) |
| `-s signal` | send a signal to the running master: `stop`\|`quit`\|`reopen`\|`reload` (mirrors ngx_signal_process: read the pid file → kill) |

## 4. Configuration file structure

```nginx
worker_processes 4;            # main: worker count (default 1; auto = CPU count)
pid logs/nginx.pid;            # main: pid file (default logs/nginx.pid, relative to prefix)

events { worker_connections 1024; }   # main: per-worker connection limit

http {
    access_log logs/access.log combined;   # http: access log (off disables)
    error_page 502 503 504 /5x.html;       # http: global error pages

    upstream backend {
        server 127.0.0.1:9001;
        server 127.0.0.1:9002 weight=2;
        keepalive 32;
    }

    server {
        listen 127.0.0.1:8080;
        # listen 443 ssl;  + certificate directives → TLS
        root html;
        index index.html;

        location /api/ {
            proxy_pass http://backend/;    # prefix replacement semantics
            proxy_read_timeout 30s;
        }

        location /assets/ {
            alias /var/www/assets;
            autoindex off;
        }
    }
}
```

Directive inheritance: unset at server level → inherits from http
level; unset at location level → inherits from server level (mirrors
nginx merge semantics; gzip/client_max_body_size/error_page etc.
support three-level merging).

## 5. Directive reference

### main context

| Directive | Syntax / default | Description |
|---|---|---|
| `worker_processes` | `n\|auto`, default **1** | worker process count; auto = CPU parallelism; n ≥ 1 (mirrors ngx_core_module) |
| `pid` | `path`, default **logs/nginx.pid** | master pid file (written/removed/read by `-s`; mirrors ngx_create_pidfile) |
| `events` | `events { worker_connections N; }` | per-worker connection limit (default 1024; over-limit closes after accept + warning, mirrors ngx_get_connection) |
| `if_modified_since` | `off\|exact\|before`, default **exact** | If-Modified-Since comparison mode (mirrors ngx_http_core_module; `off` ignores the header, `exact` answers 304 only on equality, `before` also answers 304 when the header is later than the resource; three-level inheritance main → server → location) |

### http context

| Directive | Syntax / default | Description |
|---|---|---|
| `access_log` | `path [format]\|off`, default **off** (nginx defaults to on with logs/access.log combined) | log destination; `format` references a `log_format` name (unknown name / "combined" → the built-in combined layout); 4k buffer + heartbeat flush |
| `log_format` | `log_format name [escape=default\|json\|none] "fmt"...;` | custom access-log format (mirrors ngx_http_log_module; known-variable subset: `$remote_addr` `$remote_user` `$time_local` `$time_iso8601` `$request` `$request_method` `$request_uri` `$status` `$body_bytes_sent` `$http_referer` `$http_user_agent` — unknown variables → config error; multiple format strings concatenate directly; `escape=json` escapes special characters only (no added quotes); duplicate names rejected; log variables are resolved by the log module itself — the general `variables` layer powers proxy_pass URI templates) |
| `error_page` | `codes... target;` (targets below) | global error pages (three-level inheritance) |
| `client_max_body_size` | `size`, default **1m** | k/m suffixes; over limit → 413 |
| `sendfile` | `on\|off`, default **off** (mirrors nginx's default) | static-file zero-copy delivery: `on` routes plain-file responses through io_uring splice (file → pipe → client, kernel page references, no user-space copy; ~4x throughput on 1.4MB files in loopback ab); mutually exclusive with gzip (compression needs the copy path); TLS connections use the regular path. Deviation: splice uses fd-position mode (`off_in = -1` + lseek) — pointer form returns 0 on some kernels (6.8-line tested) |
| `gzip` | `on\|off`, default **off** | response compression switch |
| `gzip_types` | `type...`, default **text/html** | compressible MIME list (`*` special parameter matches any type, mirroring ngx_http_types_slot; otherwise case-insensitive exact match — no `text/*` wildcards; per-level lists re-seed text/html and duplicates are skipped, mirroring types_slot/merge_types) |
| `gzip_min_length` | `size`, default **20** | responses below this length are not compressed |
| `gzip_comp_level` | `1..9`, default **1** | flate2 compression level |
| `gzip_vary` | `on\|off`, default **off** | append `Vary: Accept-Encoding` to compressed responses (mirrors ngx_http_header_filter's gzip_vary; uncompressed responses get no Vary) |
| `sub_filter` | `string replacement;` (multiple allowed, applied in declaration order) | response body text replacement (mirrors ngx_http_sub_filter_module; three-level inheritance; an active replacement clears Content-Length / Last-Modified / ETag — nginx parity) |
| `sub_filter_types` | `type...`, default **text/html** | MIME list participating in replacement; `*` = all types |
| `sub_filter_once` | `on\|off`, default **on** | on = replace only the first occurrence; off = replace all |
| `upstream` | `upstream name { server addr[:port] [weight=N] [max_fails=N] [fail_timeout=T] [down]; least_conn; \| ip_hash; \| hash key [consistent]; \| random; keepalive N; }` | upstream group; scheduling algorithm (default weighted round-robin — mirrors ngx_http_upstream_get_round_robin_peer; one method directive per block, duplicates rejected): `least_conn` (fewest live connections relative to weight), `ip_hash` (client-address hash, sticky), `hash key` (key restricted to `$uri`/`$request_uri`/`$remote_addr`/`$host`; `consistent` ketama ring not implemented — modulo), `random` (uniform; `two`/`max_fails` weighting not implemented); keepalive idle connection pool; health marking: `max_fails` (default **1**) consecutive failures within `fail_timeout` (default **10s**) exclude the peer (auto-recovers after the window); `down` = permanently unavailable; all peers unavailable → 502 "no live upstreams" (single-server groups never count failures — mirrors nginx's single-peer branch) |
| `keepalive_timeout` | `time`, default **75s** | idle keepalive connections close on timeout (mirrors the ngx_http_keepalive idle timer; three-level inheritance location→server→http — §8 deviation row) |
| `resolver` | `address[:port] [valid=time] [ipv4=on\|off] [ipv6=on\|off];` (multiple addresses allowed; one directive per level) | DNS nameservers for dynamic `proxy_pass` hostnames (mirrors ngx_resolver; addresses are IP literals, default port 53; `valid=` overrides the cache TTL, default = response record TTL; queries run over UDP on a background thread). Deviation: execution uses the http(main)-level config (nginx creates a resolver per conf); without `resolver`, dynamic names fall back to the system resolver (nginx errors "no resolver defined") |
| `resolver_timeout` | `time`, default **30s** | per-query UDP timeout (mirrors ngx_conf_set_msec_slot 30000ms default; three-level inheritance) |
| `max_ranges` | `number`, default **2147483647** (NGX_MAX_INT32_VALUE) | upper bound for multi-interval Range requests (mirrors ngx_http_range_filter_module; `0` disables range processing; over-limit multi-range → full 200; single range unaffected; three-level inheritance) |

### server context

| Directive | Syntax / default | Description |
|---|---|---|
| `listen` | `addr[:port] [ssl] [reuseport]` | listening address; the ssl flag enables TLS (certificate directives required); `reuseport` sets SO_REUSEPORT on the listening socket (mirrors ngx_listening_t.reuseport — deviation: this project's workers share the master's listen fds with natural io_uring wakeup distribution, so per-worker socket cloning is unnecessary; the flag is applied for correctness). Multiple listeners implemented (mirrors the ngx_open_listening_sockets array: address dedup, multiple servers on one address share a socket routed by Host/SNI; ssl grouped by the first server of that address — deviation: mixed ssl on one address takes the first server) |
| `ssl_certificate` | `path` | PEM certificate chain (rustls + ring; loaded at bind time, failure falls back leniently to plaintext — §8) |
| `ssl_certificate_key` | `path` | PEM private key |
| `server_name` | `name... [default_server]` | participates in Host routing (mirrors ngx_http_find_virtual_server: exact > leading wildcard `*.suffix` > trailing wildcard `prefix.*` (longest-suffix/longest-prefix preference among candidates — mirrors the wc_head/wc_tail chains) > regex `~pat` > default server; case-insensitive; parse-time validation EMERG). The `default_server` flag makes this server the default for its address:port (mirrors ngx_http.c:1305-1317; duplicates → EMERG; without any flag the first-declared server is the default). Matching is scoped to the accepting listener's server group (cf. the nginx per-addr_conf virtual_names trees — another listener's server_name never captures this connection) and the Host/`:authority` value is port-stripped before matching (cf. ngx_http_validate_host — `name:port` matches `name`). Participates in TLS SNI certificate + server preference (§8) |
| `root` | `path`, default **html** | static root |
| `index` | `file...`, default **index.html** | default files for directories |
| `etag` | `on\|off`, default off | ETag ("%xT-%xO" format mirrors nginx) |
| `autoindex` | `on\|off`, default off | directory listing (nginx `<pre>` format: entries padded to 32 columns with `dd-Mon-yyyy hh:mm` date (UTC) and human-readable size columns; `autoindex_localtime`/`exact_size` not implemented) |
| `error_page` | see below | server-level error pages |
| `client_max_body_size` / `gzip*` / `sub_filter*` | same as http level | inheritance override |
| `proxy_pass` | `URL` (`http://host[:port][/uri]` or `http://upstream-name[/uri]`) | reverse proxy; with a URI, location prefix replacement (mirrors plcf->uri semantics); **URI part supports variables** (known subset: `$uri` `$document_uri` `$request_uri` `$host` `$request_method` `$args` `$query_string` `$remote_addr` `$server_name` `$scheme` `$http_<name>`; `$$` escapes; unknown variable → config error, mirroring ngx_http_script compile-time lookup; a URI containing `?` drops the original query, mirroring the documented proxy_pass semantics); supported over h2c and TLS-h2 (scoped — §8) |
| `proxy_connect_timeout` / `proxy_read_timeout` / `proxy_send_timeout` | `time`, default **60s** | proxy timeouts (s/m/h/ms/bare seconds); timeout → 504 |
| `proxy_next_upstream` | `error\|timeout\|invalid_header\|http_500\|http_502\|http_503\|http_504\|http_403\|http_404\|non_idempotent\|off ...`, default **error timeout** | failure classes that trigger a retry to the next peer (mirrors ngx_http_upstream_module; repeated directives OR-accumulate; `off` disables retries). Status classes retry only while the response hasn't reached the client; `non_idempotent` allows POST/LOCK/PATCH retries after full send |
| `proxy_next_upstream_tries` | `number`, default **0** (unlimited → peer budget) | max retry attempts per request |
| `proxy_next_upstream_timeout` | `time`, default **0** (unlimited) | total time budget for retries (from the first retryable failure) |
| `fastcgi_pass` | `addr:port` (IP literal) or `unix:/path` | FastCGI relay target (mirrors ngx_http_fastcgi_module): TCP/unix-socket connect + the FastCGI request/response pipeline — the response relays incrementally (the streaming relay mirrors the proxy relay: the head parses incrementally over the STDOUT stream, the body rides the records as they arrive, END_REQUEST terminates; buffered fallback for gzip-eligible / no-body / HTTP 0.9 / whole-arrival responses — §8); HTTP/1.1 + h2 clients (the h2 stream-task relay — §8); per-phase `fastcgi_connect_timeout`/`_send_timeout`/`_read_timeout` (default 60s) |
| `fastcgi_param` | `name value` | CGI parameter sent to the responder (mirrors the directive; **values support variables** — the known subset, cf. the proxy_pass variable set; an unknown variable is a config error, mirroring the ngx_http_script compile-time lookup); server-level entries first, location entries appended |
| `fastcgi_split_path_info` | `regex` | splits the URI into script name + PATH_INFO (mirrors ngx_http_fastcgi_split: capture 1 = script, capture 2 = path info; a non-matching URI keeps the whole URI as the script with no path info; compiled at config time) |
| `fastcgi_index` | `name` | appends the index to the script when the script URI ends with `/` (mirrors the ngx_http_fastcgi_module `$fastcgi_script_name` variable's trailing-slash append — the standard conf maps SCRIPT_FILENAME/SCRIPT_NAME through it, so the append covers both params; a split_path_info capture takes it too; location overrides server) |
| `fastcgi_connect_timeout` / `fastcgi_read_timeout` / `fastcgi_send_timeout` | `time`, default **60s** | FastCGI phase timeouts (mirrors the vendor's per-phase timeout conf — connect/send/read, each inheriting independently location → server); timeout → 504 |
| `fastcgi_keep_conn` | `on\|off`, default **off** | keeps the responder connection alive after the response (mirrors the vendor's keep_conn conf flag → the FCGI_KEEP_CONN flag in BEGIN_REQUEST) and engages the responder connection pool: a cleanly completed (END_REQUEST) connection is cached and reused by the next request instead of closing. **Enhancement over nginx**: nginx reserves cross-request caching for upstream groups with `keepalive N`; a single-target `fastcgi_pass` opens a fresh connection per request there — anginx extends the pooling to single-target passes (mirroring its proxy pool), so this directive enables real reuse. A pooled connection the responder closed while idle is caught by a liveness probe before reuse |

### location context

Matching (mirrors the ngx_http_core_find_location algorithm):

1. **Exact** `location = /uri` — wins immediately
2. **`^~` longest prefix** `location ^~ /uri` — wins and skips regex
   locations (mirrors noregex)
3. **Regex** `location ~ pattern` (sensitive) / `~* pattern`
   (insensitive) — first hit in declaration order wins
4. **Prefix** `location /uri` — longest-first fallback

Named locations (`@name`) are implemented (mirrors
ngx_http_named_location: `error_page <code> @name` and
`try_files ... @name` internal redirects — keep the original URI and
swap loc_conf for static serving; deviation: no uri_changes cycle
guard). Regex capture variables are implemented (`$1..$9` in
`alias` — mirrors ngx_http_sub_variables; under regex locations the
alias is the whole expansion result). Other variable forms
unsupported (§8). Modifiers support both spaced and glued forms
(mirrors ngx_http_core_location: `location = /x` and `location =/x`
are equivalent; same for `~`/`~*`/`^~`). Directives inside the block:

| Directive | Description |
|---|---|
| `root` / `index` / `etag` / `autoindex` / `if_modified_since` | same semantics as server level |
| `alias` | path mapping (prefix replacement: location prefix → alias directory) |
| `try_files` | `file... [=/uri\|=code]`: stat in order (`$uri`/`$uri/` variables), the last argument is not stat-ed; all miss → fallback (internal URI or status code; mirrors the try_files handler loop) |
| `error_page` / `client_max_body_size` / `gzip*` / `sub_filter*` | same semantics as server level |
| `concat` | `on\|off`, default off | merged multi-file delivery (mirrors ngx_http_concat_module; location level only) |
| `concat_files` | `file...` (root-relative) | list of files to merge; any missing → 404 |
| `concat_unique` | `on\|off`, default **on** | on = duplicate files merged only once |
| `concat_delimiter` | `string`, default **empty** | inter-file delimiter |
| `proxy_pass` + `proxy_*_timeout` | same semantics as server level |
| `fastcgi_pass` / `fastcgi_param` / `fastcgi_split_path_info` / `fastcgi_index` | same semantics as server level |

### error_page semantics (mirrors ngx_http_error_page)

- `error_page 404 /404.html;` → internal page (err_status always
  overrides: response status = the configured target code)
- `error_page 500 502 503 504 =503 /err.html;` → status override
- `error_page 403 https://err.example/403;` → external redirect (302)
- `@name` named location: implemented (mirrors ngx_http_named_location
  — keeps the original URI and swaps loc_conf; if the target itself
  errors, fall back to the built-in page — recursion guard)
- recursion guard (mirrors recursive_error_pages off); three-level
  inheritance (http → server → location)

## 6. Process model and operations

Mirrors ngx_master_process_cycle / ngx_worker_process_cycle:

- **master**: binds listen (fds inherited by workers), writes the pid
  file, forks `worker_processes` workers, signal main loop (blocking
  signalfd).
- **worker**: own io_uring event loop; signal semantics: `QUIT`
  graceful stop, `TERM`/`INT` immediate termination, `USR1` log
  reopen.
- **Signal control**:

| Signal / `-s` | Behavior |
|---|---|
| `TERM` / `stop` | fast stop: workers exit immediately, master reaps then removes the pid file and exits. Escalation implemented (mirrors ngx_master_process_cycle): 50ms-start setitimer exponential backoff (SIGALRM via signalfd) re-sends TERM, delay > 1000ms → one-shot SIGKILL fallback — hung workers get reaped too |
| `QUIT` / `quit` | graceful stop: worker stops accepting, closes idle keepalive connections, exits after in-flight requests drain (mirrors ngx_worker_process_cycle) |
| `HUP` / `reload` | smooth restart: re-read config (failure keeps old workers and reports the error) → fork new generation → 100ms → old generation QUIT; listen addresses reconcile per socket (mirrors ngx_init_cycle's listening reuse): matching addresses inherit their fds, new addresses bind fresh, removed ones close before the new generation forks; pid path change creates new / removes old |
| `USR1` / `reopen` | reopen logs: access/error logs close+open by path (rotation scenario: old content stays in the renamed file) |
| `USR2` | binary upgrade: fork+execv the new binary (NGINX environment inherits listen fds; `.oldbin` pid yields — §8 deviation row) |
| `WINCH` | noaccept: master broadcasts → workers stop accepting new connections, in-flight served as usual (mirrors ngx_noaccepting; the USR2→WINCH→HUP handover semantics) |

- **Run modes**: foreground by default (container/systemd friendly);
  `-d` provides daemon mode (mirrors ngx_daemon). Deviation: nginx
  binds listen before daemonizing (bind errors visible in the
  foreground) — this project binds inside the daemon process.
- **Worker abnormal exit**: clean exit (exit 0) outside the stopping
  phase auto-respawns; non-zero exit / crash does not respawn
  (prevents crash loops — recorded difference from nginx RESPAWN).

## 7. Protocol feature scope

**HTTP/1.1**: keep-alive (HTTP/1.0 requires an explicit
`Connection: keep-alive`, mirroring nginx), pipelining (batched
requests in one segment — trailing bytes kept for re-feed, mirrors
ngx_http_keepalive_handler; surplus CL bytes and bytes past the
chunked terminator are both kept and re-fed), request bodies
(Content-Length / chunked, client_max_body_size 413/400), the full
conditional-request group (If-Modified-Since / If-None-Match /
If-Range / If-Unmodified-Since → 304/412), Last-Modified, ETag,
single-range Range (206/416), 301 for directories without trailing
slash, autoindex, alias, try_files, error_page, gzip (AE q-value
decision chain), sub_filter (response body replacement), concat
(multi-file merge), access log (combined + custom `log_format`, 4k buffer + heartbeat
flush), HEAD, HTTP/0.9.

**Reverse proxy**: **streaming pass-through** (CL pass-through /
chunked incremental decode+re-encode / UntilClose EOF-delimited —
ping-pong chunk direct delivery; **all status codes** — ≥300 streams
too, mirroring the copy loop not checking status codes with
proxy_intercept_errors default off), buffered fallback (bodyless
statuses 204/304/1xx / HTTP/0.9), upstream weighted round-robin +
keepalive connection pool, proxy timeout group (504), 502 failure
path + error_page, request header filtering (hop-by-hop / hide),
`$proxy_host` semantics (mirrors proxy_create_request set_vars).

**TLS**: rustls (ring backend) TLS 1.2/1.3; io_uring non-blocking
handshake; ALPN (h2).

**HTTP/2**: h2c prior-knowledge (`curl --http2-prior-knowledge`) +
TLS ALPN h2 (`curl --http2`); multiplexing; self-contained HPACK
(static table mirrors ngx_http_v2_table.c; Huffman decoding reuses
the hpack crate); SETTINGS first frame, PING echo, WINDOW_UPDATE
consumption credit, RST/GOAWAY error paths; PRIORITY priority-tree
ordering (rank/rel_weight — mirrors the ngx_http_v2_waiting_queue
key; nginx 1.27 has no byte-level bandwidth allocation, so ordering
is the full vendor semantics) and the `priority_limit` DoS throttle
(PRIORITY-frame budget, `concurrent_streams` default 128, exhausted
→ GOAWAY ENHANCE_YOUR_CALM — mirrors ngx_http_v2.c:250/1990/3099);
**proxy_pass implemented
over h2c and TLS-h2** (scoped — §8 deviation row; TLS-h2 shares the
rustls session with the stream task, mirroring the ssl-session-per-
connection model).

## 8. Known deviations and limitations

| Item | Status | Description |
|---|---|---|
| Streaming architecture | mostly implemented | static-file io_uring async reads (+ `sendfile on` splice zero-copy path) + proxy streaming pass-through (CL pass-through / chunked incremental decode+re-encode / UntilClose EOF → client chunked) implemented; gzip-eligible static files stream-compress incrementally (constant memory; Content-Length dropped → `Transfer-Encoding: chunked` + `Content-Encoding: gzip`, mirroring the gzip filter chain; 206 Range responses are never compressed, mirroring the vendor status set {200,403,404}); deviations: bodyless statuses (204/304/1xx) and 0.9 forward buffered; h2 materializes fully — see `docs/benchmarks/m9-report.md` |
| h2 × proxy | implemented (scoped) | dedicated slab stream task carries the upstream state machine (single active stream + queued serialization; single-writer discipline: SETTINGS lead channel + deferred frame flush while busy; TLS-h2 response frames encrypted by the stream task via the shared rustls session). Upstream keepalive pool reuse (named groups with `keepalive N`) and async hostname resolution (resolver thread + cache, mirroring ngx_resolver, with address-level connect failover across resolved addresses — mirroring the round_robin naddrs peer budget, gated by the `proxy_next_upstream` error class (`off` disables the switch — mirrors ngx_http_upstream_next)) implemented. Deviations: single active stream (nginx runs concurrent upstreams per stream); RST_STREAM aborts the active stream |
| SNI multi-certificates | implemented | exact > wildcard (longest-suffix/longest-prefix preference — mirrors the ngx_hash_find_wc_head/wc_tail chains) > regex server_name > default fallback (mirrors ngx_http_ssl_module); resolvers are built per listener group (cf. ngx_http_ssl_servername's per-addr_conf lookup — a cross-listener SNI falls back to this listener's default cert); **SNI server preference implemented** (listener-scoped): the SNI-matched server within the connection's listener group becomes the connection's default virtual host (Host-miss requests fall back to it; miss → listener default) |
| close_notify delivery | best-effort | alert sent before connection destruction; non-blocking fd EAGAIN/short-write tolerated (nginx also does not guarantee delivery) |
| daemon mode | implemented (-d) | mirrors ngx_daemon double fork/setsid/stdio redirection; bind errors exit silently inside the daemon (deviation) |
| USR2 | implemented (scoped) | mirrors ngx_exec_new_binary: pid file yields to .oldbin + listen fd inheritance (no rebind) + new generation forks its own workers; old generation yields via WINCH/QUIT. Deviations: single listener, no upgrade lock, execv via std Command::exec, argv[0] not PATH-resolved |
| QUIT drain | implemented | idle h2 connections not reclaimed separately (contrast v2 stream-level idle checks) |
| worker_connections | enforced | default 1024 (nginx 512/768/1024 varies by build — deviation); accept_mutex not needed (shared listen fd + kernel distribution) |
| pipelining | implemented | surplus bytes after CL and after the chunked terminator are kept and re-fed (mirrors the keepalive handler) |
| location matching | exact/^~/regex/named implemented | named locations `@name` (error_page/try_files internal redirects) and regex capture variables (alias `$1..$9`) implemented; deviations: capture variables only in alias (proxy_pass regex URIs are forbidden anyway); multi-char forms support consecutive digits (`$10`) and braces (`${1}`) — letter-named variables (`${host}` etc.) need a variable-resolution layer, unsupported for now |
| server_name routing | implemented | full exact/wildcard/regex/default semantics (mirrors the ngx_hash_find_combined order) including the `default_server` flag (flagged server wins the per-address default; duplicates → EMERG) and longest-suffix/longest-prefix wildcard preference (mirrors the wc_head/wc_tail chains); matching scoped to the accepting listener's server group + Host/`:authority` port-stripping (cf. ngx_http_validate_host); TLS SNI server preference implemented (listener-scoped); deviation: cross-server regex global declaration order (this project flattens per server) |
| upstream weight | scheduled | weighted round-robin (rr_pick faithfully ports ngx_http_upstream_get_round_robin_peer; equal weights = strict alternation); deviations: least_conn/hash and other algorithms not implemented |
| upstream dead-connection retry | implemented | mirrors ngx_http_upstream_test_next/next: error/timeout before response headers → next peer (group round-robin advance) or same-host reconnect (stale keepalive silent retry — cached → tries increment); POST/LOCK/PATCH not retried after full send unless `non_idempotent`. The `proxy_next_upstream`/`_tries`/`_timeout` directive group is implemented (FT-bit flags with status-code classes retried while the response hasn't reached the client); health marking implemented (`max_fails`/`fail_timeout` window exclusion with auto-recovery, `down` flag, all-unavailable → 502; single-server groups never count failures — mirrors nginx). Deviations: no `backup` server role; h2 stream tasks don't participate in health marking; exclusion with unavailable peers uses simple modular rotation (weighted state not involved) |
| proxy_pass URI construction | implemented (with deviations) | Variables template: the evaluated URI is used verbatim — the location tail is not appended (mirrors the ngx_http_proxy_create_request variables branch); a URI carrying `?` drops the original request args (documented proxy_pass semantics). Deviation: a variables template without `?` — nginx's variables branch drops the original args verbatim, anginx keeps passing them through (intentional) |
| DNS | async resolution + TTL cache + multi-address rotation | simplified ngx_resolver: background resolver thread + heartbeat-polled collection (notification delay ≤100ms — deviation); **`resolver`/`resolver_timeout` directives implemented** (UDP A/AAAA queries, response-record TTL + `valid=` override drive the cache; default TTL 30s); **TTL cache + multi-address rotation + address-level failover** (mirrors round_robin naddrs peer budget — connect-failure retry rotates to the next address); deviations: execution uses the http(main)-level resolver list (nginx creates a resolver per conf); no `resolver` configured → system-resolver fallback (nginx errors); no TCP fallback/neg-cache/resend queue; h2 stream tasks route through the same resolver thread + cache (DnsJob waiters) |
| h2 flow control | implemented (connection + stream level) | sent DATA constrained by min(conn window, stream window) (over-window held, resumed on WINDOW_UPDATE); receive-side window enforcement: connection overrun → CONNECTION_FLOW_CONTROL_ERROR + GOAWAY, stream overrun → RST_STREAM(FLOW_CONTROL_ERROR) (connection continues); INITIAL_WINDOW_SIZE takes effect (new-stream initial value + open-stream delta adjustment); `priority_limit` DoS throttle implemented (§7). Deviations: MAX_FRAME_SIZE chunks at 16384; PRIORITY is scoped scheduling — the serialized waiting queue is ordered by dependency satisfaction + rank/rel_weight (mirrors the ngx_http_v2_waiting_queue key), while nginx additionally orders the output-frame queue by rank/rel_weight (ngx_http_v2.h queue_frame); residual = concurrent-frame weight scheduling (no byte-level bandwidth allocation on either side — nginx 1.27) |
| error log reload/USR1 | implemented | reload re-applies the error_log directives (mirrors ngx_init_cycle: multiple directives → multiple output sinks with per-sink level filtering; same path keeps the writer, path change switches it — `log::reconfigure_sinks`; open failure keeps the old sink set); USR1 also reopens the master's own error_log by path (mirrors ngx_reopen_logs); inherited by worker fork. Deviations: no `memory`/`syslog` targets; default level notice |
| TLS certificate load failure | lenient plaintext fallback | nginx errors at config time |
| PQ cipher suites | none | ring backend (aws-lc needs cmake, not pulled in) |
| keepalive_timeout | implemented | idle-timeout close executed (mirrors the ngx_http_keepalive idle timer; io_uring Timeout SQE + shutdown sends FIN). Three-level inheritance (location→server→http, default 75s mirroring nginx). Deviations: the idle-timer duration is taken from the listener's default server at accept time (Host-routed server/location-level overrides don't participate in the timer); not applicable to h2 connections (multiplexed idle semantics differ). The `0` value disables keepalive (Connection: close, no reuse — enforced per request with full server/location resolution) |
| custom module conf | `module_kv` extension slot | transitional stand-in for nginx's `void*` conf slot (`docs/modules.md` D2) |
| sub_filter | implemented (scoped) | mirrors ngx_http_sub_filter_module: types/once/pairwise replacement in declaration order, HEAD not replaced (header_only), Content-Type media-range matching; an active replacement clears Content-Length / Last-Modified / ETag (mirrors ngx_http_sub_header_filter — a length-changing rewrite must not leave stale framing/validator headers). Streaming interaction (session-45 fix): the streaming relays (fastcgi h1/h2, proxy) bypass the response-filter chain, so their eligibility gates check sub_filter applicability (the gzip-gate precedent — GET + effective subs non-empty + content-type match) and route an active replacement through the buffered path; nginx applies replacement on streaming bodies via the stateful sub body filter (`ctx->in` accumulation + the busy tail) — anginx's buffered fallback is the design choice. Deviations: streaming file responses materialize fully before replacement (synchronous read — nginx buffers the whole output-filter chain); replacement strings are not re-scanned recursively (same as nginx); variable replacement (`sub_filter $var`) unsupported |
| concat | implemented (scoped) | mirrors ngx_http_concat_module: concat_files list merged delivery (root-relative concatenation), unique dedup, delimiter spacing, missing file 404. Deviations: materialized merge (synchronous reads concatenated into one body — nginx merges streaming via a subrequest chain); directives location-level only (nginx allows unique/delimiter at http/server); Content-Type from the first file, Last-Modified from the newest mtime, no ETag; subrequest semantics (per-file gzip etc.) not involved |
| FastCGI relay | implemented (scoped) | mirrors ngx_http_fastcgi_module: BEGIN_REQUEST/PARAMS/STDIN request assembly (32KiB STDIN chunks, 8-byte record framing, NV length encoding + padding), the response record scanner (STDOUT/STDERR/END_REQUEST), status inference (status line → `Status:` header → Location→302 → 200 — the `Status` header is hidden from the client in both paths, cf. ngx_http_fastcgi_hide_headers), STDERR → error log ("FastCGI sent in stderr"), split_path_info (cf. ngx_http_fastcgi_split), fastcgi_index (the trailing-`/` script append — cf. the vendor's `$fastcgi_script_name` variable). **Streaming relay landed session 43** (residual C1 — design + implementation record: [`fastcgi-streaming.md`](fastcgi-streaming.md)): eligible responses relay incrementally (the head parses incrementally — the optional status line / the php-fpm `Status:`-header shape with deferred inference; the body rides the STDOUT records as they arrive; the END_REQUEST record terminates — an until-close-style body is delimited by END_REQUEST, not socket EOF; a framing-completed body finalizes without waiting for a lagging END_REQUEST). The buffered fallback keeps: gzip-eligible responses (the relay bypasses the compression filter chain — the `fastcgi_gzip_applies` gate), no-body framings (HEAD/204/304), HTTP/0.9, whole-response-in-one-read. Streaming re-framing (deviations): unknown-length bodies go chunked to the client (`Transfer-Encoding: chunked` pushed — the buffered path would send Content-Length); the app's `Transfer-Encoding` does not survive the filter (one canonical framing header); header names forward lowercased (the streaming parser's product — RFC 7230 case-insensitive; the buffered path keeps the responder's casing); the app's framing/hop-by-hop headers (`X-Accel-*`/`Connection` …) are hidden in the streaming path (the shared response filter) but pass through in the buffered path (nginx hides them in both — cf. ngx_http_fastcgi_hide_headers). **h2 client support landed session 44** (the last FastCGI v1 residual — design + implementation record: [`h2-fastcgi.md`](h2-fastcgi.md)): the h2 stream task carries the fastcgi backend (the backend-agnostic h2 wire plumbing shared with the proxy backend — window gating, park/wake, TLS, the one priority queue), the relay mirrors the HTTP/1 streaming path (the same eligibility gates; the END_REQUEST-keyed termination + the safety valve; the `HeadParser` inference incl. the php-fpm `Status:` shape), the buffered fallback assembles + runs the filter chain and emits through the same gated funnel; the h2 wire header rules: the connection-specific five removed, names lowercased, `Content-Length` riding only for a Length framing (TE never — the nginx chunked filter never runs under h2 either); `fastcgi_keep_conn` pooling engages at the h2 completion too (the clean-END_REQUEST gate). Deviations (the h2 path): the app's framing/hop-by-hop headers (`X-Accel-*`/`Connection` …) are hidden in both h2 paths (nginx parity — the h1 buffered path passes them through); the streaming header names forward lowercased (RFC 7540 requires lowercase on the wire). Remaining v1-scope deviations: the single active stream + queue (the h2-wide deviation); no retry (the v1 fastcgi scope). Landed in sessions 41–44: `fastcgi_index`, the `fastcgi_*_timeout` directives, variable `fastcgi_param` values, unix-socket targets (`fastcgi_pass unix:/path`), `fastcgi_keep_conn` with the responder connection pool (single-target reuse — an enhancement over nginx, which reserves caching for upstream groups; a pooled connection closed while idle is caught by a liveness probe; the pooling engages at the streaming finalize too — gated on the clean END_REQUEST), the streaming relay and the h2 client support |

## 9. Testing and benchmarks

```bash
cargo test --workspace         # full Linux test suite (current baseline 803)
scripts/ci.sh                  # local CI pipeline: fetch → fmt (parallel) →
                               # test → clippy -D warnings → release →
                               # packaging ∥ smoke (--skip-package to skip)
bash scripts/bench-m9.sh       # benchmark (Linux; nginx comparison report:
                               # docs/benchmarks/m9-report.md); multi-round
                               # medians + order hedging (ROUNDS=n, default 3)
cargo llvm-cov --workspace     # coverage (cargo-llvm-cov)
```

The test system (unit / integration e2e / fuzz) and the coverage
workflow are detailed in the testing section of
[development.md](development.md); runnable examples per feature are
in [examples.md](examples.md).

Tests must run in full on Linux; non-Linux platforms can run the
platform-independent subset (`cargo test -p ngx-core -p ngx-conf
-p ngx-http -p ngx-main` — io_uring/fork modules are cfg-gated and
skipped automatically).