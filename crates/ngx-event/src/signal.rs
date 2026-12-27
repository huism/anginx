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
    sigaddset, sigemptyset, signalfd, signalfd_siginfo, sigprocmask, SIGCHLD, SIGHUP, SIGQUIT,
    SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH, SIG_BLOCK,
};

/// master 进程信号集（对照 ngx_signal.c 中 master 使用的信号）。
pub const MASTER_SIGNALS: [libc::c_int; 7] = [
    SIGHUP, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH, SIGCHLD,
];

/// worker 进程信号集（对照 ngx_worker_process_init：worker 不处理 SIGHUP/SIGUSR2）。
pub const WORKER_SIGNALS: [libc::c_int; 4] = [SIGQUIT, SIGTERM, SIGUSR1, SIGWINCH];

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
        SIGUSR1 => "SIGUSR1",
        SIGUSR2 => "SIGUSR2",
        SIGWINCH => "SIGWINCH",
        SIGCHLD => "SIGCHLD",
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
}
