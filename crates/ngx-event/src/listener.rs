//! # Listening socket management
//!
//! Mirrors nginx `src/core/ngx_connection.c`'s `ngx_create_listen` /
//! `ngx_open_listen`:
//!
//! - `socket` + `SO_REUSEADDR` (always set by nginx; `SO_REUSEPORT`
//!   is set on top when the `reuseport` listen parameter is given —
//!   [`Listener::bind_reuseport`])
//! - `bind` + `listen(backlog)` with backlog mirroring
//!   `NGX_LISTEN_BACKLOG = 511`
//! - non-blocking mode (mirrors `ngx_nonblocking`; not strictly
//!   required under io_uring, kept for semantic parity)
//!
//! ```no_run
//! use std::net::SocketAddr;
//! use ngx_event::listener::Listener;
//!
//! let l = Listener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
//! println!("listening on {}", l.addr);
//! ```

use std::io;
use std::mem;
use std::net::SocketAddr;
use std::os::unix::io::RawFd;

use libc::{sockaddr, sockaddr_storage, socklen_t};

/// Mirrors nginx `NGX_LISTEN_BACKLOG` (src/core/ngx_connection.h).
pub const NGX_LISTEN_BACKLOG: i32 = 511;

/// A listening socket — the core subset of nginx `ngx_listening_t`.
///
/// Owns the fd; dropping closes it — unless ownership was handed over
/// via [`Listener::detach`] (the reload fd-reuse path, cf.
/// `ngx_listening_t.remain`).
pub struct Listener {
    fd: RawFd,
    /// Actual bound address (read back after the kernel assigns a
    /// port for `port: 0`).
    pub addr: SocketAddr,
}

impl Listener {
    /// Bind with the default backlog (mirrors `NGX_LISTEN_BACKLOG`).
    pub fn bind(addr: SocketAddr) -> io::Result<Self> {
        Self::bind_with_backlog(addr, NGX_LISTEN_BACKLOG)
    }

    /// Bind with SO_REUSEPORT set (mirrors the `listen ... reuseport`
    /// parameter — ngx_listening_t.reuseport; the kernel may
    /// distribute connections across independently bound sockets
    /// carrying the flag).
    pub fn bind_reuseport(addr: SocketAddr) -> io::Result<Self> {
        Self::bind_with_flags(addr, NGX_LISTEN_BACKLOG, true)
    }

    /// Create the listening socket: socket → SO_REUSEADDR → bind →
    /// listen → non-blocking. On any failure the fd is closed before
    /// returning the error.
    pub fn bind_with_backlog(addr: SocketAddr, backlog: i32) -> io::Result<Self> {
        Self::bind_with_flags(addr, backlog, false)
    }

    fn bind_with_flags(addr: SocketAddr, backlog: i32, reuseport: bool) -> io::Result<Self> {
        let (domain, sa, sa_len) = to_sockaddr(addr)?;

        let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let result = (|| -> io::Result<()> {
            // SO_REUSEADDR (cf. the setsockopt before nginx's ngx_open_listen)
            let one: libc::c_int = 1;
            setsockopt_checked(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, &one)?;
            // SO_REUSEPORT (cf. the listen reuseport parameter — the ls->reuseport
            // branch of ngx_open_listen)
            if reuseport {
                setsockopt_checked(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, &one)?;
            }

            // bind
            let r = unsafe {
                libc::bind(
                    fd,
                    &sa as *const sockaddr_storage as *const sockaddr,
                    sa_len,
                )
            };
            if r < 0 {
                return Err(io::Error::last_os_error());
            }

            // listen
            if unsafe { libc::listen(fd, backlog) } < 0 {
                return Err(io::Error::last_os_error());
            }

            // non-blocking (cf. ngx_nonblocking)
            set_nonblocking(fd)?;
            Ok(())
        })();

        if let Err(e) = result {
            unsafe {
                libc::close(fd);
            }
            return Err(e);
        }

        // read back the actual address (the :0 port scenario — needed by integration tests)
        let actual = local_addr(fd)?;
        Ok(Listener { fd, addr: actual })
    }

    /// Construct from an existing fd (ownership taken — `Drop`
    /// closes it). Fork-inheritance scenario: the master binds and
    /// worker children share the same listen fd (mirrors nginx's
    /// master-binds / worker-inherits model).
    pub fn from_raw_fd(fd: RawFd, addr: SocketAddr) -> Self {
        Listener { fd, addr }
    }

    /// The underlying fd.
    pub fn fd(&self) -> RawFd {
        self.fd
    }

    /// Relinquish ownership of the fd without closing it — the socket
    /// outlives this object (cf. `ngx_listening_t.remain`: a reload-reused
    /// old entry no longer owns the socket; the inheriting new entry takes
    /// ownership via [`Listener::from_raw_fd`]).
    pub fn detach(&mut self) {
        self.fd = -1;
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

fn setsockopt_checked<T>(
    fd: RawFd,
    level: libc::c_int,
    name: libc::c_int,
    val: &T,
) -> io::Result<()> {
    let r = unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            val as *const T as *const _,
            mem::size_of::<T>() as socklen_t,
        )
    };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Read back the local address via getsockname.
fn local_addr(fd: RawFd) -> io::Result<SocketAddr> {
    let mut storage: sockaddr_storage = unsafe { mem::zeroed() };
    let mut len: socklen_t = mem::size_of::<sockaddr_storage>() as socklen_t;
    let r = unsafe {
        libc::getsockname(
            fd,
            &mut storage as *mut sockaddr_storage as *mut sockaddr,
            &mut len,
        )
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    from_sockaddr(&storage, len)
}

/// Convert a [`SocketAddr`] to `(domain, sockaddr_storage, len)`.
///
/// Public for reuse by ngx-http's http_server (proxy upstream
/// connections).
///
/// ```
/// use std::net::SocketAddr;
/// use ngx_event::listener::to_sockaddr;
///
/// let (domain, _sa, _len) = to_sockaddr("127.0.0.1:80".parse::<SocketAddr>().unwrap()).unwrap();
/// assert_eq!(domain, libc::AF_INET as i32);
/// ```
pub fn to_sockaddr(addr: SocketAddr) -> io::Result<(libc::c_int, sockaddr_storage, socklen_t)> {
    let mut storage: sockaddr_storage = unsafe { mem::zeroed() };
    match addr {
        SocketAddr::V4(v4) => {
            let sa = unsafe {
                &mut *((&mut storage) as *mut sockaddr_storage as *mut libc::sockaddr_in)
            };
            sa.sin_family = libc::AF_INET as _;
            sa.sin_port = v4.port().to_be();
            sa.sin_addr.s_addr = u32::from(*v4.ip()).to_be();
            let len = mem::size_of::<libc::sockaddr_in>() as socklen_t;
            Ok((libc::AF_INET, storage, len))
        }
        SocketAddr::V6(v6) => {
            let sa = unsafe {
                &mut *((&mut storage) as *mut sockaddr_storage as *mut libc::sockaddr_in6)
            };
            sa.sin6_family = libc::AF_INET6 as _;
            sa.sin6_port = v6.port().to_be();
            // in6_addr: the 16 bytes laid out in network byte order
            let octets = v6.ip().octets();
            for (dst, src) in sa.sin6_addr.s6_addr.iter_mut().zip(octets.iter()) {
                *dst = *src;
            }
            let len = mem::size_of::<libc::sockaddr_in6>() as socklen_t;
            Ok((libc::AF_INET6, storage, len))
        }
    }
}

/// Build an AF_UNIX `sockaddr_un` inside a `sockaddr_storage` for a
/// unix-socket endpoint (cf. the vendor's `ngx_sockaddr_t` unix family —
/// `fastcgi_pass unix:/path`). Returns `(AF_UNIX, storage, len)`.
///
/// ```
/// use ngx_event::listener::to_sockaddr_unix;
/// let (domain, _sa, _len) =
///     to_sockaddr_unix(std::path::Path::new("/tmp/x.sock")).unwrap();
/// assert_eq!(domain, libc::AF_UNIX);
/// ```
pub fn to_sockaddr_unix(
    path: &std::path::Path,
) -> io::Result<(libc::c_int, sockaddr_storage, socklen_t)> {
    use std::os::unix::ffi::OsStrExt;
    let mut storage: sockaddr_storage = unsafe { mem::zeroed() };
    let sa = unsafe { &mut *((&mut storage) as *mut sockaddr_storage as *mut libc::sockaddr_un) };
    sa.sun_family = libc::AF_UNIX as _;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= sa.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unix socket path too long",
        ));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            // c_char signedness varies by target (i8 on x86_64, u8 on
            // aarch64) — cast through .cast() so the copy is type-stable
            // across architectures without an `as` cast clippy flags
            sa.sun_path.as_mut_ptr().cast::<u8>(),
            bytes.len(),
        );
        sa.sun_path[bytes.len()] = 0;
    }
    let len = mem::size_of::<libc::sockaddr_un>() as socklen_t;
    Ok((libc::AF_UNIX, storage, len))
}

/// Convert a `sockaddr_storage` back to a [`SocketAddr`] (for
/// `local_addr`/`getpeername`). Public for reuse by ngx-http's
/// http_server.
///
/// ```
/// use std::net::SocketAddr;
/// use ngx_event::listener::{from_sockaddr, to_sockaddr};
///
/// let a: SocketAddr = "127.0.0.1:8080".parse().unwrap();
/// let (_d, sa, len) = to_sockaddr(a).unwrap();
/// assert_eq!(from_sockaddr(&sa, len).unwrap(), a);
/// ```
pub fn from_sockaddr(storage: &sockaddr_storage, _len: socklen_t) -> io::Result<SocketAddr> {
    // determine the family via sockaddr_storage's ss_family
    let family = unsafe { *(storage as *const sockaddr_storage as *const libc::sa_family_t) };
    match family as libc::c_int {
        f if f == libc::AF_INET => {
            let sa = unsafe { &*(storage as *const sockaddr_storage as *const libc::sockaddr_in) };
            Ok(SocketAddr::new(
                std::net::Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr)).into(),
                u16::from_be(sa.sin_port),
            ))
        }
        f if f == libc::AF_INET6 => {
            let sa = unsafe { &*(storage as *const sockaddr_storage as *const libc::sockaddr_in6) };
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&sa.sin6_addr.s6_addr);
            Ok(SocketAddr::new(
                std::net::Ipv6Addr::from(octets).into(),
                u16::from_be(sa.sin6_port),
            ))
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected address family {}", other),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::ptr;

    #[test]
    fn bind_localhost_v4() {
        let l = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        assert!(l.fd() >= 0);
        assert_ne!(l.addr.port(), 0, "内核应分配实际端口");
        assert_eq!(l.addr.ip().to_string(), "127.0.0.1");
    }

    /// to_sockaddr_unix builds an AF_UNIX sockaddr_un (cf. the vendor's
    /// unix-family ngx_sockaddr_t): family, length, the NUL-terminated
    /// path, and an over-long path rejected.
    #[test]
    fn to_sockaddr_unix_builds_sockaddr_un() {
        let (domain, sa, len) = to_sockaddr_unix(std::path::Path::new("/tmp/fcgi-x.sock")).unwrap();
        assert_eq!(domain, libc::AF_UNIX);
        assert_eq!(
            len,
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t
        );
        let sun = unsafe { &*(&sa as *const sockaddr_storage as *const libc::sockaddr_un) };
        assert_eq!(sun.sun_family as i32, libc::AF_UNIX);
        // the path is stored NUL-terminated in sun_path
        let stored =
            unsafe { std::ffi::CStr::from_ptr(sun.sun_path.as_ptr() as *const libc::c_char) };
        assert_eq!(stored.to_bytes(), b"/tmp/fcgi-x.sock");
        // over-long path rejected (sun_path capacity)
        assert!(to_sockaddr_unix(std::path::Path::new(&"a".repeat(200))).is_err());
    }

    #[test]
    fn bind_localhost_v6() {
        let l = Listener::bind("[::1]:0".parse().unwrap()).unwrap();
        assert!(l.fd() >= 0);
        assert_eq!(l.addr.ip().to_string(), "::1");
    }

    #[test]
    fn nonblocking_flag_set() {
        let l = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let flags = unsafe { libc::fcntl(l.fd(), libc::F_GETFL, 0) };
        assert_ne!(
            flags & libc::O_NONBLOCK,
            0,
            "应为非阻塞（对照 ngx_nonblocking）"
        );
    }

    /// SO_REUSEPORT flag set (cf. the listen reuseport parameter —
    /// ngx_listening_t.reuseport; verified via getsockopt).
    #[test]
    fn bind_reuseport_flag() {
        let l = Listener::bind_reuseport("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut val: libc::c_int = 0;
        let mut olen = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let r = unsafe {
            libc::getsockopt(
                l.fd(),
                libc::SOL_SOCKET,
                libc::SO_REUSEPORT,
                &mut val as *mut _ as *mut libc::c_void,
                &mut olen,
            )
        };
        assert_eq!(r, 0);
        assert_eq!(val, 1, "SO_REUSEPORT 应置位");
        // cf.: a plain bind does not set the flag
        let l2 = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut val2: libc::c_int = 1;
        unsafe {
            libc::getsockopt(
                l2.fd(),
                libc::SOL_SOCKET,
                libc::SO_REUSEPORT,
                &mut val2 as *mut _ as *mut libc::c_void,
                &mut olen,
            );
        }
        assert_eq!(val2, 0, "普通 bind 不置 SO_REUSEPORT");
    }

    #[test]
    fn accept_and_echo_libc_level() {
        // libc-level accept verification (io_uring accept is integrated at the http layer)
        let l = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut stream = std::net::TcpStream::connect(l.addr).unwrap();

        // non-blocking accept: the connection is already queued (enqueue happens when connect completes)
        let mut attempts = 0;
        let fd = loop {
            let fd = unsafe { libc::accept(l.fd(), ptr::null_mut(), ptr::null_mut()) };
            if fd >= 0 {
                break fd;
            }
            let e = io::Error::last_os_error();
            assert!(
                e.raw_os_error() == Some(libc::EAGAIN)
                    || e.raw_os_error() == Some(libc::EWOULDBLOCK),
                "accept 意外错误: {}",
                e
            );
            attempts += 1;
            assert!(attempts < 1000, "accept 持续 EAGAIN");
            std::thread::sleep(std::time::Duration::from_millis(1));
        };

        // echo round-trip
        stream.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        unsafe {
            let mut used = 0;
            while used < 4 {
                let n = libc::read(fd, &mut buf[used] as *mut u8 as *mut _, 4 - used);
                assert!(n > 0);
                used += n as usize;
            }
        }
        assert_eq!(&buf, b"ping");

        unsafe {
            libc::write(fd, b"pong".as_ptr() as *const _, 4);
            libc::close(fd);
        }
        let mut resp = [0u8; 4];
        stream.read_exact(&mut resp).unwrap();
        assert_eq!(&resp, b"pong");
    }

    #[test]
    fn reuseaddr_allows_rebind() {
        // SO_REUSEADDR: rebind the same port after TIME_WAIT (cf. nginx semantics)
        let l1 = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = l1.addr.port();
        drop(l1);
        let l2 = Listener::bind_with_backlog(
            format!("127.0.0.1:{}", port).parse().unwrap(),
            NGX_LISTEN_BACKLOG,
        )
        .unwrap();
        assert_eq!(l2.addr.port(), port);
    }
}
