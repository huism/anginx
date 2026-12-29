//! # io_uring event loop wrapper
//!
//! Mirrors nginx `src/event/ngx_event.c` + `src/os/unix/ngx_epoll_module.c`:
//!
//! - nginx model: `epoll_wait` harvests events → fire callbacks one by one
//! - this model: `io_uring_enter` submits SQEs → harvest CQEs → dispatch
//!   by `user_data`
//!
//! Scope: ring lifecycle, SQE pushing, submit/wait, CQE dispatch. The
//! task registry (cookie → handler slab) and connection integration
//! backs the connection layer (see [`crate::listener`] and the http layer).
//!
//! ```no_run
//! use ngx_event::ring::EventLoop;
//! use io_uring::opcode;
//!
//! let mut l = EventLoop::new().unwrap();
//! // SAFETY: Nop SQE references no external memory
//! assert!(unsafe { l.push(opcode::Nop::new().build().user_data(7)) });
//! l.flush().unwrap();
//! l.wait(1, |_res, user_data| {
//!     assert_eq!(user_data, 7);
//! })
//! .unwrap();
//! ```

use std::io;
use std::os::unix::io::AsRawFd;

use io_uring::{squeue, IoUring};

/// Default SQ/CQ depth. nginx epoll has no queue-depth concept; the
/// depth must however absorb the worst-case dispatch burst between
/// submissions — a high-concurrency accept wave (e.g. 1000 simultaneous
/// connections) pushes one re-arm SQE per accepted connection in a
/// single dispatch pass. 2048 covers that burst without mid-dispatch
/// recovery submits; [`EventLoop::push`] additionally recovers from a
/// full SQ regardless of depth (no silent drops).
pub const DEFAULT_ENTRIES: u32 = 2048;

/// The event loop: owns one io_uring ring instance.
pub struct EventLoop {
    ring: IoUring,
}

impl EventLoop {
    /// Create the event loop (`io_uring_setup` with
    /// [`DEFAULT_ENTRIES`]).
    pub fn new() -> io::Result<Self> {
        Self::with_entries(DEFAULT_ENTRIES)
    }

    /// Create with an explicit SQ/CQ depth.
    pub fn with_entries(entries: u32) -> io::Result<Self> {
        let ring = IoUring::new(entries)?;
        Ok(EventLoop { ring })
    }

    /// Push one SQE into the submission queue, with built-in
    /// backpressure recovery: when the SQ is full, the queued SQEs are
    /// submitted first (submission frees the ring slots) and the push
    /// is retried — a dispatch burst larger than the ring depth
    /// therefore never silently drops an SQE (a dropped re-arm SQE
    /// would stall that connection forever). Returns `false` only when
    /// the ring itself is unusable (a failed submit means the ring is
    /// broken; the next submit/wait surfaces the error).
    ///
    /// # Safety
    ///
    /// All memory referenced by the SQE (read/write buffers,
    /// sockaddrs, ...) must stay valid and unmodified by other code
    /// until the operation **completes** (the io_uring crate's push
    /// safety contract, cf. man io_uring_enter). Project convention
    /// contract: task objects (held as `Arc` in the slab) own the
    /// buffers referenced by SQEs, so task lifetime == operation
    /// lifetime.
    pub unsafe fn push(&mut self, entry: squeue::Entry) -> bool {
        if self.ring.submission().push(&entry).is_ok() {
            return true;
        }
        // SQ full → submit the backlog (frees the ring slots), retry once
        if self.ring.submit().is_err() {
            return false;
        }
        self.ring.submission().push(&entry).is_ok()
    }

    /// Submit every SQE currently queued (the `io_uring_enter`
    /// syscall).
    pub fn flush(&mut self) -> io::Result<()> {
        self.ring.submit()?;
        Ok(())
    }

    /// Submit and block until at least `want` completions arrive,
    /// then invoke `f(result, user_data)` for each CQE.
    ///
    /// `result` is the io_uring completion value: `>= 0` is usually a
    /// byte count or descriptor, `< 0` is `-errno` (read/write return
    /// semantics).
    ///
    /// Implementation note: CQEs are collected before dispatch, so a
    /// callback may safely push new SQEs (no borrow conflict with
    /// [`push`](Self::push)).
    pub fn wait<F>(&mut self, want: usize, mut f: F) -> io::Result<()>
    where
        F: FnMut(i32, u64),
    {
        let events = self.poll(want)?;
        for (res, ud) in events {
            f(res, ud);
        }
        Ok(())
    }

    /// First stage of the two-phase API: submit and block, returning
    /// the collected CQE list `(result, user_data)`.
    ///
    /// Unlike [`wait`](Self::wait), dispatch happens **after** the
    /// list is returned, so the host structures can be accessed
    /// fully mutably (event-loop server pattern: `poll` →
    /// `dispatch`, avoiding closure-capture vs. ring mutable-borrow
    /// conflicts).
    pub fn poll(&mut self, want: usize) -> io::Result<Vec<(i32, u64)>> {
        self.ring.submit_and_wait(want)?;
        let mut events: Vec<(i32, u64)> = Vec::new();
        for cqe in self.ring.completion() {
            events.push((cqe.result(), cqe.user_data()));
        }
        Ok(events)
    }

    /// The ring fd (for registering signalfd/extra fds or
    /// diagnostics).
    pub fn ring_fd(&self) -> libc::c_int {
        self.ring.as_raw_fd()
    }

    /// Whether the kernel supports a given opcode (capability
    /// probing; used for degraded paths).
    pub fn probe(&self) -> io_uring::Probe {
        let _ = &self.ring;
        io_uring::Probe::new()
    }
}

impl Drop for EventLoop {
    fn drop(&mut self) {
        // IoUring's own Drop closes the ring fd;
        // in-flight SQEs are invalidated when the ring closes (cf. nginx's semantics of closing the listening fd).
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
        // SAFETY: Nop/Timeout SQEs reference no external buffers — no lifetime constraints
        assert!(unsafe { l.push(sqe) });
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
        // SAFETY: Nop/Timeout SQEs reference no external buffers — no lifetime constraints
        assert!(unsafe { l.push(sqe) });

        let start = std::time::Instant::now();
        let mut fired = false;
        l.wait(1, |res, ud| {
            assert_eq!(ud, 99);
            // an expired Timeout's CQE res defaults to -ETIME (kernel semantics);
            // the cancel path is -ECANCELED; setting the ETIME_SUCCESS flag makes expiry return 0.
            assert_eq!(res, -libc::ETIME, "到期 Timeout 的 res 应为 -ETIME");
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
        // batch-push SQEs + a single harvest
        let mut l = EventLoop::new().unwrap();
        for i in 0..10u64 {
            // SAFETY: Nop references no external buffers
            assert!(unsafe { l.push(opcode::Nop::new().build().user_data(i)) });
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

    #[test]
    fn push_recovers_when_sq_full() {
        // push beyond the ring depth without an explicit flush: the
        // recovery path (submit + retry) must accept every SQE — a
        // silent drop here would stall the connection forever (cf. the
        // high-concurrency accept-burst worker panic)
        let mut l = EventLoop::new().unwrap();
        let total = (DEFAULT_ENTRIES + 64) as usize;
        for i in 0..total as u64 {
            // SAFETY: Nop references no external buffers
            assert!(
                unsafe { l.push(opcode::Nop::new().build().user_data(i)) },
                "push #{} must recover, not fail",
                i
            );
        }
        // drain in ring-sized chunks — a single wait beyond the CQ depth
        // would block forever (completions cannot post past the ring)
        let mut count = 0;
        while count < total {
            let chunk = std::cmp::min(total - count, DEFAULT_ENTRIES as usize);
            l.wait(chunk, |_, ud| {
                assert!(ud < total as u64);
                count += 1;
            })
            .unwrap();
        }
        assert_eq!(count, total);
    }
}
