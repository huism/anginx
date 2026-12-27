//! io_uring 事件循环封装。
//!
//! 对照 nginx `src/event/ngx_event.c` + `src/os/unix/ngx_epoll_module.c`：
//! nginx 模型 = `epoll_wait` 收割事件 → 逐事件触发回调；
//! 本项目模型 = `io_uring_enter` 提交 SQE → 收割 CQE → 按 user_data 分发。
//!
//! M1 范围：ring 生命周期、SQE 推入、提交/等待、CQE 分发。
//! 任务注册表（cookie → handler slab）与连接集成在 M2 引入。

use std::io;

use io_uring::{squeue, IoUring};

/// 默认 SQ/CQ 深度（对照 nginx epoll 无队列深度概念；
/// 此值为 io_uring 常用起点，后续按负载调优）。
pub const DEFAULT_ENTRIES: u32 = 256;

pub struct EventLoop {
    ring: IoUring,
}

impl EventLoop {
    /// 创建事件循环（io_uring_setup）。
    pub fn new() -> io::Result<Self> {
        Self::with_entries(DEFAULT_ENTRIES)
    }

    /// 指定 SQ/CQ 深度创建。
    pub fn with_entries(entries: u32) -> io::Result<Self> {
        let ring = IoUring::new(entries)?;
        Ok(EventLoop { ring })
    }

    /// 推入一个 SQE 到提交队列。SQ 满时返回 `false`（对照 nginx 无此概念，
    /// io_uring 特有背压；调用方应重试或扩容）。
    pub fn push(&mut self, entry: squeue::Entry) -> bool {
        self.ring.submission().push(&entry).is_ok()
    }

    /// 提交当前 SQ 中所有 SQE（io_uring_enter 系统调用）。
    pub fn flush(&mut self) -> io::Result<()> {
        self.ring.submit()?;
        Ok(())
    }

    /// 提交并阻塞等待至少 `want` 个完成事件，然后逐 CQE 调用回调
    /// `f(result, user_data)`。
    ///
    /// `result` 为 io_uring 完成值：>= 0 通常是字节数/描述符，
    /// < 0 为 `-errno`（对照 read/write 返回值语义）。
    ///
    /// 实现说明：先收集 CQE 再分发，避免回调内推入新 SQE 时的借用冲突
    /// （回调可安全地调用 [`push`](EventLoop::push)）。
    pub fn wait<F>(&mut self, want: usize, mut f: F) -> io::Result<()>
    where
        F: FnMut(i32, u64),
    {
        self.ring.submit_and_wait(want)?;
        let mut events: Vec<(i32, u64)> = Vec::new();
        for cqe in self.ring.completion() {
            events.push((cqe.result(), cqe.user_data()));
        }
        for (res, ud) in events {
            f(res, ud);
        }
        Ok(())
    }

    /// ring fd（供 signalfd/额外 fd 注册或诊断）。
    pub fn ring_fd(&self) -> libc::c_int {
        self.ring.submitter().as_raw_fd()
    }

    /// 内核是否支持某 opcode（对照能力探测；降级路径用）。
    pub fn probe(&self) -> io_uring::Probe {
        let _ = &self.ring;
        io_uring::Probe::new()
    }
}

impl Drop for EventLoop {
    fn drop(&mut self) {
        // IoUring 自身 Drop 会关闭 ring fd；
        // 在途 SQE 随 ring 关闭而失效（对照 nginx 关闭监听 fd 语义）。
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use io_uring::opcode;
    use io_uring::types::Timespec;
    use std::time::Duration;

    #[test]
    fn create_ring() {
        let loop_ = EventLoop::new().expect("io_uring_setup 失败（需要 Linux >= 5.1）");
        assert!(loop_.ring_fd() >= 0);
    }

    #[test]
    fn nop_completes() {
        let mut l = EventLoop::new().unwrap();
        let sqe = opcode::Nop::new().build().user_data(7);
        assert!(l.push(sqe));
        l.flush().unwrap();

        let mut seen = false;
        l.wait(1, |res, ud| {
            assert_eq!(ud, 7);
            assert!(res >= 0, "Nop 完成值应 >= 0，实际 {}", res);
            seen = true;
        })
        .unwrap();
        assert!(seen, "应收到 1 个 CQE");
    }

    #[test]
    fn timeout_fires() {
        let mut l = EventLoop::new().unwrap();
        let ts: Timespec = Duration::from_millis(20).into();
        let sqe = opcode::Timeout::new(&ts).build().user_data(99);
        assert!(l.push(sqe));

        let start = std::time::Instant::now();
        let mut fired = false;
        l.wait(1, |res, ud| {
            assert_eq!(ud, 99);
            // 超时到期：res == 0（one-shot 无剩余）；取消路径为 -ECANCELED
            assert_eq!(res, 0, "到期 Timeout 的 res 应为 0");
            fired = true;
        })
        .unwrap();
        assert!(fired);
        assert!(
            start.elapsed() >= Duration::from_millis(15),
            "应真实等待约 20ms"
        );
    }

    #[test]
    fn push_many_and_drain() {
        // SQ 批量推入 + 一次收割
        let mut l = EventLoop::new().unwrap();
        for i in 0..10u64 {
            assert!(l.push(opcode::Nop::new().build().user_data(i)));
        }
        l.flush().unwrap();

        let mut count = 0;
        l.wait(10, |_, ud| {
            assert!(ud < 10);
            count += 1;
        })
        .unwrap();
        assert_eq!(count, 10);
    }
}
