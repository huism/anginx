# anginx vs nginx 可视化压测（example/bench）

> 🌐 **English**（默认）: [README](README.md) | 中文

自包含的压测仪表盘组件：浏览器内调节压测参数、实时观看压测过程、
以图形化结果对比 anginx 与 nginx（RPS / 时延 / 比值徽章 / 悬停
tooltip 的明细表）。方法学对齐 `scripts/bench-m9.sh`（足量预热、
CPU 钉核、合理性重试、测量间冷却、多轮中位数 + CV%）。仅 Python
标准库——无依赖、无 CDN。

## 快速开始

前提：

- **Linux**（io_uring）+ release 构建：`cargo build --release`
  （`target/release/anginx`）
- 对比侧 nginx 1.27.4 二进制（可选）：`vendor/nginx-1.27.4/objs/nginx`
  （经 `scripts/fetch-nginx.sh` 获取；缺失时组件降级为仅 anginx
  绝对值）
- ab（apache2-utils）在 PATH，或 `AB=/path/to/ab`——无 root 解包
  经 `LD_LIBRARY_PATH` 可用（`/tmp/ab-local` 下自动探测）
- taskset 可选（CPU 钉核；不可用或核数 <8 时跳过并注记）

```bash
python3 example/bench/serve.py          # 仪表盘：http://127.0.0.1:18090/bench/
python3 example/bench/serve.py 19090    # 自定义端口
```

打开打印的地址，勾选场景、调节参数、点**开始压测**。过程面板实时
显示阶段/步骤；图表与表格随轮次完成渐进渲染。进行中的压测可随时
**中止压测**（`POST /api/abort`——ab 子进程立即被杀，部分结果保留，
阶段转 `aborted`）。Ctrl-C（或 SIGTERM）全停——被测服务器自动清理。

## 与演示站集成

`example/deploy.sh` 随演示后端一并启动控制面（尽力而为——启动失败
仅告警）。演示站（anginx :18080）随后直接托管仪表盘：`www/bench/`
是演示 root 下的静态内容，API 经前缀替换代理（`location /bench/api/`
→ `http://127.0.0.1:18090/api/`，对照 `/v1/` 演示）：

- 集成模式：**http://127.0.0.1:18080/bench/**
- 独立模式：**http://127.0.0.1:18090/bench/**（控制面同时托管页面
  与 API）

仪表盘 JS 的全部 API 调用为相对路径（`api/…` 相对页面 URL
`/bench/…` 解析），同一页面两种挂载通用、零注入。`example/stop.sh`
同时停止控制面（及其仍存活的被测服务器）。

## 参数

| 控件 | 含义 | 默认 |
|---|---|---|
| 场景 | 静态小文件（无 keep-alive）/ 静态小文件（keep-alive）/ 静态大文件 1 MiB / 代理小文件（经 origin） | 前两个 |
| 并发 `-c` | ab 并发数 | 50 |
| 请求数 `-n` | 每次计量运行请求数 | 20000 |
| 轮数 | 计量轮数——跨轮取中位数 + CV% | 1 |
| 预热 | 首轮前足量预热负载 | 开 |
| CPU 钉核 | taskset 钉核（自动规划：server 0-3 / origin 4-7 / ab 8-11） | 开 |

参数跨页面刷新持久（localStorage）。

## 架构

- **控制面**：`serve.py`——Python 标准库 `ThreadingHTTPServer`
  （127.0.0.1:18090）；托管仪表盘（`www/`）、运行 API，编排引擎
  （后台线程，同时仅一次运行）。
- **被测服务器**（生成配置 + 测试资产位于 `run/`，已 gitignore）：
  nginx-test `:18091`、anginx-test `:18092`（均 `worker_processes 4`、
  同静态 root）；静态 origin `:18093`（nginx）支撑代理场景。双侧
  被测同钉核方案；负载器独享一组核。
- **负载器**：ab——同一二进制驱动双侧（公平对比；CLI harness 另支持
  `GEN=wrk` keep-alive 原生交叉验证——发行版官方 wrk 包；仪表盘仍用
  ab，对照 `scripts/bench-m9.sh`）。
- **结果**：运行中实时渐进中位数；最终中位数 + 比值 + 逐轮样本持久
  至 `run/results.json`（页面刷新/服务重启后恢复）。

## 方法学注记

- 对齐 `scripts/bench-m9.sh`：预热、测量间冷却、畸形轮次合理性
  重试（WSL2 时钟回拨可产生负值 ab 指标）、多轮中位数 + CV% 漂移
  指标。
- **短运行噪声大**：演示级请求数（如 `-n 3000`）被建连瞬态主导——
  比值轮间可摆动 ±10pp。稳定读数请加大 `-n`（100000+）与轮数
  （≥3），对照基准报告可复现性章节（`docs/benchmarks/m9-report.zh.md`
  会话 22 节）。
- 钉核关系跨机器稳定性（自动规划需 ≥8 核；不足时跳过并注记）。

## API（供脚本化）

| 端点 | 用途 |
|---|---|
| `GET /api/status` | 二进制可用性、钉核方案、忙碌标志、场景列表 |
| `POST /api/run` | 启动压测 `{scenarios, concurrency, requests, rounds, warmup, pin}`（运行中 → 409） |
| `GET /api/progress` | 实时阶段 / 步骤 / 已用时 |
| `GET /api/results` | 最近或进行中结果（逐轮、中位数、比值、注记） |
| `POST /api/stop` | 停被测服务器（结果保留） |
| `POST /api/abort` | 中止进行中的压测（杀 ab 子进程，保留部分结果） |

## 清理

Ctrl-C（或 SIGTERM）终止被测服务器；**停止被测服务器**按钮效果
相同但控制面不退。`example/stop.sh`（演示站部署）同时停止控制面。
全部运行产物位于 `run/`（已 gitignore）：生成的配置、测试资产
（hello.txt / big.bin）、pid/日志、`results.json`。