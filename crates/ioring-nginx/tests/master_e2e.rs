//! master/worker 进程模型 e2e（colima VM 内运行——fork/io_uring/信号
//! 仅 Linux）。
//!
//! 覆盖（对照 ngx_master_process_cycle 各信号分支）：
//! - fork：worker_processes N → N 个子进程
//! - QUIT/TERM：干净退出 + pid 文件删除
//! - `-s stop`：对照 ngx_signal_process（读 pid 文件 → kill）
//! - HUP reload：新旧代切换 + 新配置生效（对照 ngx_reconfigure）
//! - USR1 日志轮转重开（对照 ngx_reopen：改名后新文件重建、旧内容留存）

#[cfg(target_os = "linux")]
mod e2e {
    use std::fs;
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    const BIN: &str = env!("CARGO_BIN_EXE_ioring-nginx");

    /// 测试环境（独立临时目录；master 子进程句柄）。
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

        /// 等待 master 退出（轮询 try_wait；超时 panic）。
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

        /// 清理：确保 master 退出（失败路径兜底 KILL）后删目录。
        fn cleanup(&mut self) {
            if self.child.try_wait().ok().flatten().is_none() {
                let _ = Command::new("kill")
                    .args(["-KILL", &self.child.id().to_string()])
                    .output();
                let _ = self.child.wait();
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn free_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    }

    fn write_conf(
        conf: &Path,
        root: &Path,
        port: u16,
        workers: &str,
        access_log: Option<&Path>,
        pid_path: &Path,
    ) {
        let al = match access_log {
            Some(p) => format!("    access_log {};\n", p.display()),
            None => String::new(),
        };
        let text = format!(
            "worker_processes {};\npid {};\nevents {{ }}\nhttp {{\n{}    server {{\n        listen 127.0.0.1:{};\n        root {};\n    }}\n}}\n",
            workers,
            pid_path.display(),
            al,
            port,
            root.display(),
        );
        fs::write(conf, text).unwrap();
    }

    /// 建环境并 spawn master（stderr → 文件供失败诊断）。
    fn setup(name: &str, workers: &str, access_log: bool) -> Env {
        let dir =
            std::env::temp_dir().join(format!("ioring-master-e2e-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        let www = dir.join("www");
        fs::create_dir_all(&www).unwrap();
        fs::write(www.join("hello.txt"), b"hello world").unwrap();
        let pid_path = dir.join("run").join("nginx.pid");
        let log_path = dir.join("logs").join("access.log");
        // access_log 打开语义：create 文件但不建父目录（宽容 warn 禁用）
        // ——测试预建目录（对照 nginx 用户自建 logs/）
        fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        let port = free_port();
        let conf = dir.join("nginx.conf");
        write_conf(
            &conf,
            &www,
            port,
            workers,
            access_log.then_some(log_path.as_path()),
            &pid_path,
        );
        let stderr_path = dir.join("stderr.log");
        let err_file = fs::File::create(&stderr_path).unwrap();
        let child = Command::new(BIN)
            .arg("-c")
            .arg(&conf)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(err_file))
            .spawn()
            .expect("spawn ioring-nginx");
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

    /// 等待就绪：pid 文件出现 + 端口可连。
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
            .expect("curl 不可用（VM 内运行）");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// master 直接子进程数（对照 worker_processes——pgrep -P）。
    fn worker_count(master_pid: i32) -> usize {
        let out = Command::new("pgrep")
            .args(["-P", &master_pid.to_string()])
            .output()
            .expect("pgrep");
        if !out.status.success() {
            return 0; // pgrep 无匹配退出码 1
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

    /// fork N worker + 服务可用 + QUIT 干净退出（pid 文件删除）。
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

    /// TERM（stop）：master 即时终止 + pid 文件删除。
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

    /// `-s stop`（对照 ngx_signal_process：读 pid 文件 → kill）。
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

    /// HUP reload（对照 ngx_reconfigure）：重读配置 → 新一代 worker →
    /// 旧代优雅退出；新 root 生效。
    #[test]
    fn reload_picks_up_new_config() {
        let mut env = setup("reload", "2", false);
        wait_ready(&env);
        assert!(curl_get(env.port, "/hello.txt").contains("hello world"));

        // 新 root（不同内容）+ 重写配置
        let www2 = env.dir.join("www2");
        fs::create_dir_all(&www2).unwrap();
        fs::write(www2.join("hello.txt"), b"new config content").unwrap();
        write_conf(&env.conf, &www2, env.port, "2", None, &env.pid_path);

        signal_master(&env, "HUP");

        // 重叠期旧 worker 可能仍 accept（共享 listen fd）——重试至新内容
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let body = curl_get(env.port, "/hello.txt");
            if body.contains("new config content") {
                break;
            }
            assert!(Instant::now() < deadline, "reload 未生效: {}", body);
            std::thread::sleep(Duration::from_millis(100));
        }

        // 旧代已退（QUIT 后即时退出）→ 子进程数回到 2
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

    /// USR1 日志轮转重开（对照 ngx_reopen）：改名后新文件重建、
    /// 旧内容留存改名文件；worker 退出时缓冲行落盘（确定性断言）。
    #[test]
    fn reopen_logs_on_usr1() {
        let mut env = setup("reopen", "1", true);
        wait_ready(&env);
        assert!(curl_get(env.port, "/hello.txt").contains("hello"));
        // access log 文件在 worker bind 期创建
        let deadline = Instant::now() + Duration::from_secs(5);
        while !env.log_path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(env.log_path.exists(), "access log 应已创建");

        // 轮转：改名旧文件
        let rotated = env.dir.join("logs").join("access.log.1");
        fs::rename(&env.log_path, &rotated).unwrap();

        signal_master(&env, "USR1");
        std::thread::sleep(Duration::from_millis(300));

        // 新请求 → 日志行进重开后的新 fd
        assert!(curl_get(env.port, "/hello.txt").contains("hello"));

        // QUIT → worker 退出前 flush（缓冲行确定落盘）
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
}
