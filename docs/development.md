# 开发环境

## 宿主机（macOS）

- macOS 26 arm64（Apple Silicon M1）
- 工具：Homebrew、git、Rust（宿主机可选，仅用于编辑器支持/语法检查；
  **构建与测试必须在 Linux VM 内**，因为 io_uring 是 Linux 专属）

## Linux VM：colima

colima 是轻量级容器/虚拟机工具（基于 lima），在 Apple Silicon 上运行原生 aarch64 Linux。

### 宿主机侧

```bash
brew install colima          # 首次安装
colima start --cpu 4 --memory 4 --disk 20 --runtime none --mount /Users/huism:w
colima status                # 查看状态
colima stop                  # 停止（不用时建议停止以省资源）
```

**两个必须参数**（踩坑记录）：

1. `--runtime none`：colima 默认配置 docker 运行时，宿主机无 docker CLI 时
   `colima start` 直接失败。本项目只用 VM 作构建/测试环境，不需要容器运行时。
2. `--mount /Users/huism:w`：colima 默认把宿主机 $HOME **只读**挂载进 VM，
   构建（cargo 写 target/）需要可写，必须加 `:w` 后缀。

挂载进 VM 后，项目目录路径不变：`/Users/huism/code/ioring_nginx`。
VM 规格：aarch64 Ubuntu 24.04、内核 6.8.0、4 CPU、4GB 内存、20GB 磁盘、
macOS Virtualization.Framework（vz）+ virtiofs 挂载。

### VM 内环境（由 scripts/vm-setup.sh 幂等完成）

1. 验证内核版本：`uname -r`（需 ≥ 5.10；io_uring 完整功能建议 ≥ 6.1）
2. 安装构建依赖：`build-essential`（gcc/make，rustc 链接器需要）
3. 安装 Rust 工具链：rustup（stable aarch64-unknown-linux-gnu）
4. 验证 io_uring 可用性：编译运行最小探测程序

VM 内进入方式：`colima ssh`。

## 日常工作流

```bash
# 宿主机
colima start --cpu 4 --memory 4 --disk 20 --runtime none   # 首次创建/启动
scripts/vm-setup.sh                   # 仅首次（幂等）

scripts/dev.sh build                  # = VM 内 cargo build
scripts/dev.sh test                   # = VM 内 cargo test
scripts/dev.sh fmt                    # = VM 内 cargo fmt
scripts/dev.sh clippy                 # = VM 内 cargo clippy
scripts/dev.sh run -- -c conf/nginx.conf   # 任意参数透传
```

**注意**：`colima start` 必须带 `--runtime none`——colima 默认尝试配置 docker
运行时，宿主机无 docker CLI 时启动失败。本项目只用 VM 作 Linux 构建/测试环境，
不需要容器运行时。

## 平台限制（重要）

- `ngx-event` 依赖 io_uring，**仅 Linux 可编译**（crate 内有 compile_error 门禁）；
  在依赖表中为 `[target.'cfg(target_os = "linux")'.dependencies]`，
  故 `ngx-http` / `ngx-main` 在宿主机可编译（其 io_uring/fork 模块
  由 `#[cfg(target_os = "linux")]` 门禁跳过）。
- 宿主机（macOS）上整个 workspace `cargo build` 会失败（ngx-event 门禁），属预期行为。
- 宿主机可开发/测试平台无关 crate（纯逻辑 + fuzz 全覆盖）：
  ```bash
  cargo test -p ngx-core -p ngx-conf -p ngx-http -p ngx-main   # 宿主机可跑
  ```
- 全量构建/测试（含 ngx-event、io_uring/fork 路径）必须在 VM 内：`scripts/dev.sh test`。

`scripts/dev.sh` 通过 `colima ssh` 在 VM 内执行命令，工作目录为项目根。

## 测试体系

三层测试 + 覆盖率测量。**约定：每个功能特性必须有对应完备测试**
（单元为主，行为路径补 e2e；解析/协议边界补 fuzz）。

### 1. 单元测试（`#[cfg(test)]`，跟随源码）

纯逻辑（解析器/归一化/构造器/决策矩阵）双平台可测：宿主机与 VM
行为一致。进程/内核交互（fork、io_uring、signalfd）仅 VM 可测
（cfg 门禁）。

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
cargo test -p ngx-conf --test fuzz          # 宿主机或 VM
scripts/dev.sh test                          # VM 全量（含全部 fuzz）
```

已发现并修复的真实 bug（fuzz 价值示例）：
- ngx-conf 递归下降深嵌套栈溢出 → `MAX_NESTING_DEPTH=512` 防护
- ngx-http h2 帧 R 位检查字节位错误（误拒合法 stream_id ≥ 0x80）
  → 对照 vendor `parse_sid` 改为屏蔽语义

### 4. 覆盖率（cargo-llvm-cov，VM 内）

```bash
# 工具链（一次性安装，记录于宿主机 ~/Desktop/README.md）：
#   colima ssh -- bash -lc 'rustup component add llvm-tools-preview
#                            && cargo install cargo-llvm-cov --locked'
scripts/dev.sh llvm-cov --workspace              # 按文件覆盖率表
scripts/dev.sh llvm-cov --workspace --lcov --output-path /tmp/coverage.lcov
# 未覆盖行提取：对 lcov 的 DA:<line>,<count> 记录过滤 count=0
```

**当前基线**（2026-12-28，会话 6/7 backlog 后重测）：VM **432 测试
全过**；行覆盖率 **92.93%**（TOTAL，cargo-llvm-cov）；最低
ngx-main/main.rs **84.65%**——残余为不可注入的 fork/kill 错误分支。
其余未覆盖 = OS 错误分支（signalfd 读错、kill 竞态、fork 失败）
与防御性死代码，均有注释说明。

### 运行方式速查

```bash
scripts/dev.sh test                                   # VM 全量（432）
cargo test -p ngx-core -p ngx-conf -p ngx-http -p ngx-main   # 宿主机子集
cargo test -p ngx-http --test fuzz_parsers --test fuzz_protocol   # 单 fuzz 文件
scripts/ci.sh                                         # 本地 CI 全流程
```

## 注意事项

- 挂载目录上的编译 I/O 较慢属正常现象；如成为瓶颈，可改为 rsync 到 VM 内路径编译（未决优化）
- VM 重启后 cargo 缓存仍在 VM 磁盘内，无需重装
- 修改代码在宿主机（macOS 编辑器）进行，构建测试进 VM —— 同一份文件，双向可见