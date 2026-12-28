# M9 基准测试报告：anginx vs nginx 1.27.4

> 🌐 **English** (default): [m9-report](m9-report.zh.md) | 中文

> 日期：2026-12-27（会话 4 续）
> 脚本：`scripts/bench-m9.sh`（Linux 运行，可复现）
> 工具：ab 2.3（apache2-utils）——wrk/wrk2 路线因"构建外部克隆仓库"
> 被安全策略阻止，改用 Ubuntu 官方仓库 ab；两侧同一压测器，对比公平。

## 环境

| 项 | 值 |
|---|---|
| 宿主机 | macOS（Darwin 25.6），Linux 环境：4 CPU / 4GB / aarch64 |
| Linux 内核 | Ubuntu 24.04，6.8.0（io_uring 完整支持） |
| 被测 A | nginx 1.27.4（vendor 源码，`./configure` 默认模块，gcc -O，epoll） |
| 被测 B | anginx（rustc 1.101.0，`--release` opt-level 3 + LTO，io_uring） |
| 压测器 | ab 2.3（单线程，回环 127.0.0.1） |
| worker | 两侧均 `worker_processes 4`（nginx 显式配置；被测 M8 指令） |

拓扑：origin（nginx 静态源站 :8081）← 两被测服务器 `/p/` 代理至
origin；被测 nginx :8082、被测 anginx :8083（同 root 静态资源）。

## 结果（单次运行；全部 0 失败请求）

| 场景 | 参数 | nginx RPS | ours RPS | 比值 | nginx 时延(ms) | ours 时延(ms) | nginx 吞吐 | ours 吞吐 |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| A 静态小文件（12B），无 keep-alive | -n 50000 -c 50 | 48,098 | 47,270 | **98.3%** | 1.040 | 1.058 | 11.4 MB/s | 10.6 MB/s |
| B 静态小文件，keep-alive | -k -n 50000 -c 50 | 325,508 | 280,225 | **86.1%** | 0.154 | 0.178 | 78.8 MB/s | 64.0 MB/s |
| C 静态大文件（1MB） | -n 2000 -c 20 | 5,988 | 5,022 | **83.9%** | 3.340 | 3.982 | 6.13 GB/s | 5.14 GB/s |
| D 代理小文件（→origin），keep-alive | -k -n 20000 -c 50 | 79,850 | 76,240 | **95.5%** | 0.626 | 0.656 | 19.3 MB/s | 18.9 MB/s |

原始 ab 输出：`/tmp/bench-m9/results/`（脚本执行后保留）。

## 分析

- **A（98.3%）**：连接建立/拆除密集路径基本打平——accept 链式注册 +
  单请求解析 + 短连接关闭开销与 nginx epoll 路径同量级。
- **B（86.1%）**：热连接每请求开销差 ~14%。候选因素：io_uring 每操作
  提交/收割的 SQE/CQE 往返 vs nginx 常驻 epoll 事件表；响应构造的
  Vec 缓冲拷贝 vs nginx 池缓冲 + 输出过滤器链；Rust 解析器与 C 状态
  机的常数差。未做 perf 剖析（留后续）。
- **C（83.9%）**：1MB 静态文件——nginx sendfile 零拷贝 vs 本实现
  同步 `fs::read` 全量读入 + 用户态拷贝（且大读阻塞事件循环）。
  改进方向即 M5 移入的流式三件套（io_uring 异步分片读/写或
  splice/sendfile 等价路径）。
- **D（95.5%）**：缓冲代理路径接近——上游连接池复用 + 缓冲转发的
  开销结构与 nginx 一致；nginx 流式回传优势未体现（小响应单包）。

## 局限

1. ab 单线程压测器：B 场景 325k RPS 已接近压测器自身上限，比值
   可能低估双侧真实能力差（同受限时比值仍有效）。
2. 单次运行，无方差分析；顺序执行（先 nginx 后被测），未做
   温度/调度对冲。
3. 未测 TLS（rustls vs openssl 不在本次范围）、HTTP/2、写路径
   （POST 上传）。
4. nginx 未启用 ssl/压测特有调优（reuseport 等）；被测未调
   SO_REUSEPORT（M8 决策：共享 listen fd）。

## 结论

HTTP/1.1 静态与代理主路径达到 nginx 同机 **84%–98%** 吞吐；差距
集中在大文件（sendfile 缺位）与热连接常数开销。功能语义（M3–M8
各里程碑对照 vendor 源码核对）不受影响；性能差距的架构性改进
（流式三件套）已在 ROADMAP 记录。

---

## 会话 10 复测（2026-12-28）：场景扩展 + 方差核查

> 触发：远期 backlog 批次落地 sub_filter/concat 后用户要求压测；
> 复测同时核查会话 8/9 变更对热路径的影响。

### 脚本与构建变更

- `scripts/bench-m9.sh` 扩展两场景：**E concat 合并交付**
  （`/c/` location，a.txt+b.txt 合并，-n 30000 -c 50）、
  **F sub_filter 替换**（`/s/` location，hello→world once off，
  -n 50000 -c 50）。
- 对比侧 nginx 重建：vendor 快照裁剪树默认 `HTTP_SUB=NO`，需
  `./configure --prefix=/tmp/nginx-bench --with-http_sub_module`
  重编（clean + make -j4）；**concat 模块源文件不在快照内**
  （auto/modules 无引用）——E 场景仅被测侧绝对值，无 nginx 对比。

### 数据（当日 3 次完整运行）

| 场景 | run1 比值 | run2 比值 | run3 比值 | 备注 |
|---|---:|---:|---:|---|
| A 静态小文件无 keep-alive | 99.6% | 98.7% | **151%** | run3 双侧悬殊（45.4k vs 30.1k） |
| B 静态小文件 keep-alive | 50.0% | 53.1% | 56.0% | 12-27 基线 86.1%——见方差核查 |
| C 静态大文件 1MB | 82.4% | 94.6% | 99.7% | |
| D 代理小文件 keep-alive | 103.6% | 94.0% | 86.0% | |
| E concat（仅被测侧） | 29.3k RPS | 28.8k | 28.5k | 与 A 静态小文件同档 |
| F sub_filter 对比 | 97.6% | 96.6% | 97.3% | **稳定 ~97%** |

（比值 = ours/nginx RPS；当日 nginx 侧绝对值全面低于 12-27 基线
——如 B nginx 325k→~205k——宿主机条件变化，非单侧回归。）

### 方差核查（bisect）

B 场景比值 86.1%（12-27）→ ~53%（当日）触发回归排查：

1. **双二进制对照**：会话 8 起点（0d54415）与 HEAD 各 release
   构建，同机同配置交替压 B（各 3 轮）：old 110k/105k/107k，
   new 108k/107k/**189k**——无代码回归，且单轮可达 189k
   （≈基线水平），证明差异由环境调度主导；
2. ab 单线程压测器 + 4 vCPU 共享 + 宿主机并发活动——毫秒级时延
   场景（B 0.24ms）对此最敏感，run 间摆动可达 ±50%。

### 结论

- **无性能回归**（会话 8/9 变更未触及 h1 keep-alive 热路径；
  bisect 实证）；比值波动为环境方差，单次运行比值不可作趋势判读。
- 新特性压测：concat 合并交付 28.5k RPS（与静态小文件同档，
  物化合并开销不显著）；sub_filter 全量替换路径达 nginx **~97%**
  且三次运行稳定。
- 复现注意：对比侧 nginx 须 `--with-http_sub_module` 重编；
  单次运行仅供量级参考，趋势判读需多轮取中位。
