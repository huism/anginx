//! Integration tests for `log::reconfigure` (mirrors ngx_init_cycle's
//! error_log directive re-application: HUP reload path switch /
//! level update).

#[test]
fn reconfigure_switches_path_and_level() {
    let dir = std::env::temp_dir().join(format!("ioring-log-reconf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.log");
    let b = dir.join("b.log");
    // init tolerance (AlreadyExists = already initialized in a concurrent scenario)
    let _ = ngx_core::log::init(ngx_core::log::NOTICE, Some(&a));

    // path switch: subsequent log writes go to the new file
    ngx_core::log::reconfigure(ngx_core::log::NOTICE, Some(&b)).unwrap();
    ngx_core::log::log(ngx_core::log::NOTICE, format_args!("to-b"));
    let content_b = std::fs::read_to_string(&b).unwrap();
    assert!(content_b.contains("to-b"), "切换后应写入新路径");

    // level update: the ERROR threshold filters NOTICE
    ngx_core::log::reconfigure(ngx_core::log::ERROR, Some(&b)).unwrap();
    assert_eq!(ngx_core::log::level(), ngx_core::log::ERROR);
    let len = std::fs::metadata(&b).unwrap().len();
    ngx_core::log::log(ngx_core::log::NOTICE, format_args!("filtered"));
    assert_eq!(
        std::fs::metadata(&b).unwrap().len(),
        len,
        "级别过滤后不应追加"
    );

    // same-path reconfigure: no reopen (the writer stays usable) + level rollback
    ngx_core::log::reconfigure(ngx_core::log::NOTICE, Some(&b)).unwrap();
    ngx_core::log::log(ngx_core::log::NOTICE, format_args!("again"));
    assert!(std::fs::read_to_string(&b).unwrap().contains("again"));

    // open failure → Err and the old writer is kept (later logs still go to the old file)
    let bad = dir.join("nodir").join("x.log");
    assert!(ngx_core::log::reconfigure(ngx_core::log::NOTICE, Some(&bad)).is_err());
    ngx_core::log::log(ngx_core::log::NOTICE, format_args!("kept-old"));
    assert!(std::fs::read_to_string(&b).unwrap().contains("kept-old"));

    // switch back to stderr (path Some → None: changed)
    ngx_core::log::reconfigure(ngx_core::log::WARN, None).unwrap();
    assert_eq!(ngx_core::log::level(), ngx_core::log::WARN);
    // writing logs on stderr does not panic (output goes to stderr; content not asserted)
    ngx_core::log::log(ngx_core::log::ERROR, format_args!("to-stderr"));

    // (None, None): same-path (no file) reconfigure → early Ok (no reopen)
    ngx_core::log::reconfigure(ngx_core::log::WARN, None).unwrap();

    std::fs::remove_dir_all(&dir).ok();
}
