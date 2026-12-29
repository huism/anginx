# 开发环境

> 🌐 **English** (default): [development](development.md) | 中文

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

scripts/ci.sh                      # 本地 CI 流水线（fetch → fmt ∥ →
                                   # test → clippy → release → 打包 ∥ 冒烟）
bash scripts/bench-m9.sh           # 基准压测（需 nginx vendor 构建 + ab）
```

## 提交与文档纪律

**Git 纪律**：

- **commit 卫生**（用户定，2026-12-29）：一个完整改动（功能特性 /
  bug 修复连同其测试与文档）合为**一个 commit**；完成改动后审视
  commit 日志、合并/压缩冗余 commit——最好只留 1 个；提交信息
  必须**准确精简**。格式 `<type>: <简述>`，type ∈ {feat, fix,
  docs, refactor, test, build, chore}，结尾加 `Co-Authored-By:
  Claude Code <noreply@anthropic.com>`
- **本地提交后不自动推送远程**（用户定，2026-12-28）：停在本地
  commit，`git push` 须等用户明确确认
- **分支纪律**（用户定，2026-12-29）：新特性 / bug 修复的改动
  **必须新建分支**再开发，分支名准确描述改动内容
  （`feat/<主题>`、`fix/<主题>`、`refactor/<主题>`、`docs/<主题>`、
  `review/<主题>`——主题用小写短横线英文词）；`main` 受 ruleset
  保护：一切改动（含文档）必须经 PR 合入，直推会被拒绝；仓库
  管理员 / 创建者可 bypass 审批要求直接合并

**文档纪律**（两层）：

1. **Markdown 文档**（`docs/*.md`、`README.md`、`CONTRIBUTING.md`）：
   中英双版——英文占规范路径，中文 `<name>.zh.md` 同级并存、
   文首横幅互链；任何文档更新**同一 commit 内同步两版**。链接
   纪律：英文文档只链英文同级；中文文档链 `.zh.md` 目标（横幅
   除外）。例外：`CLAUDE.md` 按设计仅中文；`CLAUDE.local.md` /
   `docs/development-local.md` 不入库且不双语。
2. **代码注释**（用户定，2026-12-28）：仓库内**所有代码注释
   一律英文**——Rust 文档注释（`///` / `//!`）、普通 `//` 注释
   （含"对照 nginx"惯例，以英文 `cf.` 形式注明），以及
   `scripts/` / `example/` 的 `#` 注释。Rust 文档注释另须
   **不涉及任务说明**——禁止任务池编号 / 会话号 / 里程碑 /
   "separate task" 等项目管理措辞；只注释**功能特性、注意事项
   （偏差/局限）与示例**；nginx 源文件对照（mirrors ngx_xxx）
   属功能性信息，保留。注意行首 `+` / 数字列表续行（clippy
   doc_lazy_continuation）。字符串 / 日志文案 / 断言消息不属
   注释，保持中文。自查（均应为空）：
   `grep -rnP "(//|///|//!).*[一-鿿]" crates/` 与
   `grep -rnP "#.*[一-鿿]" scripts/ example/ --include='*.sh'
   --include='*.py' --include='*.conf'`。

**问题台账**（用户定，2026-12-29）：开发中发现的问题——**无论已
修复还是未修复**——都必须记录到 `docs/ISSUES.zh.md`（中英双版，
英文规范路径 `ISSUES.md`）。每条：日期、一行描述、状态（已修复 →
落地分支/会话；未修复 → 原因/范畴），并链接到 `PROGRESS.zh.md`
会话记录中的详细叙述。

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

CI 流水线（scripts/ci.sh）阶段：preflight cargo fetch（依赖一次性
缓存）→ fmt --check **后台并行**（不占 cargo 构建锁——与编译阶段
真并行）→ cargo test --workspace（主编译；原独立 build 步骤已并入
——clippy --all-targets + test + release 三态合覆盖全部编译形态）
→ clippy -D warnings → release 构建 → 交付阶段 **deb/rpm 打包与
release 二进制冒烟并行**（-t 配置校验 + 短暂真实服务 + curl
检查）。cargo 各阶段共享同一 target 目录（构建锁本就串行化——
共享缓存才是避免重复下载/编译的关键）。GitHub Actions
（.github/workflows/ci.yml）以**并行 job**（fmt / test / clippy /
release+打包）镜像同款检查，带 registry+target 缓存；main 推送
产出 .deb artifact，v* 标签推送发布 GitHub Release。