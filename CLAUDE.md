# CLAUDE.md — anginx 开发指南

> **本文件是项目续作的入口。** 任何新会话开始开发前，先读这里，再读 `docs/PROGRESS.md`。

## 项目一句话

用 Rust + io_uring（Linux）复刻 nginx 的全部功能，实现异步 nginx。

## 关键决策（已定，不要重新讨论）

| 决策 | 结论 |
|---|---|
| 语言 | Rust（用户指定） |
| 异步框架 | 自研事件循环，基于 io_uring 系统调用（`io-uring` crate 或原始 syscall 绑定），不用 tokio 调度器 |
| 开发平台 | **Linux 直接运行**——所有脚本/测试/压测无中间层（cargo 原生）；非 Linux 宿主机的本地辅助不入 git 管理（2026-12-28 用户决策；本地环境的 Claude 指引见 `CLAUDE.local.md`，不入库） |
| 参考源码 | nginx 1.27.4（stable），位于 `vendor/nginx-1.27.4/`，gitignored，用 `scripts/fetch-nginx.sh` 获取 |
| CI | 本地 CI 流水线（`scripts/ci.sh`：fetch → fmt 并行 → test → clippy → release → 打包∥冒烟，共享 target 缓存免重复编译）；GitHub Actions（`.github/workflows/ci.yml`：fmt/test/clippy/release 并行 job + 缓存 + deb artifact + v* 标签发布） |

## 平台能力判定（开发第一步）

开始开发前先 `uname -s` 判定运行平台，按平台选择工作流：

- **Linux**：一切原生直接执行——构建/测试/压测/演示站全部 cargo 与
  shell 直跑。**不存在也不需要任何虚拟机概念**（本仓库刻意不含
  VM 相关内容）。
- **非 Linux 宿主机**（如 macOS）：仓库内仅纯逻辑子集可测
  （`cargo test -p ngx-core -p ngx-conf -p ngx-http -p ngx-main`）；
  完整构建/测试流程查阅本机辅助指引 `CLAUDE.local.md`——该文件
  **可能不存在**（各宿主机自行配置、不入库；Linux 机器上没有也
  不应有），不存在时不要臆造，只按仓库内 Linux 工作流操作并说明
  限制。

## 当前状态速查

- 开发状态：**功能全部完成**（里程碑与长期 backlog 了结：模块
  插件化、流式架构、h2c proxy_pass、USR2 升级链、死连接重试、
  multipart range、h2 双层流控/PRIORITY 等），详见
  `docs/ROADMAP.md`
- 测试基线：Linux 内 803 测试全过（会话 45；会话 46 重构后复验——
  纯搬移计数不变）；覆盖率（行）91.99% /（区域）
  91.77%（会话 28 llvm-cov 复测，分支基）
- 进度日志：`docs/PROGRESS.md`（每次开发结束必须更新）
- 下一步：见 `docs/PROGRESS.md` 顶部"下一步"一节（会话 46 已处理
  ——**重构专项开启**：阶段 A http_server.rs（22,438 行）分解为
  nginx 对照模块树（25 文件、纯搬移零逻辑变化、每切片 803/803 +
  双环境验证通过；PR #44 设计文档 / #45 实现已合入 main——
  5c00e86/dc6ea3a；设计+纪律 `docs/refactoring.md`）；阶段 B 已
  落地——config.rs（5,160 行）→ config/ 子树（mod 94 +
  error/http/types/server/parse + tests/ 66 按域）、
  modules/builtin.rs（2,483 行）→ 10 每模块文件 + testkit.rs +
  mod.rs 注册装配（PR #46；纯搬移零逻辑变化、每切片 803/803 +
  双环境验证通过，机制记录 `docs/refactoring.md` §8）；下一步
  阶段 C（余项大文件，证据驱动）；会话 45 已处理
  ——外部依赖项全部了结：CI remote 化验证（Actions 启用、ci.yml
  于每个 PR 与 main push 运行，run 历史核实）+ 演示套件两环境
  （VM + 演示服务器）以最新 main 二进制重跑（example 套件 101/101 + 部署冒烟）
  + wrk 基准解锁（发行版官方包——历史阻碍为外部仓库构建）：harness
  `GEN=wrk`（keep-alive 原生 B/D 交叉验证，时长制）+ `ONLY=` 场景
  过滤落地、ab 保留默认全覆盖生成器；基准报告会话 45 节），
  workspace 798 不变（纯 shell harness + 文档）；同会话补遗落地
  sub_filter 流式中继绕过修复（响应投递诊断发现——三处流式资格
  判定扩展 sub_filter 适用检查（gzip 门先例）+ `sub_filter_filter`
  头部清除对齐 nginx；分支 `fix/subfilter-streaming-gate`；
  workspace 798 → 803）；会话 44 处理
  ——FastCGI h2 客户端支持（v1 最后余留项）：h2 流任务携带 fastcgi
  后端（共享 h2 线级管线的后端枚举）+ 流式中继对齐 + 缓冲回落
  （h2 线级头部规则）+ h2 完成处 keep_conn 回池 + 上游写 EAGAIN
  重试；设计 + 实现记录 `docs/h2-fastcgi.md` §7），workspace
  786 → 798；会话 43 处理
  ——FastCGI 流式中继（余留 C1）：镜像代理中继的增量响应中继（增量
  头部解析 + END_REQUEST 键控终止 + gzip 门控缓冲回落 + 流收尾时
  keep_conn 回池；设计 + 实现记录 `docs/fastcgi-streaming.md` §8），
  workspace 770 → 786；会话 42 处理
  ——FastCGI keepalive：`fastcgi_keep_conn` + 响应端连接池（单目标
  复用，相对 nginx 仅上游组缓存的增强），workspace 765 → 770；会话
  41 处理 reload 监听集修复 + fork 测试挂起根因（PR #29/#30）、
  虚拟主机监听器作用域（#31）、FastCGI 模块补全：`fastcgi_index`
  （#32）/ 分阶段超时（#33）/ 变量参数（#34）/ unix socket 目标
  （#35））。
  余 B/D 残差刻画（需 perf 剖析驱动）开放条目（FastCGI v1 余留项、
  外部依赖项与会话 45 补遗的 sub_filter 流式中继绕过已全部了结）

## 开发约定（必须遵守）

1. **Git 提交**：提交信息格式 `<type>: <简述>`，type ∈ {feat, fix,
   docs, refactor, test, build, chore}；结尾加 `Co-Authored-By:
   Claude Code <noreply@anthropic.com>`。
   - **commit 卫生**（用户定，2026-12-29）：一个完整改动（功能
     特性 / bug 修复连同其测试与文档）合为一个 commit；完成改动
     后审视 commit 日志、合并冗余 commit，最好只留 1 个；提交
     信息必须准确精简。
   - **提交后不自动推送远程**（用户定，2026-12-28）：本地 commit
     完成后停在本地，推送（`git push`）须等用户明确确认
   - **分支纪律**（用户定，2026-12-29）：新特性 / bug 修复的改动
     **必须新建分支**再开发，分支名准确描述改动内容（如
     `feat/<主题>`、`fix/<主题>`、`refactor/<主题>`、
     `docs/<主题>`、`review/<主题>`，主题用小写短横线英文词）；
     `main` 受 ruleset 保护——一切改动（含文档）必须经 PR 合入，
     禁止直推；管理员/仓库创建者可 bypass 审批要求直接合并。
     **每次 commit 前确认当前分支**（`git branch --show-current`）
     ——曾发生 `checkout -b` 未生效、commit 落错本地 main（会话 37）
   - **开发起点纪律**（用户定，2026-12-30）：任何更改开始前必须
     先拉取最新代码（`git fetch --all --prune` / `git pull`），并
     从**最新的 `main`** 创建新分支再开发——除非用户特别说明，
     一律按此执行
   - **Squash 合并提交信息纪律**（用户定，2026-12-30）：
     `gh pr merge --squash` 的 main 提交体默认为**分支全部提交
     信息的拼接**（不是 PR 描述）——分支含诊断/迭代提交（尤其
     已被证伪的中间结论）时，合并后的 main 历史会混入错误内容
     （会话 38 实例：两个证伪假设以"真因/修复"口吻进入 main）。
     规避：**创建 PR 前整理分支中间提交**（soft-reset 重新提交或
     本地 squash）为信息准确的少量 commit，保证合并后提交信息
     准确精简；完整叙事写进 PR 描述（结尾 🤖 trailer）。另：
     `gh pr create` 输出可能夹杂无关文本（"gh event listen"等），
     PR 实际已创建——以 `gh pr list --head <分支>` 核实为准。
     另：squash 合并会向 main 提交**主题**自动追加 PR 引用 `(#N)`——
     分支提交主题**须省略 `(#N)`**，由合并追加（会话 41 实例：PR #33
     分支提交 amend 含号 → 合并后主题双重 `(#33) (#33)`；#34/#35 省略
     后合并均为单引用）
2. **测试驱动**（用户定，2026-12-30 补充）：所有功能特性都必须
   测试驱动——测试定义行为契约、驱动实现与回归；每个功能特性必须
   有完备测试。
   - 单元测试：`#[cfg(test)]` 模块，跟随源码
   - 集成测试：`crates/*/tests/` 或 workspace 级 `tests/`
   - 所有测试必须在 Linux 内通过；非 Linux 平台无法运行 io_uring 相关测试
3. **文档**：随开发同步完善。改动公共 API / 架构决策时更新 `docs/architecture.md`；
   每个会话结束更新 `docs/PROGRESS.md`；**已发现问题（含修改与未
   修改）必须记录到问题台账 `docs/ISSUES.md`**（双语，用户定，
   2026-12-29）。
4. **文档中英双版同步**（用户定，2026-12-28）：所有文档均有中英文
   两版——英文占规范路径（默认）、中文 `<name>.zh.md` 同级并存
   （文首语言横幅互链）。**任何文档更新必须在同一 commit 内同步
   两版**，内容与结构保持一致。
   - 链接纪律：英文文档只链英文同级；中文文档只链 `.zh.md` 目标
     （横幅互链除外）
   - 新增文档时两版一起创建（参考 `CONTRIBUTING.md` /
     `CONTRIBUTING.zh.md`）
   - 例外：本文件（`CLAUDE.md`）按设计仅中文；
     `CLAUDE.local.md` / `docs/development-local.md` 本地不入库，
     不设双语版
5. **代码风格**：`cargo fmt`；尽量 `cargo clippy` 无警告。
6. **对照 nginx**：复刻某 nginx 模块/行为时，在代码注释中注明对应的 nginx 源文件
   （如 `// cf. nginx src/http/ngx_http_request.c ngx_http_process_request_line`）。
7. **注释语言纪律**（用户定，2026-12-28）：仓库内**所有代码注释
   一律英文**——Rust 文档注释（`///` / `//!`）、普通 `//` 代码注释
   （含第 6 条"对照 nginx"，以 `cf.` 英文形式注明），以及脚本 /
   配置 / 示例（`scripts/`、`example/` 的 `#` 注释）均同。且 Rust
   文档注释**不涉及任务说明**（禁止任务池编号 / 会话号 / 里程碑 /
   "separate task" 等项目管理措辞），只注释**功能特性、注意事项和
   示例**——nginx 源文件对照（mirrors ngx_xxx）属功能性信息，保留。
   注意行首避免 `+` / 数字列表续行（clippy doc_lazy_continuation）。
   范围划分：字符串 / 日志文案 / 断言消息不属注释，保持中文。
   自查：`grep -rnP "(//|///|//!).*[一-鿿]" crates/` 与
   `grep -rnP "#.*[一-鿿]" scripts/ example/ --include='*.sh'
   --include='*.py' --include='*.conf'` 均应为 0。
8. **CI 专属 flake 处理纪律**（用户定，2026-12-30）：仅 CI 复现、
   本地不复现的 flake（环境差异——内核/外部客户端版本，如会话 38
   的 curl 8.5 本地 vs 8.18 CI 流控行为不同）：
   - 在 **CI 侧建负载复现 harness**（忙循环过订阅 × 多轮 + 无负载
     对照分离），不以本地"不复现"下结论；
   - 用 **OS 级停滞快照**（ss 套接字队列、逐线程 wchan、子进程
     状态——先定"哪一侧停滞"）与 **env 门控临时 trace**（诊断用
     eprintln，合并前移除）定位机制；
   - **宣称修复前必须以同一复现 harness 验证**（失败率 X/N → 0/N）；
     假设须证据验证，勿凭单一快照/相关性写"根因"（会话 38 连续
     证伪两个假设：EAGAIN 写路径放弃、stdout 管道背压——均非机制）；
   - 被证伪的中间尝试在台账/进度日志如实记录（含"已证伪"结论与
     证伪证据）；临时诊断代码（trace/诊断 workflow）合并前移除。
9. **测试过滤器陷阱**（用户定，2026-12-30）：libtest 的
   `--exact <裸名>` **匹配不到任何测试**（0 tests、exit 0 = 空洞
   "通过"——会话 38 曾据此得出错误的"20/20 通过"）；正确形式：
   全路径 `模块::tests::<名>` 配 `--exact`，或裸子串不带 `--exact`；
   运行后确认 `running N tests` 非零再下结论。
10. **调研先行纪律**（用户定，2026-12-30）：新模块、新功能、新
    特性一律先**完整调研**——阅读对应 nginx 源码
    （`vendor/nginx-1.27.4/`）+ 网络搜索（协议规范 / RFC / 既有
    实现资料），**掌握全部实现方案后再分步实施**；不要出现遗留
    重要知识，避免重复调研，避免错误实现。
    - **调研记录**：调研得到的实现方案必须**完整记录**（架构
      决策记录 / 模块文档 / PROGRESS 会话记录），可随调研深入
      更新——**必须有证据才修改**（被证伪的假设与修正同样如实
      记录，勿凭猜测改记录，同第 8 条精神）
11. **Rust 最优复刻**（用户定，2026-12-30）：anginx 复刻 nginx
    功能，但**不机械搬运 C 实现**——借助 Rust 语言特性（所有权/
    借用、trait 体系、枚举状态机、类型系统、零成本抽象等）以
    **最优方案**实现复刻的功能；不得违背 Rust 核心设计开发原则
    （内存安全优先、避免不必要的 `unsafe`、惯用的错误处理与并发
    模型）。nginx 的 C 式做法与 Rust 惯用法冲突时以 Rust 最优
    方案优先——行为与 nginx 语义等价由测试（第 2 条）与源码
    对照（第 6 条）保障。

12. **后台任务超时纪律**（用户定，2026-12-31）：后台任务
    （`run_in_background` / 超时转后台的命令）必须**设置超时时间
    或定时检测**，不能一直被动等待——长任务以定时检查确认仍在
    推进而非挂起；发现挂起立即诊断进程树（ps/ppid/wchan）并处置。
    宿主机（macOS）无 `timeout` 命令，自限轮询循环（计数 × sleep）
    或 VM 内 `timeout` 均可。

## 构建与测试（Linux 直接运行）

```bash
cargo build --workspace           # 构建
cargo test --workspace            # 全量测试
scripts/ci.sh                     # 本地 CI 流水线（fetch → fmt∥ → test → clippy → release → 打包∥冒烟）
bash scripts/bench-m9.sh          # 基准压测
```

## 目录与模块映射（对照 nginx 源码）

| 本项目 crate | 对应 nginx 源码 | 职责 |
|---|---|---|
| `crates/ngx-core` | `src/core/`, `src/os/` | 内存/buffer（ngx_buf_t）、链表、日志、原子操作、工具函数 |
| `crates/ngx-event` | `src/event/`, `src/os/unix/` | 事件循环（epoll→io_uring）、定时器、信号、连接抽象 |
| `crates/ngx-conf` | `src/core/ngx_conf_file.c` 等 | 配置文件词法/语法解析、指令注册 |
| `crates/ngx-http` | `src/http/`, `src/http/modules/` | HTTP 解析、请求处理、各功能模块 |
| `crates/ngx-main` | `src/core/nginx.c` | main、master/worker 进程模型、信号处理 |

## 续作提示

用户会说"继续开发"或类似提示。此时（若续作重构专项：先读
`docs/refactoring.md`——设计+纪律+阶段计划 A–E+进度日志，再按
阶段队列推进）：

1. 读 `docs/PROGRESS.md` 找到"下一步"
2. 读 `docs/ROADMAP.md` 确认当前里程碑的未完成任务
3. 按里程碑顺序推进；每个功能完成即 commit + 更新 PROGRESS.md
4. 若涉及 nginx 行为细节，去 `vendor/nginx-1.27.4/` 查对应源码确认语义
5. 新模块 / 新功能 / 新特性：先按第 10 条完成调研（源码 + 网络
   搜索，方案完整记录、证据化更新），再分步实施——测试驱动
   （第 2 条）、Rust 最优方案（第 11 条）