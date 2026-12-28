//! log::reopen 集成测试（对照 ngx_reopen_files 的按路径重开语义）。
//!
//! 独立测试进程：LOGGER 为进程级 OnceLock，单元测试中其他日志调用
//! 可能先行 get_or_init 抢占——集成测试保证 init 独占。

use std::fs;

#[test]
fn reopen_rotates_log_file() {
    let dir = std::env::temp_dir().join(format!("ngx-core-log-reopen-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("error.log");
    let rotated = dir.join("error.log.1");
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(&rotated);

    ngx_core::log::init(ngx_core::log::ERROR, Some(&path)).expect("init 独占");

    ngx_core::ngx_error!("before reopen");
    // 模拟日志轮转：改名旧文件
    fs::rename(&path, &rotated).unwrap();
    ngx_core::log::reopen().expect("reopen");
    ngx_core::ngx_error!("after reopen");

    let old = fs::read_to_string(&rotated).unwrap();
    let new = fs::read_to_string(&path).unwrap();
    assert!(old.contains("before reopen"), "旧文件内容异常: {:?}", old);
    assert!(new.contains("after reopen"), "新文件内容异常: {:?}", new);
    assert!(
        !new.contains("before reopen"),
        "reopen 后旧内容泄漏: {:?}",
        new
    );

    fs::remove_dir_all(&dir).ok();
}
