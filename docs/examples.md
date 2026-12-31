# Feature examples

> 🌐 **English** (default) | [中文](examples.zh.md)

> This document gives **ready-to-use config examples + verification
> commands**, one per feature. Every feature has complete tests in the
> codebase (unit / integration e2e / fuzz — see the testing section of
> `docs/development.md`); example behavior matches the test
> assertions.
>
> Conventions: examples run directly on Linux; `./target/release/anginx`
> is the build artifact (`cargo build --release`); ports avoid common
> services.

## Table of contents

1. [Minimal startup](#1-minimal-startup)
2. [Static file serving](#2-static-file-serving)
3. [Location match precedence](#3-location-match-precedence)
4. [alias and try_files](#4-alias-and-try_files)
5. [Reverse proxy: proxy_pass](#5-reverse-proxy-proxy_pass)
6. [Upstream load balancing](#6-upstream-load-balancing)
7. [gzip compression](#7-gzip-compression)
8. [Access log and log rotation](#8-access-log-and-log-rotation)
9. [error_page](#9-error_page)
10. [HTTP/2 (h2c and TLS ALPN)](#10-http2-h2c-and-tls-alpn)
11. [TLS (HTTPS)](#11-tls-https)
12. [Request body limit: 413](#12-request-body-limit-413)
13. [Process model and signal operations](#13-process-model-and-signal-operations)
14. [keepalive and pipelining](#14-keepalive-and-pipelining)
15. [Module assembly and removal](#15-module-assembly-and-removal)
16. [FastCGI relay: fastcgi_pass](#16-fastcgi-relay-fastcgi_pass)

---

## 1. Minimal startup

`conf/nginx.conf`:

```nginx
worker_processes auto;        # worker count = CPU parallelism (default 1)
pid logs/nginx.pid;           # master pid file (relative to prefix)

events { }                    # placeholder block (worker_connections defaults to 1024, enforced)

http {
    server {
        listen 127.0.0.1:8080;
        root html;
        index index.html;
    }
}
```

Verify:

```bash
mkdir -p logs html && echo hello > html/index.html
./target/release/anginx -t -c conf/nginx.conf   # config syntax test
./target/release/anginx -c conf/nginx.conf &    # foreground start
curl -s http://127.0.0.1:8080/                        # → hello
./target/release/anginx -s quit                 # graceful exit
```

nginx contrast: `src/core/nginx.c` (main/directive dispatch),
`ngx_core_module.c` (worker_processes/pid defaults).

## 2. Static file serving

```nginx
http {
    server {
        listen 8080;
        root html;              # file path = root + full URI
        index index.html;       # default file for directories
        etag on;                # ETag: "<mtime>T-<size>O" (nginx format)
        autoindex on;           # directory listing
    }
}
```

Verify:

```bash
curl -si http://127.0.0.1:8080/index.html | head -6   # 200 + ETag + Last-Modified
curl -s  http://127.0.0.1:8080/nope                  # 404 (built-in error page)
curl -s  http://127.0.0.1:8080/assets/               # autoindex directory listing
```

Note the `root` semantics against nginx: **file path = root + full
URI** (prefix stripping is `alias`'s job — see §4).

## 3. Location match precedence

The matching algorithm mirrors `ngx_http_core_find_location`:
**exact `=` > `^~` longest prefix (skips regex) > regex (first hit in
declaration order) > longest prefix**.

```nginx
server {
    listen 8080;

    # each level points at a different root, marker files show which
    # one actually matched (mirrors the ngx_http_core_find_location
    # algorithm precedence)
    location = /exact   { root html_exact; }    # 1. exact: wins immediately
    location ^~ /static { root html_static; }   # 2. ^~: wins and skips regex
    location ~ \.png$   { root html_regex; }    # 3. regex (case-sensitive)
    location ~* \.JPG$  { root html_regex_ci; } # 3. regex (case-insensitive)
    location /          { root html_root; }     # 4. prefix fallback (longest first)
}
```

Verify (marker file contents identify the match source; note root
semantics = root + full URI):

```bash
mkdir -p html_exact html_static/static html_regex html_regex_ci html_root
echo EXACT   > html_exact/exact
echo STATIC  > html_static/static/a.png
echo REGEX   > html_regex/x.png
echo REGEXCI > html_regex_ci/X.JPG
echo ROOT    > html_root/anything

curl -s http://127.0.0.1:8080/exact       # → EXACT (= beats everything)
curl -s http://127.0.0.1:8080/static/a.png # → STATIC (^~ skips the ~ \.png$ regex)
curl -s http://127.0.0.1:8080/x.png       # → REGEX (regex beats prefix)
curl -s http://127.0.0.1:8080/X.JPG       # → REGEXCI (~* is case-insensitive;
                                          #   note the filesystem is
                                          #   case-sensitive — the filename
                                          #   must match the request URI; ~*
                                          #   only affects location matching,
                                          #   not file lookup, mirroring nginx)
curl -s http://127.0.0.1:8080/anything    # → ROOT (prefix fallback)
```

Spaced and glued modifier forms are equivalent (mirrors
`ngx_http_core_location`): `location = /x` ≡ `location =/x`; same for
`^~`, `~`, `~*`. Illegal modifiers (e.g. `location /foo bar;`) fail at
startup (mirrors the nginx EMERG).

Test coverage: `ngx-http/src/config.rs` (find_location algorithm unit
tests) + `http_server.rs` e2e (`regex_and_exact_location_end_to_end`,
`prefer_prefix_beats_regex_end_to_end`).

## 4. alias and try_files

```nginx
server {
    listen 8080;

    # alias: prefix replacement (location prefix → alias directory);
    # note root is "root + full URI" — alias is the stripping semantics
    location /assets/ {
        alias /var/www/assets;
    }

    # try_files: probe in order, last entry is the fallback (internal
    # URI or =code)
    location /spa/ {
        try_files $uri $uri/ /spa/index.html;
    }
}
```

Verify:

```bash
# /var/www/assets/logo.png ← request /assets/logo.png
curl -s -o /dev/null -w "%{http_code}\n" http://127.0.0.1:8080/assets/logo.png
# /spa/anything has no file → fallback to /spa/index.html (internal rewrite)
curl -s http://127.0.0.1:8080/spa/anything
```

nginx contrast: `ngx_http_core_module.c` (alias handler, try_files
handler).

## 5. Reverse proxy: proxy_pass

```nginx
http {
    server {
        listen 8080;

        # proxy_pass with a URI: location prefix replacement
        # (mirrors ngx_http_proxy_module plcf->uri semantics)
        location /api/ {
            proxy_pass http://127.0.0.1:9001/backend/;
            proxy_connect_timeout 5s;
            proxy_read_timeout 30s;
            proxy_send_timeout 30s;
        }

        # without a URI: the full original URI passes through
        location /raw/ {
            proxy_pass http://127.0.0.1:9001;
        }
    }
}
```

Verify (run an echo service on backend 9001, e.g.
`python3 -m http.server 9001`):

```bash
curl -s http://127.0.0.1:8080/api/users      # backend receives /backend/users
curl -s http://127.0.0.1:8080/raw/users      # backend receives /raw/users (pass-through)
```

Limits (see the §8-style deviation table in the user guide):
proxy_pass in regex/named locations **may not carry a URI part**
(mirrors the nginx EMERG — fails at startup); proxy_pass is supported
over h2c (scoped: single active stream + queueing); TLS-h2 connections
return 501; upstream failure → 502 (error_page can take over).

Test coverage: `proxy.rs` (pure-logic unit tests) + `http_server.rs`
e2e ×8 (proxy state machine: connect/send/receive/502/timeouts).

## 6. Upstream load balancing

```nginx
http {
    upstream backend {
        server 127.0.0.1:9001;
        server 127.0.0.1:9002 weight=2;   # weighted round-robin (mirrors ngx_http_upstream_get_round_robin_peer)
        keepalive 32;                     # idle connection pool
    }

    server {
        listen 8080;
        location / {
            proxy_pass http://backend/;   # $proxy_host = group name
        }
    }
}
```

Verify:

```bash
# weighted round-robin: weight 1:2 → 9002 takes 2 of every 3 requests
# (mirrors the ngx round-robin effective_weight increment semantics)
for i in 1 2 3 4 5 6; do curl -s http://127.0.0.1:8080/; done
```

nginx contrast: `ngx_http_upstream_module.c` /
`ngx_http_upstream_round_robin.c` (weighted round-robin rr_pick);
`ngx_http_proxy_module.c:1141` (`$proxy_host` = upstream group name).

## 7. gzip compression

```nginx
http {
    gzip on;
    gzip_types text/html text/plain application/json;
    gzip_min_length 1024;      # short responses are not compressed
    gzip_comp_level 4;         # 1..9
    gzip_vary on;              # append Vary: Accept-Encoding to compressed responses
}
```

Verify:

```bash
# Accept-Encoding: gzip → Content-Encoding: gzip
# (gzip_vary on → also Vary: Accept-Encoding)
curl -s -H 'Accept-Encoding: gzip' --compressed \
     http://127.0.0.1:8080/big.txt | head -c 200
curl -sI -H 'Accept-Encoding: gzip' http://127.0.0.1:8080/big.txt \
     | grep -i content-encoding        # → gzip
# q=0 exclusion (mirrors ngx_http_parse_accept_header semantics)
curl -sI -H 'Accept-Encoding: gzip;q=0' http://127.0.0.1:8080/big.txt \
     | grep -ci content-encoding       # → 0
```

Rules (mirrors the `ngx_http_gzip_module` skip-condition chain): only
200 responses, no existing Content-Encoding, body ≥ gzip_min_length,
Content-Type matches gzip_types, Accept-Encoding contains a valid
gzip token. text/html is always compressed by default.

Test coverage: `gzip.rs` decision-matrix unit tests + fuzz (random
Accept-Encoding).

## 8. Access log and log rotation

```nginx
http {
    access_log logs/access.log combined;   # combined format (nginx default)
    error_log  logs/error.log  notice;
}
```

Verify:

```bash
curl -s http://127.0.0.1:8080/ > /dev/null
tail -1 logs/access.log
# 127.0.0.1 - - [27/Dec/2026:12:00:00 +0000] "GET / HTTP/1.1" 200 6 "-" "curl/8.x"

# USR1 log rotation (mirrors nginx -s reopen / ngx_reopen_logs):
mv logs/access.log logs/access.log.1
kill -USR1 "$(cat logs/nginx.pid)"
curl -s http://127.0.0.1:8080/ > /dev/null
ls logs/           # access.log recreated
```

Format mirrors `ngx_http_log_module` combined:
`$remote_addr - $remote_user [$time_local] "$request" $status
$body_bytes_sent "$http_referer" "$http_user_agent"`.

Test coverage: `access_log.rs` unit tests + fuzz (concatenation
properties); `ngx-main/tests/master_e2e.rs::reopen_log_rotation` e2e.

## 9. error_page

```nginx
http {
    # internal page (status code stays as configured)
    error_page 404 /404.html;
    # status override: 502/503/504 → serve the custom page as 503
    error_page 502 503 504 =503 /5x.html;
    # external redirect (302)
    error_page 403 https://err.example/403;
}
```

Verify:

```bash
curl -si http://127.0.0.1:8080/missing        | head -1   # 404 → /404.html content
curl -si http://127.0.0.1:8080/api/down        | head -1  # backend unreachable → 503 + /5x.html
```

Three-level inheritance (http → server → location); `@name` named
locations unsupported (fall back to the built-in page, §8 deviation);
recursion guard mirrors recursive_error_pages off.

nginx contrast: `ngx_http_core_module.c` ngx_http_core_error_page +
`ngx_http_special_response.c` (built-in page format).

## 10. HTTP/2 (h2c and TLS ALPN)

```nginx
# h2c (direct HTTP/2, cleartext): prior-knowledge preface auto-detection,
# no extra listen flag needed (mirrors the ngx_http_v2 preface check timing)
server {
    listen 8080;
    root html;
}
```

Verify:

```bash
# curl direct over h2c (no TLS ALPN needed)
curl -s --http2-prior-knowledge http://127.0.0.1:8080/index.html

# multiplexing: concurrent requests over one connection
curl -s --http2-prior-knowledge \
     http://127.0.0.1:8080/a http://127.0.0.1:8080/b http://127.0.0.1:8080/c

# POST upload
curl -s --http2-prior-knowledge -d 'payload' http://127.0.0.1:8080/upload
```

h2 over TLS (ALPN negotiation, see §11):

```bash
curl -s --http2 https://127.0.0.1:8443/ -k
```

Implementation notes (mirrors `ngx_http_v2.c` / RFC 7540): the server
**sends its own SETTINGS first** (§6.5); HPACK is a self-contained
implementation (static table mirrors `ngx_http_v2_table.c`); after TLS
ALPN negotiates h2 the **preface must still be stripped** (it can span
TLS records). proxy_pass is supported over h2c (scoped: single active
stream + queued serialization); proxy_pass over TLS-h2 → 501 (§8
deviation row).

Test coverage: `h2/` (frame/hpack/conn unit tests + fuzz round trips)
+ `http_server.rs` e2e (h2c GET/multiplexing/POST, TLS ALPN).

## 11. TLS (HTTPS)

```nginx
server {
    listen 8443 ssl;
    ssl_certificate     conf/server.crt;    # PEM certificate chain
    ssl_certificate_key conf/server.key;    # PEM private key
    root html;
}
```

Self-signed certificate generation (needs openssl; `sudo apt-get
install openssl`):

```bash
openssl req -x509 -newkey rsa:2048 -nodes -days 365 \
    -keyout conf/server.key -out conf/server.crt \
    -subj "/CN=localhost" -addext "subjectAltName=DNS:localhost,IP:127.0.0.1"
```

Verify:

```bash
curl -sk https://127.0.0.1:8443/index.html          # plaintext HTTP over TLS
curl -sk --http2 https://127.0.0.1:8443/ -o /dev/null -w "%{http_version}\n"  # → 2
./target/release/anginx -s quit               # sends TLS close_notify on exit
```

Implementation mirrors `ngx_http_ssl_module` + `ngx_ssl_shutdown`:
close_notify is sent on connection close (graceful shutdown semantics).
Certificate-load failure falls back leniently to plaintext (§8
deviation).

Test coverage: `http_server.rs` e2e (TLS handshake / HTTP over TLS /
close_notify sticky flag; test certificates generated with rcgen).

## 12. Request body limit: 413

```nginx
http {
    client_max_body_size 1m;    # default 1m; k/m suffixes
}
```

Verify:

```bash
# over the limit → 413 (mirrors the ngx_http_core_module client_max_body_size path)
dd if=/dev/zero bs=1024 count=2048 2>/dev/null | \
    curl -s -o /dev/null -w "%{http_code}\n" \
         -X POST --data-binary @- http://127.0.0.1:8080/upload   # → 413
```

## 13. Process model and signal operations

```nginx
worker_processes 2;    # fork 2 workers (mirrors ngx_master_process_cycle)
pid logs/nginx.pid;
```

```bash
./target/release/anginx -c conf/nginx.conf &
MASTER=$(cat logs/nginx.pid)

ps -o pid,ppid,cmd --ppid "$MASTER"        # 2 workers (parent = master)

kill -HUP  "$MASTER"     # reload: fork new generation + old generation QUIT (mirrors ngx_reload)
kill -USR1 "$MASTER"     # reopen logs (mirrors ngx_reopen_logs)
kill -QUIT "$MASTER"     # graceful exit: close listeners + drain (mirrors ngx_quit)
kill -TERM "$MASTER"     # fast exit
kill -WINCH "$MASTER"    # noaccept: workers stop accepting, in-flight served (ngx_noaccepting)

# USR2 binary upgrade (mirrors ngx_exec_new_binary): execv the new
# binary + listen fd inheritance (NGINX environment) + pid file yields
# to .oldbin; then WINCH + QUIT the old generation (upgrade-chain e2e:
# usr2_binary_upgrade_handoff)
kill -USR2 "$MASTER"
ls logs/                          # nginx.pid.oldbin appears; nginx.pid = new generation
kill -WINCH "$MASTER"; kill -QUIT "$MASTER"   # old generation exits gracefully

# worker dies unexpectedly → master reaps and re-forks (mirrors CHLD handling)
WPID=$(pgrep -P "$MASTER" | head -1); kill -9 "$WPID"; sleep 0.5
ps -o pid,ppid --ppid "$MASTER"        # worker count restored

./target/release/anginx -s quit  # -s: read pidfile → send signal (ngx_signal_process)
```

Test coverage: `ngx-main/tests/master_e2e.rs` ×14 (fork counts, QUIT/
TERM clean exit, -s stop, HUP reload config hot-update, USR1 log
rotation, USR2 upgrade chain, WINCH noaccept, respawn/crash,
worker_connections, daemon, etc.).

## 14. keepalive and pipelining

HTTP/1.1 persistent connections and same-segment batched requests
(mirrors the `ngx_http_request.c` keepalive/pipeline handling):

```bash
# keepalive: multiple requests over one connection
curl -s -w "\n%{num_connects}\n" http://127.0.0.1:8080/a http://127.0.0.1:8080/b
# → num_connects = 1 (connection reused)

# pipelining: batched requests within one TCP segment (bash /dev/tcp, no nc needed)
exec 3<>/dev/tcp/127.0.0.1/8080
printf 'GET /a HTTP/1.1\r\nHost: x\r\n\r\nGET /b HTTP/1.1\r\nHost: x\r\n\r\n' >&3
head -c 200 <&3    # → two complete responses (trailing bytes kept for re-feed, see pipeline_buf)
exec 3<&-
```

Implementation notes: trailing bytes of the same segment are kept
(`pipeline_buf`) → re-fed after the parser reset on keepalive
transition; surplus CL bytes of body-carrying requests are kept the
same way.

Test coverage: `http_server.rs` e2e (`pipelined_requests_same_segment`,
`pipelined_with_cl_body`).

---

## 15. Module assembly and removal

Module system against nginx: `ngx_modules[]` (auto/modules build-time
selection) → `ModuleRegistry`; `ngx_command_t` → `CommandDef`. The
full authoring guide and deviation record live in
[modules.md](modules.md); here is a runnable example (same source as
`crates/ngx-http/tests/modules_assembly.rs`).

### Custom module (response header + Access short-circuit)

```rust
use ngx_http::modules::{
    default_modules, CommandDef, CmdContext, FilterCtx, HttpModule,
    ModuleRegistry, Phase, PhaseCtx, PhaseHandlers, PhaseOutcome, ScopeMut,
};
use ngx_http::config::ConfigError;

struct DemoModule;

static DEMO_COMMANDS: &[CommandDef] = &[CommandDef {
    name: "demo_header", contexts: &[CmdContext::Http],
}];

static DEMO_HANDLERS: PhaseHandlers = PhaseHandlers {
    request: &[],
    filter: &[|ctx: &FilterCtx<'_>, resp: &mut ngx_http::response::HttpResponse| {
        if let Some((_, v)) = ctx.http.module_kv.iter().find(|(k, _)| k == "demo_header") {
            resp.headers.push(("X-Demo".to_string(), v.to_string()));
        }
    }],
    log: &[],
};

impl HttpModule for DemoModule {
    fn name(&self) -> &'static str { "demo" }
    fn commands(&self) -> &'static [CommandDef] { DEMO_COMMANDS }
    fn phase_handlers(&self) -> &'static PhaseHandlers { &DEMO_HANDLERS }
    fn apply_command(&self, d: &ngx_conf::Directive, scope: &mut ScopeMut<'_>,
                     _reg: &ModuleRegistry) -> Result<(), ConfigError> {
        let v = d.args.first().cloned().ok_or(ConfigError::SizeInvalid(d.name.clone()))?;
        scope.http.unwrap().module_kv.push((d.name.clone(), v));
        Ok(())
    }
}
```

### Assembly / removal

```rust
// assembly: built-ins + custom (mirrors auto/modules selection)
let mut mods = default_modules();
mods.push(Arc::new(DemoModule));
let reg = ModuleRegistry::new(mods);

let config = ngx_http::config::parse_http_with(&directives, &reg)?;
let server = ngx_http::http_server::HttpServer::with_modules(config, listener, reg)?;

// removal: filter the registry — gzip directives become unknown
// directives; after removing static, static requests 404 (mirrors the
// nginx EMERG / phase with no handler)
let reg = ModuleRegistry::new(
    default_modules().into_iter().filter(|m| m.name() != "static").collect(),
);
```

Verify: `cargo test -p ngx-http --test modules_assembly`
(6 tests: custom directive/filter activation, Access 503
short-circuit, removal consequences, ordering semantics).

---

## 16. FastCGI relay: fastcgi_pass

Serving PHP (or any FastCGI responder) through php-fpm — the shape
verified end-to-end with a complete Typecho site behind anginx:

```nginx
server {
    listen 8098;
    root /srv/typecho;

    # homepage: direct script dispatch (php-fpm takes the LAST
    # duplicate fastcgi_param — verified empirically)
    location = / {
        fastcgi_pass 127.0.0.1:9000;
        fastcgi_param SCRIPT_FILENAME /srv/typecho/index.php;
        fastcgi_param SCRIPT_NAME /index.php;
    }

    # /index.php and /index.php/<path-info> (the non-rewrite URL
    # shape) — the split regex maps the URI onto SCRIPT_NAME +
    # PATH_INFO (mirrors ngx_http_fastcgi_split)
    location ~ ^(.+\.php)(/.*)?$ {
        fastcgi_pass 127.0.0.1:9000;
        fastcgi_split_path_info ^(.+\.php)(/.+)$;
    }
}
```

php-fpm side — a TCP pool (the v1 target set is IP literals):

```ini
; /etc/php/8.3/fpm/pool.d/www.conf
listen = 127.0.0.1:9000
```

Behavior notes:

- Request assembly mirrors ngx_http_fastcgi_send_request:
  BEGIN_REQUEST (role RESPONDER) + PARAMS + empty-PARAMS terminator +
  STDIN body chunks (32KiB, padded) + empty-STDIN terminator.
- The standard CGI params derive from the request (SCRIPT_FILENAME /
  SCRIPT_NAME / PATH_INFO / PATH_TRANSLATED / DOCUMENT_URI /
  DOCUMENT_ROOT / REQUEST_METHOD / REQUEST_URI / QUERY_STRING /
  GATEWAY_INTERFACE / SERVER_SOFTWARE / SERVER_PROTOCOL / REMOTE_ADDR /
  CONTENT_* / HTTP_*); `fastcgi_param` entries append (literal values
  in v1 — no variable expansion).
- The response is fully buffered and assembled at END_REQUEST; the
  status is inferred (status line → `Status:` header → Location→302 →
  200 — php-fpm sends the `Status:` header form, hidden from the
  client); STDERR records go to the error log; the buffered body runs
  the filter chain (gzip applies).
- Failures: connect/send/read timeout → 504 (fixed 60s per phase);
  protocol errors / premature close → 502. HTTP/1.1 clients only
  (h2 + fastcgi → 501); the v1 scope deviations are listed in
  [user-guide.md](user-guide.md) §8.

---

## Related documents

- Full directive reference & deviation table: [user-guide.md](user-guide.md)
- Architecture & nginx source mapping: [architecture.md](architecture.md)
- Test system (unit/integration/fuzz/coverage): [development.md](development.md)