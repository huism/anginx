//! ioring-nginx 主程序。
//!
//! 对照 nginx `src/core/nginx.c`：main 入口、命令行解析、
//! master/worker 进程模型（M8）、信号分发（M1/M8）。

fn main() {
    println!(
        "ioring-nginx {} (io_uring async nginx)",
        env!("CARGO_PKG_VERSION")
    );
    // TODO(M1): 命令行解析（-c 配置文件、-t 测试配置、-v 版本）
}
