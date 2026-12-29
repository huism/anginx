//! Integration tests for `log::reopen` (mirrors ngx_reopen_files'
//! per-path reopen semantics).
//!
//! Separate test process: LOGGER is a process-wide OnceLock; other
//! logging calls in unit tests may win the get_or_init race first —
//! the integration test guarantees exclusive initialization.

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
    // simulate log rotation: rename the old file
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
