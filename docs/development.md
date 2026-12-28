# 开发环境

> **项目约定：所有脚本/测试/压测直接在 Linux 上运行**（cargo 原生，
> 无中间层）。io_uring 为 Linux 专属内核特性（需 ≥ 5.10，推荐 ≥ 6.x）。

## Linux 环境准备

1. 内核版本：`uname -r`（需 ≥ 5.10；io_uring 完整功能建议 ≥ 6.1）
2. 构建依赖：`build-essential`（gcc/make，rustc 链接器需要）
3. Rust 工具链：rustup（stable，`x86_64-unknown-linux-gnu` 或
   `aarch64-unknown-linux-gnu`）
4. 验证 io_uring：`cargo test -p ngx-event`（crate 自带探测）

可选（压测/覆盖率）：

```bash
sudo apt-get install apache2-utils        # ab（scripts/bench-m9.sh）
rustup component add llvm-tools-preview
cargo install cargo-llvm-cov --locked     # 覆盖率
```

## 日常工作流

```bash
cargo build --workspace            # 构建
cargo test --workspace             # 全量测试
cargo fmt --all                    # 格式化
cargo clippy --workspace --all-targets -- -D warnings
cargo run -- -c conf/nginx.conf    # 运行

scripts/ci.sh                      # 一键本地 CI（build/test/clippy/fmt/release）
bash scripts/bench-m9.sh           # 基准压测（需 nginx vendor 构建 + ab）
```

## 平台限制（重要）

- `ngx-event` 依赖 io_uring，**仅 Linux 可编译**（crate 内有
  compile_error 门禁）；在依赖表中为
  `[target.'cfg(target_os = "linux")'.dependencies]`，故
  `ngx-http` / `ngx-main` 在非 Linux 平台可编译（其 io_uring/fork
  模块由 `#[cfg(target_os = "linux")]` 门禁跳过）。
- 非 Linux 平台（如 macOS）上整个 workspace `cargo build` 会失败
  （ngx-event 门禁），属预期行为。
- 非 Linux 平台可开发/测试平台无关 crate（纯逻辑 + fuzz 全覆盖）：
  ```bash
  cargo test -p ngx-core -p ngx-conf -p ngx-http -p ngx-main
  ```
- 全量构建/测试（含 ngx-event、io_uring/fork 路径）必须在 Linux。

## macOS 宿主机开发（可选，本地辅助）

在 macOS 宿主机开发时，可经本地 colima Linux VM 作为构建/测试环境
（**辅助脚本与说明不入库**，gitignored——项目本体工作流如上，全部
Linux 直接运行）：

- 本地辅助脚本：`scripts/vm-setup.sh`（VM 工具链初始化，幂等）、
  `scripts/dev.sh`（= 经 colima ssh 在 VM 内执行 cargo 命令的包装器）
- 配置要点与踩坑记录：本地文件 `docs/development-colima.md`
  （不入 git；含 `--runtime none` / `:w` 挂载等必选参数说明）

## 测试体系

三层测试 + 覆盖率测量。**约定：每个功能特性必须有对应完备测试**
（单元为主，行为路径补 e2e；解析/协议边界补 fuzz）。

### 1. 单元测试（`#[cfg(test)]`，跟随源码）

纯逻辑（解析器/归一化/构造器/决策矩阵）跨平台可测；进程/内核交互
（fork、io_uring、signalfd）仅 Linux 可测（cfg 门禁）。

### 2. 集成测试 / e2e（`crates/*/tests/`）

- `ngx-main/tests/master_e2e.rs`：master/worker 进程模型（fork 数、
  信号语义、reload/reopen、USR2 升级链、WINCH noaccept、respawn、
  pid 文件、daemon）——spawn 真实二进制
- `ngx-http` e2e（内置于 `http_server.rs`）：真实 HTTP 语义
  （静态/proxy/location/gzip/TLS/h2/pipelining 等）

### 3. 模糊测试（`tests/fuzz*.rs`）

stable Rust 实现，**无 libFuzzer/nightly 依赖**：xorshift64*
确定性 PRNG + 固定种子（失败时 panic 携带种子与输入片段，便于
手工缩减）。两类断言：

- **不崩溃**：任意输入下解析器/编解码器不 panic（结构化报错是
  合法结局）
- **不变量/属性**：行号界内单调、往返一致（encode→decode、
  compress→decompress、chunked 编码→解码）、结构不变量（URI
  归一化折叠/合并）、对照 vendor 源码核实的语义边界（如
  HTTP/0.9 三形态、header trim 仅空格）

```bash
cargo test -p ngx-conf --test fuzz     # 单 fuzz crate
cargo test --workspace                 # 全量（含全部 fuzz）
```

已发现并修复的真实 bug（fuzz 价值示例）：
- ngx-conf 递归下降深嵌套栈溢出 → `MAX_NESTING_DEPTH=512` 防护
- ngx-http h2 帧 R 位检查字节位错误（误拒合法 stream_id ≥ 0x80）
  → 对照 vendor `parse_sid` 改为屏蔽语义

### 4. 覆盖率（cargo-llvm-cov）

```bash
cargo llvm-cov --workspace                            # 按文件覆盖率表
cargo llvm-cov --workspace --json --output-path /tmp/cov.json
# JSON segments 提取未覆盖行：count==0 的 execute_at 区段
```

**当前基线**（2026-12-28，会话 10 复测）：Linux **480 测试全过**；
行覆盖率 **92.34%**（TOTAL，cargo-llvm-cov）；最低
ngx-main/master.rs **81.56%**——残余为不可注入的 fork/kill/signal
错误分支。其余未覆盖 = OS 错误分支与防御性死代码，均有注释说明。

### 运行方式速查

```bash
cargo test --workspace                           # 全量（480）
cargo test -p ngx-core -p ngx-conf -p ngx-http -p ngx-main   # 非 Linux 子集
cargo test -p ngx-http --test fuzz_parsers --test fuzz_protocol   # 单 fuzz
scripts/ci.sh                                    # 本地 CI 全流程
```