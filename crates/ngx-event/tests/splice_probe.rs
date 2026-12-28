//! splice SQE 回归探针（Linux-only）：文件 → 管道的 io_uring splice。
//!
//! 偏差记录（对照 splice(2)）：`off_in` 指针形态在本项目验证内核
//! （6.8 系）返回 0——**off_in = -1（fd 当前位置）形态可移植**，
//! http_server 的 splice 会话据此在建立期 lseek 定位起点。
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

    // off_in = -1：fd 当前位置（起点 0）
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

    // 二次 splice（位置推进）→ EOF 0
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
