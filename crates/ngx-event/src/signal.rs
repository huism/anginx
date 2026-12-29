//! # Signal handling
//!
//! Mirrors nginx `src/os/unix/ngx_signal.c` + `src/core/nginx.c`
//! signal sets:
//!
//! - master watches: SIGHUP (reload), SIGQUIT (quit), SIGTERM
//!   (stop), SIGUSR1 (reopen logs), SIGUSR2 (binary upgrade),
//!   SIGWINCH, SIGCHLD
//! - worker watches: SIGQUIT, SIGTERM, SIGUSR1, SIGWINCH (SIGHUP is
//!   handled by the master)
//!
//! Implementation: nginx uses a self-pipe (`ngx_signal_process`
//! writes to a pipe, the event loop reads it); this project uses
//! **signalfd** (the kernel queues signals as fd-readable events),
//! registered directly into io_uring — one less userspace hop.
//!
//! Note: signalfd only works when the corresponding signals are
//! blocked (`SIG_BLOCK`); otherwise they take default dispositions
//! (e.g. terminate the process). [`SignalWatcher::new`] blocks the
//! set automatically.
//!
//! ```
//! use ngx_event::signal::{signal_from_name, signal_name, WORKER_SIGNALS};
//!
//! assert_eq!(signal_from_name("reload"), Some(libc::SIGHUP));
//! assert_eq!(signal_name(libc::SIGUSR1), "SIGUSR1");
//! assert_eq!(WORKER_SIGNALS.len(), 4);
//! ```

use std::io;
use std::mem;
use std::os::unix::io::RawFd;

use libc::{
    sigaddset, sigemptyset, signalfd, signalfd_siginfo, sigprocmask, SIGALRM, SIGCHLD, SIGHUP,
    SIGINT, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH, SIG_BLOCK,
};

/// Master process signal set (mirrors the `sigprocmask` block set of
/// `ngx_master_process_cycle`: CHLD/INT/HUP (reconfigure)/USR1
/// (reopen)/WINCH (noaccept)/TERM (terminate)/QUIT (shutdown)/USR2
/// (changebin). SIGALRM backs the terminate-escalation backoff timer
/// (mirrors nginx's `setitimer(ITIMER_REAL)` → `ngx_sigalrm`). SIGIO
/// is nginx async-IO specific and not needed here.
pub const MASTER_SIGNALS: [libc::c_int; 9] = [
    SIGHUP, SIGQUIT, SIGTERM, SIGINT, SIGUSR1, SIGUSR2, SIGWINCH, SIGCHLD, SIGALRM,
];

/// Worker process signal set (mirrors `ngx_worker_process_init`:
/// workers do not handle SIGHUP/SIGUSR2).
pub const WORKER_SIGNALS: [libc::c_int; 4] = [SIGQUIT, SIGTERM, SIGUSR1, SIGWINCH];

/// Map a `-s` signal name to its number (mirrors the signals table
/// of `ngx_os_signal_process`: reload→SIGHUP, reopen→SIGUSR1,
/// stop→SIGTERM, quit→SIGQUIT).
///
/// ```
/// use ngx_event::signal::signal_from_name;
///
/// assert_eq!(signal_from_name("stop"), Some(libc::SIGTERM));
/// assert_eq!(signal_from_name("bogus"), None);
/// ```
pub fn signal_from_name(name: &str) -> Option<libc::c_int> {
    match name {
        "reload" => Some(SIGHUP),
        "reopen" => Some(SIGUSR1),
        "stop" => Some(SIGTERM),
        "quit" => Some(SIGQUIT),
        _ => None,
    }
}

/// Set the signal mask to exactly the given set (`SIG_SETMASK`).
///
/// Mirrors `ngx_worker_process_init` resetting the inherited mask: a
/// worker forked from the master carries the master's blocked set and
/// must reset before creating its signalfd, otherwise unhandled
/// signals stay pending forever.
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

/// Send a signal to a process (mirrors `ngx_os_signal_process`'s
/// `kill(pid, signo)`).
pub fn kill_pid(pid: libc::pid_t, sig: libc::c_int) -> io::Result<()> {
    let r = unsafe { libc::kill(pid, sig) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// signalfd wrapper: owns the signal fd for event-loop registration.
pub struct SignalWatcher {
    fd: RawFd,
}

impl SignalWatcher {
    /// Create the signalfd and block the given signal set.
    ///
    /// `signals` is usually [`MASTER_SIGNALS`] or [`WORKER_SIGNALS`].
    ///
    /// ```
    /// use ngx_event::signal::{SignalWatcher, WORKER_SIGNALS};
    ///
    /// let w = SignalWatcher::new(&WORKER_SIGNALS).unwrap();
    /// assert!(w.fd() >= 0);
    /// ```
    pub fn new(signals: &[libc::c_int]) -> io::Result<Self> {
        unsafe {
            let mut mask: libc::sigset_t = mem::zeroed();
            sigemptyset(&mut mask);
            for &sig in signals {
                sigaddset(&mut mask, sig);
            }
            // block the signals: prevent the default disposition (terminate / terminal hangup) and queue them via signalfd instead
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

    /// The signal fd (register into io_uring: Read SQE or PollAdd).
    pub fn fd(&self) -> RawFd {
        self.fd
    }

    /// Read one signal event (mirrors `ngx_signal_process`'s read
    /// loop).
    ///
    /// Non-blocking behavior is the caller's responsibility via the
    /// event loop (call only when the CQE reports readability).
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

/// Signal name (as used in nginx error/notice messages, e.g.
/// "siganal %V"). Unknown numbers render as `SIG?`.
///
/// ```
/// use ngx_event::signal::signal_name;
///
/// assert_eq!(signal_name(libc::SIGHUP), "SIGHUP");
/// assert_eq!(signal_name(999), "SIG?");
/// ```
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

        // send SIGUSR1 to self — signalfd should become readable
        unsafe {
            assert_eq!(libc::raise(libc::SIGUSR1), 0);
        }

        // signalfd becomes readable after the signal arrives; poll and wait briefly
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

    /// `-s` name mapping (mirrors the signals table of
    /// ngx_os_signal_process)
    #[test]
    fn signal_name_mapping() {
        assert_eq!(signal_from_name("reload"), Some(SIGHUP));
        assert_eq!(signal_from_name("reopen"), Some(SIGUSR1));
        assert_eq!(signal_from_name("stop"), Some(SIGTERM));
        assert_eq!(signal_from_name("quit"), Some(SIGQUIT));
        assert_eq!(signal_from_name("bogus"), None);
    }

    /// kill a nonexistent pid → ESRCH
    #[test]
    fn kill_missing_pid() {
        // a large pid other than 1 does not exist (no real signal is sent)
        let r = kill_pid(4_000_000, SIGTERM);
        assert!(r.is_err());
    }

    /// signal_name arm coverage (every MASTER_SIGNALS member has a
    /// name; unknown → SIG?)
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

    /// mask_only (SIG_SETMASK) takes effect: the target signals enter
    /// the blocked set. Mirrors ngx_worker_process_init's mask reset
    /// — master.rs's fork_worker relies on this path (a fork inherits
    /// the master's blocked set and must reset it before creating the
    /// signalfd). Signal masks are thread-local (pthread_sigmask
    /// semantics), so changes inside the test thread do not affect
    /// other tests.
    #[test]
    fn mask_only_blocks_signals() {
        mask_only(&[SIGUSR1, SIGTERM]).expect("mask_only");
        // read the current mask: SIG_UNBLOCK + empty set = no-op, only retrieving the old mask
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

    /// Empty-signal-set signalfd: created legally (fd never readable)
    /// — defensive path
    #[test]
    fn watcher_empty_mask_ok() {
        let w = SignalWatcher::new(&[]).expect("空掩码 signalfd 应合法");
        assert!(w.fd() >= 0);
    }
}
