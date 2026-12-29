//! # Timers
//!
//! Mirrors nginx `src/event/ngx_event_timer.c` / `ngx_add_timer`
//! semantics: nginx organizes timers with a red-black tree + heap and
//! feeds the nearest expiry into `epoll_wait`'s timeout argument.
//!
//! Design decision (recorded in docs/architecture.md): use
//! **per-task `IORING_OP_TIMEOUT` SQEs** — every timed task gets one
//! cancellable timeout operation (`TimeoutRemove` cancels it,
//! mirroring `ngx_del_timer`), with expiry maintained by the kernel
//! and no userspace time wheel. Performance comparison deferred to
//! measured in the benchmarks.
//!
//! ```no_run
//! use std::time::Duration;
//! use ngx_event::{ring::EventLoop, timer};
//!
//! let mut l = EventLoop::new().unwrap();
//! let ts = timer::timespec(Duration::from_millis(100));
//! // SAFETY: `ts` outlives the submit/processing window
//! assert!(unsafe { l.push(timer::one_shot(&ts, 42)) });
//! l.flush().unwrap();
//! l.wait(1, |_res, ud| assert_eq!(ud, 42)).unwrap();
//! ```

use std::time::Duration;

use io_uring::opcode;
use io_uring::squeue;
use io_uring::types::{TimeoutFlags, Timespec};

/// Convert a [`Duration`] into an io_uring [`Timespec`].
///
/// ```
/// use std::time::Duration;
/// use ngx_event::timer::{one_shot, timespec};
///
/// let ts = timespec(Duration::from_millis(1500));
/// // The conversion feeds io_uring timeout SQEs (see one_shot):
/// let entry = one_shot(&ts, 0);
/// assert_eq!(entry.get_user_data(), 0);
/// ```
pub fn timespec(d: Duration) -> Timespec {
    d.into()
}

/// Build a one-shot timeout SQE.
///
/// CQE semantics (kernel default): **expiry yields `res = -ETIME`**;
/// cancellation via [`remove`] yields `res = -ECANCELED`. Add
/// `types::TimeoutFlags::ETIME_SUCCESS` at construction if expiry
/// should complete with 0 instead. Connection-timeout handling
/// distinguishes "timed out" from "cancelled" on this basis.
///
/// # Lifetime discipline (important)
///
/// The SQE holds a `*const Timespec`; the kernel reads its contents
/// when the SQE is **processed** (after submission). The caller must
/// keep `ts` alive until submission and processing complete: store
/// the `Timespec` in a long-lived object (heap/struct field — note
/// moving the object changes the address of stack fields while heap
/// addresses stay stable); never pass a reference to a temporary
/// local.
///
/// Mirrors `ngx_add_timer(ev, timer)`: register one expiry callback.
///
/// ```
/// use std::time::Duration;
/// use ngx_event::timer::{one_shot, timespec};
///
/// let ts = timespec(Duration::from_millis(10));
/// let entry = one_shot(&ts, 1);
/// assert_eq!(entry.get_user_data(), 1);
/// ```
pub fn one_shot(ts: &Timespec, user_data: u64) -> squeue::Entry {
    opcode::Timeout::new(ts).build().user_data(user_data)
}

/// Build a periodic timeout SQE (fires every `ts`; `count` is the
/// repeat count, 0 = repeat indefinitely until TimeoutRemove). Same
/// lifetime discipline as [`one_shot`].
///
/// Mirrors nginx periodic tasks (e.g. ngx_event_timer's periodic
/// checks).
///
/// ```
/// use std::time::Duration;
/// use ngx_event::timer::{periodic, timespec};
///
/// let ts = timespec(Duration::from_millis(10));
/// assert_eq!(periodic(&ts, 3, 2).get_user_data(), 2);
/// ```
pub fn periodic(ts: &Timespec, count: u32, user_data: u64) -> squeue::Entry {
    opcode::Timeout::new(ts)
        .count(count)
        .flags(TimeoutFlags::MULTISHOT)
        .build()
        .user_data(user_data)
}

/// Build an SQE that cancels a timeout (mirrors `ngx_del_timer`).
///
/// - `target_user_data`: the user_data of the original
///   Timeout/Periodic SQE (the kernel uses it to locate the request)
/// - `self_user_data`: the user_data of this cancellation's own CQE
///   (acknowledgement)
///
/// The cancelled timeout's CQE completes with `-ECANCELED`.
///
/// ```
/// use ngx_event::timer::remove;
///
/// assert_eq!(remove(11, 22).get_user_data(), 22);
/// ```
pub fn remove(target_user_data: u64, self_user_data: u64) -> squeue::Entry {
    opcode::TimeoutRemove::new(target_user_data)
        .build()
        .user_data(self_user_data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::EventLoop;

    #[test]
    fn timespec_from_duration() {
        let ts = timespec(Duration::from_millis(1500));
        // Timespec's inner fields are private; only verify that construction does not panic;
        // exact values are verified indirectly by the ring integration test (timeout_fires).
        let _ = ts.sec(0);
    }

    #[test]
    fn one_shot_entry_builds() {
        let ts = timespec(Duration::from_millis(10));
        let e = one_shot(&ts, 1);
        assert_eq!(e.get_user_data(), 1);
        assert_eq!(e.get_opcode() as i32, opcode::Timeout::CODE as i32);
    }

    #[test]
    fn periodic_entry_builds() {
        let ts = timespec(Duration::from_millis(10));
        let e = periodic(&ts, 3, 2);
        assert_eq!(e.get_user_data(), 2);
    }

    #[test]
    fn remove_entry_builds() {
        let e = remove(11, 22);
        assert_eq!(e.get_user_data(), 22);
        assert_eq!(e.get_opcode() as i32, opcode::TimeoutRemove::CODE as i32);
    }

    #[test]
    fn cancel_timeout_via_ring() {
        // long timeout + immediate cancel: the original Timeout CQE should return -ECANCELED
        let mut l = EventLoop::new().unwrap();
        let ts = timespec(Duration::from_secs(10));
        // SAFETY: ts is a local variable whose lifetime covers the flush (the kernel reads
        // and copies the timespec contents while processing the SQE); TimeoutRemove holds no buffer reference.
        assert!(unsafe { l.push(opcode::Timeout::new(&ts).build().user_data(1)) });
        assert!(unsafe { l.push(remove(1, 2)) });
        l.flush().unwrap();

        let mut got_cancel = false;
        let mut got_ack = false;
        l.wait(2, |res, ud| match ud {
            1 => {
                assert_eq!(res, -libc::ECANCELED);
                got_cancel = true;
            }
            2 => got_ack = true,
            other => panic!("意外 user_data {}", other),
        })
        .unwrap();
        assert!(got_cancel, "原 Timeout 应被取消");
        assert!(got_ack, "取消操作应有确认 CQE");
    }
}
