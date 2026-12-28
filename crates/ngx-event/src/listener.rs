//! 监听 socket 管理。
//!
//! 对照 nginx `src/core/ngx_connection.c` 的 `ngx_create_listen` /
//! `ngx_open_listen`：
//! - `socket` + `SO_REUSEADDR`（nginx 总设；`SO_REUSEPORT`/reuseport 指令留后续）
//! - `bind` + `listen(backlog)`，backlog 对照 `NGX_LISTEN_BACKLOG = 511`
//! - 非阻塞模式（对照 `ngx_nonblocking`；io_uring 下非严格必需，保持语义一致）

use std::io;
use std::mem;
use std::net::SocketAddr;
use std::os::unix::io::RawFd;

use libc::{sockaddr, sockaddr_storage, socklen_t};

/// 对照 nginx `NGX_LISTEN_BACKLOG`（src/core/ngx_connection.h）。
pub const NGX_LISTEN_BACKLOG: i32 = 511;

/// 监听 socket，对照 nginx 中 `ngx_listening_t` 的核心子集。
pub struct Listener {
    fd: RawFd,
    /// 实际绑定地址（`port: 0` 时内核分配后回读）。
    pub addr: SocketAddr,
}

impl Listener {
    /// 以默认 backlog（对照 NGX_LISTEN_BACKLOG）创建监听。
    pub fn bind(addr: SocketAddr) -> io::Result<Self> {
        Self::bind_with_backlog(addr, NGX_LISTEN_BACKLOG)
    }

    /// 创建监听 socket：socket → SO_REUSEADDR → bind → listen → 非阻塞。
    pub fn bind_with_backlog(addr: SocketAddr, backlog: i32) -> io::Result<Self> {
        let (domain, sa, sa_len) = to_sockaddr(addr)?;

        let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let result = (|| -> io::Result<()> {
            // SO_REUSEADDR（对照 nginx ngx_open_listen 前的 setsockopt）
            let one: libc::c_int = 1;
            setsockopt_checked(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, &one)?;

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

            // 非阻塞（对照 ngx_nonblocking）
            set_nonblocking(fd)?;
            Ok(())
        })();

        if let Err(e) = result {
            unsafe {
                libc::close(fd);
            }
            return Err(e);
        }

        // 回读实际地址（:0 端口场景，集成测试需要）
        let actual = local_addr(fd)?;
        Ok(Listener { fd, addr: actual })
    }

    /// 从既有 fd 构造（接管所有权——Drop 关闭）。
    /// fork 继承场景：master 绑定后 worker 子进程用同一 listen fd
    /// （对照 nginx master 绑定、worker 继承 listening fd 模型）。
    pub fn from_raw_fd(fd: RawFd, addr: SocketAddr) -> Self {
        Listener { fd, addr }
    }

    pub fn fd(&self) -> RawFd {
        self.fd
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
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

/// getsockname 回读本地地址。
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

/// SocketAddr → (domain, sockaddr_storage, len)。
/// pub 供 ngx-http http_server 跨 crate 复用（proxy 上游连接）。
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
            // in6_addr：16 字节按网络序摆放
            let octets = v6.ip().octets();
            for (dst, src) in sa.sin6_addr.s6_addr.iter_mut().zip(octets.iter()) {
                *dst = *src;
            }
            let len = mem::size_of::<libc::sockaddr_in6>() as socklen_t;
            Ok((libc::AF_INET6, storage, len))
        }
    }
}

/// sockaddr_storage → SocketAddr（local_addr / getpeername 用；
/// pub 供 ngx-http http_server 跨 crate 复用）。
pub fn from_sockaddr(storage: &sockaddr_storage, _len: socklen_t) -> io::Result<SocketAddr> {
    // sockaddr_storage 的 ss_family 判断族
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

    #[test]
    fn accept_and_echo_libc_level() {
        // libc 级 accept 验证（io_uring accept 集成在 M2 后续）
        let l = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut stream = std::net::TcpStream::connect(l.addr).unwrap();

        // 非阻塞 accept：连接已在队列中（connect 完成即入队）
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

        // 回显往返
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
        // SO_REUSEADDR：TIME_WAIT 后重绑同端口（对照 nginx 语义）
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
