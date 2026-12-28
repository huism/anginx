//! The anginx main program.
//!
//! Mirrors nginx `src/core/nginx.c`: the main entry, command-line
//! parsing, the master/worker process model, and signal dispatch.
//!
//! Scope: command line (-c/-p/-e/-t/-q/-v/-V/-h/-s/-d/-g), config
//! loading and test mode, logger initialization, daemon mode, and
//! the Run-mode HTTP server (event loop + listening).

mod cli;
mod config;
#[cfg(target_os = "linux")]
mod master;
#[cfg(target_os = "linux")]
mod pid;

use std::path::Path;

use cli::Options;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("anginx: {}", e);
            std::process::exit(1);
        }
    }
}

/// Default config file path (nginx's compile-time default is
/// NGX_CONF = prefix/conf/nginx.conf; simplified here to a path
/// relative to the current directory).
const DEFAULT_CONFIG: &str = "conf/nginx.conf";

fn run(args: &[String]) -> Result<i32, String> {
    let opts = cli::parse(args).map_err(|e| e.to_string())?;

    if opts.help {
        print!("{}", cli::help_text());
        return Ok(0);
    }
    if opts.version {
        // 对照 nginx -v："nginx version: nginx/1.27.4"
        println!("anginx version: anginx/{}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    if opts.version_full {
        println!("anginx version: anginx/{}", env!("CARGO_PKG_VERSION"));
        println!("built with: rust (io_uring async nginx)");
        // 对照 nginx -V 输出 configure arguments；补充构建信息
        return Ok(0);
    }

    let config_path = opts
        .config
        .clone()
        .unwrap_or_else(|| DEFAULT_CONFIG.to_string());

    match config::load_with_param(Path::new(&config_path), opts.conf_param.as_deref()) {
        Ok(cfg) => {
            // -s 模式（对照 ngx_signal_process：init_cycle 之后向 master
            // 发信号即退出——pid 路径取自配置）
            if let Some(sig) = opts.signal.as_deref() {
                return signal_process(&cfg, sig, opts.prefix.as_deref());
            }
            if opts.test {
                // 语义校验（对照 nginx -t 的完整 ngx_init_cycle 路径：
                // 未知指令/配置期 EMERG 亦在此阶段拦截——仅词法通过
                // 不足以宣告 test is successful）
                if let Err(e) = master::build_config(&cfg, opts.prefix.as_deref()) {
                    eprintln!("anginx: configuration file {} test failed", config_path);
                    eprintln!("{}", e);
                    return Ok(1);
                }
                // 对照 nginx -t 输出格式
                if !opts.quiet {
                    println!(
                        "anginx: the configuration file {} syntax is ok",
                        config_path
                    );
                    println!(
                        "anginx: configuration file {} test is successful",
                        config_path
                    );
                }
                Ok(0)
            } else {
                run_server(&opts, &cfg)
            }
        }
        Err(e) => {
            eprintln!("anginx: configuration file {} test failed", config_path);
            eprintln!("{}", e);
            Ok(1)
        }
    }
}

/// Run mode: initialize logging → parse the http block → HTTP server
/// main loop. On non-Linux platforms reports the limitation (io_uring
/// is Linux-only).
fn run_server(opts: &Options, cfg: &config::LoadedConfig) -> Result<i32, String> {
    // 日志初始化：error_log 指令优先（对照 nginx 配置文件解析后于
    // -e 生效；多条指令 → 多路输出，对照 ngx_core_module error_log
    // 重复语义），无指令 → -e 文件；均无 → stderr。级别缺省 notice
    // （对照 nginx error_log 缺省级别）。重复初始化（测试场景并发
    // 调用）幂等容忍。
    match config::parse_error_logs(&cfg.directives) {
        Ok(list) if !list.is_empty() => {
            // 多条 error_log → 多路 sink（级别独立过滤）
            let specs: Vec<(u8, Option<std::path::PathBuf>)> = list
                .into_iter()
                .map(|(p, l)| (l.unwrap_or(ngx_core::log::NOTICE), Some(p)))
                .collect();
            if let Err(e) = ngx_core::log::init_sinks(&specs) {
                if e.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(format!("failed to init logger: {}", e));
                }
            }
        }
        Ok(_) => {
            let (log_file, log_level): (Option<std::path::PathBuf>, u8) =
                match opts.error_log.as_deref() {
                    Some(p) => (Some(std::path::PathBuf::from(p)), ngx_core::log::NOTICE),
                    None => (None, ngx_core::log::NOTICE),
                };
            if let Err(e) = ngx_core::log::init(log_level, log_file.as_deref()) {
                if e.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(format!("failed to init logger: {}", e));
                }
            }
        }
        Err(e) => return Err(e),
    }

    ngx_core::ngx_notice!(
        "anginx {} starting, config: {} ({} directives)",
        env!("CARGO_PKG_VERSION"),
        cfg.path.display(),
        cfg.directives.len()
    );

    #[cfg(target_os = "linux")]
    {
        run_http(opts, cfg)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (opts, cfg);
        Err("HTTP server requires Linux (io_uring)".to_string())
    }
}

/// HTTP server startup (mirrors ngx_master_process_cycle: the
/// master/worker fork model — master handles bind/pid/fork/signal
/// orchestration; each worker runs its own event loop).
#[cfg(target_os = "linux")]
fn run_http(opts: &Options, cfg: &config::LoadedConfig) -> Result<i32, String> {
    let n = config::parse_worker_processes(config::main_directive(
        &cfg.directives,
        "worker_processes",
    ))?;
    let max_conns = config::parse_worker_connections(&cfg.directives)?;
    let pid_path = config::resolve_pid_path(&cfg.directives, opts.prefix.as_deref());
    let built = master::build_config(cfg, opts.prefix.as_deref())?;
    // daemon 化（对照 nginx main：init_cycle/signals 后、master cycle 前
    // ngx_daemon；-t/-s 路径已在前面早退——时序一致。偏差：nginx 在
    // daemonize 前已绑定 listen（错误前台可见）——本项目 bind 在
    // daemon 内，失败静默退出）
    if opts.daemon {
        daemonize()?;
    }
    master::run(master::MasterParams {
        config: built.config,
        listen_addrs: built.listen_addrs,
        listen_reuseport: built.listen_reuseport,
        pid_path,
        worker_processes: n,
        worker_connections: max_conns,
        conf_path: cfg.path.clone(),
        prefix: opts.prefix.clone(),
        // -g global directives string (reread on reload — compare cycle->conf_param)
        conf_param: opts.conf_param.clone(),
        // 完整 argv（USR2 execv 重执行——对照 ngx_argv）
        argv: std::env::args_os().collect(),
    })
}

/// Daemonization (mirrors ngx_daemon, src/os/unix/ngx_daemon.c):
/// fork → setsid (new session, detached from the terminal) → ignore
/// SIGHUP → second fork (ensures not a session leader) → redirect
/// stdio to /dev/null. No concurrent threads exist in-process at call
/// time (the logger has no background thread) — fork-safe.
#[cfg(target_os = "linux")]
fn daemonize() -> Result<(), String> {
    unsafe {
        // 第一次 fork：原始进程立即退出（对照 default 分支 _exit）
        match libc::fork() {
            -1 => {
                return Err(format!(
                    "daemon fork() failed: {}",
                    std::io::Error::last_os_error()
                ))
            }
            0 => {}
            _ => std::process::exit(0),
        }
        if libc::setsid() == -1 {
            std::process::exit(1);
        }
        // 对照 signal(SIGHUP, SIG_IGN)
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        // 二次 fork：确保非会话首领（对照 ngx_daemon 第二段）
        match libc::fork() {
            -1 => std::process::exit(1),
            0 => {}
            _ => std::process::exit(0),
        }
        // stdio → /dev/null（对照 open("/dev/null", O_RDWR) + dup2）
        let path = b"/dev/null\0";
        let fd = libc::open(path.as_ptr() as *const libc::c_char, libc::O_RDWR, 0);
        if fd >= 0 {
            libc::dup2(fd, 0);
            libc::dup2(fd, 1);
            libc::dup2(fd, 2);
            if fd > 2 {
                libc::close(fd);
            }
        }
        Ok(())
    }
}

/// -s mode: send a signal to the master process (mirrors
/// ngx_signal_process → ngx_os_signal_process: resolve pid path from
/// config → read the pid file → kill).
#[cfg(target_os = "linux")]
fn signal_process(
    cfg: &config::LoadedConfig,
    sig_name: &str,
    prefix: Option<&str>,
) -> Result<i32, String> {
    let sig = ngx_event::signal::signal_from_name(sig_name)
        .ok_or_else(|| format!("invalid signal '{}'", sig_name))?;
    let pid_path = config::resolve_pid_path(&cfg.directives, prefix);
    let pid = pid::read(&pid_path).map_err(|e| e.to_string())?;
    ngx_event::signal::kill_pid(pid, sig).map_err(|e| {
        format!(
            "kill({}, {}) failed: {}",
            pid,
            ngx_event::signal::signal_name(sig),
            e
        )
    })?;
    Ok(0)
}

#[cfg(not(target_os = "linux"))]
fn signal_process(
    _cfg: &config::LoadedConfig,
    sig_name: &str,
    _prefix: Option<&str>,
) -> Result<i32, String> {
    Err(format!(
        "signal '{}' requires Linux (io_uring master/worker)",
        sig_name
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// Each test uses a unique file name to avoid overwriting/deleting
    /// another test's file when tests run in parallel.
    fn tmp_config(name: &str, content: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "anginx-main-test-{}-{}.conf",
            std::process::id(),
            name
        ));
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn help_exits_zero() {
        assert_eq!(run(&args(&["-h"])).unwrap(), 0);
    }

    #[test]
    fn version_exits_zero() {
        assert_eq!(run(&args(&["-v"])).unwrap(), 0);
        assert_eq!(run(&args(&["-V"])).unwrap(), 0);
    }

    #[test]
    fn test_mode_success() {
        // -t 现含语义校验（对照 nginx -t 完整路径）——配置须有 http 块
        let path = tmp_config(
            "success",
            "worker_processes 1;\nevents { }\nhttp { server { listen 18080; } }\n",
        );
        let code = run(&args(&["-t", "-c", path.to_str().unwrap()])).unwrap();
        assert_eq!(code, 0);
        fs::remove_file(&path).ok();
    }

    /// -g global directive string participating in -t test (contrast ngx_conf_param:
    /// syntax errors in the string → test fails)
    #[test]
    fn test_mode_with_g_param() {
        let path = tmp_config(
            "gparam_t",
            "worker_processes 1;\nhttp { server { listen 18081; } }\n",
        );
        let code = run(&args(&[
            "-t",
            "-c",
            path.to_str().unwrap(),
            "-g",
            "worker_processes 4;",
        ]))
        .unwrap();
        assert_eq!(code, 0);
        // String syntax error → 1
        let code = run(&args(&[
            "-t",
            "-c",
            path.to_str().unwrap(),
            "-g",
            "worker_processes 4",
        ]))
        .unwrap();
        assert_eq!(code, 1);
        fs::remove_file(&path).ok();
    }

    #[test]
    fn test_mode_failure() {
        let path = tmp_config("failure", "events {\n"); // 未闭合块
        let code = run(&args(&["-t", "-c", path.to_str().unwrap()])).unwrap();
        assert_eq!(code, 1);
        fs::remove_file(&path).ok();
    }

    #[test]
    fn run_mode_without_http_block() {
        // Run 模式解析 http 块；无 http 块 → 配置错误。
        // 非 Linux：报告 io_uring 平台限制。
        let path = tmp_config("runmode", "worker_processes 1;\n");
        let r = run(&args(&["-c", path.to_str().unwrap()]));
        let err = r.unwrap_err();
        if cfg!(target_os = "linux") {
            assert!(err.contains("http"), "意外错误: {}", err);
        } else {
            assert!(err.contains("Linux"), "意外错误: {}", err);
        }
        fs::remove_file(&path).ok();
    }

    #[test]
    fn unknown_option_error() {
        assert!(run(&args(&["-x"])).is_err());
    }
}
