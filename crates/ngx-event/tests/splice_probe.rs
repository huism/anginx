//! Splice SQE regression probe (Linux-only): io_uring splice from a
//! file into a pipe.
//!
//! Deviation note (cf. splice(2)): the pointer form of `off_in`
//! returns 0 on the project's verification kernel (6.8-line) —
//! **the `off_in = -1` (current file position) form is portable**;
//! http_server's splice sessions lseek to the start offset at
//! session setup accordingly.
#![cfg(target_os = "linux")]

use io_uring::{opcode, types::Fd, IoUring};

#[test]
fn splice_file_to_pipe_position_mode() {
    let mut ring = IoUring::new(8).unwrap();
    let path = std::env::temp_dir().join("splice_probe.txt");
    std::fs::write(&path, b"x".repeat(4096)).unwrap();
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC, 0) };
    assert!(fd >= 0);
    let mut fds = [-1i32; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    let (pipe_r, pipe_w) = (fds[0], fds[1]);

    // off_in = -1: the fd's current position (starting at 0)
    let sqe = opcode::Splice::new(Fd(fd), -1, Fd(pipe_w), -1, 4096)
        .build()
        .user_data(1);
    unsafe {
        ring.submission().push(&sqe).unwrap();
        ring.submit_and_wait(1).unwrap();
    }
    let mut res = None;
    for cqe in ring.completion() {
        if cqe.user_data() == 1 {
            res = Some(cqe.result());
        }
    }
    assert_eq!(res, Some(4096), "splice 位置形态失败: {:?}", res);

    // second splice (position advanced) → EOF 0
    let sqe = opcode::Splice::new(Fd(fd), -1, Fd(pipe_w), -1, 4096)
        .build()
        .user_data(2);
    unsafe {
        ring.submission().push(&sqe).unwrap();
        ring.submit_and_wait(1).unwrap();
    }
    let mut res2 = None;
    for cqe in ring.completion() {
        if cqe.user_data() == 2 {
            res2 = Some(cqe.result());
        }
    }
    assert_eq!(res2, Some(0), "splice EOF 语义异常: {:?}", res2);

    unsafe {
        libc::close(fd);
        libc::close(pipe_r);
        libc::close(pipe_w);
    }
    let _ = std::fs::remove_file(&path);
}
