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

- `ngx-event` 依赖 io_uring，**仅 Linux 可编译**（crate 内有 compile_error 门禁）。
- 宿主机（macOS）上整个 workspace `cargo build` 会失败，属预期行为。
- 宿主机只能开发/测试平台无关 crate：
  ```bash
  cargo test -p ngx-core -p ngx-conf    # 宿主机可跑
  ```
- 全量构建/测试（含 ngx-event、ngx-http、bin）必须在 VM 内：`scripts/dev.sh test`。

`scripts/dev.sh` 通过 `colima ssh` 在 VM 内执行命令，工作目录为项目根。

## 注意事项

- 挂载目录上的编译 I/O 较慢属正常现象；如成为瓶颈，可改为 rsync 到 VM 内路径编译（未决优化）
- VM 重启后 cargo 缓存仍在 VM 磁盘内，无需重装
- 修改代码在宿主机（macOS 编辑器）进行，构建测试进 VM —— 同一份文件，双向可见