//! 信号处理。
//!
//! 对照 nginx `src/os/unix/ngx_signal.c` + `src/core/nginx.c` 信号集：
//! - master 关注：SIGHUP(reload)、SIGQUIT(quit)、SIGTERM(stop)、
//!   SIGUSR1(reopen logs)、SIGUSR2(binary upgrade)、SIGWINCH、SIGCHLD
//! - worker 关注：SIGQUIT、SIGTERM、SIGUSR1、SIGWINCH（SIGHUP 由 master 处理）
//!
//! 实现方式：nginx 用"信号管道"（ngx_signal_process 写 pipe，事件循环读）；
//! 本项目用 **signalfd**（内核将信号排队为 fd 可读事件），
//! 直接注册进 io_uring，减少一次用户态转发。
//!
//! 注意：signalfd 生效前提是相应信号被阻塞（SIG_BLOCK），
//! 否则信号走默认处置（如终止进程）。本模块创建时自动阻塞信号集。

use std::io;
use std::mem;
use std::os::unix::io::RawFd;

use libc::{
    sigaddset, sigemptyset, signalfd, signalfd_siginfo, sigprocmask, SIGALRM, SIGCHLD, SIGHUP,
    SIGINT, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH, SIG_BLOCK,
};

/// master 进程信号集（对照 ngx_master_process_cycle 的 sigprocmask 块集：
/// CHLD/INT/HUP(reconfigure)/USR1(reopen)/WINCH(noaccept)/TERM(terminate)/
/// QUIT(shutdown)/USR2(changebin)；SIGALRM 为 terminate escalation 的
/// 退避定时器（对照 nginx 的 setitimer(ITIMER_REAL) → ngx_sigalrm）；
/// SIGIO 为 nginx 异步 IO 专用，本项目不需要）。
pub const MASTER_SIGNALS: [libc::c_int; 9] = [
    SIGHUP, SIGQUIT, SIGTERM, SIGINT, SIGUSR1, SIGUSR2, SIGWINCH, SIGCHLD, SIGALRM,
];

/// worker 进程信号集（对照 ngx_worker_process_init：worker 不处理 SIGHUP/SIGUSR2）。
pub const WORKER_SIGNALS: [libc::c_int; 4] = [SIGQUIT, SIGTERM, SIGUSR1, SIGWINCH];

/// `-s` 信号名 → 信号号（对照 ngx_os_signal_process 的 signals 表：
/// reload→SIGHUP、reopen→SIGUSR1、stop→SIGTERM、quit→SIGQUIT）。
pub fn signal_from_name(name: &str) -> Option<libc::c_int> {
    match name {
        "reload" => Some(SIGHUP),
        "reopen" => Some(SIGUSR1),
        "stop" => Some(SIGTERM),
        "quit" => Some(SIGQUIT),
        _ => None,
    }
}

/// 仅设置信号掩码为指定集合（SIG_SETMASK；对照 ngx_worker_process_init
/// 重置继承掩码——fork 自 master 的 worker 携带 master 的块集，须先
/// 重置再建 signalfd，否则未处理信号永挂起）。
pub fn mask_only(signals: &[libc::c_int]) -> io::Result<()> {
    unsafe {
        let mut mask: libc::sigset_t = mem::zeroed();
        sigemptyset(&mut mask);
        for &sig in signals {
            sigaddset(&mut mask, sig);
        }
        if sigprocmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// 向进程发信号（对照 ngx_os_signal_process 的 kill(pid, signo)）。
pub fn kill_pid(pid: libc::pid_t, sig: libc::c_int) -> io::Result<()> {
    let r = unsafe { libc::kill(pid, sig) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// signalfd 封装：持有信号 fd，供事件循环注册读取。
pub struct SignalWatcher {
    fd: RawFd,
}

impl SignalWatcher {
    /// 创建 signalfd 并阻塞指定信号集。
    ///
    /// `signals` 通常传 [`MASTER_SIGNALS`] 或 [`WORKER_SIGNALS`]。
    pub fn new(signals: &[libc::c_int]) -> io::Result<Self> {
        unsafe {
            let mut mask: libc::sigset_t = mem::zeroed();
            sigemptyset(&mut mask);
            for &sig in signals {
                sigaddset(&mut mask, sig);
            }
            // 阻塞信号：防止默认处置（终止/终止终端），改由 signalfd 排队
            if sigprocmask(SIG_BLOCK, &mask, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }

            let fd = signalfd(-1, &mask, libc::SFD_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(SignalWatcher { fd })
        }
    }

    /// 信号 fd（注册进 io_uring：Read SQE 或 PollAdd）。
    pub fn fd(&self) -> RawFd {
        self.fd
    }

    /// 读取一个 signal 事件（对照 ngx_signal_process 的读循环）。
    ///
    /// 非阻塞语义由调用方通过事件循环保证（CQE 可读时才调用）。
    pub fn read_signal(&self) -> io::Result<signalfd_siginfo> {
        let mut info: signalfd_siginfo = unsafe { mem::zeroed() };
        let n = unsafe {
            libc::read(
                self.fd,
                &mut info as *mut _ as *mut _,
                mem::size_of::<signalfd_siginfo>(),
            )
        };
        if n != mem::size_of::<signalfd_siginfo>() as isize {
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short read from signalfd",
            ));
        }
        Ok(info)
    }
}

impl Drop for SignalWatcher {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

/// 信号名（对照 nginx 错误/notice 消息中的信号名，如 "siganal %V"）。
pub fn signal_name(sig: libc::c_int) -> &'static str {
    match sig {
        SIGHUP => "SIGHUP",
        SIGQUIT => "SIGQUIT",
        SIGTERM => "SIGTERM",
        SIGINT => "SIGINT",
        SIGUSR1 => "SIGUSR1",
        SIGUSR2 => "SIGUSR2",
        SIGWINCH => "SIGWINCH",
        SIGCHLD => "SIGCHLD",
        SIGALRM => "SIGALRM",
        _ => "SIG?",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_and_read_signal() {
        let watcher = SignalWatcher::new(&MASTER_SIGNALS).expect("signalfd 创建失败");
        assert!(watcher.fd() >= 0);

        // 给自己发 SIGUSR1，signalfd 应可读
        unsafe {
            assert_eq!(libc::raise(libc::SIGUSR1), 0);
        }

        // signalfd 在信号到达后可读；轮询等待短暂时间
        let info = {
            let mut waited = 0;
            loop {
                let mut pfd = libc::pollfd {
                    fd: watcher.fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let r = unsafe { libc::poll(&mut pfd, 1, 100) };
                if r > 0 {
                    break watcher.read_signal().expect("read signalfd");
                }
                waited += 100;
                assert!(waited < 2000, "等待信号超时");
            }
        };

        assert_eq!(info.ssi_signo as libc::c_int, SIGUSR1);
        assert_eq!(signal_name(info.ssi_signo as libc::c_int), "SIGUSR1");
    }

    #[test]
    fn signal_names() {
        assert_eq!(signal_name(SIGHUP), "SIGHUP");
        assert_eq!(signal_name(SIGWINCH), "SIGWINCH");
        assert_eq!(signal_name(999), "SIG?");
    }

    /// `-s` 名映射（对照 ngx_os_signal_process signals 表）
    #[test]
    fn signal_name_mapping() {
        assert_eq!(signal_from_name("reload"), Some(SIGHUP));
        assert_eq!(signal_from_name("reopen"), Some(SIGUSR1));
        assert_eq!(signal_from_name("stop"), Some(SIGTERM));
        assert_eq!(signal_from_name("quit"), Some(SIGQUIT));
        assert_eq!(signal_from_name("bogus"), None);
    }

    /// kill 不存在的 pid → ESRCH
    #[test]
    fn kill_missing_pid() {
        // pid 1 之外的大数 pid 不存在（不发真实信号）
        let r = kill_pid(4_000_000, SIGTERM);
        assert!(r.is_err());
    }

    /// signal_name 全臂覆盖（MASTER_SIGNALS 每个信号有名；未知 → SIG?）
    #[test]
    fn signal_names_all_master_set() {
        for &sig in &MASTER_SIGNALS {
            let name = signal_name(sig);
            assert_ne!(name, "SIG?", "MASTER_SIGNALS 成员缺名: {}", sig);
        }
        assert_eq!(signal_name(SIGHUP), "SIGHUP");
        assert_eq!(signal_name(SIGQUIT), "SIGQUIT");
        assert_eq!(signal_name(SIGTERM), "SIGTERM");
        assert_eq!(signal_name(SIGINT), "SIGINT");
        assert_eq!(signal_name(SIGUSR1), "SIGUSR1");
        assert_eq!(signal_name(SIGUSR2), "SIGUSR2");
        assert_eq!(signal_name(SIGWINCH), "SIGWINCH");
        assert_eq!(signal_name(SIGCHLD), "SIGCHLD");
    }

    /// mask_only（SIG_SETMASK）生效：目标信号进入阻塞集。
    /// 对照 ngx_worker_process_init 掩码重置——master.rs fork_worker
    /// 依赖此路径（fork 继承 master 块集，须先重置再建 signalfd）。
    /// 信号掩码为线程局部（pthread_sigmask 语义），测试线程内修改
    /// 不影响其他测试。
    #[test]
    fn mask_only_blocks_signals() {
        mask_only(&[SIGUSR1, SIGTERM]).expect("mask_only");
        // 读当前掩码：SIG_UNBLOCK + 空集 = 无操作，仅取回旧掩码
        let mut empty: libc::sigset_t = unsafe { mem::zeroed() };
        let mut old: libc::sigset_t = unsafe { mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut empty);
            libc::sigemptyset(&mut old);
            assert_eq!(libc::sigprocmask(libc::SIG_UNBLOCK, &empty, &mut old), 0);
        }
        assert_eq!(unsafe { libc::sigismember(&old, SIGUSR1) }, 1);
        assert_eq!(unsafe { libc::sigismember(&old, SIGTERM) }, 1);
        assert_eq!(
            unsafe { libc::sigismember(&old, SIGHUP) },
            0,
            "SIGHUP 不应在掩码集"
        );
    }

    /// 空信号集 signalfd：合法创建（fd 恒不可读）——防御路径
    #[test]
    fn watcher_empty_mask_ok() {
        let w = SignalWatcher::new(&[]).expect("空掩码 signalfd 应合法");
        assert!(w.fd() >= 0);
    }
}
