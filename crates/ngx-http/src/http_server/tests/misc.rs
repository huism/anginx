//! Misc unit-level tests: socket helpers.
use crate::http_server::util::make_upstream_socket;

// make_upstream_socket: the successful fd must be non-blocking; socket failure
// returns -1 (the fcntl-failure path cannot be injected — the defensive branch is guaranteed by code review)
#[test]
fn make_upstream_socket_nonblock_or_minus_one() {
    let fd = make_upstream_socket(libc::AF_INET);
    assert!(fd >= 0);
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    assert!(flags >= 0 && flags & libc::O_NONBLOCK != 0, "fd 应为非阻塞");
    unsafe {
        libc::close(fd);
    }
    // invalid protocol family → socket failure → -1 (no fd leak)
    assert_eq!(make_upstream_socket(9999), -1);
}
