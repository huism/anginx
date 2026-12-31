# anginx 用户手册

> 🌐 **English** (default): [user-guide](user-guide.md) | 中文

> 版本对应：仓库 main（全部开发里程碑与长期 backlog 已完成）。对照 nginx
> 1.27.4 语义；偏差与限制见 [§8](#8-已知偏差与限制)。

## 1. 概述

anginx 是用 Rust + io_uring（Linux 专属）复刻 nginx 的异步
HTTP 服务器：master/worker 多进程模型、HTTP/1.1 与 HTTP/2
（h2c prior-knowledge + TLS ALPN）、静态文件服务、反向代理与
upstream、TLS（rustls）。

**平台要求**：Linux（内核 ≥ 5.x，io_uring；开发验证于 6.8）。
非 Linux 平台仅可跑纯逻辑测试（h2 帧/HPACK/解析器），服务器主体
须在 Linux 内构建运行（见 `docs/development.md`）。

## 2. 构建与运行

```bash
# Linux 内直接执行
cargo build --release          # 产物 target/release/anginx
./target/release/anginx -t -c conf/nginx.conf   # 配置测试
./target/release/anginx -c conf/nginx.conf      # 前台启动
```

默认配置文件 `conf/nginx.conf`（相对当前目录；nginx 为
prefix/conf/nginx.conf——简化记录）。

### 安装与打包

```bash
sudo PREFIX=/usr/local scripts/install.sh    # 二进制 + 配置 + logs/html + systemd 单元
scripts/package-deb.sh                        # 最小 .deb（dpkg-deb 路线，dist/）
scripts/package-rpm.sh                        # 最小 .rpm（rpmbuild；缺失时跳过）
sudo PREFIX=/usr/local scripts/install.sh --uninstall
```

安装布局对照 nginx 的 prefix 约定（`$PREFIX/bin/anginx`、
`$PREFIX/conf/nginx.conf`——已存在不覆盖、`$PREFIX/logs/`、
`$PREFIX/html/`）；systemd 单元以 `anginx -g "daemon off;"` 前台
运行 + `WorkingDirectory=$PREFIX`（相对 `logs/`/`html/` 路径以此为
基）、`Type=simple`、`LimitNOFILE=65535`。

## 3. 命令行

对照 nginx.c getopt（选项串 `hv?Vtqde:c:p:s:`；支持合并短选项：`-tq`、`-cfile`、`-tc file`、`-g"value"` 等）：

| 选项 | 说明 |
|---|---|
| `-c file` | 指定配置文件 |
| `-p prefix` | 指定 prefix（相对 root 以此为基） |
| `-e file` | 指定错误日志文件（缺省 stderr） |
| `-t` | 测试配置（语法 + 加载），不启动 |
| `-q` | 测试时抑制非错误消息 |
| `-v` / `-V` | 版本 / 版本与构建信息 |
| `-d` | daemon 模式：fork → setsid → 二次 fork → stdio 重定向 /dev/null（对照 ngx_daemon） |
| `-h` / `-?` | 帮助 |
| `-g directives` | 全局指令串（对照 ngx_conf_params → ngx_conf_param：内存串经同一解析器，先于配置文件解析；支持 `-g"v"` 合并形；reload 重读沿用）。偏差：同名标量指令文件值生效（对照 nginx 文件后解析胜——语义一致）；块指令重复不报 duplicate 错（-g 块被首命中忽略） |
| `-s signal` | 向运行中的 master 发信号：`stop`\|`quit`\|`reopen`\|`reload`（对照 ngx_signal_process：读 pid 文件 → kill） |

## 4. 配置文件结构

```nginx
worker_processes 4;            # main：worker 数（缺省 1；auto = CPU 数）
pid logs/nginx.pid;            # main：pid 文件（缺省 logs/nginx.pid，相对 prefix）

events { worker_connections 1024; }   # main：每 worker 连接上限

http {
    access_log logs/access.log combined;   # http：访问日志（off 关闭）
    error_page 502 503 504 /5x.html;       # http：全局错误页

    upstream backend {
        server 127.0.0.1:9001;
        server 127.0.0.1:9002 weight=2;
        keepalive 32;
    }

    server {
        listen 127.0.0.1:8080;
        # listen 443 ssl;  + 证书指令 → TLS
        root html;
        index index.html;

        location /api/ {
            proxy_pass http://backend/;    # 前缀替换语义
            proxy_read_timeout 30s;
        }

        location /assets/ {
            alias /var/www/assets;
            autoindex off;
        }
    }
}
```

指令继承：server 级未配置时继承 http 级，location 级未配置时继承
server 级（对照 nginx 合并语义；gzip/client_max_body_size/error_page
等支持三级合并）。

## 5. 指令参考

### main 上下文

| 指令 | 语法 / 缺省 | 说明 |
|---|---|---|
| `worker_processes` | `n\|auto`，缺省 **1** | worker 进程数；auto = CPU 并行度；n ≥ 1（对照 ngx_core_module） |
| `pid` | `path`，缺省 **logs/nginx.pid** | master pid 文件（写入/删除/`-s` 读取；对照 ngx_create_pidfile） |
| `events` | `events { worker_connections N; }` | 每 worker 连接上限（缺省 1024；超限 accept 后关闭 + 告警，对照 ngx_get_connection） |
| `if_modified_since` | `off\|exact\|before`，缺省 **exact** | If-Modified-Since 比较模式（对照 ngx_http_core_module；`off` 忽略该头、`exact` 仅相等时 304、`before` 头晚于资源时也 304；三级继承 main → server → location） |

### http 上下文

| 指令 | 语法 / 缺省 | 说明 |
|---|---|---|
| `access_log` | `path [format]\|off`，缺省 **关闭**（nginx 默认开 logs/access.log combined） | 日志目的地；`format` 引用 `log_format` 名（未知名/"combined" → 内置 combined 布局）；4k 缓冲 + 心跳 flush |
| `log_format` | `log_format name [escape=default\|json\|none] "fmt"...;` | 自定义访问日志格式（对照 ngx_http_log_module；已知变量子集：`$remote_addr` `$remote_user` `$time_local` `$time_iso8601` `$request` `$request_method` `$request_uri` `$status` `$body_bytes_sent` `$http_referer` `$http_user_agent`——未知变量 → 配置期报错；多格式串直接拼接；`escape=json` 仅转义特殊字符（不加引号）；重名 → 报错；日志变量由 log 模块自行解析——通用 `variables` 层服务于 proxy_pass URI 模板） |
| `error_page` | `codes... target;`（target 见下） | 全局错误页（三级继承） |
| `client_max_body_size` | `size`，缺省 **1m** | k/m 后缀；超限 413 |
| `sendfile` | `on\|off`，缺省 **off**（对照 nginx 缺省语义） | 静态文件零拷贝交付：`on` 时纯文件响应经 io_uring splice（文件 → 管道 → 客户端，内核页引用，无用户态拷贝；回环 ab 1.4MB 文件约 4x 吞吐）；与 gzip 互斥（压缩需拷贝路径）；TLS 连接走常规路径。偏差：splice 用 fd 位置形态（`off_in = -1` + lseek）——指针形态在部分内核（6.8 系实测）返回 0 |
| `gzip` | `on\|off`，缺省 **off** | 响应压缩开关 |
| `gzip_types` | `type...`，缺省 **text/html** | 压缩 MIME 列表（`*` 特殊参数匹配任意类型——对照 ngx_http_types_slot 哨兵；否则大小写不敏感精确匹配，无 `text/*` 通配；每级列表重预置 text/html、duplicate 跳过——对照 types_slot/merge_types） |
| `gzip_min_length` | `size`，缺省 **20** | 小于此长度不压缩 |
| `gzip_comp_level` | `1..9`，缺省 **1** | flate2 压缩级别 |
| `gzip_vary` | `on\|off`，缺省 **off** | 压缩响应附加 `Vary: Accept-Encoding`（对照 ngx_http_header_filter 的 gzip_vary；未压缩响应不附加） |
| `sub_filter` | `string replacement;`（可多条，声明序应用） | 响应体文本替换（对照 ngx_http_sub_filter_module；三级继承；替换激活时清除 Content-Length / Last-Modified / ETag——nginx 对齐） |
| `sub_filter_types` | `type...`，缺省 **text/html** | 参与替换的 MIME 列表；`*` = 全类型 |
| `sub_filter_once` | `on\|off`，缺省 **on** | on = 仅替换首处；off = 全部替换 |
| `upstream` | `upstream name { server addr[:port] [weight=N] [max_fails=N] [fail_timeout=T] [down]; least_conn; \| ip_hash; \| hash key [consistent]; \| random; keepalive N; }` | 上游组；调度算法（缺省加权轮询——对照 ngx_http_upstream_get_round_robin_peer；每块至多一条方法指令，重复 → 报错）：`least_conn`（相对权重连接数最少）、`ip_hash`（客户端地址哈希，粘性）、`hash key`（键限定 `$uri`/`$request_uri`/`$remote_addr`/`$host`；`consistent` ketama 环未实现——取模）、`random`（均匀；`two`/`max_fails` 加权未实现）；keepalive 空闲连接池；健康标记：`max_fails`（缺省 **1**）连续失败达阈值且处于 `fail_timeout`（缺省 **10s**）窗口内剔除该对等（窗口过期自动恢复）；`down` = 恒不可用；全不可用 → 502 "no live upstreams"（单服务器组不计失败——对照 nginx single 分支） |
| `keepalive_timeout` | `time`，缺省 **75s** | 空闲 keepalive 连接超时关闭（对照 ngx_http_keepalive idle 定时器；三级继承 location→server→http——§8 偏差行） |
| `resolver` | `address[:port] [valid=time] [ipv4=on\|off] [ipv6=on\|off];`（可多地址；每级至多一条指令） | 动态 `proxy_pass` 主机名的 DNS nameserver（对照 ngx_resolver；地址为 IP 字面量，缺省端口 53；`valid=` 覆盖缓存 TTL，缺省 = 响应记录 TTL；UDP 查询由后台线程承载）。偏差：执行采用 http(main) 级配置（nginx per-conf 创建 resolver 实例）；未配置 `resolver` 时动态名回退系统解析器（nginx 报错） |
| `resolver_timeout` | `time`，缺省 **30s** | 单次查询 UDP 超时（对照 ngx_conf_set_msec_slot 30000ms 缺省；三级继承） |
| `max_ranges` | `number`，缺省 **2147483647**（NGX_MAX_INT32_VALUE） | Range 多区间数量上限（对照 ngx_http_range_filter_module；`0` = 禁用 Range 处理；超限多区间 → 完整 200；单区间不受限；三级继承） |

### server 上下文

| 指令 | 语法 / 缺省 | 说明 |
|---|---|---|
| `listen` | `addr[:port] [ssl] [reuseport]` | 监听地址；ssl 标志启用 TLS（须配证书指令）；`reuseport` 置位监听 socket 的 SO_REUSEPORT（对照 ngx_listening_t.reuseport——偏差：本项目 worker 共享 master 监听 fd、io_uring 唤醒天然分发，无需 per-worker socket 克隆；标志置位为正确性）。多 listener 已实现（对照 ngx_open_listening_sockets 数组：地址去重、同地址多 server 共享 socket 由 Host/SNI 路由；ssl 按该地址首 server 归组——偏差：同地址 ssl 混配取首 server） |
| `ssl_certificate` | `path` | PEM 证书链（rustls + ring；bind 期加载，失败宽容回退明文——§8） |
| `ssl_certificate_key` | `path` | PEM 私钥 |
| `server_name` | `name... [default_server]` | Host 路由参与（对照 ngx_http_find_virtual_server：精确 > 前导通配 `*.suffix` > 尾通配 `prefix.*`（候选间最长后缀/前缀优先——对照 wc_head/wc_tail 链）> 正则 `~pat` > 默认 server；大小写不敏感；配置期校验 EMERG）。`default_server` 标志使本 server 成为该 address:port 的默认（对照 ngx_http.c:1305-1317；重复 → EMERG；无标志时首个声明 server 为默认）。匹配作用域限定于接受监听的 server 组（对照 nginx per-addr_conf virtual_names 树——他监听器的 server_name 不会劫持本连接），且 Host/`:authority` 值在匹配前去端口（对照 ngx_http_validate_host——`name:port` 匹配 `name`）。TLS SNI 证书与 server 偏好参与（§8） |
| `root` | `path`，缺省 **html** | 静态根 |
| `index` | `file...`，缺省 **index.html** | 目录默认文件 |
| `etag` | `on\|off`，缺省 off | ETag（"%xT-%xO" 格式对照 nginx） |
| `autoindex` | `on\|off`，缺省 off | 目录列表（nginx `<pre>` 格式：条目补齐 32 列 + `dd-Mon-yyyy hh:mm` 日期（UTC）与人类可读尺寸列；`autoindex_localtime`/`exact_size` 未实现） |
| `error_page` | 见下 | server 级错误页 |
| `client_max_body_size` / `gzip*` / `sub_filter*` | 同 http 级 | 继承覆盖 |
| `proxy_pass` | `URL`（`http://host[:port][/uri]` 或 `http://upstream名[/uri]`） | 反向代理；带 URI 时 location 前缀替换（对照 plcf->uri 语义）；**URI 部分支持变量**（已知子集：`$uri` `$document_uri` `$request_uri` `$host` `$request_method` `$args` `$query_string` `$remote_addr` `$server_name` `$scheme` `$http_<名>`；`$$` 转义；未知变量配置期报错——对照 ngx_http_script 编译期查找；URI 自带 `?` 时原始查询串不透传，对照 proxy_pass 文档语义）；h2c 与 TLS-h2 均已支持（scoped——§8） |
| `proxy_connect_timeout` / `proxy_read_timeout` / `proxy_send_timeout` | `time`，缺省 **60s** | 代理超时（s/m/h/ms/裸数秒）；超时 → 504 |
| `proxy_next_upstream` | `error\|timeout\|invalid_header\|http_500\|http_502\|http_503\|http_504\|http_403\|http_404\|non_idempotent\|off ...`，缺省 **error timeout** | 触发换对等重试的失败类别（对照 ngx_http_upstream_module；重复指令 OR 累积；`off` 禁用重试）。状态码类仅在响应未送客户端前重试；`non_idempotent` 允许 POST/LOCK/PATCH 全发后重试 |
| `proxy_next_upstream_tries` | `number`，缺省 **0**（无限 → peer 预算） | 单请求最大重试次数 |
| `proxy_next_upstream_timeout` | `time`，缺省 **0**（无限） | 重试总时长预算（自首次可重试失败起算） |
| `fastcgi_pass` | `addr:port`（IP 字面量）或 `unix:/path` | FastCGI 中继目标（对照 ngx_http_fastcgi_module）：TCP/unix socket 连接 + FastCGI 请求/响应管线——响应增量中继（流式中继镜像代理中继：头部对 STDOUT 流增量解析、body 随记录到达即转发、END_REQUEST 终止；gzip 适用 / 无 body / HTTP 0.9 / 整响应单批到达走缓冲回落——§8）；HTTP/1.1 + h2 客户端（h2 流任务中继——§8）；连接/发送/读取分阶段超时（`fastcgi_connect_timeout`/`_send_timeout`/`_read_timeout`，缺省 60s） |
| `fastcgi_param` | `name value` | 发给响应端的 CGI 参数（对照同名指令；**值支持变量**——已知子集，对照 proxy_pass 变量集；未知变量配置期报错，对照 ngx_http_script 编译期查找）；server 级条目在前、location 级条目追加在后 |
| `fastcgi_split_path_info` | `regex` | 将 URI 拆分为脚本名 + PATH_INFO（对照 ngx_http_fastcgi_split：捕获 1 = 脚本、捕获 2 = path info；不匹配的 URI 整体作为脚本、无 path info；配置期编译） |
| `fastcgi_index` | `name` | 当脚本 URI 以 `/` 结尾时将 index 追加至脚本（对照 ngx_http_fastcgi_module `$fastcgi_script_name` 变量的尾斜杠追加——标准 conf 经该变量映射 SCRIPT_FILENAME/SCRIPT_NAME，故追加覆盖两参数；split_path_info 捕获同样适用；location 覆盖 server） |
| `fastcgi_connect_timeout` / `fastcgi_read_timeout` / `fastcgi_send_timeout` | `time`，缺省 **60s** | FastCGI 分阶段超时（对照 vendor 分阶段超时 conf——连接/发送/读取，各项独立继承 location → server）；超时 → 504 |
| `fastcgi_keep_conn` | `on\|off`，缺省 **off** | 响应后保持响应端连接存活（对照 vendor keep_conn conf 标志 → BEGIN_REQUEST 的 FCGI_KEEP_CONN 标志）并启用响应端连接池：干净完成（END_REQUEST）的连接被缓存、供下一请求复用而非关闭。**相对 nginx 的增强**：nginx 将跨请求缓存保留给声明 `keepalive N` 的上游组；单目标 `fastcgi_pass` 在其处每请求新开连接——anginx 将池化扩展到单目标 pass（镜像其代理池），故此指令实现真实复用。响应端空闲期间关闭的池连接经复用前存活探测捕获 |

### location 上下文

匹配（对照 ngx_http_core_find_location 算法）：

1. **精确** `location = /uri`——即刻胜出
2. **`^~` 最长前缀** `location ^~ /uri`——胜出且跳过正则（对照 noregex）
3. **正则** `location ~ pattern`（敏感）/ `~* pattern`（不敏感）——
   按声明序首个命中胜出
4. **前缀** `location /uri`——最长优先兜底

命名 location（`@name`）已实现（对照 ngx_http_named_location：
`error_page <code> @name` 与 `try_files ... @name` 内部重定向——保留
原 URI 换 loc_conf 静态服务；偏差：无 uri_changes 环保护）。正则
捕获变量已实现（`alias` 的 `$1..$9`——对照 ngx_http_sub_variables；
正则 location 下 alias 整体为展开结果）。其余变量形式不支持（§8）。修饰符支持空格与粘连两种形式（对照
ngx_http_core_location：`location = /x` 与 `location =/x` 等价；
`~`/`~*`/`^~` 同）。块内指令：

| 指令 | 说明 |
|---|---|
| `root` / `index` / `etag` / `autoindex` / `if_modified_since` | 同 server 级语义 |
| `alias` | 路径映射（前缀替换：location 前缀 → alias 目录） |
| `try_files` | `file... [=/uri\|=code]`：按序 stat（`$uri`/`$uri/` 变量），末位参数不 stat；全失 → fallback（内部 URI 或状态码；对照 try_files handler 循环） |
| `error_page` / `client_max_body_size` / `gzip*` / `sub_filter*` | 同 server 级语义 |
| `concat` | `on\|off`，缺省 off | 多文件合并交付（对照 ngx_http_concat_module；仅 location 级） |
| `concat_files` | `file...`（root 相对） | 参与合并的文件列表；任一缺失 → 404 |
| `concat_unique` | `on\|off`，缺省 **on** | on = 重复文件仅合并一次 |
| `concat_delimiter` | `string`，缺省 **空** | 文件间隔符 |
| `proxy_pass` + `proxy_*_timeout` | 同 server 级语义 |
| `fastcgi_pass` / `fastcgi_param` / `fastcgi_split_path_info` / `fastcgi_index` | 同 server 级语义 |

### error_page 语义（对照 ngx_http_error_page）

- `error_page 404 /404.html;` → 内部页（err_status 恒覆盖语义：响应
  状态 = 配置的目标码）
- `error_page 500 502 503 504 =503 /err.html;` → 状态覆盖
- `error_page 403 https://err.example/403;` → 外部重定向（302）
- `@name` 命名 location：已实现（对照 ngx_http_named_location——保留原 URI 换 loc_conf；目标自身出错回退内置页——递归防护）
- 递归防护（recursive_error_pages off 对照）；三级继承（http →
  server → location）

## 6. 进程模型与运维

对照 ngx_master_process_cycle / ngx_worker_process_cycle：

- **master**：绑定 listen（fd 由 worker 继承）、写 pid 文件、fork
  `worker_processes` 个 worker、信号主循环（阻塞 signalfd）。
- **worker**：独立 io_uring 事件循环；信号语义：`QUIT` 优雅停止、
  `TERM`/`INT` 即时终止、`USR1` 重开日志。
- **信号控制**：

| 信号 / `-s` | 行为 |
|---|---|
| `TERM` / `stop` | 快速停止：worker 即时退出，master 收尸后删 pid 文件退出。escalation 已实现（对照 ngx_master_process_cycle）：50ms 起步 setitimer 指数退避（SIGALRM 经 signalfd）重发 TERM，delay > 1000ms → SIGKILL 一次性兜底——挂死 worker 也能收掉 |
| `QUIT` / `quit` | 优雅停止：worker 停止接受、关闭空闲 keepalive 连接、在途请求排空后退出（对照 ngx_worker_process_cycle） |
| `HUP` / `reload` | 平滑重启：重读配置（失败保留旧 worker 并报错）→ fork 新一代 → 100ms → 旧代 QUIT；listen 地址逐 socket 复用（对照 ngx_init_cycle 的 listening 复用）：匹配地址继承 fd、新地址全新绑定、被移除地址在新一代 fork 前关闭；pid 路径变化创新删旧 |
| `USR1` / `reopen` | 重开日志：access/error log 按路径 close+open（轮转场景旧内容留存改名文件） |
| `USR2` | 二进制升级：fork+execv 新二进制（NGINX 环境继承 listen fd；`.oldbin` pid 让位——§8 偏差行） |
| `WINCH` | noaccept：master 广播 → worker 停止接受新连接、在途照常服务（对照 ngx_noaccepting；USR2→WINCH→HUP 升级让位语义） |

- **运行形态**：默认前台运行（容器/systemd 托管友好）；`-d` 提供
  daemon 模式（对照 ngx_daemon）。偏差：nginx 在 daemonize 前已绑定
  listen（bind 错误前台可见）——本项目 bind 在 daemon 进程内。
- **worker 异常退出**：非停止期的干净退出（exit 0）自动 respawn；
  非零退出/崩溃不重生（防崩溃循环——与 nginx RESPAWN 的差异记录）。

## 7. 协议功能范围

**HTTP/1.1**：keep-alive（HTTP/1.0 须显式 `Connection: keep-alive`，
对照 nginx）、pipelining（同段批量多请求——尾字节留存重喂，对照
ngx_http_keepalive_handler；CL 超出字节与 chunked 终止块后超出字节
均留存重喂）、请求体（Content-Length / chunked，client_max_body_size
413/400）、条件请求全组（If-Modified-Since / If-None-Match / If-Range /
If-Unmodified-Since → 304/412）、Last-Modified、ETag、Range 单区间
（206/416）、目录无尾斜杠 301、autoindex、alias、try_files、
error_page、gzip（AE q 值决策链）、sub_filter（响应体替换）、concat
（多文件合并）、access log（combined + 自定义 `log_format`，4k 缓冲 + 心跳 flush）、HEAD、
HTTP/0.9。

**反向代理**：**流式回传**（CL 透传 / chunked 增量解码重编码 /
UntilClose EOF 定界——ping-pong 分块直送；**全状态码**——≥300
同样流式，对照 copy 循环不看状态码、proxy_intercept_errors 缺省
off）、缓冲回退（无体状态 204/304/1xx / HTTP/0.9）、upstream 加权轮询 + keepalive 连接池、代理超时组
（504）、502 失败路径 + error_page、请求头过滤（hop-by-hop /
hide）、`$proxy_host` 语义（对照 proxy_create_request set_vars）。

**TLS**：rustls（ring 后端）TLS 1.2/1.3；io_uring 非阻塞握手；
ALPN（h2）。

**HTTP/2**：h2c prior-knowledge（`curl --http2-prior-knowledge`）+
TLS ALPN h2（`curl --http2`）；多路复用；自研 HPACK（静态表对照
ngx_http_v2_table.c；Huffman 解码复用 hpack crate）；SETTINGS 首帧、
PING 回显、WINDOW_UPDATE 消费回补、RST/GOAWAY 错误路径；
PRIORITY 优先级树排序（rank/rel_weight——对照 ngx_http_v2_
waiting_queue 比较键；nginx 1.27 无字节级带宽分配，排序即
vendor 全语义）与 `priority_limit` DoS 限速（PRIORITY 帧预算，
concurrent_streams 缺省 128，耗尽 → GOAWAY ENHANCE_YOUR_CALM
——对照 ngx_http_v2.c:250/1990/3099）；
**proxy_pass 已在 h2c 与 TLS-h2 实现**（scoped——§8 偏差行；
TLS-h2 与流任务共享 rustls 会话——对照 ssl 会话随连接模型）。

## 8. 已知偏差与限制

| 项 | 状态 | 说明 |
|---|---|---|
| 流式架构 | 大部分实现 | 静态文件 io_uring 异步读（+ `sendfile on` splice 零拷贝路径）+ proxy 流式回传（CL 透传 / chunked 增量解码重编码 / UntilClose EOF 定界→客户端 chunked）已实现；gzip 适用静态文件流式增量压缩（常量内存；Content-Length 清除 → `Transfer-Encoding: chunked` + `Content-Encoding: gzip`——对照 gzip filter 链；206 Range 响应不压缩——对照 vendor 状态集 {200,403,404}）；偏差：无体状态（204/304/1xx）与 0.9 缓冲转发；h2 物化全量——见 `docs/benchmarks/m9-report.md` |
| h2 × proxy | 已实现（scoped） | 独立 slab 流任务承载上游状态机（单活跃流 + 排队串行；单写者纪律：SETTINGS 先行通道 + busy 期帧延迟代刷；TLS-h2 响应帧经共享 rustls 会话由流任务加密）。上游 keepalive 池复用（命名组 `keepalive N`）与异步主机名解析（resolver 线程 + 缓存——对照 ngx_resolver；解析多地址间连接级失败切换——对照 round_robin naddrs 对等预算，受 `proxy_next_upstream` error 类门禁——对照 ngx_http_upstream_next，off 关闭切换）已实现。偏差：单活跃流（nginx 每流并发上游）；RST_STREAM 中止活跃流 |
| SNI 多证书 | 已实现 | 精确 > 通配（最长后缀/前缀优先——对照 ngx_hash_find_wc_head/wc_tail 链）> 正则 server_name > default 回退（对照 ngx_http_ssl_module）；解析器按监听器组构建（对照 ngx_http_ssl_servername 的 per-addr_conf 查找——跨监听器 SNI 回落本监听器默认证书）；**SNI server 偏好已实现**（监听器作用域）：连接所在监听器组内 SNI 命中的 server 成为该连接默认虚拟主机（Host 未命中请求回退此 server；未命中 → listener 默认） |
| close_notify 送达 | best-effort | 连接销毁前发 alert；非阻塞 fd EAGAIN/短写容忍（对照 nginx 亦不保证送达） |
| daemon 模式 | 已实现（-d） | 对照 ngx_daemon 双 fork/setsid/stdio 重定向；bind 错误在 daemon 内静默退出（偏差） |
| USR2 | 已实现（scoped） | 对照 ngx_exec_new_binary：pid 文件 .oldbin 让位 + listen fd 继承（不重绑）+ 新代自 fork worker；旧代 WINCH/QUIT 让位。偏差：单 listener、无 upgrade lock、execv 经 std Command::exec、argv[0] 不解析 PATH |
| QUIT 排空 | 已实现 | h2 空闲连接不单独回收（对照 v2 stream 级 idle 判定） |
| worker_connections | 已强制 | 缺省 1024（nginx 512/768/1024 随构建——偏差）；accept_mutex 不需要（共享 listen fd + 内核分发） |
| pipelining | 已实现 | CL 与 chunked 终止块后的超出字节均留存重喂（对照 keepalive handler） |
| location 匹配 | 精确/^~/正则/命名已实现 | 命名 location `@name`（error_page/try_files 内部重定向）与正则捕获变量（alias `$1..$9`）已实现；偏差：捕获变量仅 alias（proxy_pass 正则 URI 本禁）；多字符形式支持连续数字（`$10`）与花括号（`${1}`）——字母名变量（`${host}` 等）需变量解析层，暂不支持 |
| server_name 路由 | 已实现 | 精确/通配/正则/默认全语义（对照 ngx_hash_find_combined 序），含 `default_server` 标志（标志 server 优先于声明序缺省；重复 → EMERG）与通配最长后缀/前缀优先（对照 wc_head/wc_tail 链）；匹配限定于接受监听的 server 组 + Host/`:authority` 去端口（对照 ngx_http_validate_host）；TLS SNI server 偏好已实现（监听器作用域）；偏差：跨 server 正则全局声明序（本项目按 server 序展平） |
| upstream weight | 已调度 | 加权轮询（rr_pick 忠实移植 ngx_http_upstream_get_round_robin_peer；等权 = 严格交替）；偏差：least_conn/hash 等其它算法未实现 |
| upstream 死连接重试 | 已实现 | 对照 ngx_http_upstream_test_next/next：响应头未达前的 error/timeout → 换下一对等（组内轮询推进）或同主机重连（陈旧 keepalive 静默重试——cached → tries 递增）；POST/LOCK/PATCH 全发后不重试（除非 `non_idempotent`）。`proxy_next_upstream`/`_tries`/`_timeout` 指令组已实现（FT 位标志；状态码类在响应未送客户端前重试）；健康标记已实现（`max_fails`/`fail_timeout` 窗口剔除 + 自动恢复、`down` 标志、全不可用 → 502；单服务器组不计失败——对照 nginx single 分支）。偏差：无 `backup` 角色；h2 流任务不参与健康标记；存在不可用对等时按简单取模轮转（加权状态不参与） |
| proxy_pass URI 构造 | 已实现（有偏差） | 变量模板：求值 URI 原样使用——不追加 location 尾段（对照 ngx_http_proxy_create_request 变量分支）；URI 含 `?` 时丢弃原始请求 args（proxy_pass 文档语义）。偏差：变量模板不含 `?` 时 nginx 原样丢弃原始 args，anginx 仍透传（有意保留） |
| DNS | 异步解析 + TTL 缓存 + 多地址轮询 | 对照 ngx_resolver 简化：后台解析线程 + 心跳轮询收集（通知延迟 ≤100ms——偏差）；**`resolver`/`resolver_timeout` 指令已实现**（UDP A/AAAA 查询，响应记录 TTL + `valid=` 覆盖驱动缓存；缺省 TTL 30s）；**TTL 缓存 + 多地址轮询 + 地址级失败切换**（对照 round_robin naddrs 对等预算——connect 失败重试轮至下一地址）；偏差：执行采用 http(main) 级 resolver 列表（nginx per-conf 创建实例）；未配置 resolver → 系统解析器兜底（nginx 报错）；无 TCP 回退/负缓存/重发队列；h2 流任务经同一 resolver 线程 + 缓存解析（DnsJob 等待者） |
| h2 流控 | 已实现（连接级+流级） | 发送侧 DATA 受 min(连接窗, 流窗) 约束（超窗挂起，WINDOW_UPDATE 续发）；接收侧守窗强制：连接超窗 → CONNECTION_FLOW_CONTROL_ERROR + GOAWAY、流超窗 → RST_STREAM(FLOW_CONTROL_ERROR)（连接继续）；INITIAL_WINDOW_SIZE 设置生效（新流初值 + 开放流增量调整）；`priority_limit` DoS 限速已实现（§7）。偏差：MAX_FRAME_SIZE 按 16384 切块；PRIORITY 为 scoped 调度——串行等待队列按依赖满足 + rank/rel_weight 排序（对照 ngx_http_v2_waiting_queue 比较键），而 nginx 另按 rank/rel_weight 排序输出帧队列（ngx_http_v2.h queue_frame）；剩余项 = 并发帧权重调度（两侧均无字节级带宽分配——nginx 1.27） |
| 错误日志 reload/USR1 | 已实现 | reload 重应用 error_log 指令（对照 ngx_init_cycle：多条指令 → 多路输出 sink、逐路级别过滤；同路径保留 writer / 路径变化切换——`log::reconfigure_sinks`；打开失败保留旧输出集）；USR1 master 自身 error_log 亦按路径重开（对照 ngx_reopen_logs）；worker fork 继承。偏差：无 `memory`/`syslog` 目标；级别缺省 notice |
| TLS 证书加载失败 | 宽容回退明文 | nginx 为配置期报错 |
| PQ 加密套件 | 无 | ring 后端（aws-lc 需 cmake，未引入） |
| keepalive_timeout | 已实现 | 空闲超时关闭已执行（对照 ngx_http_keepalive 的 idle 定时器；io_uring Timeout SQE + shutdown 发 FIN）。三级继承（location→server→http，缺省 75s 对照 nginx）。偏差：空闲定时器时长按 accept 时 listener 默认 server 取值（Host 路由的 server/location 级覆盖不参与定时器）；h2 连接不适用（多路复用空闲语义不同）。`0` 值禁用 keepalive（Connection: close、不复用——按请求以完整 server/location 解析强制） |
| 模块自定义 conf | `module_kv` 扩展槽 | nginx `void*` conf 槽的过渡替代（`docs/modules.md` D2） |
| sub_filter | 已实现（scoped） | 对照 ngx_http_sub_filter_module：types/once/声明序逐对替换、HEAD 不替换（header_only）、Content-Type 媒体段匹配；替换激活时清除 Content-Length / Last-Modified / ETag（对照 ngx_http_sub_header_filter——变长改写不得遗留陈旧框架/验证头）。流式交互（会话 45 修复）：流式中继（fastcgi h1/h2、代理）绕过响应过滤链，其资格判定检查 sub_filter 适用性（gzip 门先例——GET + 生效替换非空 + content-type 匹配），激活替换时改走缓冲路径；nginx 以有状态 sub body filter（`ctx->in` 累积 + busy 尾）对流式 body 亦替换——anginx 缓冲回落为设计选择。偏差：流式文件响应物化全量再替换（同步读——nginx 为输出过滤链全缓冲）；替换串不递归重扫（与 nginx 一致）；变量替换（`sub_filter $var`）不支持 |
| concat | 已实现（scoped） | 对照 ngx_http_concat_module：concat_files 列表合并交付（root 相对拼接）、unique 去重、delimiter 间隔、缺失文件 404。偏差：物化合并（同步读拼接单 body——nginx 为子请求链流式合并）；指令仅 location 级（nginx 的 unique/delimiter 允许 http/server）；Content-Type 取首文件、Last-Modified 取最新 mtime、无 ETag；子请求语义（gzip 各文件独立压缩等）不参与 |
| FastCGI 中继 | 已实现（scoped） | 对照 ngx_http_fastcgi_module：BEGIN_REQUEST/PARAMS/STDIN 请求组装（32KiB STDIN 分块、8 字节记录帧、NV 长度编码 + padding）、响应记录扫描器（STDOUT/STDERR/END_REQUEST）、状态推断（状态行 → `Status:` 头 → Location→302 → 200——`Status` 头两路径均对客户端隐藏，对照 ngx_http_fastcgi_hide_headers）、STDERR → 错误日志（"FastCGI sent in stderr"）、split_path_info（对照 ngx_http_fastcgi_split）、fastcgi_index（脚本尾 '/' 追加——对照 vendor `$fastcgi_script_name` 变量的尾斜杠分支）。**流式中继会话 43 落地**（余留 C1——设计 + 实现记录：[`fastcgi-streaming.zh.md`](fastcgi-streaming.zh.md)）：合格响应增量中继（头部增量解析——可选状态行 / php-fpm `Status:` 头形态延迟推断；body 随 STDOUT 记录到达即转发；END_REQUEST 记录终止——until-close 形态 body 以 END_REQUEST 定界而非 socket EOF；框架完成的 body 无需等待迟到的 END_REQUEST 即 finalize）。缓冲回落保留：gzip 适用响应（中继绕过压缩过滤链——`fastcgi_gzip_applies` 门）、无 body 框架（HEAD/204/304）、HTTP/0.9、整响应单批到达。流式重 framed（偏差）：未知长度 body 到客户端为 chunked（推送 `Transfer-Encoding: chunked`——缓冲路径给 Content-Length）；应用的 `Transfer-Encoding` 不过滤器（单一规范框架头）；头部名小写化转发（流式解析器产物——RFC 7230 大小写不敏感；缓冲路径保留 responder 原 casing）；应用的框架/逐跳头（`X-Accel-*`/`Connection` 等）流式路径隐藏（共享响应过滤器）、缓冲路径透传（nginx 两者均隐藏——对照 ngx_http_fastcgi_hide_headers）。**h2 客户端支持会话 44 落地**（FastCGI v1 的最后余留项——设计 + 实现记录：[`h2-fastcgi.zh.md`](h2-fastcgi.zh.md)）：h2 流任务携带 fastcgi 后端（与代理后端共享的后端无关 h2 线级管线——窗口门控、停泊/唤醒、TLS、单一优先队列），中继镜像 HTTP/1 流式路径（同一合格性门；END_REQUEST 键控终止 + 安全阀；`HeadParser` 推断含 php-fpm `Status:` 形态），缓冲回落 assemble + 过滤链并经同一门控漏斗发射；h2 线级头部规则：连接相关五件套移除、名称小写化、`Content-Length` 仅 Length 框架携带（TE 从不——nginx 的 chunked 过滤器在 h2 下亦从不运行）；`fastcgi_keep_conn` 回池在 h2 完成处亦生效（干净 END_REQUEST 门）。偏差（h2 路径）：应用的框架/逐跳头（`X-Accel-*`/`Connection` 等）在 h2 两路径均隐藏（nginx 对齐——h1 缓冲路径透传）；流式头部名小写化转发（RFC 7540 线级要求小写）。其余 v1 范围偏差：单活动流 + 队列（h2 全局偏差）；无重试（v1 fastcgi 范围）。会话 41–44 已落地：`fastcgi_index`、`fastcgi_*_timeout` 指令、变量 `fastcgi_param` 值、unix socket 目标（`fastcgi_pass unix:/path`）、`fastcgi_keep_conn` + 响应端连接池（单目标复用——相对 nginx 的增强，nginx 将缓存保留给上游组；空闲期间关闭的池连接经存活探测捕获；流式 finalize 亦回池——干净 END_REQUEST 门）、流式中继与 h2 客户端支持 |

## 9. 测试与基准

```bash
cargo test --workspace         # Linux 全量测试（当前基线 803）
scripts/ci.sh                  # 本地 CI 流水线：fetch → fmt（并行）→
                               # test → clippy -D warnings → release →
                               # 打包 ∥ 冒烟（--skip-package 跳过打包）
ROUNDS=3 bash scripts/bench-m9.sh  # 多轮取中位 + 顺序对冲（轮数可调）
bash scripts/bench-m9.sh       # 基准（Linux；nginx 对比报告见
                               # docs/benchmarks/m9-report.md）
cargo llvm-cov --workspace     # 覆盖率（cargo-llvm-cov）
```

测试体系（单元 / 集成 e2e / 模糊测试）与覆盖率工作流详见
[development.md](development.zh.md) 测试章节；各功能特性的可用示例见
[examples.md](examples.zh.md)。

测试须在 Linux 内全量运行；非 Linux 平台可跑平台无关子集
（`cargo test -p ngx-core -p ngx-conf -p ngx-http -p ngx-main`——
io_uring/fork 相关模块有 cfg 门禁自动跳过）。