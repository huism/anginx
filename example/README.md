# iouring-nginx 演示站（example）

一个覆盖 iouring-nginx 现有功能特性的示例网站 + API 服务，附一键部署、
功能测试与停止脚本。适合新手快速感知特性，也回归验证端到端行为。

## 快速开始（一键）

前提：macOS 宿主机 + colima（io_uring 仅 Linux，构建/运行都在
colima VM 内；colima 已把 VM 端口转发到宿主机 localhost）。

```bash
example/deploy.sh    # 一键：构建 → 证书/大文件 → 启动后端 → 启动服务 → 自检
example/test.sh      # 功能测试套件（53 项断言）
example/stop.sh      # 停止
```

部署完成后浏览器直接访问：**http://127.0.0.1:18080/**

## 目录结构

```
example/
├── deploy.sh          一键部署（宿主机执行，内部经 colima ssh 进 VM）
├── stop.sh            停止（TERM → 兜底 KILL；幂等）
├── test.sh            功能测试套件（curl 断言，A–H 八组）
├── conf/nginx.conf    演示配置（逐条注释对应特性）
├── backend/api.py     演示后端 API（Python 标准库，无依赖）
├── www/               静态站点（首页/样式/脚本/错误页/目录/头像）
├── run/               运行时产物（pid/日志；gitignored）
└── certs/             自签证书（deploy.sh 生成；gitignored）
```

## 功能地图（特性 → 体验方式）

| 特性 | 体验方式 | 预期 |
|---|---|---|
| 静态服务 / index | `curl http://127.0.0.1:18080/` | 200 + 首页 HTML |
| ETag / 条件请求 | `curl -i http://127.0.0.1:18080/css/style.css` 取 ETag 后 `curl -i -H 'If-None-Match: <etag>' …` | 304 |
| If-Modified-Since | `curl -i -H 'If-Modified-Since: Wed, 01 Jan 2050 00:00:00 GMT' …/css/style.css` | 304 |
| Range 单区间 | `curl -i -H 'Range: bytes=0-99' http://127.0.0.1:18080/downloads/large.bin` | 206 + `Content-Range: bytes 0-99/1048576` |
| 多区间 multipart | `curl -i -H 'Range: bytes=0-99,200-299' …/large.bin` | 206 + `multipart/byteranges`（每段带 Content-Range） |
| Range 越界 | `curl -i -H 'Range: bytes=99999999-' …/large.bin` | 416 + `Content-Range: bytes */1048576` |
| 大文件下载 | 浏览器打开 `/downloads/large.bin`（1 MiB，io_uring 异步分块读） | 完整下载 |
| autoindex | http://127.0.0.1:18080/files/ | 目录列表 |
| 目录跳转 | `curl -i http://127.0.0.1:18080/files` | 301 → `/files/` |
| gzip + Vary | `curl -s -D - -o /dev/null -H 'Accept-Encoding: gzip' …/css/style.css` | `Content-Encoding: gzip` + `Vary: Accept-Encoding` |
| gzip_min_length | 同上请求 `/tiny.txt`（17 字节） | 不压缩 |
| try_files | http://127.0.0.1:18080/probe/任意路径 | fallback 到 index.html |
| 正则 + alias 捕获 | http://127.0.0.1:18080/avatar/1 、`/avatar/2` | `www/img/avatar$1.svg` 展开 |
| error_page 404 | http://127.0.0.1:18080/不存在 | 自定义 404 页（状态仍 404） |
| 反向代理 | http://127.0.0.1:18080/api/echo | 后端 JSON 回显（proxy_pass → upstream） |
| 前缀替换 | `curl http://127.0.0.1:18080/v1/echo` | 后端收到 `/api/echo` |
| chunked 请求体 | `curl -H 'Transfer-Encoding: chunked' -d data …/api/echo` | 解码回显 |
| upstream keepalive 池 | 连续两次 `curl …/api/echo` 后看 `…/api/stats` | connections 不增长（连接复用） |
| 代理超时 504 | `curl -i http://127.0.0.1:18080/slow/x`（读超时 1s，后端睡 3s） | 504 |
| client_max_body_size | `curl -i -X POST --data-binary @大文件 …/upload/x`（>64k） | 413 |
| chunked 响应 | http://127.0.0.1:18080/api/chunked | 5×1KiB 流式分块 |
| 上游状态透传 | `curl -i …/api/status/418` | 418 原样透传（≥300 流式回传） |
| server_name 路由 | `curl -H 'Host: alt.local' http://127.0.0.1:18080/` | alternate 站点（同 socket 多 server） |
| 多 listener | http://127.0.0.1:18081/ | 第二端口站点 |
| HTTP/2 (h2c) | `curl -s --http2-prior-knowledge -o /dev/null -w '%{http_version}\n' http://127.0.0.1:18080/` | `2` |
| h2 下代理 | `curl -s --http2-prior-knowledge http://127.0.0.1:18080/api/echo` | JSON 回显 |
| TLS + ALPN h2 | `curl -sk --http2 -o /dev/null -w '%{http_version}\n' https://127.0.0.1:18443/` | `2`（自签证书需 `-k`） |
| keep-alive 复用 | test.sh G 组（单连接双请求） | 两次完整响应 |
| keepalive_timeout | http://127.0.0.1:18085/ 空闲 2s 后 | 服务端关闭连接 |
| 并发访问 | test.sh：50 并发静态 + 30 并发代理 | 全 200 |
| access_log | `cat example/run/access.log` | combined 格式请求行 |
| USR1 日志轮转 | `mv run/access.log run/access.log.old && kill -USR1 $(cat run/nginx.pid)` | 新日志文件重建 |
| HUP reload | `kill -HUP $(cat run/nginx.pid)` 后再请求 | 服务照常（error.log 见 reconfiguring） |
| 优雅停止 | `example/stop.sh` | TERM → worker 退出 → master 删 pid |

## 端口一览

| 端口 | 用途 |
|---|---|
| 18080 | 主站（HTTP + h2c；Host: alt.local → alternate 站点） |
| 18081 | 第二 listener（多端口监听演示） |
| 18082 | 后端 API（python3，仅 VM 内 127.0.0.1） |
| 18085 | keepalive_timeout 2s 演示 |
| 18443 | TLS（自签证书；ALPN 协商 h2） |

## 已知偏差（演示中可能观察到）

- TLS-h2 下 `proxy_pass` → 501（scoped 限制，见 docs/user-guide.md §8）
- gzip 对 HEAD 请求不压缩（无 body——对照 nginx 语义，非缺陷）
- 上游 dead-connection 重试、pipelining、USR2 升级等底层特性由
  仓库测试覆盖（`cargo test`），不在本演示的 curl 断言范围内

## 故障排查

- `deploy.sh` 报端口未就绪：查看 `example/run/error.log` 与
  `example/run/backend.log`
- colima 未运行：`deploy.sh` 会自动 `colima start --runtime none`
  （首次较慢）；详见 docs/development.md
- 证书浏览器告警：自签证书，确认继续访问即可