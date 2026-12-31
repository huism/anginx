# 功能特性示例

> 🌐 **English** (default): [examples](examples.md) | 中文

> 本文档按功能特性给出**可直接使用的配置示例 + 验证命令**。
> 每个特性在代码库中都有对应的完备测试（单元 / 集成 e2e / 模糊测试，
> 见 `docs/development.md` 测试章节）；示例行为与测试断言一致。
>
> 约定：示例在 Linux 内直接运行；`./target/release/anginx`
> 为构建产物（`cargo build --release`）；端口避开常用服务。

## 目录

1. [最小启动](#1-最小启动)
2. [静态文件服务](#2-静态文件服务)
3. [location 匹配优先级](#3-location-匹配优先级)
4. [alias 与 try_files](#4-alias-与-try_files)
5. [反向代理 proxy_pass](#5-反向代理-proxy_pass)
6. [upstream 负载均衡](#6-upstream-负载均衡)
7. [gzip 压缩](#7-gzip-压缩)
8. [访问日志与日志轮转](#8-访问日志与日志轮转)
9. [error_page 错误页](#9-error_page-错误页)
10. [HTTP/2（h2c 与 TLS ALPN）](#10-http2h2c-与-tls-alpn)
11. [TLS（HTTPS）](#11-tlshttps)
12. [请求体限制 413](#12-请求体限制-413)
13. [进程模型与信号运维](#13-进程模型与信号运维)
14. [keepalive 与 pipelining](#14-keepalive-与-pipelining)
15. [模块组装与增删](#15-模块组装与增删)
16. [FastCGI 中继：fastcgi_pass](#16-fastcgi-中继fastcgi_pass)

---

## 1. 最小启动

`conf/nginx.conf`：

```nginx
worker_processes auto;        # worker 数 = CPU 并行度（缺省 1）
pid logs/nginx.pid;           # master pid 文件（相对 prefix）

events { }                    # 占位块（worker_connections 缺省 1024，已强制）

http {
    server {
        listen 127.0.0.1:8080;
        root html;
        index index.html;
    }
}
```

验证：

```bash
mkdir -p logs html && echo hello > html/index.html
./target/release/anginx -t -c conf/nginx.conf   # 配置语法测试
./target/release/anginx -c conf/nginx.conf &    # 前台启动
curl -s http://127.0.0.1:8080/                        # → hello
./target/release/anginx -s quit                 # 优雅退出
```

对照 nginx：`src/core/nginx.c`（main/指令分派）、`ngx_core_module.c`
（worker_processes/pid 缺省值）。

## 2. 静态文件服务

```nginx
http {
    server {
        listen 8080;
        root html;              # 文件路径 = root + 完整 URI
        index index.html;       # 目录默认文件
        etag on;                # ETag: "<mtime>T-<size>O"（对照 nginx 格式）
        autoindex on;           # 目录列表
    }
}
```

验证：

```bash
curl -si http://127.0.0.1:8080/index.html | head -6   # 200 + ETag + Last-Modified
curl -s  http://127.0.0.1:8080/nope                  # 404（内置错误页）
curl -s  http://127.0.0.1:8080/assets/               # autoindex 目录列表
```

注意 `root` 语义对照 nginx：**文件路径 = root + 完整 URI**（前缀剥离
是 `alias` 的职责，见 §4）。

## 3. location 匹配优先级

匹配算法对照 `ngx_http_core_find_location`：
**精确 `=` > `^~` 最长前缀（跳过正则）> 正则（声明序首个命中）> 最长前缀**。

```nginx
server {
    listen 8080;

    # 每级指向不同 root，以标记文件区分实际命中（对照
    # ngx_http_core_find_location 算法优先级）
    location = /exact   { root html_exact; }    # 1. 精确：即刻胜出
    location ^~ /static { root html_static; }   # 2. ^~：胜出且跳过正则
    location ~ \.png$   { root html_regex; }    # 3. 正则（大小写敏感）
    location ~* \.JPG$  { root html_regex_ci; } # 3. 正则（不敏感）
    location /          { root html_root; }     # 4. 前缀兜底（最长优先）
}
```

验证（标记文件内容指明命中来源；注意 root 语义 = root + 完整 URI）：

```bash
mkdir -p html_exact html_static/static html_regex html_regex_ci html_root
echo EXACT   > html_exact/exact
echo STATIC  > html_static/static/a.png
echo REGEX   > html_regex/x.png
echo REGEXCI > html_regex_ci/X.JPG
echo ROOT    > html_root/anything

curl -s http://127.0.0.1:8080/exact       # → EXACT（= 胜过一切）
curl -s http://127.0.0.1:8080/static/a.png # → STATIC（^~ 跳过 ~ \.png$ 正则）
curl -s http://127.0.0.1:8080/x.png       # → REGEX（正则胜过前缀）
curl -s http://127.0.0.1:8080/X.JPG       # → REGEXCI（~* 大小写不敏感；
                                          #   注意文件系统大小写敏感——文件名
                                          #   须与请求 URI 一致，~* 只影响
                                          #   location 匹配不影响文件查找，
                                          #   对照 nginx 行为）
curl -s http://127.0.0.1:8080/anything    # → ROOT（前缀兜底）
```

修饰符空格/粘连两种形式等价（对照 `ngx_http_core_location`）：
`location = /x` ≡ `location =/x`；`^~`、`~`、`~*` 同。非法修饰符
（如 `location /foo bar;`）启动即报错（对照 nginx EMERG）。

测试覆盖：`ngx-http/src/config.rs`（find_location 算法单测）+
`http_server.rs` e2e（`regex_and_exact_location_end_to_end`、
`prefer_prefix_beats_regex_end_to_end`）。

## 4. alias 与 try_files

```nginx
server {
    listen 8080;

    # alias：前缀替换（location 前缀 → alias 目录）；
    # 注意 root 是"root + 完整 URI"，alias 才是剥离语义
    location /assets/ {
        alias /var/www/assets;
    }

    # try_files：按序探测，末位为 fallback（内部 URI 或 =code）
    location /spa/ {
        try_files $uri $uri/ /spa/index.html;
    }
}
```

验证：

```bash
# /var/www/assets/logo.png ← 请求 /assets/logo.png
curl -s -o /dev/null -w "%{http_code}\n" http://127.0.0.1:8080/assets/logo.png
# /spa/anything 不存在文件 → fallback 到 /spa/index.html（内部重写）
curl -s http://127.0.0.1:8080/spa/anything
```

对照 nginx：`ngx_http_core_module.c`（alias handler、try_files handler）。

## 5. 反向代理 proxy_pass

```nginx
http {
    server {
        listen 8080;

        # 带 URI 的 proxy_pass：location 前缀替换
        #（对照 ngx_http_proxy_module plcf->uri 语义）
        location /api/ {
            proxy_pass http://127.0.0.1:9001/backend/;
            proxy_connect_timeout 5s;
            proxy_read_timeout 30s;
            proxy_send_timeout 30s;
        }

        # 无 URI：完整原始 URI 透传
        location /raw/ {
            proxy_pass http://127.0.0.1:9001;
        }
    }
}
```

验证（后端 9001 起一个回显服务，如 `python3 -m http.server 9001`）：

```bash
curl -s http://127.0.0.1:8080/api/users      # 后端收到 /backend/users
curl -s http://127.0.0.1:8080/raw/users      # 后端收到 /raw/users（透传）
```

限制（对照 §8 偏差表）：正则/命名 location 中的 proxy_pass **不允许带
URI 部分**（对照 nginx EMERG，启动即报错）；h2c 连接下 proxy_pass
已支持（scoped：单活跃流 + 排队）；TLS-h2 连接下返回 501；上游失败
→ 502（error_page 可接管）。

测试覆盖：`proxy.rs`（纯逻辑层单测）+ `http_server.rs` e2e x8
（代理状态机：连接/发送/接收/502/超时）。

## 6. upstream 负载均衡

```nginx
http {
    upstream backend {
        server 127.0.0.1:9001;
        server 127.0.0.1:9002 weight=2;   # 加权轮询（对照 ngx_http_upstream_get_round_robin_peer）
        keepalive 32;                     # 空闲连接池
    }

    server {
        listen 8080;
        location / {
            proxy_pass http://backend/;   # $proxy_host = 组名
        }
    }
}
```

验证：

```bash
# 加权轮询：weight 1:2 → 每 3 个请求中 9002 占 2（对照 ngx
# round-robin effective_weight 递增语义）
for i in 1 2 3 4 5 6; do curl -s http://127.0.0.1:8080/; done
```

对照 nginx：`ngx_http_upstream_module.c` /
`ngx_http_upstream_round_robin.c`（加权轮询 rr_pick）；
`ngx_http_proxy_module.c:1141`（`$proxy_host` = upstream 组名）。

## 7. gzip 压缩

```nginx
http {
    gzip on;
    gzip_types text/html text/plain application/json;
    gzip_min_length 1024;      # 短响应不压缩
    gzip_comp_level 4;         # 1..9
    gzip_vary on;              # 压缩响应附加 Vary: Accept-Encoding
}
```

验证：

```bash
# Accept-Encoding: gzip → Content-Encoding: gzip
#（gzip_vary on → 另附 Vary: Accept-Encoding）
curl -s -H 'Accept-Encoding: gzip' --compressed \
     http://127.0.0.1:8080/big.txt | head -c 200
curl -sI -H 'Accept-Encoding: gzip' http://127.0.0.1:8080/big.txt \
     | grep -i content-encoding        # → gzip
# q=0 排除（对照 ngx_http_parse_accept_header 语义）
curl -sI -H 'Accept-Encoding: gzip;q=0' http://127.0.0.1:8080/big.txt \
     | grep -ci content-encoding       # → 0
```

规则（对照 `ngx_http_gzip_module` 跳过条件链）：仅 200 响应、
无既有 Content-Encoding、body ≥ gzip_min_length、Content-Type 命中
gzip_types、Accept-Encoding 含有效 gzip。仅 text/html 缺省恒压缩。

测试覆盖：`gzip.rs` 决策矩阵单测 + fuzz（随机 Accept-Encoding）。

## 8. 访问日志与日志轮转

```nginx
http {
    access_log logs/access.log combined;   # combined 格式（nginx 缺省）
    error_log  logs/error.log  notice;
}
```

验证：

```bash
curl -s http://127.0.0.1:8080/ > /dev/null
tail -1 logs/access.log
# 127.0.0.1 - - [27/Dec/2026:12:00:00 +0000] "GET / HTTP/1.1" 200 6 "-" "curl/8.x"

# USR1 日志轮转（对照 nginx -s reopen / ngx_reopen_logs）：
mv logs/access.log logs/access.log.1
kill -USR1 "$(cat logs/nginx.pid)"
curl -s http://127.0.0.1:8080/ > /dev/null
ls logs/           # access.log 重新创建
```

格式对照 `ngx_http_log_module` combined：
`$remote_addr - $remote_user [$time_local] "$request" $status
$body_bytes_sent "$http_referer" "$http_user_agent"`。

测试覆盖：`access_log.rs` 单测 + fuzz（拼接属性）；
`ngx-main/tests/master_e2e.rs::reopen_log_rotation` e2e。

## 9. error_page 错误页

```nginx
http {
    # 内部页（状态码恒为配置目标——err_status 覆盖语义）
    error_page 404 /404.html;
    # 状态覆盖：502/503/504 → 以 503 返回自定义页
    error_page 502 503 504 =503 /5x.html;
    # 外部重定向（302）
    error_page 403 https://err.example/403;
}
```

验证：

```bash
curl -si http://127.0.0.1:8080/missing        | head -1   # 404 → /404.html 内容
curl -si http://127.0.0.1:8080/api/down        | head -1  # 后端不可达 → 503 + /5x.html
```

三级继承（http → server → location）；`@name` 命名 location 不支持
（回退内置页，§8）；递归防护对照 recursive_error_pages off。

对照 nginx：`ngx_http_core_module.c` ngx_http_core_error_page +
`ngx_http_special_response.c`（内置页格式）。

## 10. HTTP/2（h2c 与 TLS ALPN）

```nginx
# h2c（直接 HTTP/2，明文）：prior-knowledge preface 自动检测，
# 无需额外 listen 标志（对照 ngx_http_v2 的 preface 校验时机）
server {
    listen 8080;
    root html;
}
```

验证：

```bash
# curl 以 h2c 直连（不需要 TLS ALPN）
curl -s --http2-prior-knowledge http://127.0.0.1:8080/index.html

# 多路复用：单连接并发多请求
curl -s --http2-prior-knowledge \
     http://127.0.0.1:8080/a http://127.0.0.1:8080/b http://127.0.0.1:8080/c

# POST 上传
curl -s --http2-prior-knowledge -d 'payload' http://127.0.0.1:8080/upload
```

TLS 上的 h2（ALPN 协商，见 §11）：

```bash
curl -s --http2 https://127.0.0.1:8443/ -k
```

实现要点（对照 `ngx_http_v2.c` / RFC 7540）：服务端**先发自身
SETTINGS**（§6.5）；HPACK 自研实现（静态表对照
`ngx_http_v2_table.c`）；TLS ALPN 协商 h2 后 **preface 仍须剥离**
（可跨 TLS 记录分片）。h2c 下 proxy_pass 已支持（scoped：单活跃流
+ 排队串行）；TLS-h2 下 proxy_pass → 501（§8 偏差行）。

测试覆盖：`h2/`（frame/hpack/conn 单测 + fuzz 往返）+
`http_server.rs` e2e（h2c GET/多路复用/POST、TLS ALPN）。

## 11. TLS（HTTPS）

```nginx
server {
    listen 8443 ssl;
    ssl_certificate     conf/server.crt;    # PEM 证书链
    ssl_certificate_key conf/server.key;    # PEM 私钥
    root html;
}
```

自签证书生成（需 openssl；`sudo apt-get install openssl`）：

```bash
openssl req -x509 -newkey rsa:2048 -nodes -days 365 \
    -keyout conf/server.key -out conf/server.crt \
    -subj "/CN=localhost" -addext "subjectAltName=DNS:localhost,IP:127.0.0.1"
```

验证：

```bash
curl -sk https://127.0.0.1:8443/index.html          # 明文 HTTP over TLS
curl -sk --http2 https://127.0.0.1:8443/ -o /dev/null -w "%{http_version}\n"  # → 2
./target/release/anginx -s quit               # 退出时 TLS close_notify
```

实现对照 `ngx_http_ssl_module` + `ngx_ssl_shutdown`：连接关闭时发送
close_notify（优雅关闭语义）。证书加载失败宽容回退明文（§8 偏差）。

测试覆盖：`http_server.rs` e2e（TLS 握手/HTTP over TLS/close_notify
sticky 标志；rcgen 生成测试证书）。

## 12. 请求体限制 413

```nginx
http {
    client_max_body_size 1m;    # 缺省 1m；k/m 后缀
}
```

验证：

```bash
# 超限 → 413（对照 ngx_http_core_module client_max_body_size 路径）
dd if=/dev/zero bs=1024 count=2048 2>/dev/null | \
    curl -s -o /dev/null -w "%{http_code}\n" \
         -X POST --data-binary @- http://127.0.0.1:8080/upload   # → 413
```

## 13. 进程模型与信号运维

```nginx
worker_processes 2;    # fork 2 个 worker（对照 ngx_master_process_cycle）
pid logs/nginx.pid;
```

```bash
./target/release/anginx -c conf/nginx.conf &
MASTER=$(cat logs/nginx.pid)

ps -o pid,ppid,cmd --ppid "$MASTER"        # 2 个 worker（父 = master）

kill -HUP  "$MASTER"     # reload：fork 新代 + 旧代 QUIT（对照 ngx_reload）
kill -USR1 "$MASTER"     # reopen logs（对照 ngx_reopen_logs）
kill -QUIT "$MASTER"     # 优雅退出：关监听 + 排空（对照 ngx_quit）
kill -TERM "$MASTER"     # 快速退出
kill -WINCH "$MASTER"    # noaccept：worker 停止接受、在途照常（ngx_noaccepting）

# USR2 二进制升级（对照 ngx_exec_new_binary）：execv 新二进制 +
# listen fd 继承（NGINX 环境）+ pid 文件 .oldbin 让位；随后
# WINCH + QUIT 旧代让位（升级链 e2e：usr2_binary_upgrade_handoff）
kill -USR2 "$MASTER"
ls logs/                          # nginx.pid.oldbin 出现；nginx.pid = 新代
kill -WINCH "$MASTER"; kill -QUIT "$MASTER"   # 旧代优雅退出

# worker 意外死亡 → master  reap 后重新 fork（对照 CHLD 处理）
WPID=$(pgrep -P "$MASTER" | head -1); kill -9 "$WPID"; sleep 0.5
ps -o pid,ppid --ppid "$MASTER"        # worker 数恢复

./target/release/anginx -s quit  # -s：读 pidfile → 发信号（ngx_signal_process）
```

测试覆盖：`ngx-main/tests/master_e2e.rs` x14（fork 数、QUIT/TERM 干净
退出、-s stop、HUP reload 配置热更、USR1 日志轮转、USR2 升级链、
WINCH noaccept、respawn/崩溃、worker_connections、daemon 等）。

## 14. keepalive 与 pipelining

HTTP/1.1 持久连接与同段批量请求（对照 `ngx_http_request.c`
keepalive/pipeline 处理）：

```bash
# keepalive：单连接多请求
curl -s -w "\n%{num_connects}\n" http://127.0.0.1:8080/a http://127.0.0.1:8080/b
# → num_connects = 1（连接复用）

# pipelining：同一 TCP 段内批量请求（bash /dev/tcp，无需 nc）
exec 3<>/dev/tcp/127.0.0.1/8080
printf 'GET /a HTTP/1.1\r\nHost: x\r\n\r\nGET /b HTTP/1.1\r\nHost: x\r\n\r\n' >&3
head -c 200 <&3    # → 两个完整响应（尾字节留存重喂，对照 pipeline_buf 实现）
exec 3<&-
```

实现要点：同段 trailing 字节留存（`pipeline_buf`）→ keepalive 转换时
在解析器重置后重喂；带 body 请求的 CL 多余字节同样留存。

测试覆盖：`http_server.rs` e2e（`pipelined_requests_same_segment`、
`pipelined_with_cl_body`）。

---

## 15. 模块组装与增删

模块体系对照 nginx：`ngx_modules[]`（auto/modules 构建期选择）→
`ModuleRegistry`；`ngx_command_t` → `CommandDef`。完整编写指南与
偏差记录见 [modules.md](modules.zh.md)；此处为可运行范例
（`crates/ngx-http/tests/modules_assembly.rs` 同源）。

### 自定义模块（响应头 + Access 短路）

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

### 组装 / 删除

```rust
// 组装：内置 + 自定义（对照 auto/modules 选择）
let mut mods = default_modules();
mods.push(Arc::new(DemoModule));
let reg = ModuleRegistry::new(mods);

let config = ngx_http::config::parse_http_with(&directives, &reg)?;
let server = ngx_http::http_server::HttpServer::with_modules(config, listener, reg)?;

// 删除：过滤注册表——gzip 指令变为 unknown directive，
// 移除 static 后静态请求 404（对照 nginx EMERG / 阶段无 handler）
let reg = ModuleRegistry::new(
    default_modules().into_iter().filter(|m| m.name() != "static").collect(),
);
```

验证：`cargo test -p ngx-http --test modules_assembly`
（6 测试：自定义指令/过滤器生效、Access 503 短路、移除后果、顺序语义）。

---

## 16. FastCGI 中继：fastcgi_pass

经 php-fpm 服务 PHP（或任意 FastCGI 响应端）——完整 Typecho 站点经
anginx 端到端验证所用的形态：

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

php-fpm 侧——TCP 池（v1 目标集为 IP 字面量）：

```ini
; /etc/php/8.3/fpm/pool.d/www.conf
listen = 127.0.0.1:9000
```

行为要点：

- 请求组装对照 ngx_http_fastcgi_send_request：BEGIN_REQUEST
  （role RESPONDER）+ PARAMS + 空 PARAMS 终止 + STDIN body 分块
  （32KiB、padding）+ 空 STDIN 终止。
- 标准 CGI 参数由请求派生（SCRIPT_FILENAME / SCRIPT_NAME / PATH_INFO /
  PATH_TRANSLATED / DOCUMENT_URI / DOCUMENT_ROOT / REQUEST_METHOD /
  REQUEST_URI / QUERY_STRING / GATEWAY_INTERFACE / SERVER_SOFTWARE /
  SERVER_PROTOCOL / REMOTE_ADDR / CONTENT_* / HTTP_*）；`fastcgi_param`
  条目追加（v1 仅字面量值——无变量展开）。
- 响应全量缓冲、END_REQUEST 时组装；状态推断（状态行 → `Status:` 头 →
  Location→302 → 200——php-fpm 发送 `Status:` 头形态，对客户端隐藏）；
  STDERR 记录进错误日志；缓冲 body 经过滤器链（gzip 适用）。
- 失败：连接/发送/读取超时 → 504（每阶段固定 60s）；协议错误 /
  提前关闭 → 502。仅 HTTP/1.1 客户端（h2 + fastcgi → 501）；v1
  范围偏差见 [user-guide.md](user-guide.zh.md) §8。

---

## 相关文档

- 指令完整参考与偏差表：[user-guide.md](user-guide.zh.md)
- 架构与 nginx 源码对照：[architecture.md](architecture.zh.md)
- 测试体系（单元/集成/模糊/覆盖率）：[development.md](development.zh.md)
- 模块系统（编写/组装/增删/nginx 对照）：[modules.md](modules.zh.md)