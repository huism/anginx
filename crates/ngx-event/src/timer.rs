//! 定时器。
//!
//! 对照 nginx `src/event/ngx_event_timer.c` / `ngx_add_timer` 语义：
//! nginx 用红黑树 + 堆组织定时器，epoll_wait 超时参数取最近到期时间。
//!
//! M1 决策（见 docs/architecture.md 未决问题）：
//! 采用 **per-task `IORING_OP_TIMEOUT` SQE** 方案——每个定时任务一个
//! 可取消的 Timeout 操作（`TimeoutRemove` 取消，对照 ngx_del_timer），
//! 由内核维护到期，无需用户态时间轮。性能对比留待 M9 基准测试。

use std::time::Duration;

use io_uring::opcode;
use io_uring::squeue;
use io_uring::types::{TimeoutFlags, Timespec};

/// Duration → io_uring Timespec。
pub fn timespec(d: Duration) -> Timespec {
    d.into()
}

/// 构造一次性 Timeout SQE。
///
/// CQE 语义（内核默认）：**到期 res = -ETIME**；被 [`remove`] 取消
/// res = -ECANCELED。如需到期返回 0，构造时加
/// `types::TimeoutFlags::ETIME_SUCCESS`。
/// M2 连接超时处理据此区分"超时"与"取消"。
///
/// # 生命周期纪律（重要）
///
/// SQE 持有 `*const Timespec`，内核在 **SQE 处理时**（提交之后）才读取
/// timespec 内容。调用方必须保证 `ts` 存活至提交与处理完成：
/// 推荐将 Timespec 存于长生命周期对象（堆/结构体字段，注意对象
/// move 后栈字段地址会变，堆地址稳定）；切勿传临时局部变量的引用。
///
/// 对照 `ngx_add_timer(ev, timer)`：注册一个到期回调。
pub fn one_shot(ts: &Timespec, user_data: u64) -> squeue::Entry {
    opcode::Timeout::new(ts).build().user_data(user_data)
}

/// 构造周期性 Timeout SQE（每 `ts` 周期到期一次，count 为重复次数，
/// 0 = 无限重复，直到 TimeoutRemove）。生命周期纪律同 [`one_shot`]。
///
/// 对照 nginx 周期任务（如 ngx_event_timer 的周期检查）语义。
pub fn periodic(ts: &Timespec, count: u32, user_data: u64) -> squeue::Entry {
    opcode::Timeout::new(ts)
        .count(count)
        .flags(TimeoutFlags::MULTISHOT)
        .build()
        .user_data(user_data)
}

/// 构造取消 Timeout 的 SQE（对照 `ngx_del_timer`）。
///
/// `target_user_data`：原 Timeout/Periodic SQE 的 user_data（内核据此定位请求）。
/// `self_user_data`：本取消操作自身 CQE 的 user_data（确认用）。
///
/// 被取消的 Timeout 其 CQE 返回 `-ECANCELED`。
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
        // Timespec 内部字段私有，仅验证构造不 panic；
        // 精确值由 ring 集成测试（timeout_fires）间接验证。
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
        // 长超时 + 立即取消：原 Timeout CQE 应返回 -ECANCELED
        let mut l = EventLoop::new().unwrap();
        let ts = timespec(Duration::from_secs(10));
        // SAFETY: ts 为局部变量，存活期覆盖 flush（内核在 SQE 处理时
        // 才读取 timespec 内容并复制）；TimeoutRemove 无缓冲引用。
        assert!(unsafe { l.push(opcode::Timeout::new(&ts).build().user_data(1)) });
        assert!(unsafe { l.push(remove(1, 2)) });
        l.flush().unwrap();

        let mut got_cancel = false;
        let mut got_ack = false;
        l.wait(2, |res, ud| match ud {
            1 => {
                assert_eq!(res, -(libc::ECANCELED as i32));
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
