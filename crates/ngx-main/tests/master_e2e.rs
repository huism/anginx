//! master/worker process-model e2e (runs on Linux — fork/io_uring/
//! signals are Linux-only).
//!
//! Coverage (mirrors ngx_master_process_cycle's signal branches):
//! - fork: worker_processes N → N child processes
//! - QUIT/TERM: clean exit + pid file removal
//! - `-s stop`: mirrors ngx_signal_process (read the pid file → kill)
//! - HUP reload: old/new generation switch + new config effective
//!   (mirrors ngx_reconfigure); listen address changes rebind; a
//!   failed rebind keeps the old generation; a pid path change
//!   creates the new and removes the old
//! - USR1 log rotation reopen (mirrors ngx_reopen: after the rename
//!   the new file is recreated, old content retained)
//! - USR2 binary upgrade: execv of the new binary + listen fd
//!   inheritance + .oldbin yield
//!   (usr2_binary_upgrade_handoff); WINCH noaccept
//! - the respawn branch (mirrors ngx_reap_children): a worker dies
//!   → respawned regardless of the cause (QUIT clean exit, SIGKILL
//!   crash — NGX_PROCESS_RESPAWN parity); the crash-loop guard
//!   stops respawning after consecutive rapid deaths
//!   (crash_loop_guard_stops_respawn)

#[cfg(target_os = "linux")]
mod e2e {
    use std::fs;
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    const BIN: &str = env!("CARGO_BIN_EXE_anginx");

    /// Test environment (private temp directory; master child
    /// process handle).
    struct Env {
        dir: PathBuf,
        conf: PathBuf,
        pid_path: PathBuf,
        log_path: PathBuf,
        port: u16,
        child: std::process::Child,
        stderr_path: PathBuf,
    }

    impl Env {
        fn master_pid(&self) -> i32 {
            let text = fs::read_to_string(&self.pid_path).unwrap_or_else(|e| {
                panic!("读 pid 文件失败: {}；stderr: {}", e, self.stderr_tail())
            });
            text.trim().parse().expect("pid 解析")
        }

        fn stderr_tail(&self) -> String {
            fs::read_to_string(&self.stderr_path).unwrap_or_default()
        }

        /// Wait for the master to exit (poll try_wait; panic on
        /// timeout).
        fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(st) = self.child.try_wait().expect("try_wait") {
                    return st;
                }
                assert!(
                    Instant::now() < deadline,
                    "master 未在时限内退出；stderr: {}",
                    self.stderr_tail()
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        /// Cleanup: ensure the master exits (graceful QUIT first — the
        /// master stops its workers, so none are orphaned holding the
        /// listen fds; KILL fallback for a stuck master), then remove
        /// the directory.
        fn cleanup(&mut self) {
            if self.child.try_wait().ok().flatten().is_none() {
                let id = self.child.id().to_string();
                let _ = Command::new("kill").args(["-QUIT", &id]).output();
                let mut exited = false;
                for _ in 0..100 {
                    if self.child.try_wait().ok().flatten().is_some() {
                        exited = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !exited {
                    let _ = Command::new("kill").args(["-KILL", &id]).output();
                    let _ = self.child.wait();
                }
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// Panic-path hygiene: every test path (including a panic before
    /// the explicit cleanup call) reaps the instance — no orphaned
    /// master holding the listen ports.
    impl Drop for Env {
        fn drop(&mut self) {
            self.cleanup();
        }
    }

    fn free_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    }

    #[allow(dead_code)]
    fn write_conf(
        conf: &Path,
        root: &Path,
        port: u16,
        workers: &str,
        access_log: Option<&Path>,
        pid_path: &Path,
    ) {
        write_conf_events(
            conf,
            root,
            port,
            workers,
            access_log,
            pid_path,
            "events { }\n",
        );
    }

    fn write_conf_events(
        conf: &Path,
        root: &Path,
        port: u16,
        workers: &str,
        access_log: Option<&Path>,
        pid_path: &Path,
        events: &str,
    ) {
        let al = match access_log {
            Some(p) => format!("    access_log {};\n", p.display()),
            None => String::new(),
        };
        let text = format!(
            "worker_processes {};\npid {};\n{}http {{\n{}    server {{\n        listen 127.0.0.1:{};\n        root {};\n    }}\n}}\n",
            workers,
            pid_path.display(),
            events,
            al,
            port,
            root.display(),
        );
        fs::write(conf, text).unwrap();
    }

    /// Build the environment and spawn the master (stderr → file
    /// for failure diagnostics).
    fn setup(name: &str, workers: &str, access_log: bool) -> Env {
        setup_with_events(name, workers, access_log, "events { }\n")
    }

    /// Same, with a customizable events block (for
    /// worker_connections tests).
    fn setup_with_events(name: &str, workers: &str, access_log: bool, events: &str) -> Env {
        let dir =
            std::env::temp_dir().join(format!("ioring-master-e2e-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        let www = dir.join("www");
        fs::create_dir_all(&www).unwrap();
        fs::write(www.join("hello.txt"), b"hello world").unwrap();
        let pid_path = dir.join("run").join("nginx.pid");
        let log_path = dir.join("logs").join("access.log");
        // access_log open semantics: create the file but not parent dirs (tolerant warn-disable)
        // — tests pre-create the directory (cf. nginx users creating logs/ themselves)
        fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        let port = free_port();
        let conf = dir.join("nginx.conf");
        write_conf_events(
            &conf,
            &www,
            port,
            workers,
            access_log.then_some(log_path.as_path()),
            &pid_path,
            events,
        );
        let stderr_path = dir.join("stderr.log");
        let err_file = fs::File::create(&stderr_path).unwrap();
        let child = Command::new(BIN)
            .arg("-c")
            .arg(&conf)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(err_file))
            .spawn()
            .expect("spawn anginx");
        Env {
            dir,
            conf,
            pid_path,
            log_path,
            port,
            child,
            stderr_path,
        }
    }

    /// Wait until ready: pid file appears + port connectable.
    fn wait_ready(env: &Env) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let pid_ok = env.pid_path.exists();
            let conn = TcpStream::connect(("127.0.0.1", env.port)).is_ok();
            if pid_ok && conn {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "master 未就绪 (pid={}, conn={})；stderr: {}",
                pid_ok,
                conn,
                env.stderr_tail()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn curl_get(port: u16, path: &str) -> String {
        let out = Command::new("curl")
            .args(["-s", "--max-time", "5"])
            .arg(format!("http://127.0.0.1:{}{}", port, path))
            .output()
            .expect("curl 不可用（Linux 环境）");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// master's direct child count (vs worker_processes —
    /// pgrep -P).
    fn worker_count(master_pid: i32) -> usize {
        let out = Command::new("pgrep")
            .args(["-P", &master_pid.to_string()])
            .output()
            .expect("pgrep");
        if !out.status.success() {
            return 0; // pgrep exits 1 when nothing matches
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count()
    }

    fn signal_master(env: &Env, sig: &str) {
        let out = Command::new("kill")
            .arg(format!("-{}", sig))
            .arg(env.master_pid().to_string())
            .output()
            .expect("kill");
        assert!(
            out.status.success(),
            "kill -{} 失败: {:?}；stderr: {}",
            sig,
            out,
            env.stderr_tail()
        );
    }

    /// master's direct child pid list (for respawn/crash branch
    /// tests).
    fn worker_pids(master_pid: i32) -> Vec<i32> {
        let out = Command::new("pgrep")
            .args(["-P", &master_pid.to_string()])
            .output()
            .expect("pgrep");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.trim().parse().expect("pid 解析"))
            .collect()
    }

    /// Signal a specific pid (operate on the worker directly —
    /// bypassing the master broadcast).
    fn signal_pid(pid: i32, sig: &str) {
        let out = Command::new("kill")
            .arg(format!("-{}", sig))
            .arg(pid.to_string())
            .output()
            .expect("kill");
        assert!(
            out.status.success(),
            "kill -{} {} 失败: {:?}",
            sig,
            pid,
            out
        );
    }

    /// Poll-wait for a marker in the stderr file (master log
    /// assertions).
    fn wait_stderr_contains(env: &Env, marker: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if env.stderr_tail().contains(marker) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "stderr 未在 {:?} 内出现 {:?}；当前: {}",
                timeout,
                marker,
                env.stderr_tail()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// fork N workers + service available + QUIT clean exit (pid
    /// file removed).
    #[test]
    fn forks_workers_and_quits() {
        let mut env = setup("forkquit", "2", false);
        wait_ready(&env);
        let body = curl_get(env.port, "/hello.txt");
        assert!(body.contains("hello world"), "GET 异常: {}", body);
        assert_eq!(worker_count(env.master_pid()), 2, "worker_processes 2");
        signal_master(&env, "QUIT");
        let st = env.wait_exit(Duration::from_secs(5));
        assert!(st.success(), "QUIT 退出码异常: {:?}", st);
        assert!(!env.pid_path.exists(), "QUIT 后 pid 文件应删除");
        env.cleanup();
    }

    /// TERM (stop): master terminates immediately + pid file
    /// removed.
    #[test]
    fn term_stops_master() {
        let mut env = setup("term", "1", false);
        wait_ready(&env);
        assert!(curl_get(env.port, "/hello.txt").contains("hello"));
        signal_master(&env, "TERM");
        let st = env.wait_exit(Duration::from_secs(5));
        assert!(st.success(), "TERM 退出码异常: {:?}", st);
        assert!(!env.pid_path.exists(), "TERM 后 pid 文件应删除");
        env.cleanup();
    }

    /// `-s stop` (mirrors ngx_signal_process: read the pid file →
    /// kill).
    #[test]
    fn s_flag_stop_sends_signal() {
        let mut env = setup("sflag", "1", false);
        wait_ready(&env);
        let out = Command::new(BIN)
            .args(["-s", "stop"])
            .arg("-c")
            .arg(&env.conf)
            .output()
            .expect("spawn -s stop");
        assert!(
            out.status.success(),
            "-s stop 失败: {:?} stderr: {}",
            out,
            env.stderr_tail()
        );
        let st = env.wait_exit(Duration::from_secs(5));
        assert!(st.success());
        assert!(!env.pid_path.exists());
        env.cleanup();
    }

    /// HUP reload (mirrors ngx_reconfigure): re-read config → new-
    /// generation workers → old generation exits gracefully; the new
    /// root takes effect.
    #[test]
    fn reload_picks_up_new_config() {
        let mut env = setup("reload", "2", false);
        wait_ready(&env);
        assert!(curl_get(env.port, "/hello.txt").contains("hello world"));

        // new root (different content) + rewritten config
        let www2 = env.dir.join("www2");
        fs::create_dir_all(&www2).unwrap();
        fs::write(www2.join("hello.txt"), b"new config content").unwrap();
        write_conf(&env.conf, &www2, env.port, "2", None, &env.pid_path);

        signal_master(&env, "HUP");

        // overlap window: old workers may still accept (shared listen fd) — retry until new content
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let body = curl_get(env.port, "/hello.txt");
            if body.contains("new config content") {
                break;
            }
            assert!(Instant::now() < deadline, "reload 未生效: {}", body);
            std::thread::sleep(Duration::from_millis(100));
        }

        // old generation gone (exits right after QUIT) → child count back to 2
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            worker_count(env.master_pid()),
            2,
            "reload 后应仍有 2 worker"
        );

        signal_master(&env, "QUIT");
        env.wait_exit(Duration::from_secs(5));
        env.cleanup();
    }

    /// Reload with a changed listen address set (mirrors ngx_init_cycle's
    /// per-socket listening reuse): an added address must not rebind the
    /// unchanged ones — the old generation still holds them (the EADDRINUSE
    /// regression); the added address binds fresh; a removed address's master
    /// fd closes once the old generation drains.
    #[test]
    fn reload_listen_set_change() {
        let dir = std::env::temp_dir().join(format!(
            "ioring-master-e2e-{}-listenchange",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let www = dir.join("www");
        fs::create_dir_all(&www).unwrap();
        fs::write(www.join("hello.txt"), b"hello world").unwrap();
        let pid_path = dir.join("run").join("nginx.pid");
        fs::create_dir_all(pid_path.parent().unwrap()).unwrap();
        let stderr_path = dir.join("stderr.log");
        let conf = dir.join("nginx.conf");
        let p1 = free_port();
        let p2 = free_port();
        let err_file = fs::File::create(&stderr_path).unwrap();

        let pid_disp = pid_path.display().to_string();
        let www_disp = www.display().to_string();
        // one listen address per server block (the conf model carries a
        // single listen per server) — two servers for the two-address set
        let srv = move |port: u16| {
            format!(
                "    server {{\n        listen 127.0.0.1:{};\n        root {};\n    }}\n",
                port, www_disp
            )
        };
        let conf_text = move |servers: &str| {
            format!(
                "worker_processes 1;\npid {};\nhttp {{\n{}\n}}\n",
                pid_disp, servers
            )
        };

        // L1: single listen
        fs::write(&conf, conf_text(&srv(p1))).unwrap();
        let child = Command::new(BIN)
            .arg("-c")
            .arg(&conf)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(err_file))
            .spawn()
            .expect("spawn anginx");
        let log_path = dir.join("logs").join("access.log");
        let mut env = Env {
            dir,
            conf,
            pid_path,
            log_path,
            port: p1,
            child,
            stderr_path,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if env.pid_path.exists() && TcpStream::connect(("127.0.0.1", p1)).is_ok() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "master 未就绪；stderr: {}",
                env.stderr_tail()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(curl_get(p1, "/hello.txt").contains("hello world"));

        // L2: add p2 — the unchanged p1 must be reused, not rebound
        fs::write(&env.conf, conf_text(&(srv(p1) + &srv(p2)))).unwrap();
        signal_master(&env, "HUP");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ok1 = curl_get(p1, "/hello.txt").contains("hello world");
            let ok2 = curl_get(p2, "/hello.txt").contains("hello world");
            if ok1 && ok2 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "监听集变更后双端口未就绪: p1={} p2={}",
                ok1,
                ok2
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            env.stderr_tail().contains("reconfiguring"),
            "reload 应发生；stderr: {}",
            env.stderr_tail()
        );
        assert!(
            !env.stderr_tail().contains("reconfiguring failed"),
            "reload 不应失败；stderr: {}",
            env.stderr_tail()
        );

        // L3: drop p2 — its master fd closes once the old generation drains
        fs::write(&env.conf, conf_text(&srv(p1))).unwrap();
        signal_master(&env, "HUP");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let p1_ok = curl_get(p1, "/hello.txt").contains("hello world");
            let p2_gone = TcpStream::connect(("127.0.0.1", p2)).is_err();
            if p1_ok && p2_gone {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "L3: p1_ok={} p2_gone={}",
                p1_ok,
                p2_gone
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !env.stderr_tail().contains("reconfiguring failed"),
            "L3 reload 不应失败；stderr: {}",
            env.stderr_tail()
        );

        signal_master(&env, "QUIT");
        env.wait_exit(Duration::from_secs(5));
        env.cleanup();
    }

    /// USR1 log rotation reopen (mirrors ngx_reopen): after the
    /// rename the new file is recreated, old content stays in the
    /// renamed file; buffered lines flush on worker exit
    /// (deterministic assertions).
    #[test]
    fn reopen_logs_on_usr1() {
        let mut env = setup("reopen", "1", true);
        wait_ready(&env);
        assert!(curl_get(env.port, "/hello.txt").contains("hello"));
        // access log file created during worker bind
        let deadline = Instant::now() + Duration::from_secs(5);
        while !env.log_path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(env.log_path.exists(), "access log 应已创建");

        // rotation: rename the old file
        let rotated = env.dir.join("logs").join("access.log.1");
        fs::rename(&env.log_path, &rotated).unwrap();

        signal_master(&env, "USR1");
        std::thread::sleep(Duration::from_millis(300));

        // new request → log line goes to the reopened fd
        assert!(curl_get(env.port, "/hello.txt").contains("hello"));

        // QUIT → workers flush before exiting (buffered lines land on disk deterministically)
        signal_master(&env, "QUIT");
        env.wait_exit(Duration::from_secs(5));

        assert!(env.log_path.exists(), "USR1 后 access log 应重建");
        let new_content = fs::read_to_string(&env.log_path).unwrap();
        let old_content = fs::read_to_string(&rotated).unwrap();
        assert!(
            old_content.contains("hello.txt"),
            "轮转文件应含首轮请求行: {:?}",
            old_content
        );
        assert!(
            new_content.contains("hello.txt"),
            "新文件应含重开后请求行: {:?}",
            new_content
        );
        env.cleanup();
    }

    /// The respawn branch (mirrors ngx_reap_children): a worker dies
    /// → respawned regardless of the cause (QUIT clean exit, SIGKILL
    /// crash — NGX_PROCESS_RESPAWN's unconditional respawn parity);
    /// the service keeps serving after a crash respawn.
    #[test]
    fn respawn_clean_exit_and_crash() {
        let mut env = setup("respawn2", "2", false);
        wait_ready(&env);
        let master = env.master_pid();
        assert_eq!(worker_count(master), 2);

        // 1. QUIT one worker directly → clean exit → master respawns → count back to 2
        let wps = worker_pids(master);
        assert_eq!(wps.len(), 2);
        signal_pid(wps[0], "QUIT");
        wait_stderr_contains(&env, "respawning", Duration::from_secs(5));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let pids = worker_pids(master);
            if pids.len() == 2 && !pids.contains(&wps[0]) {
                break; // new pid took over
            }
            assert!(
                Instant::now() < deadline,
                "respawn 未完成: {:?}",
                worker_pids(master)
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        // 2. SIGKILL another → crash → respawned too (the guard only
        //    caps *consecutive rapid* deaths — a single crash after a
        //    healthy interval resets the count)
        let wps = worker_pids(master);
        let old = wps[0];
        signal_pid(old, "KILL");
        wait_stderr_contains(&env, "respawning", Duration::from_secs(5));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let pids = worker_pids(master);
            if pids.len() == 2 && !pids.contains(&old) {
                break; // new pid took over
            }
            assert!(
                Instant::now() < deadline,
                "crash respawn 未完成: {:?}",
                worker_pids(master)
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        // the service keeps serving after the crash respawn
        assert!(
            curl_get(env.port, "/hello.txt").contains("hello"),
            "崩溃重生后服务应持续可用"
        );

        // 3. QUIT master → clean exit
        signal_master(&env, "QUIT");
        env.wait_exit(Duration::from_secs(5));
        env.cleanup();
    }

    /// Crash-loop guard (deviation from the vendor's uncapped
    /// NGX_PROCESS_RESPAWN): consecutive rapid deaths cap the
    /// respawns — after RESPAWN_GUARD_MAX of them the master stops
    /// respawning (error log) and the service stays down until
    /// HUP/redeploy. Each kill below lands within the guard window
    /// of the previous death, so the five respawns accumulate and
    /// the sixth death trips the cap.
    #[test]
    fn crash_loop_guard_stops_respawn() {
        let mut env = setup("respawn-guard", "1", false);
        wait_ready(&env);
        let master = env.master_pid();

        // 5 rapid kills → each respawns (the accumulated rapid count
        // stays under the cap)
        for i in 0..5 {
            let wps = worker_pids(master);
            assert_eq!(wps.len(), 1, "第 {} 次击杀前应有 1 个 worker", i + 1);
            let old = wps[0];
            signal_pid(old, "KILL");
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let pids = worker_pids(master);
                if pids.len() == 1 && !pids.contains(&old) {
                    break; // the new worker took over
                }
                assert!(
                    Instant::now() < deadline,
                    "第 {} 次击杀后 respawn 未完成",
                    i + 1
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        // the 6th rapid death trips the guard → no respawn
        let wps = worker_pids(master);
        signal_pid(wps[0], "KILL");
        wait_stderr_contains(&env, "crash-loop guard", Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(worker_count(master), 0, "守护触发后不应再重生");

        signal_master(&env, "QUIT");
        env.wait_exit(Duration::from_secs(5));
        env.cleanup();
    }

    /// WINCH noaccept: workers stop accepting, in-flight requests
    /// continue; HUP restores. (USR2 upgrade-chain coverage: see
    /// usr2_binary_upgrade_handoff.)
    #[test]
    fn winch_noaccept_and_hup_resume() {
        use std::io::{Read, Write};
        let mut env = setup("usr2winch", "1", false);
        wait_ready(&env);

        // WINCH → workers noaccept (cf. ngx_noaccepting: stop accepting,
        // neither master nor worker exits)
        signal_master(&env, "WINCH");
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            env.child.try_wait().ok().flatten().is_none(),
            "WINCH 不应终止 master"
        );
        assert_eq!(worker_count(env.master_pid()), 1);
        // new connections are not accepted (backlog pending — no response)
        let mut c = TcpStream::connect(("127.0.0.1", env.port)).unwrap();
        c.set_read_timeout(Some(Duration::from_millis(800)))
            .unwrap();
        c.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut buf = [0u8; 64];
        // both rejection shapes are acceptable: a committed accept SQE completes → immediate close (RST/EOF);
        // no pending SQE → backlog pending (read timeout WouldBlock)
        let r = c.read(&mut buf);
        assert!(
            matches!(&r, Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::ConnectionReset)
                || matches!(r, Ok(0)),
            "noaccept 后新连接不应有响应: {:?}",
            r
        );
        drop(c);

        // HUP reload: the new generation forks (same listen fd) and resumes accepting — cf.
        // the old-generation yield semantics of the USR2→WINCH→HUP upgrade flow
        signal_master(&env, "HUP");
        assert!(curl_get(env.port, "/hello.txt").contains("hello"));

        signal_master(&env, "QUIT");
        env.wait_exit(Duration::from_secs(5));
        env.cleanup();
    }

    /// USR2 binary upgrade (mirrors ngx_exec_new_binary + the
    /// upgrade chain):
    /// - the .oldbin pid file appears; the new master takes over
    ///   the pid file (new pid)
    /// - shared listen fds — the new generation keeps serving
    /// - old generation WINCH (noaccept) + QUIT graceful exit;
    ///   .oldbin cleanup
    /// - the new generation continues serving
    #[test]
    fn usr2_binary_upgrade_handoff() {
        let mut env = setup("usr2upgrade", "1", false);
        wait_ready(&env);
        let old_pid = env.master_pid();
        assert!(curl_get(env.port, "/hello.txt").contains("hello"));
        let oldbin = PathBuf::from(format!("{}.oldbin", env.pid_path.display()));

        signal_master(&env, "USR2");

        // .oldbin appears + the new master rewrites the pid file (different pid)
        let deadline = Instant::now() + Duration::from_secs(10);
        let new_pid = loop {
            if oldbin.exists() && env.pid_path.exists() {
                if let Ok(text) = fs::read_to_string(&env.pid_path) {
                    if let Ok(p) = text.trim().parse::<i32>() {
                        if p != old_pid {
                            break p;
                        }
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "新 master 未接管 pid 文件；stderr: {}",
                env.stderr_tail()
            );
            std::thread::sleep(Duration::from_millis(50));
        };

        // the new generation keeps serving (shared listen fd — kernel distribution)
        assert!(curl_get(env.port, "/hello.txt").contains("hello"));
        // the new generation forks its own workers
        assert_eq!(worker_count(new_pid), 1, "新 master 应有自己的 worker");

        // old generation yields: WINCH (noaccept) → QUIT (drain and exit)
        let _ = Command::new("kill")
            .args(["-WINCH", &old_pid.to_string()])
            .output();
        let _ = Command::new("kill")
            .args(["-QUIT", &old_pid.to_string()])
            .output();
        let st = env.wait_exit(Duration::from_secs(5));
        assert!(st.success(), "旧代应干净退出: {:?}", st);

        // old generation exits: .oldbin cleaned up; the new generation keeps serving
        assert!(!oldbin.exists(), ".oldbin 应随旧代退出清理");
        assert!(curl_get(env.port, "/hello.txt").contains("hello"));

        // clean up the new generation
        let _ = Command::new("kill")
            .args(["-QUIT", &new_pid.to_string()])
            .output();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let alive = Command::new("kill")
                .args(["-0", &new_pid.to_string()])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!env.pid_path.exists(), "新代退出应删 pid 文件");
        env.cleanup();
    }

    /// reload with a listen address change (mirrors ngx_init_cycle's
    /// listening rebind): the master rebinds and serves on the new
    /// port; the old port closes with the old generation's exit.
    #[test]
    fn reload_listens_on_new_port() {
        let mut env = setup("portchange", "1", false);
        wait_ready(&env);
        let old_port = env.port;
        let new_port = free_port();

        write_conf(
            &env.conf,
            &env.dir.join("www"),
            new_port,
            "1",
            None,
            &env.pid_path,
        );
        signal_master(&env, "HUP");

        // the new port is available and serving correctly
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let conn = TcpStream::connect(("127.0.0.1", new_port)).is_ok();
            let body = if conn {
                curl_get(new_port, "/hello.txt")
            } else {
                String::new()
            };
            if conn && body.contains("hello world") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "新端口未生效: conn={} body={}",
                conn,
                body
            );
            std::thread::sleep(Duration::from_millis(100));
        }

        // the old port closes as the old-generation workers exit (inherited fd released)
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if TcpStream::connect(("127.0.0.1", old_port)).is_err() {
                break;
            }
            assert!(Instant::now() < deadline, "旧端口应在旧代退出后关闭");
            std::thread::sleep(Duration::from_millis(100));
        }

        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(worker_count(env.master_pid()), 1, "新一代 worker 数");

        signal_master(&env, "QUIT");
        env.wait_exit(Duration::from_secs(5));
        env.cleanup();
    }

    /// Multi-listener e2e (mirrors the ngx_open_listening_sockets
    /// array): two listen addresses each serve their own server
    /// root; workers inherit all fds.
    #[test]
    fn multi_listener_master_serves_both() {
        let dir = std::env::temp_dir().join(format!("ioring-master-e2e-{}-ml", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let www_a = dir.join("www_a");
        let www_b = dir.join("www_b");
        fs::create_dir_all(&www_a).unwrap();
        fs::create_dir_all(&www_b).unwrap();
        fs::write(www_a.join("hello.txt"), b"A-root").unwrap();
        fs::write(www_b.join("hello.txt"), b"B-root").unwrap();
        let pid_path = dir.join("nginx.pid");
        let p1 = free_port();
        let p2 = free_port();
        let conf = dir.join("nginx.conf");
        fs::write(
            &conf,
            format!(
                "worker_processes 1;\npid {};\nevents {{ }}\n\
                 http {{\n\
                 \x20   server {{\n        listen 127.0.0.1:{};\n        root {};\n    }}\n\
                 \x20   server {{\n        listen 127.0.0.1:{};\n        root {};\n    }}\n\
                 }}\n",
                pid_path.display(),
                p1,
                www_a.display(),
                p2,
                www_b.display(),
            ),
        )
        .unwrap();
        let stderr_path = dir.join("stderr.log");
        let err_file = fs::File::create(&stderr_path).unwrap();
        let mut child = Command::new(BIN)
            .arg("-c")
            .arg(&conf)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(err_file))
            .spawn()
            .expect("spawn anginx");

        // both ports ready
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let c1 = TcpStream::connect(("127.0.0.1", p1)).is_ok();
            let c2 = TcpStream::connect(("127.0.0.1", p2)).is_ok();
            if c1 && c2 && pid_path.exists() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "双 listener 未就绪: {} {}; stderr: {}",
                c1,
                c2,
                fs::read_to_string(&stderr_path).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        assert_eq!(curl_get(p1, "/hello.txt"), "A-root", "listener 1 root");
        assert_eq!(curl_get(p2, "/hello.txt"), "B-root", "listener 2 root");

        let _ = Command::new("kill")
            .args(["-QUIT", &child.id().to_string()])
            .output();
        let st = child.wait().expect("wait");
        assert!(st.success(), "master 应干净退出: {:?}", st);
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn reload_listen_busy_keeps_old_generation() {
        let mut env = setup("busyport", "1", false);
        wait_ready(&env);

        // the test process occupies the target port
        let blocker = TcpListener::bind("127.0.0.1:0").unwrap();
        let busy_port = blocker.local_addr().unwrap().port();

        write_conf(
            &env.conf,
            &env.dir.join("www"),
            busy_port,
            "1",
            None,
            &env.pid_path,
        );
        signal_master(&env, "HUP");
        std::thread::sleep(Duration::from_millis(500));

        // master alive, old port still serving, old generation not replaced
        assert!(
            env.child.try_wait().ok().flatten().is_none(),
            "重绑失败不应退出 master"
        );
        assert!(curl_get(env.port, "/hello.txt").contains("hello world"));
        assert_eq!(worker_count(env.master_pid()), 1, "旧代应保留");
        let err = env.stderr_tail();
        assert!(
            err.contains("listen error"),
            "stderr 缺重绑失败日志: {}",
            err
        );

        signal_master(&env, "QUIT");
        env.wait_exit(Duration::from_secs(5));
        drop(blocker);
        env.cleanup();
    }

    /// reload with a pid path change (mirrors ngx_init_cycle's
    /// create-new/remove-old): the new pid file is created, the old
    /// removed, contents correct; exit cleanup uses the new path.
    #[test]
    fn reload_pid_path_change() {
        let mut env = setup("pidchange", "1", false);
        wait_ready(&env);
        let old_pid_path = env.pid_path.clone();
        let new_pid_path = env.dir.join("run2").join("nginx.pid");

        write_conf(
            &env.conf,
            &env.dir.join("www"),
            env.port,
            "1",
            None,
            &new_pid_path,
        );
        signal_master(&env, "HUP");

        // new pid file appears + old one removed
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if new_pid_path.exists() && !old_pid_path.exists() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "pid 迁移未完成: new={} old={}",
                new_pid_path.exists(),
                old_pid_path.exists()
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        // service continues (new generation); new pid content = master pid
        assert!(curl_get(env.port, "/hello.txt").contains("hello world"));
        let pid_text = fs::read_to_string(&new_pid_path).unwrap();
        assert_eq!(
            pid_text.trim().parse::<u32>().unwrap(),
            env.child.id(),
            "新 pid 文件应为 master pid"
        );

        // exit cleanup goes through the new path
        env.pid_path = new_pid_path.clone();
        signal_master(&env, "QUIT");
        env.wait_exit(Duration::from_secs(5));
        assert!(!new_pid_path.exists(), "退出应删除新路径 pid 文件");
        env.cleanup();
    }

    /// QUIT drain (mirrors ngx_worker_process_cycle's ngx_quit
    /// branch):
    /// ① idle keepalive connections are closed (EOF, mirrors
    ///    ngx_close_idle_connections)
    /// ② in-flight requests (headers incomplete) are not cut off —
    ///    after completion the response is delivered as usual
    ///    (mirrors ngx_exiting closing once requests complete; the
    ///    drain does not hang)
    /// ③ after the drain completes the worker exits (old pid gone)
    #[test]
    fn quit_drains_inflight_and_closes_idle() {
        use std::io::{Read, Write};
        let mut env = setup("quit-drain", "1", false);
        wait_ready(&env);

        // connection A: idle after one keepalive request/response round
        let mut a = TcpStream::connect(("127.0.0.1", env.port)).unwrap();
        a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        a.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 256];
        while !String::from_utf8_lossy(&buf).contains("hello world") {
            let n = a.read(&mut chunk).unwrap();
            assert!(n > 0, "A 响应中断");
            buf.extend_from_slice(&chunk[..n]);
        }

        // connection B: in-flight request (headers incomplete, missing trailing blank line)
        let mut b = TcpStream::connect(("127.0.0.1", env.port)).unwrap();
        b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        b.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n")
            .unwrap();
        std::thread::sleep(Duration::from_millis(300)); // ensure it is accepted and parsed

        // send QUIT to the worker directly (bypassing the master broadcast)
        let wpid = worker_pids(env.master_pid())[0];
        signal_pid(wpid, "QUIT");

        // ① A idle → server closes → EOF
        let mut eof = [0u8; 64];
        let n = a.read(&mut eof).unwrap_or(0);
        assert_eq!(n, 0, "空闲连接应被 QUIT 排空关闭（EOF）");

        // ② B in-flight → not cut; complete the request → response delivered
        b.write_all(b"\r\n").unwrap();
        let mut got = Vec::new();
        loop {
            let mut chunk = [0u8; 256];
            match b.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    got.extend_from_slice(&chunk[..n]);
                    if String::from_utf8_lossy(&got).contains("hello world") {
                        break;
                    }
                }
                Err(e) => panic!("B 在途请求被切断: {}", e),
            }
        }
        assert!(
            String::from_utf8_lossy(&got).contains("hello world"),
            "在途请求应排空完成"
        );

        // ③ drain complete → old worker exits (respawned with a new pid — does not affect assertions)
        let deadline = Instant::now() + Duration::from_secs(5);
        while worker_pids(env.master_pid()).contains(&wpid) {
            assert!(
                Instant::now() < deadline,
                "worker 应在排空完成后退出；stderr: {}",
                env.stderr_tail()
            );
            std::thread::sleep(Duration::from_millis(100));
        }

        signal_master(&env, "QUIT");
        env.wait_exit(Duration::from_secs(5));
        env.cleanup();
    }

    /// worker_connections enforcement (mirrors ngx_get_connection's
    /// "worker_connections are not enough"): over-limit accepted
    /// connections are closed + a stderr warning; requests within
    /// the limit work normally.
    #[test]
    fn worker_connections_enforced() {
        use std::io::{Read, Write};
        let mut env = setup_with_events("wconn", "1", false, "events { worker_connections 1; }\n");
        wait_ready(&env);
        // the wait_ready probe connection must be reclaimed first (EOF → slab removal), otherwise
        // it competes for the quota of 1
        std::thread::sleep(Duration::from_millis(500));

        // connection 1: served normally (occupies the only slot — keepalive idle held)
        let mut a = TcpStream::connect(("127.0.0.1", env.port)).unwrap();
        a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        a.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 256];
        while !String::from_utf8_lossy(&buf).contains("hello world") {
            let n = a.read(&mut chunk).unwrap();
            assert!(n > 0, "连接 1 响应中断");
            buf.extend_from_slice(&chunk[..n]);
        }

        // connection 2: over the limit → closed right after accept (no response; client sees EOF/RST)
        let mut b = TcpStream::connect(("127.0.0.1", env.port)).unwrap();
        b.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        b.write_all(b"GET /hello.txt HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut got = [0u8; 64];
        // unread request data at close → RST (cf. kernel semantics); EOF/RST both count as rejection
        let n = match b.read(&mut got) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => 0,
            Err(e) => panic!("超限连接意外错误: {}", e),
        };
        assert_eq!(n, 0, "超限连接应被拒绝（无响应数据）");

        // stderr warning (cf. the ngx_log "worker_connections are not enough")
        wait_stderr_contains(
            &env,
            "worker_connections are not enough",
            Duration::from_secs(3),
        );

        // after connection 1 releases (closes), the slot is reclaimed: a new connection works
        drop(a);
        std::thread::sleep(Duration::from_millis(300));
        let c = curl_get(env.port, "/hello.txt");
        assert!(c.contains("hello world"), "名额回收后应正常服务: {}", c);

        signal_master(&env, "QUIT");
        env.wait_exit(Duration::from_secs(5));
        env.cleanup();
    }

    /// daemon mode (mirrors ngx_daemon): the command returns
    /// immediately (the original process exits after forking); the
    /// daemon process serves normally; clean exit after TERM (pid
    /// file removed).
    #[test]
    fn daemon_mode_detaches_and_serves() {
        let dir =
            std::env::temp_dir().join(format!("ioring-master-e2e-{}-daemon", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let www = dir.join("www");
        fs::create_dir_all(&www).unwrap();
        fs::write(www.join("hello.txt"), b"hello world").unwrap();
        let pid_path = dir.join("nginx.pid");
        let port = free_port();
        let conf = dir.join("nginx.conf");
        write_conf_events(&conf, &www, port, "1", None, &pid_path, "events { }\n");

        let mut child = Command::new(BIN)
            .args(["-d", "-c", conf.to_str().unwrap()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn -d");
        // the original process should exit immediately (_exit after the first daemonize fork)
        let status = child.wait().expect("wait");
        assert!(
            status.success(),
            "daemonize 后原始进程应成功退出: {:?}",
            status
        );

        // daemon process ready: pid file + port
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if pid_path.exists() && TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "daemon 未就绪");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(curl_get(port, "/hello.txt").contains("hello world"));

        // TERM stop (cf. ngx_term_handler → clean exit + pid removal)
        let pid: u32 = fs::read_to_string(&pid_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        signal_pid(pid as i32, "TERM");
        let deadline = Instant::now() + Duration::from_secs(5);
        while pid_path.exists() {
            assert!(Instant::now() < deadline, "TERM 后 pid 文件应删除");
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Daemon-mode bind failure must be visible (cf. nginx: listen
    /// sockets are opened inside ngx_init_cycle, before ngx_daemon —
    /// a bind error surfaces in the foreground with a non-zero exit).
    /// Regression: the bind used to happen inside the daemon (after
    /// the double fork), so a port conflict made the spawning process
    /// exit 0 immediately and the failure died silently in the
    /// daemon child — deploy scripts then reported false success.
    #[test]
    fn daemon_bind_conflict_is_visible() {
        let dir =
            std::env::temp_dir().join(format!("ioring-master-e2e-{}-bindconf", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let www = dir.join("www");
        fs::create_dir_all(&www).unwrap();
        fs::write(www.join("hello.txt"), b"hello world").unwrap();
        let pid_path = dir.join("nginx.pid");
        let port = free_port();
        let conf = dir.join("nginx.conf");
        write_conf_events(&conf, &www, port, "1", None, &pid_path, "events { }\n");

        // instance A occupies the port (foreground master)
        let mut a = Command::new(BIN)
            .arg("-c")
            .arg(&conf)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn A");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if pid_path.exists() && TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "instance A not ready");
            std::thread::sleep(Duration::from_millis(50));
        }

        // instance B: same conf/port, daemon mode — the bind conflict
        // must fail the spawning process visibly (non-zero + stderr)
        let stderr_path = dir.join("stderr-b.log");
        let err_file = fs::File::create(&stderr_path).unwrap();
        let mut b = Command::new(BIN)
            .args(["-d", "-c", conf.to_str().unwrap()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(err_file))
            .spawn()
            .expect("spawn B -d");
        let status = b.wait().expect("wait B");
        let stderr_text = fs::read_to_string(&stderr_path).unwrap_or_default();
        assert!(
            !status.success(),
            "daemon bind conflict must exit non-zero; stderr: {}",
            stderr_text
        );
        assert!(
            stderr_text.contains("listen error"),
            "stderr should carry the listen error, got: {}",
            stderr_text
        );

        let _ = Command::new("kill")
            .args(["-TERM", &a.id().to_string()])
            .output();
        let _ = a.wait();
        let _ = fs::remove_dir_all(&dir);
    }
}
