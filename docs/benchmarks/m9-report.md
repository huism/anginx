# M9 基准测试报告：iouring-nginx vs nginx 1.27.4

> 日期：2026-12-27（会话 4 续）
> 脚本：`scripts/bench-m9.sh`（colima VM 内运行，可复现）
> 工具：ab 2.3（apache2-utils）——wrk/wrk2 路线因"构建外部克隆仓库"
> 被安全策略阻止，改用 Ubuntu 官方仓库 ab；两侧同一压测器，对比公平。

## 环境

| 项 | 值 |
|---|---|
| 宿主机 | macOS（Darwin 25.6），colima VM：4 CPU / 4GB / aarch64 |
| VM 内核 | Ubuntu 24.04，6.8.0（io_uring 完整支持） |
| 被测 A | nginx 1.27.4（vendor 源码，`./configure` 默认模块，gcc -O，epoll） |
| 被测 B | iouring-nginx（rustc 1.101.0，`--release` opt-level 3 + LTO，io_uring） |
| 压测器 | ab 2.3（单线程，回环 127.0.0.1） |
| worker | 两侧均 `worker_processes 4`（nginx 显式配置；被测 M8 指令） |

拓扑：origin（nginx 静态源站 :8081）← 两被测服务器 `/p/` 代理至
origin；被测 nginx :8082、被测 iouring-nginx :8083（同 root 静态资源）。

## 结果（单次运行；全部 0 失败请求）

| 场景 | 参数 | nginx RPS | ours RPS | 比值 | nginx 时延(ms) | ours 时延(ms) | nginx 吞吐 | ours 吞吐 |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| A 静态小文件（12B），无 keep-alive | -n 50000 -c 50 | 48,098 | 47,270 | **98.3%** | 1.040 | 1.058 | 11.4 MB/s | 10.6 MB/s |
| B 静态小文件，keep-alive | -k -n 50000 -c 50 | 325,508 | 280,225 | **86.1%** | 0.154 | 0.178 | 78.8 MB/s | 64.0 MB/s |
| C 静态大文件（1MB） | -n 2000 -c 20 | 5,988 | 5,022 | **83.9%** | 3.340 | 3.982 | 6.13 GB/s | 5.14 GB/s |
| D 代理小文件（→origin），keep-alive | -k -n 20000 -c 50 | 79,850 | 76,240 | **95.5%** | 0.626 | 0.656 | 19.3 MB/s | 18.9 MB/s |

原始 ab 输出：VM `/tmp/bench-m9/results/`（脚本执行后保留）。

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