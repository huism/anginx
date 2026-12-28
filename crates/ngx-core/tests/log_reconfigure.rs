//! Integration tests for `log::reconfigure` (mirrors ngx_init_cycle's
//! error_log directive re-application: HUP reload path switch /
//! level update).

#[test]
fn reconfigure_switches_path_and_level() {
    let dir = std::env::temp_dir().join(format!("ioring-log-reconf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.log");
    let b = dir.join("b.log");
    // init 容错（AlreadyExists = 并发场景已初始化）
    let _ = ngx_core::log::init(ngx_core::log::NOTICE, Some(&a));

    // 路径切换：后续日志写入新文件
    ngx_core::log::reconfigure(ngx_core::log::NOTICE, Some(&b)).unwrap();
    ngx_core::log::log(ngx_core::log::NOTICE, format_args!("to-b"));
    let content_b = std::fs::read_to_string(&b).unwrap();
    assert!(content_b.contains("to-b"), "切换后应写入新路径");

    // 级别更新：ERROR 阈值过滤 NOTICE
    ngx_core::log::reconfigure(ngx_core::log::ERROR, Some(&b)).unwrap();
    assert_eq!(ngx_core::log::level(), ngx_core::log::ERROR);
    let len = std::fs::metadata(&b).unwrap().len();
    ngx_core::log::log(ngx_core::log::NOTICE, format_args!("filtered"));
    assert_eq!(
        std::fs::metadata(&b).unwrap().len(),
        len,
        "级别过滤后不应追加"
    );

    // 同路径重配置：不重开（writer 仍可用）+ 级别回滚
    ngx_core::log::reconfigure(ngx_core::log::NOTICE, Some(&b)).unwrap();
    ngx_core::log::log(ngx_core::log::NOTICE, format_args!("again"));
    assert!(std::fs::read_to_string(&b).unwrap().contains("again"));

    // 打开失败 → Err 且保留旧 writer（后续日志仍入旧文件）
    let bad = dir.join("nodir").join("x.log");
    assert!(ngx_core::log::reconfigure(ngx_core::log::NOTICE, Some(&bad)).is_err());
    ngx_core::log::log(ngx_core::log::NOTICE, format_args!("kept-old"));
    assert!(std::fs::read_to_string(&b).unwrap().contains("kept-old"));

    // 切回 stderr（path Some → None：changed）
    ngx_core::log::reconfigure(ngx_core::log::WARN, None).unwrap();
    assert_eq!(ngx_core::log::level(), ngx_core::log::WARN);
    // stderr 下写日志不 panic（输出走 stderr，不断言内容）
    ngx_core::log::log(ngx_core::log::ERROR, format_args!("to-stderr"));

    // (None, None)：同路径（无文件）重配置 → 早退 Ok（不重开）
    ngx_core::log::reconfigure(ngx_core::log::WARN, None).unwrap();

    std::fs::remove_dir_all(&dir).ok();
}
