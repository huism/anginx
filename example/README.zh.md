# anginx 演示站（example）

> 🌐 **English** (default): [README](README.md) | 中文

一个覆盖 anginx 现有功能特性的示例网站 + API 服务，附一键部署、
功能测试与停止脚本。适合新手快速感知特性，也回归验证端到端行为。

## 快速开始（一键）

前提：**Linux**（io_uring 仅 Linux；需 Rust 工具链 + python3 +
curl/openssl，见 `docs/development.md`）。

```bash
example/deploy.sh    # 一键：构建 → 证书/大文件 → 启动后端 → 启动服务 → 自检
example/test.sh      # 功能测试套件（100+ 项断言）
example/stop.sh      # 停止
```

部署完成后浏览器直接访问：**http://127.0.0.1:18080/**

独立的可视化压测组件（仪表盘 + 控制面，anginx vs nginx）位于
[`example/bench/`](bench/README.zh.md)——与演示站部署相互独立。

## 目录结构

```
example/
├── deploy.sh          一键部署（Linux 直接执行）
├── stop.sh            停止（TERM → 兜底 KILL；幂等）
├── test.sh            功能测试套件（curl 断言，A–J 十组）
├── conf/nginx.conf    演示配置（逐条注释对应特性）
├── backend/api.py     演示后端 API（Python 标准库，无依赖）
├── www/               静态站点（首页/样式/脚本/错误页/目录/头像）
├── bench/             可视化压测组件（仪表盘 + 控制面；见 bench/README.zh.md）
├── run/               运行时产物（pid/日志；gitignored）
└── certs/             自签证书（deploy.sh 生成；gitignored）
```

## 功能地图（特性 → 体验方式）

| 特性 | 体验方式 | 预期 |
|---|---|---|
| 静态服务 / index | `curl http://127.0.0.1:18080/` | 200 + 首页 HTML |
| ETag / 条件请求 | `curl -i http://127.0.0.1:18080/css/style.css` 取 ETag 后 `curl -i -H 'If-None-Match: <etag>' …` | 304 |
| If-Modified-Since | `curl -i -H "If-Modified-Since: <Last-Modified 值>" …/css/style.css`（exact 语义：与 mtime 相等 → 304；未来日期 → 200） | 304 |
| Range 单区间 | `curl -i -H 'Range: bytes=0-99' http://127.0.0.1:18080/downloads/large.bin` | 206 + `Content-Range: bytes 0-99/1048576` |
| 多区间 multipart | `curl -i -H 'Range: bytes=0-99,200-299' …/large.bin` | 206 + `multipart/byteranges`（每段带 Content-Range） |
| Range 越界 | `curl -i -H 'Range: bytes=99999999-' …/large.bin` | 416 + `Content-Range: bytes */1048576` |
| max_ranges | `curl -i -H 'Range: bytes=0-99,200-299' …/dl1/large.bin`（`max_ranges 1` location） | 多区间超限 → 完整 200；单区间仍 206 |
| 大文件下载（sendfile） | 浏览器打开 `/downloads/large.bin`（1 MiB；`sendfile on` → io_uring splice 零拷贝路径） | 完整下载，sha256 一致（test.sh B 组） |
| autoindex | http://127.0.0.1:18080/files/ | 目录列表 |
| 目录跳转 | `curl -i http://127.0.0.1:18080/files` | 301 → `/files/` |
| gzip + Vary | `curl -s -D - -o /dev/null -H 'Accept-Encoding: gzip' …/css/style.css` | `Content-Encoding: gzip` + `Vary: Accept-Encoding` |
| gzip_min_length | 同上请求 `/tiny.txt`（17 字节） | 不压缩 |
| try_files | http://127.0.0.1:18080/probe/任意路径 | fallback 到 index.html |
| 正则 + alias 捕获 | http://127.0.0.1:18080/avatar/1 、`/avatar/2` | `www/img/avatar$1.svg` 展开 |
| error_page 404 | http://127.0.0.1:18080/不存在 | 自定义 404 页（状态仍 404） |
| sub_filter | http://127.0.0.1:18080/sub-demo.html | `</body>` 被替换为演示标记（字面匹配、`once on`） |
| concat | http://127.0.0.1:18080/concat/ | `files/a.txt` + `files/b.txt` 以分隔符合并 |
| 反向代理 | http://127.0.0.1:18080/api/echo | 后端 JSON 回显（proxy_pass → upstream） |
| 前缀替换 | `curl http://127.0.0.1:18080/v1/echo` | 后端收到 `/api/echo` |
| proxy_pass 变量 URI | `curl http://127.0.0.1:18080/var-uri/x` | 模板 `…?u=$uri&tag=demo` 服务端求值 |
| proxy_next_upstream | `curl -i …/retry-demo/status/502` | `http_502` 重试策略（单服务器组 → 透传 502） |
| chunked 请求体 | `curl -H 'Transfer-Encoding: chunked' -d data …/api/echo` | 解码回显 |
| upstream keepalive 池 | 连续两次 `curl …/api/echo` 后看 `…/api/stats` | connections 不增长（连接复用） |
| 代理超时 → error_page | `curl -i http://127.0.0.1:18080/slow/x`（读超时 1s，后端睡 3s） | 500 + 自定义 /50x.html（合成 504 被 `error_page 500 502 503 504 =500` 拦截） |
| client_max_body_size | `curl -i -X POST --data-binary @大文件 …/upload/x`（>64k） | 413 |
| chunked 响应 | http://127.0.0.1:18080/api/chunked | 5×1KiB 流式分块 |
| 上游状态透传 | `curl -i …/api/status/418` | 418 原样透传（≥300 流式回传） |
| API 数据量中继 | `curl …/api/data?bytes=1048576`（确定性载荷；J 组在 h1 / h2c / TLS-h2 下比对 sha256，另有 256KiB chunked 流式变体） | 各协议下字节级一致中继 |
| 大请求体 | `curl -X POST --data-binary @1MiB文件 …/api/echo`（h1 Content-Length / h1 chunked / h2c DATA） | `body_len: 1048576` 完整（test.sh J 组） |
| client_max_body_size 边界 | 恰 64k POST → 200；64k+1 → 413（严格大于语义） | 边界精确（test.sh J 组） |
| h2 多路复用 | 单条 curl 命令 8 个 URL（curl 将其复用为单 h2 连接上的并发流） | 全 200（test.sh J 组） |
| 并发大文件下载 | 4 路并发拉取 1MiB `/downloads/large.bin`（sendfile/splice 并行路径） | sha256 全部一致（test.sh J 组） |
| server_name 路由 | `curl -H 'Host: alt.local' http://127.0.0.1:18080/` | alternate 站点（同 socket 多 server） |
| 多 listener | http://127.0.0.1:18081/ | 第二端口站点 |
| HTTP/2 (h2c) | `curl -s --http2-prior-knowledge -o /dev/null -w '%{http_version}\n' http://127.0.0.1:18080/` | `2` |
| h2 下代理 | `curl -s --http2-prior-knowledge http://127.0.0.1:18080/api/echo` | JSON 回显 |
| TLS + ALPN h2 | `curl -sk --http2 -o /dev/null -w '%{http_version}\n' https://127.0.0.1:18443/` | `2`（自签证书需 `-k`） |
| TLS-h2 下代理 | `curl -sk --http2 https://127.0.0.1:18443/api/echo` | JSON 回显（共享 TLS 会话，流侧代写加密响应帧） |
| keep-alive 复用 | test.sh G 组（单连接双请求） | 两次完整响应 |
| keepalive_timeout | http://127.0.0.1:18085/ 空闲 2s 后 | 服务端关闭连接 |
| 并发访问 | test.sh：50 并发静态 + 30 并发代理 | 全 200 |
| access_log / log_format | `cat example/run/access.log` | 自定义 `demo` 格式：`$remote_addr [$time_iso8601] "$request" $status …` |
| USR1 日志轮转 | `mv run/access.log run/access.log.old && kill -USR1 $(cat run/nginx.pid)` | 新日志文件重建 |
| HUP reload | `kill -HUP $(cat run/nginx.pid)` 后再请求 | 服务照常（error.log 见 reconfiguring） |
| 优雅停止 | `example/stop.sh` | TERM → worker 退出 → master 删 pid |
| 可视化压测 | http://127.0.0.1:18080/bench/ | 仪表盘——调参/实时过程/anginx vs nginx 图形对比（控制面 :18090 由 deploy.sh 启动；API 经 `/bench/api/` 代理） |

## 端口一览

| 端口 | 用途 |
|---|---|
| 18080 | 主站（HTTP + h2c；Host: alt.local → alternate 站点） |
| 18081 | 第二 listener（多端口监听演示） |
| 18082 | 后端 API（python3，仅本机 127.0.0.1） |
| 18085 | keepalive_timeout 2s 演示 |
| 18090 | 压测控制面（python3，仅本机；仪表盘亦可独立经 `/bench/` 访问） |
| 18443 | TLS（自签证书；ALPN 协商 h2） |

## 已知偏差（演示中可能观察到）

- gzip 对 HEAD 请求不压缩（无 body——对照 nginx 语义，非缺陷）
- 上游 dead-connection 重试、pipelining、USR2 升级等底层特性由
  仓库测试覆盖（`cargo test`），不在本演示的 curl 断言范围内

## 故障排查

- `deploy.sh` 报端口未就绪：查看 `example/run/error.log` 与
  `example/run/backend.log`
- 非 Linux 平台：`deploy.sh` 直接拒绝（io_uring 门禁）
- 证书浏览器告警：自签证书，确认继续访问即可