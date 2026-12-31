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
//! - workers are respawned regardless of the death cause (mirroring
//!   NGX_PROCESS_RESPAWN's unconditional respawn — signal deaths and
//!   non-zero exits included); a crash-loop guard (deviation: the
//!   vendor has no cap) stops respawning after RESPAWN_GUARD_MAX
//!   consecutive deaths within RESPAWN_GUARD_WINDOW, and the
//!   stopping phase (terminate/quit) never respawns

use std::ffi::OsString;
use std::io;
use std::mem;
use std::net::SocketAddr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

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

    // -p prefix: relative root is based on the prefix (cf. the nginx prefix/html semantics)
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

    // listen address dedup (server declaration order — same address across servers shares a socket;
    // :0 ephemeral gets an independent socket per declaration — test scenario)
    let mut listen_addrs: Vec<SocketAddr> = Vec::new();
    let mut listen_reuseport: Vec<bool> = Vec::new();
    for s in &http_config.servers {
        if s.listen.port() == 0 || !listen_addrs.contains(&s.listen) {
            listen_addrs.push(s.listen);
            // the reuseport flag follows the first declaring server (cf. the per-listening
            // flag of ngx_listening_t)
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
    /// Pre-bound listen sockets — initialized by `init_listeners`
    /// before daemonize (cf. ngx_open_listening_sockets completing
    /// before ngx_daemon; bind errors surface in the foreground).
    /// The reload path reconciles the new generation's address list
    /// against these listeners directly (cf. ngx_init_cycle's per-socket
    /// listening reuse).
    pub listeners: Vec<Listener>,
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

/// Master loop state (mirrors ngx_master_process_cycle's locals:
/// ccf/ccycle/live/ngx_terminate/ngx_quit/ngx_reconfigure/ngx_reopen).
struct MasterState {
    conf_path: PathBuf,
    prefix: Option<String>,
    /// -g global directive string (reload re-read — mirrors
    /// cycle->conf_param).
    conf_param: Option<String>,
    pid_path: PathBuf,
    /// Listeners held by the master (closed after quit — mirrors
    /// ngx_close_listening_sockets; workers' inherited fds are
    /// unaffected).
    listeners: Vec<Listener>,
    /// Current-generation config (updated after reload).
    config: Arc<HttpConfig>,
    /// Per-worker connection cap (re-read on reload — mirrors
    /// ngx_init_cycle's per-cycle value).
    worker_connections: usize,
    /// Current-generation worker pids.
    workers: Vec<i32>,
    /// Old-generation worker pids (during reload graceful exit).
    old_workers: Vec<i32>,
    /// USR2 new-binary process pid (0 = none — mirrors
    /// ngx_new_binary).
    new_binary: i32,
    /// .oldbin pid file path (after USR2 — mirrors ccf->oldpid).
    oldbin_path: Option<PathBuf>,
    /// Full argv (USR2 execv — mirrors ngx_argv).
    argv: Vec<OsString>,
    terminate: bool,
    quit: bool,
    /// terminate escalation delay (milliseconds; 0 = inactive —
    /// mirrors ngx_master_process_cycle's delay variable)
    term_delay: u32,
    /// crash-loop guard state (cf. RESPAWN_GUARD_WINDOW/MAX): the
    /// consecutive rapid-death count + the last death instant
    rapid_deaths: u32,
    last_death: Option<Instant>,
}

/// The master process (mirrors ngx_master_process_cycle). Returns
/// the exit code.
/// Initialize the listen sockets (mirrors ngx_open_listening_sockets —
/// called before daemonize so bind errors surface in the foreground:
/// ngx_error to the log + the Err message for the caller's stderr
/// report).
///
/// USR2 upgrade path: inherits the old generation's listen fd list
/// from the NGINX environment (cf. ngx_add_inherited_sockets — no
/// rebind; old and new generations share one open file description;
/// the kernel distributes accepts).
pub fn init_listeners(
    listen_addrs: &[SocketAddr],
    listen_reuseport: &[bool],
) -> Result<Vec<Listener>, String> {
    let listeners: Vec<Listener> = match std::env::var("NGINX") {
        Ok(v) => {
            ngx_core::ngx_notice!("using inherited sockets from \"{}\"", v);
            let fds: Vec<i32> = v
                .split([':', ';'])
                .filter(|s| !s.is_empty())
                .map(|s| s.parse().ok())
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| format!("invalid NGINX env: {}", v))?;
            if fds.len() != listen_addrs.len() {
                return Err(format!(
                    "NGINX env fd count {} != listen count {}",
                    fds.len(),
                    listen_addrs.len()
                ));
            }
            fds.iter()
                .zip(listen_addrs)
                .map(|(&fd, &addr)| Listener::from_raw_fd(fd, addr))
                .collect()
        }
        Err(_) => {
            let mut v = Vec::with_capacity(listen_addrs.len());
            for (i, a) in listen_addrs.iter().enumerate() {
                let l = if listen_reuseport.get(i).copied().unwrap_or(false) {
                    Listener::bind_reuseport(*a)
                } else {
                    Listener::bind(*a)
                };
                match l {
                    Ok(l) => v.push(l),
                    Err(e) => {
                        // cf. the nginx bind-failure report (ngx_log_error
                        // EMERG + stderr): log it, then surface to the
                        // caller for the foreground stderr report
                        let msg = format!("listen error: {}", e);
                        ngx_core::ngx_error!("{}", msg);
                        return Err(msg);
                    }
                }
            }
            v
        }
    };
    for l in &listeners {
        ngx_core::ngx_notice!("listening on {}", l.addr);
    }
    Ok(listeners)
}

/// Reconcile the current listeners against a new generation's listen
/// address list (mirrors the ngx_init_cycle "handle the listening
/// sockets" block): a new address matching an old listener (strict
/// family/port/address equality — cf. ngx_cmp_sockaddr with cmp_port)
/// inherits its fd (the old entry is detached, cf. `remain`); unmatched
/// addresses bind fresh; old entries nobody reuses keep ownership until
/// the vec is dropped (their fds close — cf. "close the unnecessary
/// listening sockets").
///
/// Two-phase: every fresh bind completes before any fd hand-over, so a
/// bind failure leaves the old listeners untouched (the caller keeps the
/// old generation). Deviation note: the reuseport flag of a reused entry
/// keeps the original socket setting (the flag was applied at its bind;
/// nginx likewise does not re-evaluate it on reuse).
fn reconcile_listeners(
    old: &mut [Listener],
    addrs: &[SocketAddr],
    reuseport: &[bool],
) -> io::Result<Vec<Listener>> {
    // phase 1 — match scan (cf. the remain-flag walk: first unconsumed match)
    let mut remain = vec![false; old.len()];
    let mut match_of: Vec<Option<usize>> = Vec::with_capacity(addrs.len());
    for a in addrs {
        let hit = old
            .iter()
            .enumerate()
            .position(|(j, l)| !remain[j] && l.addr == *a);
        if let Some(j) = hit {
            remain[j] = true;
        }
        match_of.push(hit);
    }
    // phase 2 — fresh binds (before any hand-over: failure keeps old intact)
    let mut out: Vec<Option<Listener>> = Vec::with_capacity(addrs.len());
    for (i, a) in addrs.iter().enumerate() {
        if match_of[i].is_some() {
            out.push(None);
            continue;
        }
        let rp = reuseport.get(i).copied().unwrap_or(false);
        out.push(Some(if rp {
            Listener::bind_reuseport(*a)?
        } else {
            Listener::bind(*a)?
        }));
    }
    // phase 3 — hand over the inherited fds (cf. nls[n].fd = ls[i].fd)
    for (i, a) in addrs.iter().enumerate() {
        if let Some(j) = match_of[i] {
            let fd = old[j].fd();
            old[j].detach();
            out[i] = Some(Listener::from_raw_fd(fd, *a));
        }
    }
    Ok(out
        .into_iter()
        .map(|l| l.expect("phase 2/3 filled every slot"))
        .collect())
}

pub fn run(params: MasterParams) -> Result<i32, String> {
    // 1. listen sockets: pre-bound by init_listeners before daemonize
    //    (cf. ngx_open_listening_sockets completing before ngx_daemon/
    //    fork — bind errors surface in the foreground; the USR2
    //    NGINX-env fd inheritance lives in init_listeners)
    let listeners = params.listeners;

    // 2. pid file (cf. ngx_create_pidfile)
    pid::write(&params.pid_path, std::process::id())
        .map_err(|e| format!("open() \"{}\" failed: {}", params.pid_path.display(), e))?;

    // 3. signal mask + signalfd (cf. the sigprocmask block set of
    //    ngx_master_process_cycle; the master blocks reading signalfd — cf. sigsuspend)
    let watcher = SignalWatcher::new(&MASTER_SIGNALS).map_err(|e| format!("signalfd: {}", e))?;

    // 4. fork workers (cf. ngx_start_worker_processes)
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

    let mut state = MasterState {
        conf_path: params.conf_path,
        prefix: params.prefix,
        conf_param: params.conf_param,
        pid_path: params.pid_path,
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
        rapid_deaths: 0,
        last_death: None,
    };

    // 5. main loop (cf. the for(;;) of ngx_master_process_cycle:
    //    all children reaped and terminate/quit → exit)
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
                // cf. the ngx_terminate branch: escalation activates on first hit
                // (delay starts at 50ms — ngx_master_process_cycle line 182)
                state.terminate = true;
                if state.term_delay == 0 {
                    state.term_delay = 50;
                    arm_term_alarm(state.term_delay);
                }
                broadcast(&state, libc::SIGTERM);
            }
            libc::SIGALRM => {
                // cf. the ngx_sigalrm handling (line 140): delay *= 2 exponential backoff
                // → resend TERM; delay > 1000 → one-shot SIGKILL fallback
                if !state.terminate {
                    continue; // stale alarm (defensive: escalation not active)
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
                // cf. the ngx_quit branch: workers get QUIT + the master closes the listen fds
                // (workers' inherited fds unaffected — open file description refcounting)
                state.quit = true;
                broadcast(&state, libc::SIGQUIT);
                state.listeners.clear();
            }
            libc::SIGHUP => reload(&mut state),
            libc::SIGUSR1 => {
                // cf. ngx_reopen_logs: the master's own error_log reopens by path
                // + broadcasts to workers (access_log/error_log both reopen)
                ngx_core::ngx_notice!("reopening logs");
                if let Err(e) = ngx_core::log::reopen() {
                    ngx_core::ngx_error!("error_log reopen failed: {}", e);
                }
                broadcast(&state, libc::SIGUSR1);
            }
            libc::SIGUSR2 => {
                // cf. the ngx_change_binary branch: fork + execv the new binary
                // (NGINX env inherits the listen fds); the old generation keeps serving
                // WINCH (noaccept) + QUIT
                ngx_core::ngx_notice!("changing binary");
                match exec_new_binary(&mut state) {
                    Ok(pid) => {
                        state.new_binary = pid;
                    }
                    Err(e) => ngx_core::ngx_error!("changing binary failed: {}", e),
                }
            }
            libc::SIGWINCH => {
                // noaccept broadcast (cf. ngx_signal_worker_processes: workers stop accepting,
                // in-flight requests are served normally — the old generation yields during the
                // USR2 upgrade flow; this project broadcasts directly, not waiting for reconfigure timing)
                ngx_core::ngx_notice!("SIGWINCH (noaccept): broadcasting to workers");
                broadcast(&state, libc::SIGWINCH);
            }
            other => {
                ngx_core::ngx_debug!("master signal: {}", signal::signal_name(other));
            }
        }
    }

    // 6. cleanup: remove the pid file (cf. ngx_master_process_exit → ngx_delete_pidfile)
    pid::remove(&state.pid_path);
    // .oldbin cleanup (cf. ngx_delete_pidfile → oldpid when ngx_new_binary=1)
    if let Some(ob) = state.oldbin_path.take() {
        let _ = std::fs::remove_file(ob);
    }
    Ok(0)
}

/// .oldbin pid file path (mirrors ccf->oldpid / NGX_OLDPID_EXT).
fn oldbin_path(pid_path: &std::path::Path) -> PathBuf {
    let mut s = pid_path.as_os_str().as_bytes().to_vec();
    s.extend_from_slice(b".oldbin");
    PathBuf::from(OsString::from_vec(s))
}

/// USR2 new-binary exec (mirrors ngx_exec_new_binary,
/// src/core/nginx.c): rename the pid file to .oldbin → fork → child
/// sets NGINX=<fd1>;<fd2>;... → execv(argv[0]) (the listening fd list
/// mirrors ngx_set_environment). The master is single-threaded —
/// fork-safe (see the fork_worker note). Deviation: no upgrade
/// lock; execv execs argv[0] directly (no PATH resolution — nginx
/// does the same).
fn exec_new_binary(state: &mut MasterState) -> io::Result<i32> {
    if state.listeners.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotConnected, "no listener"));
    }
    // all listen fds (NGINX environment list — cf. ngx_add_inherited_sockets)
    let fds: Vec<i32> = state.listeners.iter().map(|l| l.fd()).collect();
    let nginx_env = {
        let mut s = String::new();
        for fd in &fds {
            s.push_str(&fd.to_string());
            s.push(';');
        }
        s
    };
    // pid file yield: rename to .oldbin (the new master rewrites the original path after starting)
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
            // roll back the rename (no .oldbin leftover on failure)
            if let Some(ob) = state.oldbin_path.take() {
                let _ = std::fs::rename(&ob, &state.pid_path);
            }
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            // ---- child process ----
            use std::os::unix::process::CommandExt;
            // Command::exec: argv/env construction is handled by std (cf.
            // ngx_exec_new_binary's execv — deviation: goes through std exec)
            let err = std::process::Command::new(&state.argv[0])
                .args(state.argv.iter().skip(1))
                .env("NGINX", nginx_env.clone())
                .exec();
            // exec failure → diagnostics + exit 127 (master reaps → rename rolled back)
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

/// Crash-loop guard (deviation from the vendor's unconditional
/// NGX_PROCESS_RESPAWN): consecutive worker deaths within
/// RESPAWN_GUARD_WINDOW of the previous death accumulate; after
/// RESPAWN_GUARD_MAX respawns the guard stops respawning (error
/// log — the service stays down until HUP/redeploy). A death after
/// a healthy interval resets the count.
const RESPAWN_GUARD_WINDOW: Duration = Duration::from_secs(1);
const RESPAWN_GUARD_MAX: u32 = 5;

/// The respawn policy decision (mirrors NGX_PROCESS_RESPAWN's
/// unconditional respawn during normal operation + the crash-loop
/// guard deviation): the stopping phase (terminate/quit) never
/// respawns; otherwise deaths within RESPAWN_GUARD_WINDOW of the
/// previous one accumulate toward the cap, and a death after a
/// healthy interval resets the count.
fn respawn_allowed(state: &mut MasterState) -> bool {
    if state.terminate || state.quit {
        return false;
    }
    let now = Instant::now();
    let rapid = state
        .last_death
        .map(|t| now.duration_since(t) < RESPAWN_GUARD_WINDOW)
        .unwrap_or(false);
    state.rapid_deaths = if rapid { state.rapid_deaths + 1 } else { 0 };
    state.last_death = Some(now);
    state.rapid_deaths < RESPAWN_GUARD_MAX
}

/// Reap children (mirrors ngx_reap_children): a waitpid loop. A
/// current-generation worker death → respawn regardless of the
/// cause (mirrors NGX_PROCESS_RESPAWN's unconditional respawn, with
/// the crash-loop guard); an old-generation exit → removal.
fn reap_children(state: &mut MasterState) {
    loop {
        let mut status: libc::c_int = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            break;
        }
        // the new USR2 binary exiting early → rename rollback (cf. the ngx_new_binary
        // reap branch of ngx_reap_children: oldbin → pid restored)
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
            // respawn regardless of the death cause (mirrors
            // NGX_PROCESS_RESPAWN's unconditional respawn — signal
            // deaths and non-zero exits included; the previous
            // clean-exit-only deviation left the service down until
            // the next HUP/redeploy), with the crash-loop guard
            if respawn_allowed(state) {
                ngx_core::ngx_warn!("worker {} died (status {:#x}), respawning", pid, status);
                if !state.listeners.is_empty() {
                    match fork_worker(&state.listeners, &state.config, state.worker_connections) {
                        Ok(np) => state.workers.push(np),
                        Err(e) => ngx_core::ngx_error!("respawn failed: {}", e),
                    }
                }
            } else if !state.terminate && !state.quit {
                ngx_core::ngx_error!(
                    "worker {} died repeatedly within a short window — crash-loop guard: not respawning (HUP/redeploy needed)",
                    pid
                );
            }
        }
    }
}

/// terminate escalation step (mirrors ngx_master_process_cycle's
/// delay exponential backoff: each tick *= 2; delay ≤ 1000 re-sends
/// TERM, > 1000 → SIGKILL). Returns (kill?, next delay in ms).
fn term_step(delay_ms: u32) -> (bool, u32) {
    let next = (delay_ms * 2).min(4000);
    (next > 1000, next)
}

/// Arm the backoff timer (mirrors a one-shot setitimer(ITIMER_REAL)
/// — SIGALRM wakes the master loop through signalfd).
fn arm_term_alarm(delay_ms: u32) {
    let mut itv: libc::itimerval = unsafe { mem::zeroed() };
    itv.it_interval.tv_sec = 0;
    itv.it_interval.tv_usec = 0;
    itv.it_value.tv_sec = (delay_ms / 1000) as libc::time_t;
    itv.it_value.tv_usec = ((delay_ms % 1000) * 1000) as libc::suseconds_t;
    // SAFETY: itv is a stack object; setitimer copies the value into the kernel.
    unsafe {
        libc::setitimer(libc::ITIMER_REAL, &itv, std::ptr::null_mut());
    }
}

/// Signal all workers (current + old generations — mirrors
/// ngx_signal_worker_processes).
fn broadcast(state: &MasterState, sig: libc::c_int) {
    for &p in state.workers.iter().chain(state.old_workers.iter()) {
        if let Err(e) = signal::kill_pid(p, sig) {
            ngx_core::ngx_warn!("kill({}, {}) failed: {}", p, sig, e);
        }
    }
}

/// reload (mirrors the ngx_reconfigure branch): re-read the config;
/// failure → keep the old workers running; success → fork the new
/// generation + wait 100ms (mirrors ngx_msleep(100)) + the old
/// generation exits gracefully (QUIT).
fn reload(state: &mut MasterState) {
    // quit/terminate take priority (cf. the master loop: the terminate/quit branches
    // precede reconfigure and continue)
    if state.quit || state.terminate {
        return;
    }
    ngx_core::ngx_notice!("reconfiguring");

    // re-read + interpret (cf. ngx_init_cycle)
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
    // error_log directive re-applied (cf. ngx_init_cycle re-parsing error_log:
    // multiple directives → multi-output reconfiguration — path change switches the
    // writer / level updates; workers fork inheriting the logger state)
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
        Ok(_) => {} // no directive → keep the current logger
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

    // pid path change (cf. ngx_init_cycle: create new, remove old)
    let new_pid_path = config::resolve_pid_path(&cfg.directives, state.prefix.as_deref());
    if new_pid_path != state.pid_path {
        if let Err(e) = pid::write(&new_pid_path, std::process::id()) {
            ngx_core::ngx_error!("reconfiguring failed: pid file: {}", e);
            return;
        }
        pid::remove(&state.pid_path);
        state.pid_path = new_pid_path;
    }

    // listen address set: per-socket incremental reuse (mirrors the
    // ngx_init_cycle listening handling — matching entries hand over their
    // fds, new addresses bind fresh, dropped ones close with the old vec).
    // The former "any set change rebinds everything" hit EADDRINUSE: the
    // old generation still holds the unchanged addresses until it drains.
    let mut old_listeners = mem::take(&mut state.listeners);
    match reconcile_listeners(
        &mut old_listeners,
        &built.listen_addrs,
        &built.listen_reuseport,
    ) {
        Ok(new_listeners) => {
            state.listeners = new_listeners;
            // Release the old vec before the fork below: detached (inherited)
            // fds are not closed; unreused entries' fds close here (cf.
            // ngx_init_cycle's "close the unnecessary listening sockets").
            // The drop must precede fork_worker — an unreused fd still open
            // at fork time would leak into the new generation's fd table and
            // keep the dropped address bound until that generation exits.
            drop(old_listeners);
        }
        Err(e) => {
            // bind failure → keep the old generation entirely (cf. the
            // ngx_init_cycle failure path — the old cycle stays live)
            state.listeners = old_listeners;
            ngx_core::ngx_error!("reconfiguring failed: listen error: {}", e);
            return;
        }
    }

    // fork the new generation (cf. ngx_start_worker_processes(JUST_RESPAWN))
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

    // allow the new process to start (cf. ngx_msleep(100))
    std::thread::sleep(Duration::from_millis(100));

    // old generation exits gracefully (cf. ngx_signal_worker_processes(SHUTDOWN) —
    // only the old generation receives QUIT; the new generation is unaffected)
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

/// Fork one worker (mirrors ngx_spawn_process /
/// ngx_worker_process_cycle). The child: resets the signal mask
/// (inherits the master block → the worker set — mirrors
/// ngx_worker_process_init) → builds an HttpServer from the
/// inherited listen fds (its own io_uring, created after fork) →
/// event loop → exit. The master is single-threaded at fork time
/// (the logger has no background thread) — fork-safe.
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
            // ---- child process ----
            let _ = signal::mask_only(&WORKER_SIGNAL_SET);
            let ls: Vec<Listener> = listeners
                .iter()
                .map(|l| Listener::from_raw_fd(l.fd(), l.addr))
                .collect();
            let code = match HttpServer::with_listeners(config.clone(), ls) {
                Ok(mut srv) => {
                    // worker_connections enforcement (cf. ngx_get_connection)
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
// unit tests (run on Linux — the master module is Linux-only).
// fork/event-loop paths are covered by tests/master_e2e.rs; these cover pure-logic branches:
// prefix correction, defensive errors, reload early-exit and failure paths.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn tmp_conf(name: &str, content: &str) -> PathBuf {
        // includes the thread id: no conflicts between parallel tests (libtest: one thread per test)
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

    /// Build a fields-only MasterState (testing reload
    /// early-return/failure paths — those paths never touch
    /// listeners/workers).
    fn test_state(conf_path: PathBuf, quit: bool) -> MasterState {
        let cpath = tmp_conf("state-base", "http { server { listen 127.0.0.1:18081; } }");
        let built = build_config(&loaded(&cpath), None).unwrap();
        MasterState {
            conf_path,
            prefix: None,
            conf_param: None,
            pid_path: PathBuf::from("/tmp/anginx-unit-test.pid"),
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
            rapid_deaths: 0,
            last_death: None,
        }
    }

    /// -p prefix: relative roots (server-level + location-level)
    /// resolve against the prefix; absolute roots stay as-is
    /// (mirrors nginx's prefix/html semantics).
    #[test]
    fn build_config_prefix_join() {
        let path = tmp_conf(
            "prefix",
            "http { server { listen 127.0.0.1:18082; root html; \
             location /x/ { root loc_html; } \
             location /y/ { root /abs/y; } } }",
        );
        let cfg = loaded(&path);

        // with prefix: joined onto the relative root
        let built = build_config(&cfg, Some("/opt/pfx")).unwrap();
        let srv = &built.config.servers[0];
        assert_eq!(srv.root, PathBuf::from("/opt/pfx/html"));
        let x = srv.locations.iter().find(|l| l.prefix == "/x/").unwrap();
        assert_eq!(x.root, Some(PathBuf::from("/opt/pfx/loc_html")));
        let y = srv.locations.iter().find(|l| l.prefix == "/y/").unwrap();
        assert_eq!(y.root, Some(PathBuf::from("/abs/y")), "绝对 root 不拼接");

        // without prefix: the relative root as-is
        let built2 = build_config(&cfg, None).unwrap();
        assert_eq!(built2.config.servers[0].root, PathBuf::from("html"));

        std::fs::remove_file(&path).ok();
    }

    /// run() defense: worker_processes 0 → error (the normal path
    /// rejects it at config-parse time; this is defense in depth —
    /// mirrors the ngx_core_module message).
    #[test]
    fn run_zero_workers_rejected() {
        let path = tmp_conf("zero", "http { server { listen 127.0.0.1:0; } }");
        let cfg = loaded(&path);
        let built = build_config(&cfg, None).unwrap();
        let pid_path =
            std::env::temp_dir().join(format!("anginx-master-unit-{}.pid", std::process::id()));
        // pre-bind as run_http does before daemonize (port 0 → ephemeral)
        let listeners = init_listeners(&built.listen_addrs, &built.listen_reuseport).unwrap();
        let r = run(MasterParams {
            config: built.config,
            listeners,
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

    /// run() pid-write failure path: creating a directory under
    /// /proc always fails (non-root) → "open() ... failed" (mirrors
    /// ngx_create_pidfile's error).
    #[test]
    fn run_pid_write_failure() {
        let path = tmp_conf("pidfail", "http { server { listen 127.0.0.1:0; } }");
        let cfg = loaded(&path);
        let built = build_config(&cfg, None).unwrap();
        // pre-bind as run_http does before daemonize (port 0 → ephemeral)
        let listeners = init_listeners(&built.listen_addrs, &built.listen_reuseport).unwrap();
        let r = run(MasterParams {
            config: built.config,
            listeners,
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

    /// terminate escalation step sequence (mirrors
    /// ngx_master_process_cycle's delay exponential backoff: start
    /// at 50, each tick *= 2; initial TERM once + 4 backoff-tick
    /// TERMs; delay 1600 > 1000 → a one-shot KILL backstop).
    #[test]
    fn term_escalation_sequence() {
        let mut d = 50u32;
        let mut term_count = 1; // initial TERM (terminate branch)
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

    /// reload early return: HUP during quit/terminate does not
    /// trigger reconfiguration (mirrors the master loop's
    /// terminate/quit branches preceding reconfigure).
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

    /// reload failure paths: keep the old generation entirely (no
    /// new-generation fork, pid untouched).
    #[test]
    fn reload_error_paths_keep_old() {
        // 1. config file missing → the 270-272 region
        let mut state = test_state(PathBuf::from("/nonexistent/nginx.conf"), false);
        reload(&mut state);
        assert!(state.old_workers.is_empty());

        // 2. illegal worker_processes (0) → the 280-282 region
        let p2 = tmp_conf(
            "rel-wp0",
            "worker_processes 0;\nhttp { server { listen 127.0.0.1:18083; } }",
        );
        state.conf_path = p2.clone();
        reload(&mut state);
        assert!(state.old_workers.is_empty());

        // 3. no http block → build_config failure, the 287-289 region
        let p3 = tmp_conf("rel-nohttp", "worker_processes 1;");
        state.conf_path = p3;
        reload(&mut state);
        assert!(state.old_workers.is_empty(), "失败路径不得 fork 新一代");
        assert!(state.workers.is_empty());

        std::fs::remove_file(&p2).ok();
        std::fs::remove_file(&state.conf_path).ok();
    }

    /// reconcile_listeners (mirrors the ngx_init_cycle per-socket
    /// listening reuse): a matching address inherits the old fd (the old
    /// entry detaches — dropping it must not close the socket), an added
    /// address binds fresh, a dropped entry keeps ownership until the old
    /// vec is released, and a bind failure leaves the old listeners
    /// untouched (the caller keeps the old generation).
    #[test]
    fn reconcile_listeners_mechanics() {
        use std::net::TcpStream;

        // Serialize against the fork tests below: their children inherit
        // the listener fds of whatever test is running (socket(2) leaves
        // CLOEXEC unset), and a child's delayed exit keeps a just-freed
        // port transiently busy — the mutex removes that inheritance at
        // the source; rebind_soon absorbs any remaining transient holder
        // (e.g. a sibling test's ephemeral bind landing on the port).
        let _fork_guard = FORK_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());

        // Poll-rebind: Ok(()) once the address can be bound again (the
        // trial listener is dropped immediately), or the last error after
        // a 2s deadline. A transient holder resolves within the window; a
        // permanent one — a real ownership bug where drop fails to close
        // the fd — still fails the assert.
        fn rebind_soon(addr: std::net::SocketAddr) -> Result<(), io::Error> {
            let mut last_err = None;
            for _ in 0..400 {
                match Listener::bind(addr) {
                    Ok(l) => {
                        drop(l);
                        return Ok(());
                    }
                    Err(e) => {
                        last_err = Some(e);
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            // the loop only falls through after recording an error
            Err(last_err.expect("rebind polling should record the last error"))
        }

        // (1) unchanged set → every fd inherited; the old vec detaches
        //     without closing (the new vec owns the sockets now)
        let a = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let b = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let (addr_a, fd_a, addr_b, fd_b) = (a.addr, a.fd(), b.addr, b.fd());
        let mut old = vec![a, b];
        let out = reconcile_listeners(&mut old, &[addr_a, addr_b], &[false, false]).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(
            (out[0].fd(), out[1].fd()),
            (fd_a, fd_b),
            "匹配地址应继承旧 fd"
        );
        assert_eq!(out[0].addr, addr_a);
        assert_eq!(out[1].addr, addr_b);
        drop(old); // detached entries must not close the inherited sockets
        assert!(
            TcpStream::connect(addr_a).is_ok() && TcpStream::connect(addr_b).is_ok(),
            "继承的 socket 应仍在监听"
        );
        let held = Listener::bind(addr_a);
        assert!(
            held.is_err(),
            "地址仍被新一代持有，重绑应失败: {:?}",
            held.err()
        );
        drop(out);
        let err_a = rebind_soon(addr_a);
        assert!(
            err_a.is_ok(),
            "释放后地址应可重绑（无双重 close 泄漏）: addr={:?} err={:?}",
            addr_a,
            err_a
        );

        // (2) added address binds fresh; the dropped entry keeps ownership
        //     until the old vec is released
        let c = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let d = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let (addr_c, addr_d, fd_d) = (c.addr, d.addr, d.fd());
        let mut old2 = vec![c, d];
        let out2 = reconcile_listeners(&mut old2, &[addr_d], &[false]).unwrap();
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0].fd(), fd_d, "保留地址应继承 fd");
        assert!(
            Listener::bind(addr_c).is_err(),
            "old 未释放前被移除地址不应已关闭"
        );
        drop(old2);
        let err_c = rebind_soon(addr_c);
        assert!(
            err_c.is_ok(),
            "old 释放后被移除地址应关闭可重绑: addr={:?} err={:?}",
            addr_c,
            err_c
        );
        drop(out2);

        // (3) bind failure → the old listeners stay untouched
        let blocker = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let l = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr_l = l.addr;
        let mut old3 = vec![l];
        let err = match reconcile_listeners(&mut old3, &[blocker.addr], &[false]) {
            Ok(_) => panic!("被占用地址应报错"),
            Err(e) => e,
        };
        assert_eq!(
            err.raw_os_error(),
            Some(libc::EADDRINUSE),
            "被占用地址应报 EADDRINUSE"
        );
        assert!(
            TcpStream::connect(addr_l).is_ok() && old3[0].fd() >= 0,
            "失败路径不得动用旧监听器"
        );
        drop(old3);
        drop(blocker);
    }

    /// oldbin path shape (mirrors ngx_exec_new_binary's .oldbin
    /// rename).
    #[test]
    fn oldbin_path_suffix() {
        let p = PathBuf::from("/tmp/anginx-unit.pid");
        assert_eq!(
            oldbin_path(&p),
            PathBuf::from("/tmp/anginx-unit.pid.oldbin")
        );
    }

    /// exec_new_binary failure paths (mirrors ngx_exec_new_binary's
    /// three failure stages: no listener / pid rename failure /
    /// missing argv).
    #[test]
    fn exec_new_binary_failure_paths() {
        let mut state = test_state(PathBuf::from("/nonexistent.conf"), false);

        // 1. no listener → NotConnected (early exit before the rename)
        let err = exec_new_binary(&mut state).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected);
        assert!(state.oldbin_path.is_none());

        // 2. pid file missing → rename failure (with the listener ready)
        let l = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        state.listeners.push(l);
        state.pid_path = PathBuf::from("/nonexistent-dir/anginx-unit.pid");
        let err = exec_new_binary(&mut state).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        // 3. argv missing → InvalidInput (the rename already happened — .oldbin in place;
        //    cf. the existing semantics of no rollback for pre-fork failures)
        let pid_file = tmp_conf("execbin-pid", "x"); // reuse the temp-file factory
        state.pid_path = pid_file.clone();
        state.argv = Vec::new();
        let err = exec_new_binary(&mut state).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(oldbin_path(&pid_file).exists(), "改名应已发生");
        // cleanup: .oldbin → restore the original path + remove
        let _ = std::fs::rename(oldbin_path(&pid_file), &pid_file);
        std::fs::remove_file(&pid_file).ok();
    }

    /// Fork-test mutex (waitpid(-1) reaps **any** exited child —
    /// concurrent fork tests steal each other's reap status;
    /// serialization keeps status ownership per test).
    ///
    /// The forked children below run a bare `libc::_exit` **before any
    /// other statement** — never `std::process::exit`, never an assert
    /// or a panic path: this test binary is multi-threaded, so fork
    /// snapshots locks held by sibling threads (stdio, malloc, atexit
    /// registries), and any libc cleanup or panic printing the child
    /// does on the way out can block on those locks forever. A stuck
    /// child stays unreapable and keeps every fd inherited at fork
    /// open (holding those ports busy for other tests) — observed live
    /// as a 36-minute hang (a child stuck mid-panic pinned the
    /// blocking waitpid) and as CI flakes. `_exit` is a single
    /// syscall: no locks, no cleanup, same waitpid-observable status.
    /// Production children are immune: the upgrade-chain child execs
    /// right away, and worker forks happen from the single-threaded
    /// master context.
    static FORK_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Fault injection: fork a real child → clean exit (exit 0) →
    /// reaped and removed; empty listeners → no respawn (mirrors
    /// the NGX_PROCESS_RESPAWN gate).
    #[test]
    fn reap_children_clean_exit() {
        let _guard = FORK_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = test_state(PathBuf::from("/nonexistent.conf"), false);
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // bare exit before any other statement — see FORK_TEST_MUTEX note
            unsafe {
                libc::_exit(0);
            }
        }
        assert!(pid > 0);
        state.workers.push(pid);
        // child exit is delayed — poll reaping under a 3s window (CI
        // runners saturate under full-suite parallel load: a forked
        // child's exit+reap scheduling can exceed 1s there)
        for _ in 0..300 {
            reap_children(&mut state);
            if state.workers.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(state.workers.is_empty(), "干净退出应被收割移除");
    }

    /// Fault injection: dirty exit (exit 3) → removed; the respawn
    /// policy now allows respawning regardless of the death cause
    /// (cf. NGX_PROCESS_RESPAWN's unconditional respawn + the
    /// crash-loop guard) — the fixture's empty listeners skip the
    /// fork, so the observable end state is the same removal.
    #[test]
    fn reap_children_dirty_exit() {
        let _guard = FORK_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = test_state(PathBuf::from("/nonexistent.conf"), false);
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // bare exit before any other statement — see FORK_TEST_MUTEX note
            unsafe {
                libc::_exit(3);
            }
        }
        assert!(pid > 0);
        state.workers.push(pid);
        for _ in 0..300 {
            reap_children(&mut state);
            if state.workers.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(state.workers.is_empty());
    }

    /// Crash-loop guard policy (respawn_allowed): the first death
    /// is allowed; consecutive rapid deaths accumulate toward the
    /// cap; the cap blocks; a healthy interval resets the count;
    /// the stopping phase never respawns.
    #[test]
    fn respawn_allowed_guard_sequence() {
        let mut s = test_state(PathBuf::from("/nonexistent.conf"), false);
        assert!(respawn_allowed(&mut s), "首次死亡应允许重生");
        assert_eq!(s.rapid_deaths, 0, "首次死亡不计入快速序列");
        // rapid consecutive deaths accumulate (each within the window)
        for i in 1..=4 {
            assert!(respawn_allowed(&mut s), "快速死亡 {} 应允许重生", i);
        }
        assert_eq!(s.rapid_deaths, 4);
        // the cap blocks further respawns
        assert!(!respawn_allowed(&mut s), "达到上限应阻止重生");
        assert_eq!(s.rapid_deaths, RESPAWN_GUARD_MAX);
        // …and stays blocked while deaths remain rapid
        assert!(!respawn_allowed(&mut s));
    }

    #[test]
    fn respawn_allowed_reset_and_stopping() {
        let mut s = test_state(PathBuf::from("/nonexistent.conf"), false);
        assert!(respawn_allowed(&mut s));
        assert!(respawn_allowed(&mut s)); // rapid #1
                                          // a healthy interval (last death backdated past the window)
                                          // resets the count
        s.last_death =
            Some(Instant::now() - Duration::from_secs(RESPAWN_GUARD_WINDOW.as_secs() + 1));
        assert!(respawn_allowed(&mut s), "健康间隔后的死亡应重置计数");
        assert_eq!(s.rapid_deaths, 0);
        // the stopping phase never respawns
        let mut q = test_state(PathBuf::from("/nonexistent.conf"), true);
        assert!(!respawn_allowed(&mut q));
        let mut t = test_state(PathBuf::from("/nonexistent.conf"), false);
        t.terminate = true;
        assert!(!respawn_allowed(&mut t));
    }

    /// Fault injection: USR2 new binary exits early → the reap
    /// branch renames it back (mirrors ngx_reap_children'
    /// ngx_new_binary branch).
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
        if pid == 0 {
            // bare exit before any other statement — see FORK_TEST_MUTEX note
            unsafe {
                libc::_exit(0);
            }
        }
        assert!(pid > 0);
        state.new_binary = pid;
        for _ in 0..300 {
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

    /// broadcast tolerates dead pids (mirrors
    /// ngx_signal_worker_processes' kill-failure warn path — ESRCH
    /// does not panic).
    #[test]
    fn broadcast_dead_pid_tolerated() {
        let _guard = FORK_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = test_state(PathBuf::from("/nonexistent.conf"), false);
        // fork + immediate reap → the pid is dead (tiny reuse window; SIGCONT is harmless)
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // bare exit before any other statement — see FORK_TEST_MUTEX note
            unsafe {
                libc::_exit(0);
            }
        }
        assert!(pid > 0);
        unsafe {
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
        state.workers.push(pid);
        broadcast(&state, libc::SIGCONT); // dead pid → warn path (no panic)
    }

    /// arm_term_alarm with a long delay (mirrors a one-shot
    /// setitimer) — the 1h delay never fires within the test
    /// (SIGALRM's default action would kill the process — do not
    /// arm short delays).
    #[test]
    fn arm_term_alarm_arms_without_fire() {
        arm_term_alarm(3_600_000);
        // reaching this point means it did not fire (firing under the default disposition = process termination)
    }
}
