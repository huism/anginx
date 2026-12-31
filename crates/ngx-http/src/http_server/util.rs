//! Small helpers shared across the server paths: socket setup, peer
//! address lookup, and byte/string utilities.
use libc::{sockaddr, sockaddr_storage, socklen_t};
use ngx_event::listener::from_sockaddr;
use std::borrow::Cow;
use std::io;
use std::mem;
use std::net::SocketAddr;
use std::os::unix::io::RawFd;

/// Case-insensitive ASCII substring search (zero-allocation — cf.
/// the nginx case-insensitive token checks; replaces the
/// lowercase-then-contains pattern on request paths).
pub(super) fn ci_contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// UTF-8 view of raw request bytes: valid input borrows zero-copy;
/// invalid input falls back to the lossy conversion (same product as
/// `String::from_utf8_lossy` for malformed bytes).
pub(super) fn utf8_view(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => Cow::Owned(String::from_utf8_lossy(bytes).into_owned()),
    }
}

pub(super) fn peer_addr_of(fd: RawFd) -> io::Result<SocketAddr> {
    let mut storage: sockaddr_storage = unsafe { mem::zeroed() };
    let mut len = mem::size_of::<sockaddr_storage>() as socklen_t;
    let r = unsafe {
        libc::getpeername(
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

pub(super) fn set_nodelay(fd: RawFd) {
    let one: libc::c_int = 1;
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            &one as *const _ as *const _,
            mem::size_of::<libc::c_int>() as socklen_t,
        );
    }
}

/// Create a non-blocking, nodelay TCP socket (cf. ngx_event_connect_peer
/// 's nonblock + TCP_NODELAY settings). Returns -1 on any failure
/// (socket / fcntl) — the fd is closed before returning, so callers
/// never see a blocking fd that could stall the io_uring worker.
pub(super) fn make_upstream_socket(domain: libc::c_int) -> libc::c_int {
    let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return -1;
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        unsafe {
            libc::close(fd);
        }
        return -1;
    }
    set_nodelay(fd);
    fd
}
