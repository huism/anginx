//! The master/worker process model (mirrors
//! ngx_master_process_cycle / ngx_worker_process_cycle /
//! ngx_start_worker_processes in nginx
//! `src/os/unix/ngx_process_cycle.c`, plus ngx_create_pidfile /
//! ngx_signal_process / the reload part of ngx_init_cycle in
//! `src/core/ngx_cycle.c`).
//!
//! Division of labor:
//! - **master**: config loading, listen binding (fds inherited by
//!   workers after fork), pid file writing, worker forking, the
//!   signal main loop (blocking signalfd reads — mirroring
//!   sigsuspend semantics; the master has no event loop), child
//!   reaping, reload/reopen/stop/quit orchestration
//! - **worker**: reset the signal mask → build an HttpServer from
//!   inherited listen fds (its own io_uring — created after fork) →
//!   event loop → exit
//!
//! Deviation notes:
//! - daemon mode `-d` implemented (mirrors ngx_daemon; `-g` global
//!   directives deferred)
//! - multiple listeners implemented (mirrors the
//!   ngx_open_listening_sockets array: listen addresses
//!   deduplicated, in server declaration order; workers inherit all
//!   fds; the USR2 NGINX environment carries all fds)
//! - USR2 binary upgrade: implemented (scoped — mirrors
//!   ngx_exec_new_binary: NGINX environment inherits listen fds +
//!   execv; the pid file yields to .oldbin; deviations: no upgrade
//!   lock, argv[0] passed straight to execv (no PATH resolution));
//!   WINCH noaccept implemented (master broadcasts → workers stop
//!   accepting, in-flight requests served as usual)
//! - terminate escalation implemented (mirrors the exponential delay
//!   backoff of ngx_master_process_cycle: starting at 50ms,
//!   setitimer(ITIMER_REAL) → SIGALRM wakes the loop, delay *= 2 and
//!   re-send TERM; delay > 1000 → one-shot SIGKILL fallback.
//!   Deviation: no sigio count cap — every tick broadcasts to all)
//! - graceful QUIT (worker-side draining implemented: stop
//!   accepting + close idle keepalives + exit after in-flight
//!   requests finish); idle h2 connections are not reclaimed
//!   separately (deviation recorded in docs/user-guide.md §8)
//! - reload re-applies the error_log directive (mirrors ngx_init_cycle
//!   re-parsing: path change switches the writer / level updates;
//!   USR1 reopens the master's own error_log by path — mirrors
//!   ngx_reopen_logs)
//! - accept_mutex not needed (single-shot chained accept + multiple
//!   workers sharing one listen fd — kernel io_uring wakeups
//!   distribute naturally); worker_connections enforced (mirrors the
//!   ngx_get_connection limit warning)
//! - a worker exiting non-zero or crashing on a signal is not
//!   respawned (mirroring NGX_PROCESS_RESPAWN's unconditional
//!   respawn would risk crash loops; respawn only on clean exit
//!   outside the stopping phase)

use std::ffi::OsString;
use std::io;
use std::mem;
use std::net::SocketAddr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ngx_conf::Directive;
use ngx_event::listener::Listener;
use ngx_event::signal::{self, SignalWatcher, MASTER_SIGNALS};
use ngx_http::config::{parse_http, HttpConfig};
use ngx_http::http_server::{HttpServer, WORKER_SIGNAL_SET};

use crate::config::{self, LoadedConfig};
use crate::pid;

/// The configuration build product (interpreted http block + listen
/// address list — deduplicated, in server declaration order; mirrors
/// the listening array of ngx_open_listening_sockets).
pub struct Built {
    pub config: Arc<HttpConfig>,
    pub listen_addrs: Vec<SocketAddr>,
    /// Per-address SO_REUSEPORT flag (mirrors ngx_listening_t.reuseport
    /// — first server declaring the address with `listen ... reuseport`)
    pub listen_reuseport: Vec<bool>,
}

/// Build the configuration (mirrors the http-block interpretation of
/// ngx_init_cycle: find the http block → parse_http → correct
/// relative roots against the `-p` prefix). Shared by first startup
/// and reload.
pub fn build_config(cfg: &LoadedConfig, prefix: Option<&str>) -> Result<Built, String> {
    let http_block: &[Directive] = cfg
        .directives
        .iter()
        .find(|d| d.name == "http")
        .and_then(|d| d.block.as_ref())
        .ok_or("no 'http' block in configuration")?;

    let mut http_config =
        parse_http(http_block).map_err(|e| format!("http config error: {}", e))?;

    // -p prefix：相对 root 以 prefix 为基（对照 nginx prefix/html 语义）
    if let Some(prefix) = prefix {
        let prefix = std::path::Path::new(prefix);
        for server in &mut http_config.servers {
            if server.root.is_relative() {
                server.root = prefix.join(&server.root);
            }
            for loc in &mut server.locations {
                if let Some(r) = &mut loc.root {
                    if r.is_relative() {
                        *r = prefix.join(&*r);
                    }
                }
            }
        }
    }

    // listen 地址去重（server 声明序——同地址多 server 共享 socket；
    // :0 ephemeral 每次声明独立 socket——测试场景）
    let mut listen_addrs: Vec<SocketAddr> = Vec::new();
    let mut listen_reuseport: Vec<bool> = Vec::new();
    for s in &http_config.servers {
        if s.listen.port() == 0 || !listen_addrs.contains(&s.listen) {
            listen_addrs.push(s.listen);
            // reuseport 标志随首声明 server（对照 ngx_listening_t
            // 的 per-listening 标志）
            listen_reuseport.push(s.reuseport);
        }
    }
    Ok(Built {
        config: Arc::new(http_config),
        listen_addrs,
        listen_reuseport,
    })
}

/// Master startup parameters.
pub struct MasterParams {
    /// First-generation configuration.
    pub config: Arc<HttpConfig>,
    /// First-generation listen address list (deduplicated, in server
    /// declaration order).
    pub listen_addrs: Vec<SocketAddr>,
    /// Per-address SO_REUSEPORT flag (parallel to listen_addrs).
    pub listen_reuseport: Vec<bool>,
    /// Pid file path.
    pub pid_path: PathBuf,
    /// Worker count (the `worker_processes` directive).
    pub worker_processes: usize,
    /// Per-worker connection limit (the `worker_connections`
    /// directive; mirrors ngx_cycle->connection_n).
    pub worker_connections: usize,
    /// Configuration file path (re-read on reload).
    pub conf_path: PathBuf,
    /// The `-p` prefix (used when re-reading on reload).
    pub prefix: Option<String>,
    /// The `-g` global directive string (re-read on reload — mirrors
    /// cycle->conf_param).
    pub conf_param: Option<String>,
    /// Full argv (including argv[0] — for re-exec via USR2 execv;
    /// mirrors ngx_argv).
    pub argv: Vec<OsString>,
}

/// master 循环状态（对照 ngx_master_process_cycle 的局部变量：
/// ccf/ccycle/live/ngx_terminate/ngx_quit/ngx_reconfigure/ngx_reopen）。
struct MasterState {
    conf_path: PathBuf,
    prefix: Option<String>,
    /// -g 全局指令串（reload 重读用——对照 cycle->conf_param）。
    conf_param: Option<String>,
    pid_path: PathBuf,
    listen_addrs: Vec<SocketAddr>,
    /// Per-address SO_REUSEPORT flag (parallel to listen_addrs —
    /// reload rebind uses it)
    listen_reuseport: Vec<bool>,
    /// master 持有的 listeners（quit 后关闭——对照
    /// ngx_close_listening_sockets；worker 继承 fd 不受影响）。
    listeners: Vec<Listener>,
    /// 当前代配置（reload 后更新）。
    config: Arc<HttpConfig>,
    /// 每 worker 连接上限（reload 重读更新——对照 ngx_init_cycle 周期级）。
    worker_connections: usize,
    /// 当前代 worker pids。
    workers: Vec<i32>,
    /// 旧代 worker pids（reload 优雅退出期）。
    old_workers: Vec<i32>,
    /// USR2 新二进制进程 pid（0 = 无——对照 ngx_new_binary）。
    new_binary: i32,
    /// .oldbin pid 文件路径（USR2 后——对照 ccf->oldpid）。
    oldbin_path: Option<PathBuf>,
    /// 完整 argv（USR2 execv——对照 ngx_argv）。
    argv: Vec<OsString>,
    terminate: bool,
    quit: bool,
    /// terminate escalation 延迟（毫秒；0 = 未激活——对照
    /// ngx_master_process_cycle 的 delay 变量）
    term_delay: u32,
}

/// The master process (mirrors ngx_master_process_cycle). Returns
/// the exit code.
pub fn run(params: MasterParams) -> Result<i32, String> {
    // 1. 绑定 listen（master 持 fd，fork 后 worker 继承——对照
    //    ngx_open_listening_sockets 在 fork 前完成）。USR2 升级
    //    场景：NGINX 环境继承旧代 listen fd 列表（对照
    //    ngx_add_inherited_sockets——不重绑，新旧代共享同一
    //    open file description，内核分发 accept）
    let listeners: Vec<Listener> = match std::env::var("NGINX") {
        Ok(v) => {
            ngx_core::ngx_notice!("using inherited sockets from \"{}\"", v);
            let fds: Vec<i32> = v
                .split([':', ';'])
                .filter(|s| !s.is_empty())
                .map(|s| s.parse().ok())
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| format!("invalid NGINX env: {}", v))?;
            if fds.len() != params.listen_addrs.len() {
                return Err(format!(
                    "NGINX env fd count {} != listen count {}",
                    fds.len(),
                    params.listen_addrs.len()
                ));
            }
            fds.iter()
                .zip(&params.listen_addrs)
                .map(|(&fd, &addr)| Listener::from_raw_fd(fd, addr))
                .collect()
        }
        Err(_) => {
            let mut v = Vec::with_capacity(params.listen_addrs.len());
            for (i, a) in params.listen_addrs.iter().enumerate() {
                let l = if params.listen_reuseport.get(i).copied().unwrap_or(false) {
                    Listener::bind_reuseport(*a)
                } else {
                    Listener::bind(*a)
                };
                v.push(l.map_err(|e| format!("listen error: {}", e))?);
            }
            v
        }
    };
    for l in &listeners {
        ngx_core::ngx_notice!("listening on {}", l.addr);
    }

    // 2. pid 文件（对照 ngx_create_pidfile）
    pid::write(&params.pid_path, std::process::id())
        .map_err(|e| format!("open() \"{}\" failed: {}", params.pid_path.display(), e))?;

    // 3. 信号掩码 + signalfd（对照 ngx_master_process_cycle 的
    //    sigprocmask 块集；master 阻塞读 signalfd——对照 sigsuspend）
    let watcher = SignalWatcher::new(&MASTER_SIGNALS).map_err(|e| format!("signalfd: {}", e))?;

    // 4. fork workers（对照 ngx_start_worker_processes）
    let n = params.worker_processes;
    if n == 0 {
        return Err("worker_processes must be greater than 0".to_string());
    }
    let mut workers = Vec::with_capacity(n);
    for _ in 0..n {
        workers.push(fork_worker(
            &listeners,
            &params.config,
            params.worker_connections,
        )?);
    }
    ngx_core::ngx_notice!("started {} worker process(es)", n);

    let listen_addrs = listeners.iter().map(|l| l.addr).collect();
    let mut state = MasterState {
        conf_path: params.conf_path,
        prefix: params.prefix,
        conf_param: params.conf_param,
        pid_path: params.pid_path,
        listen_addrs,
        listen_reuseport: params.listen_reuseport,
        listeners,
        config: params.config,
        worker_connections: params.worker_connections,
        workers,
        old_workers: Vec::new(),
        new_binary: 0,
        oldbin_path: None,
        argv: params.argv,
        terminate: false,
        quit: false,
        term_delay: 0,
    };

    // 5. 主循环（对照 ngx_master_process_cycle 的 for(;;)：
    //    子进程全收且 terminate/quit → 退出）
    while !(state.workers.is_empty()
        && state.old_workers.is_empty()
        && (state.terminate || state.quit))
    {
        let info = match watcher.read_signal() {
            Ok(i) => i,
            Err(e) => return Err(format!("signalfd read error: {}", e)),
        };
        let signo = info.ssi_signo as libc::c_int;
        match signo {
            libc::SIGCHLD => reap_children(&mut state),
            libc::SIGTERM | libc::SIGINT => {
                // 对照 ngx_terminate 分支：首次激活 escalation
                // （delay = 50ms 起步——ngx_master_process_cycle 182 行）
                state.terminate = true;
                if state.term_delay == 0 {
                    state.term_delay = 50;
                    arm_term_alarm(state.term_delay);
                }
                broadcast(&state, libc::SIGTERM);
            }
            libc::SIGALRM => {
                // 对照 ngx_sigalrm 处理（140 行）：delay *= 2 指数退避
                // → 重发 TERM；delay > 1000 → SIGKILL 一次性兜底
                if !state.terminate {
                    continue; // 陈旧告警（防御：escalation 未激活）
                }
                let (kill, next) = term_step(state.term_delay);
                state.term_delay = next;
                if kill {
                    broadcast(&state, libc::SIGKILL);
                } else {
                    arm_term_alarm(state.term_delay);
                    broadcast(&state, libc::SIGTERM);
                }
            }
            libc::SIGQUIT => {
                // 对照 ngx_quit 分支：worker 收 QUIT + master 关监听 fd
                // （worker 继承 fd 不受影响——open file description 引用计数）
                state.quit = true;
                broadcast(&state, libc::SIGQUIT);
                state.listeners.clear();
            }
            libc::SIGHUP => reload(&mut state),
            libc::SIGUSR1 => {
                // 对照 ngx_reopen_logs：master 自身 error_log 按路径
                // 重开 + 广播 worker（access_log/error_log 均重开）
                ngx_core::ngx_notice!("reopening logs");
                if let Err(e) = ngx_core::log::reopen() {
                    ngx_core::ngx_error!("error_log reopen failed: {}", e);
                }
                broadcast(&state, libc::SIGUSR1);
            }
            libc::SIGUSR2 => {
                // 对照 ngx_change_binary 分支：fork + execv 新二进制
                // （NGINX 环境继承 listen fd）；旧代继续服务至
                // WINCH（noaccept）+ QUIT
                ngx_core::ngx_notice!("changing binary");
                match exec_new_binary(&mut state) {
                    Ok(pid) => {
                        state.new_binary = pid;
                    }
                    Err(e) => ngx_core::ngx_error!("changing binary failed: {}", e),
                }
            }
            libc::SIGWINCH => {
                // noaccept 广播（对照 ngx_signal_worker_processes：
                // worker 停止接受、在途照常服务——USR2 升级流程旧代
                // 让位；本项目直接广播，不等 reconfigure 时序）
                ngx_core::ngx_notice!("SIGWINCH (noaccept): broadcasting to workers");
                broadcast(&state, libc::SIGWINCH);
            }
            other => {
                ngx_core::ngx_debug!("master signal: {}", signal::signal_name(other));
            }
        }
    }

    // 6. 清理：删 pid 文件（对照 ngx_master_process_exit → ngx_delete_pidfile）
    pid::remove(&state.pid_path);
    // .oldbin 清理（对照 ngx_new_binary=1 时 ngx_delete_pidfile → oldpid）
    if let Some(ob) = state.oldbin_path.take() {
        let _ = std::fs::remove_file(ob);
    }
    Ok(0)
}

/// .oldbin pid 文件路径（对照 ccf->oldpid / NGX_OLDPID_EXT）。
fn oldbin_path(pid_path: &std::path::Path) -> PathBuf {
    let mut s = pid_path.as_os_str().as_bytes().to_vec();
    s.extend_from_slice(b".oldbin");
    PathBuf::from(OsString::from_vec(s))
}

/// USR2 新二进制 exec（对照 ngx_exec_new_binary，src/core/nginx.c）：
/// pid 文件改名 .oldbin → fork → 子进程置 NGINX=<fd1>;<fd2>;... →
/// execv(argv[0])（对照 ngx_set_environment 的 listening fd 列表）。
/// master 单线程——fork 安全（对照 fork_worker 注释）。偏差：无
/// upgrade lock；execv 以 argv[0] 直exec（不解析 PATH——nginx 同为
/// execv）。
fn exec_new_binary(state: &mut MasterState) -> io::Result<i32> {
    if state.listeners.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotConnected, "no listener"));
    }
    // 全部 listen fd（NGINX 环境列表——对照 ngx_add_inherited_sockets）
    let fds: Vec<i32> = state.listeners.iter().map(|l| l.fd()).collect();
    let nginx_env = {
        let mut s = String::new();
        for fd in &fds {
            s.push_str(&fd.to_string());
            s.push(';');
        }
        s
    };
    // pid 文件让位：改名 .oldbin（新 master 启动后重写原路径）
    let oldbin = oldbin_path(&state.pid_path);
    std::fs::rename(&state.pid_path, &oldbin)?;
    state.oldbin_path = Some(oldbin);

    if state.argv.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "argv unavailable for exec",
        ));
    }
    unsafe {
        let pid = libc::fork();
        if pid < 0 {
            // 回滚改名（失败不留 .oldbin 残留）
            if let Some(ob) = state.oldbin_path.take() {
                let _ = std::fs::rename(&ob, &state.pid_path);
            }
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            // ---- 子进程 ----
            use std::os::unix::process::CommandExt;
            // Command::exec：argv/env 构造由 std 承担（对照
            // ngx_exec_new_binary 的 execv——偏差：经 std exec）
            let err = std::process::Command::new(&state.argv[0])
                .args(state.argv.iter().skip(1))
                .env("NGINX", nginx_env.clone())
                .exec();
            // exec 失败 → 诊断 + 127 退出（master 收割 → 改名回滚）
            let _ = std::io::Write::write_all(
                &mut std::io::stderr(),
                format!(
                    "exec failed ({}): {}\n",
                    state.argv[0].to_string_lossy(),
                    err
                )
                .as_bytes(),
            );
            std::process::exit(127);
        }
        Ok(pid)
    }
}

/// 收割子进程（对照 ngx_reap_children）：waitpid 循环。当前代 worker
/// 意外退出且干净（exit 0）→ respawn（对照 NGX_PROCESS_RESPAWN）；
/// 旧代退出 → 移除。
fn reap_children(state: &mut MasterState) {
    loop {
        let mut status: libc::c_int = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            break;
        }
        // USR2 新二进制提前退出 → 改名回滚（对照 ngx_reap_children
        // 的 ngx_new_binary 收割分支：oldbin → pid 恢复）
        if state.new_binary != 0 && pid == state.new_binary {
            state.new_binary = 0;
            if let Some(ob) = state.oldbin_path.take() {
                if let Err(e) = std::fs::rename(&ob, &state.pid_path) {
                    ngx_core::ngx_warn!(
                        "rename {} back to {} failed: {}",
                        ob.display(),
                        state.pid_path.display(),
                        e
                    );
                }
            }
            continue;
        }
        if let Some(pos) = state.old_workers.iter().position(|&p| p == pid) {
            state.old_workers.remove(pos);
            ngx_core::ngx_debug!("old worker {} exited", pid);
        } else if let Some(pos) = state.workers.iter().position(|&p| p == pid) {
            state.workers.remove(pos);
            let clean = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
            if !state.terminate && !state.quit && clean {
                ngx_core::ngx_warn!("worker {} exited, respawning", pid);
                if !state.listeners.is_empty() {
                    match fork_worker(&state.listeners, &state.config, state.worker_connections) {
                        Ok(np) => state.workers.push(np),
                        Err(e) => ngx_core::ngx_error!("respawn failed: {}", e),
                    }
                }
            } else if !clean {
                ngx_core::ngx_error!(
                    "worker {} failed (status {:#x}), not respawning",
                    pid,
                    status
                );
            }
        }
    }
}

/// 向全部 worker（当前代 + 旧代）发信号（对照
/// ngx_signal_worker_processes）。
/// terminate escalation 步进（对照 ngx_master_process_cycle 的
/// delay 指数退避：每拍 *= 2；delay ≤ 1000 重发 TERM，> 1000 →
/// SIGKILL）。返回 (kill?, 下一 delay 毫秒)。
fn term_step(delay_ms: u32) -> (bool, u32) {
    let next = (delay_ms * 2).min(4000);
    (next > 1000, next)
}

/// 退避定时器武装（对照 setitimer(ITIMER_REAL) 单发——SIGALRM 经
/// signalfd 唤醒 master 循环）。
fn arm_term_alarm(delay_ms: u32) {
    let mut itv: libc::itimerval = unsafe { mem::zeroed() };
    itv.it_interval.tv_sec = 0;
    itv.it_interval.tv_usec = 0;
    itv.it_value.tv_sec = (delay_ms / 1000) as libc::time_t;
    itv.it_value.tv_usec = ((delay_ms % 1000) * 1000) as libc::suseconds_t;
    // SAFETY: itv 栈对象；setitimer 内核拷贝值。
    unsafe {
        libc::setitimer(libc::ITIMER_REAL, &itv, std::ptr::null_mut());
    }
}

fn broadcast(state: &MasterState, sig: libc::c_int) {
    for &p in state.workers.iter().chain(state.old_workers.iter()) {
        if let Err(e) = signal::kill_pid(p, sig) {
            ngx_core::ngx_warn!("kill({}, {}) failed: {}", p, sig, e);
        }
    }
}

/// reload（对照 ngx_reconfigure 分支）：重读配置；失败 → 保留旧
/// worker 继续；成功 → fork 新一代 + 等待 100ms（对照
/// ngx_msleep(100)）+ 旧代优雅退出（QUIT）。
fn reload(state: &mut MasterState) {
    // quit/terminate 优先（对照 master 循环：terminate/quit 分支先于
    // reconfigure 且 continue）
    if state.quit || state.terminate {
        return;
    }
    ngx_core::ngx_notice!("reconfiguring");

    // 重读 + 解释（对照 ngx_init_cycle）
    let cfg = match config::load_with_param(&state.conf_path, state.conf_param.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            ngx_core::ngx_error!("reconfiguring failed: {} (keeping old workers)", e);
            return;
        }
    };
    let n = match config::parse_worker_processes(config::main_directive(
        &cfg.directives,
        "worker_processes",
    )) {
        Ok(n) => n,
        Err(e) => {
            ngx_core::ngx_error!("reconfiguring failed: {}", e);
            return;
        }
    };
    let max_conns = match config::parse_worker_connections(&cfg.directives) {
        Ok(n) => n,
        Err(e) => {
            ngx_core::ngx_error!("reconfiguring failed: {}", e);
            return;
        }
    };
    // error_log 指令重应用（对照 ngx_init_cycle 重新解析 error_log：
    // 多条指令 → 多路输出重配置——路径变化切换 writer / 级别更新；
    // worker fork 继承 logger 状态）
    match config::parse_error_logs(&cfg.directives) {
        Ok(list) if !list.is_empty() => {
            let specs: Vec<(u8, Option<std::path::PathBuf>)> = list
                .into_iter()
                .map(|(p, l)| (l.unwrap_or(ngx_core::log::NOTICE), Some(p)))
                .collect();
            if let Err(e) = ngx_core::log::reconfigure_sinks(&specs) {
                ngx_core::ngx_error!("reconfiguring failed: error_log: {}", e);
                return;
            }
        }
        Ok(_) => {} // 无指令 → 维持当前 logger
        Err(e) => {
            ngx_core::ngx_error!("reconfiguring failed: {}", e);
            return;
        }
    }
    let built = match build_config(&cfg, state.prefix.as_deref()) {
        Ok(b) => b,
        Err(e) => {
            ngx_core::ngx_error!("reconfiguring failed: {}", e);
            return;
        }
    };

    // pid 路径变化（对照 ngx_init_cycle：创新删旧）
    let new_pid_path = config::resolve_pid_path(&cfg.directives, state.prefix.as_deref());
    if new_pid_path != state.pid_path {
        if let Err(e) = pid::write(&new_pid_path, std::process::id()) {
            ngx_core::ngx_error!("reconfiguring failed: pid file: {}", e);
            return;
        }
        pid::remove(&state.pid_path);
        state.pid_path = new_pid_path;
    }

    // listen 地址集：不变则复用 fd（对照 ngx_init_cycle 的 listening
    // 复用）；变化 → master 全量重绑（旧 worker 继承 fd 不受影响；
    // 偏差：逐 socket 增量对照留后续——集合变化即全绑）
    if built.listen_addrs != state.listen_addrs || built.listen_reuseport != state.listen_reuseport
    {
        let mut new_listeners = Vec::with_capacity(built.listen_addrs.len());
        for (i, a) in built.listen_addrs.iter().enumerate() {
            let r = if built.listen_reuseport.get(i).copied().unwrap_or(false) {
                Listener::bind_reuseport(*a)
            } else {
                Listener::bind(*a)
            };
            match r {
                Ok(l) => new_listeners.push(l),
                Err(e) => {
                    ngx_core::ngx_error!("reconfiguring failed: listen error: {}", e);
                    return;
                }
            }
        }
        state.listeners = new_listeners;
        state.listen_addrs = built.listen_addrs;
        state.listen_reuseport = built.listen_reuseport;
    }

    // fork 新一代（对照 ngx_start_worker_processes(JUST_RESPAWN)）
    if state.listeners.is_empty() {
        return;
    }
    let mut new_workers = Vec::with_capacity(n);
    for _ in 0..n {
        match fork_worker(&state.listeners, &built.config, max_conns) {
            Ok(p) => new_workers.push(p),
            Err(e) => {
                ngx_core::ngx_error!("reconfiguring failed: fork: {}", e);
                break;
            }
        }
    }

    // 允许新进程启动（对照 ngx_msleep(100)）
    std::thread::sleep(Duration::from_millis(100));

    // 旧代优雅退出（对照 ngx_signal_worker_processes(SHUTDOWN)——
    // 仅旧代收 QUIT，新一代不受影响）
    let old = std::mem::replace(&mut state.workers, new_workers);
    state.old_workers = old;
    state.config = built.config;
    state.worker_connections = max_conns;
    for &p in &state.old_workers {
        if let Err(e) = signal::kill_pid(p, libc::SIGQUIT) {
            ngx_core::ngx_warn!("kill({}, SIGQUIT) failed: {}", p, e);
        }
    }
}

/// fork 一个 worker（对照 ngx_spawn_process / ngx_worker_process_cycle）。
/// 子进程：重置信号掩码（继承 master 块集 → worker 集——对照
/// ngx_worker_process_init）→ 继承 listen fd 构造 HttpServer（独立
/// io_uring，fork 后创建）→ 事件循环 → exit。
/// master fork 时单线程（logger 无后台线程）——fork 安全。
fn fork_worker(
    listeners: &[Listener],
    config: &Arc<HttpConfig>,
    max_conns: usize,
) -> Result<i32, String> {
    unsafe {
        let pid = libc::fork();
        if pid < 0 {
            return Err(format!("fork() failed: {}", io::Error::last_os_error()));
        }
        if pid == 0 {
            // ---- 子进程 ----
            let _ = signal::mask_only(&WORKER_SIGNAL_SET);
            let ls: Vec<Listener> = listeners
                .iter()
                .map(|l| Listener::from_raw_fd(l.fd(), l.addr))
                .collect();
            let code = match HttpServer::with_listeners(config.clone(), ls) {
                Ok(mut srv) => {
                    // worker_connections 强制（对照 ngx_get_connection）
                    srv.set_connection_limit(max_conns);
                    match srv.run() {
                        Ok(()) => 0,
                        Err(e) => {
                            ngx_core::ngx_error!("worker run error: {}", e);
                            1
                        }
                    }
                }
                Err(e) => {
                    ngx_core::ngx_error!("worker init error: {}", e);
                    1
                }
            };
            std::process::exit(code);
        }
        Ok(pid)
    }
}

// ---------------------------------------------------------------------------
// 单元测试（Linux 运行——master 模块仅 Linux）。
// fork/事件循环路径由 tests/master_e2e.rs 覆盖；此处覆盖纯逻辑分支：
// prefix 校正、防御性错误、reload 早退与失败路径。
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn tmp_conf(name: &str, content: &str) -> PathBuf {
        // 含线程 id：并行测试间不冲突（libtest 每测试一线程）
        let path = std::env::temp_dir().join(format!(
            "anginx-master-unit-{}-{:?}-{}.conf",
            std::process::id(),
            std::thread::current().id(),
            name
        ));
        std::fs::write(&path, content).unwrap();
        path
    }

    fn loaded(path: &Path) -> LoadedConfig {
        config::load(path).expect("临时配置加载")
    }

    /// 构造仅含字段的 MasterState（测试 reload 早退/失败路径——
    /// 这些路径不触碰 listener/workers）。
    fn test_state(conf_path: PathBuf, quit: bool) -> MasterState {
        let cpath = tmp_conf("state-base", "http { server { listen 127.0.0.1:18081; } }");
        let built = build_config(&loaded(&cpath), None).unwrap();
        MasterState {
            conf_path,
            prefix: None,
            conf_param: None,
            pid_path: PathBuf::from("/tmp/anginx-unit-test.pid"),
            listen_addrs: built.listen_addrs,
            listen_reuseport: vec![false; built.listen_reuseport.len()],
            listeners: Vec::new(),
            config: built.config,
            worker_connections: config::DEFAULT_WORKER_CONNECTIONS,
            workers: Vec::new(),
            old_workers: Vec::new(),
            new_binary: 0,
            oldbin_path: None,
            argv: Vec::new(),
            terminate: false,
            quit,
            term_delay: 0,
        }
    }

    /// -p prefix：相对 root（server 级 + location 级）以 prefix 为基；
    /// 绝对 root 原样（对照 nginx prefix/html 语义）。
    #[test]
    fn build_config_prefix_join() {
        let path = tmp_conf(
            "prefix",
            "http { server { listen 127.0.0.1:18082; root html; \
             location /x/ { root loc_html; } \
             location /y/ { root /abs/y; } } }",
        );
        let cfg = loaded(&path);

        // 带 prefix：相对 root 拼接
        let built = build_config(&cfg, Some("/opt/pfx")).unwrap();
        let srv = &built.config.servers[0];
        assert_eq!(srv.root, PathBuf::from("/opt/pfx/html"));
        let x = srv.locations.iter().find(|l| l.prefix == "/x/").unwrap();
        assert_eq!(x.root, Some(PathBuf::from("/opt/pfx/loc_html")));
        let y = srv.locations.iter().find(|l| l.prefix == "/y/").unwrap();
        assert_eq!(y.root, Some(PathBuf::from("/abs/y")), "绝对 root 不拼接");

        // 无 prefix：相对 root 原样
        let built2 = build_config(&cfg, None).unwrap();
        assert_eq!(built2.config.servers[0].root, PathBuf::from("html"));

        std::fs::remove_file(&path).ok();
    }

    /// run() 防御：worker_processes 0 → 报错（正常路径在配置解析期
    /// 已拒绝，此处为纵深防御——对照 ngx_core_module 消息）。
    #[test]
    fn run_zero_workers_rejected() {
        let path = tmp_conf("zero", "http { server { listen 127.0.0.1:0; } }");
        let cfg = loaded(&path);
        let built = build_config(&cfg, None).unwrap();
        let pid_path =
            std::env::temp_dir().join(format!("anginx-master-unit-{}.pid", std::process::id()));
        let r = run(MasterParams {
            config: built.config,
            listen_addrs: built.listen_addrs,
            listen_reuseport: built.listen_reuseport,
            pid_path: pid_path.clone(),
            worker_processes: 0,
            worker_connections: config::DEFAULT_WORKER_CONNECTIONS,
            conf_path: path.clone(),
            prefix: None,
            conf_param: None,
            argv: Vec::new(),
        });
        let err = r.unwrap_err();
        assert!(err.contains("greater than 0"), "错误消息不符: {}", err);
        std::fs::remove_file(&pid_path).ok();
        std::fs::remove_file(&path).ok();
    }

    /// run() pid 写入失败路径：/proc 下建目录必败（非 root）→
    /// "open() ... failed"（对照 ngx_create_pidfile 报错）。
    #[test]
    fn run_pid_write_failure() {
        let path = tmp_conf("pidfail", "http { server { listen 127.0.0.1:0; } }");
        let cfg = loaded(&path);
        let built = build_config(&cfg, None).unwrap();
        let r = run(MasterParams {
            config: built.config,
            listen_addrs: built.listen_addrs,
            listen_reuseport: built.listen_reuseport,
            pid_path: PathBuf::from("/proc/anginx-unit-test/x.pid"),
            worker_processes: 1,
            worker_connections: config::DEFAULT_WORKER_CONNECTIONS,
            conf_path: path.clone(),
            prefix: None,
            conf_param: None,
            argv: Vec::new(),
        });
        let err = r.unwrap_err();
        assert!(err.contains("failed"), "错误消息不符: {}", err);
        std::fs::remove_file(&path).ok();
    }

    /// terminate escalation 步进序列（对照 ngx_master_process_cycle
    /// 的 delay 指数退避：50 起步每拍 *= 2；初始 TERM 1 次 + 退避拍
    /// TERM 4 次；delay 1600 > 1000 → KILL 一次性兜底）。
    #[test]
    fn term_escalation_sequence() {
        let mut d = 50u32;
        let mut term_count = 1; // 初始 TERM（terminate 分支）
        loop {
            let (kill, next) = term_step(d);
            d = next;
            if kill {
                break;
            }
            term_count += 1;
            assert!(d <= 1000, "非 KILL 拍 delay 应 ≤ 1000");
        }
        assert_eq!(term_count, 5);
        assert_eq!(d, 1600);
    }

    /// reload 早退：quit/terminate 期间 HUP 不触发重配置
    /// （对照 master 循环 terminate/quit 分支先于 reconfigure）。
    #[test]
    fn reload_early_return_during_quit() {
        let mut state = test_state(PathBuf::from("/nonexistent.conf"), true);
        reload(&mut state);
        assert!(state.old_workers.is_empty(), "quit 期 reload 应为 no-op");
        assert!(state.workers.is_empty());

        state.quit = false;
        state.terminate = true;
        reload(&mut state);
        assert!(
            state.old_workers.is_empty(),
            "terminate 期 reload 应为 no-op"
        );
    }

    /// reload 失败路径：全部保留旧代（不 fork 新一代、不动 pid）。
    #[test]
    fn reload_error_paths_keep_old() {
        // 1. 配置文件不存在 → 270-272 区段
        let mut state = test_state(PathBuf::from("/nonexistent/nginx.conf"), false);
        reload(&mut state);
        assert!(state.old_workers.is_empty());

        // 2. worker_processes 非法（0）→ 280-282 区段
        let p2 = tmp_conf(
            "rel-wp0",
            "worker_processes 0;\nhttp { server { listen 127.0.0.1:18083; } }",
        );
        state.conf_path = p2.clone();
        reload(&mut state);
        assert!(state.old_workers.is_empty());

        // 3. 无 http 块 → build_config 失败 287-289 区段
        let p3 = tmp_conf("rel-nohttp", "worker_processes 1;");
        state.conf_path = p3;
        reload(&mut state);
        assert!(state.old_workers.is_empty(), "失败路径不得 fork 新一代");
        assert!(state.workers.is_empty());

        std::fs::remove_file(&p2).ok();
        std::fs::remove_file(&state.conf_path).ok();
    }

    /// oldbin 路径形态（对照 ngx_exec_new_binary 的 .oldbin 改名）。
    #[test]
    fn oldbin_path_suffix() {
        let p = PathBuf::from("/tmp/anginx-unit.pid");
        assert_eq!(
            oldbin_path(&p),
            PathBuf::from("/tmp/anginx-unit.pid.oldbin")
        );
    }

    /// exec_new_binary 失败路径（对照 ngx_exec_new_binary 的三段
    /// 失败：无 listener / pid 改名失败 / argv 缺失）。
    #[test]
    fn exec_new_binary_failure_paths() {
        let mut state = test_state(PathBuf::from("/nonexistent.conf"), false);

        // 1. 无 listener → NotConnected（改名前早退）
        let err = exec_new_binary(&mut state).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected);
        assert!(state.oldbin_path.is_none());

        // 2. pid 文件不存在 → rename 失败（listener 就绪前提下）
        let l = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        state.listeners.push(l);
        state.pid_path = PathBuf::from("/nonexistent-dir/anginx-unit.pid");
        let err = exec_new_binary(&mut state).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        // 3. argv 缺失 → InvalidInput（改名已发生——.oldbin 在位；
        //    对照 fork 前失败不回滚的既有语义）
        let pid_file = tmp_conf("execbin-pid", "x"); // 复用临时文件工厂
        state.pid_path = pid_file.clone();
        state.argv = Vec::new();
        let err = exec_new_binary(&mut state).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(oldbin_path(&pid_file).exists(), "改名应已发生");
        // 清理：.oldbin → 原路径还原 + 删除
        let _ = std::fs::rename(oldbin_path(&pid_file), &pid_file);
        std::fs::remove_file(&pid_file).ok();
    }

    /// fork 类测试互斥（waitpid(-1) 会收割**任意**已退子进程——
    /// 并发 fork 测试互相偷收割状态；串行化保证各自状态归属）。
    static FORK_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 故障注入：fork 真实子进程 → 干净退出（exit 0）→ 收割移除；
    /// listeners 空 → 不 respawn（对照 NGX_PROCESS_RESPAWN 门槛）。
    #[test]
    fn reap_children_clean_exit() {
        let _guard = FORK_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = test_state(PathBuf::from("/nonexistent.conf"), false);
        let pid = unsafe { libc::fork() };
        assert!(pid > 0);
        if pid == 0 {
            std::process::exit(0);
        }
        state.workers.push(pid);
        // 子进程退出有延迟——轮询收割至多 1s
        for _ in 0..100 {
            reap_children(&mut state);
            if state.workers.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(state.workers.is_empty(), "干净退出应被收割移除");
    }

    /// 故障注入：脏退出（exit 3）→ 移除且不 respawn（对照
    /// WIFEXITED/WEXITSTATUS 非 0 分支）。
    #[test]
    fn reap_children_dirty_exit() {
        let _guard = FORK_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = test_state(PathBuf::from("/nonexistent.conf"), false);
        let pid = unsafe { libc::fork() };
        assert!(pid > 0);
        if pid == 0 {
            std::process::exit(3);
        }
        state.workers.push(pid);
        for _ in 0..100 {
            reap_children(&mut state);
            if state.workers.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(state.workers.is_empty());
    }

    /// 故障注入：USR2 新二进制提前退出 → 收割分支改名回滚
    /// （对照 ngx_reap_children 的 ngx_new_binary 分支）。
    #[test]
    fn reap_children_new_binary_rollback() {
        let _guard = FORK_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = test_state(PathBuf::from("/nonexistent.conf"), false);
        let pid_file = tmp_conf("newbin-pid", "x");
        state.pid_path = pid_file.clone();
        let oldbin = oldbin_path(&pid_file);
        std::fs::rename(&pid_file, &oldbin).unwrap();
        state.oldbin_path = Some(oldbin.clone());

        let pid = unsafe { libc::fork() };
        assert!(pid > 0);
        if pid == 0 {
            std::process::exit(0);
        }
        state.new_binary = pid;
        for _ in 0..100 {
            reap_children(&mut state);
            if state.new_binary == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(state.new_binary, 0, "新二进制应被收割清零");
        assert!(pid_file.exists(), "改名应回滚至原路径");
        assert!(!oldbin.exists());
        std::fs::remove_file(&pid_file).ok();
    }

    /// broadcast 对已死 pid 的容忍（对照 ngx_signal_worker_processes
    /// 的 kill 失败告警路径——ESRCH 不 panic）。
    #[test]
    fn broadcast_dead_pid_tolerated() {
        let _guard = FORK_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = test_state(PathBuf::from("/nonexistent.conf"), false);
        // fork + 立即收割 → pid 已消亡（复用窗口极小；SIGCONT 无害）
        let pid = unsafe { libc::fork() };
        assert!(pid > 0);
        if pid == 0 {
            std::process::exit(0);
        }
        unsafe {
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
        state.workers.push(pid);
        broadcast(&state, libc::SIGCONT); // 死 pid → warn 路径（不 panic）
    }

    /// arm_term_alarm 长延时武装（对照 setitimer 单发）——1h 延时
    /// 测试期内不触发（SIGALRM 默认动作会终止进程——不武装短延时）。
    #[test]
    fn arm_term_alarm_arms_without_fire() {
        arm_term_alarm(3_600_000);
        // 到达此处即未触发（默认处置下触发 = 进程终止）
    }
}
