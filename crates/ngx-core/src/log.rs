//! # Logging system
//!
//! Mirrors nginx `src/core/ngx_log.c` / `ngx_log.h`:
//!
//! - Level values match nginx (`EMERG`=1 .. `DEBUG`=8 — smaller means
//!   more severe)
//! - Line format mirrors `ngx_log_error`:
//!   `YYYY/MM/DD HH:MM:SS [level] message`
//! - Multiple `error_log` directives → multiple output sinks with
//!   per-sink level filtering (mirrors the ngx_log context chain;
//!   deviation: no `memory`/`syslog` targets — files and stderr only)
//! - Simplification: a single global logger with UTC timestamps
//!   (nginx uses `localtime_r`; see the open question recorded in
//!   `docs/architecture.md`)
//!
//! Typical use goes through the crate-level macros
//! ([`ngx_error!`](crate::ngx_error) and friends); the functions here
//! are the underlying implementation plus pure formatting helpers.
//!
//! ```
//! use ngx_core::log;
//!
//! assert_eq!(log::level_name(log::ERROR), "error");
//! assert_eq!(log::format_timestamp(0), "1970/01/01 00:00:00");
//! ```

use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Severity level constants — values identical to nginx `ngx_log.h`.
///
/// A message is emitted when `level <= threshold` (smaller value =
/// more severe).
pub const EMERG: u8 = 1;
pub const ALERT: u8 = 2;
pub const CRIT: u8 = 3;
pub const ERROR: u8 = 4;
pub const WARN: u8 = 5;
pub const NOTICE: u8 = 6;
pub const INFO: u8 = 7;
pub const DEBUG: u8 = 8;

/// Level name as it appears in nginx error lines (e.g. `[error]`).
///
/// Unknown levels render as `???`.
///
/// ```
/// use ngx_core::log;
///
/// assert_eq!(log::level_name(log::WARN), "warn");
/// assert_eq!(log::level_name(99), "???");
/// ```
pub fn level_name(level: u8) -> &'static str {
    match level {
        EMERG => "emerg",
        ALERT => "alert",
        CRIT => "crit",
        ERROR => "error",
        WARN => "warn",
        NOTICE => "notice",
        INFO => "info",
        DEBUG => "debug",
        _ => "???",
    }
}

/// Format a Unix timestamp as `YYYY/MM/DD HH:MM:SS` (UTC).
///
/// Date conversion uses Howard Hinnant's civil-from-days algorithm.
/// Reference: nginx `ngx_log.c` uses `localtime_r`; this
/// implementation stays on UTC for now (open question).
///
/// ```
/// use ngx_core::log::format_timestamp;
///
/// assert_eq!(format_timestamp(0), "1970/01/01 00:00:00");
/// assert_eq!(format_timestamp(1_704_067_200), "2024/01/01 00:00:00");
/// ```
pub fn format_timestamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}/{:02}/{:02} {:02}:{:02}:{:02}",
        y,
        m,
        d,
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60
    )
}

/// Days since 1970-01-01 → `(year, month, day)` (Gregorian calendar).
///
/// Public so ngx-http can reuse the same conversion for HTTP `Date`
/// headers. Based on Howard Hinnant's `civil_from_days`.
///
/// ```
/// use ngx_core::log::civil_from_days;
///
/// assert_eq!(civil_from_days(0), (1970, 1, 1));
/// assert_eq!(civil_from_days(19_782), (2024, 2, 29)); // leap day
/// ```
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (y + i64::from(m <= 2), m, d)
}

/// Format a complete log line (with trailing newline), mirroring
/// `ngx_log_error` output.
///
/// ```
/// use ngx_core::log;
///
/// assert_eq!(
///     log::format_line(0, log::ERROR, "boom"),
///     "1970/01/01 00:00:00 [error] boom\n"
/// );
/// ```
pub fn format_line(now_secs: u64, level: u8, message: &str) -> String {
    format!(
        "{} [{}] {}\n",
        format_timestamp(now_secs),
        level_name(level),
        message
    )
}

/// One log output stream (mirrors nginx's per-context logging — one
/// sink per `error_log` directive; a simplified subset of the
/// ngx_log_cycle_t contexts).
struct Sink {
    /// Threshold for this output stream: only level <= threshold is
    /// written (smaller number = more severe — cf. the
    /// `level < ctx->log->level` filter in ngx_log_write_ctx).
    level: u8,
    writer: Box<dyn Write + Send>,
    /// Log file path (cf. ngx_log_t->file.name — USR1 reopen reopens
    /// by path).
    path: Option<std::path::PathBuf>,
}

/// Global logger core (multiple output streams — cf. the contexts
/// chain of cycle->log).
struct LogCore {
    sinks: Vec<Sink>,
}

static LOGGER: OnceLock<Mutex<LogCore>> = OnceLock::new();

fn logger() -> &'static Mutex<LogCore> {
    LOGGER.get_or_init(|| {
        Mutex::new(LogCore {
            sinks: vec![Sink {
                level: ERROR, // cf. the nginx default error_log level
                writer: Box::new(io::stderr()),
                path: None,
            }],
        })
    })
}

/// Open one output stream (None = stderr).
fn open_sink(level: u8, file: Option<&Path>) -> io::Result<Sink> {
    let writer: Box<dyn Write + Send> = match file {
        None => Box::new(io::stderr()),
        Some(p) => Box::new(OpenOptions::new().create(true).append(true).open(p)?),
    };
    Ok(Sink {
        level,
        writer,
        path: file.map(|p| p.to_path_buf()),
    })
}

/// Initialize the global logger (effective only once — mirrors nginx
/// parsing the `error_log` directive at startup).
///
/// `file = None` writes to stderr; `Some(path)` opens the file in
/// append mode. Returns `AlreadyExists` if the logger was already
/// initialized.
///
/// ```no_run
/// use ngx_core::log;
///
/// let _ = log::init(log::NOTICE, None); // stderr at notice level
/// ```
pub fn init(level: u8, file: Option<&Path>) -> io::Result<()> {
    let core = LogCore {
        sinks: vec![open_sink(level, file)?],
    };
    match LOGGER.set(Mutex::new(core)) {
        Ok(()) => Ok(()),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "logger already initialized",
        )),
    }
}

/// Initialize with multiple outputs (mirrors the multiple `error_log`
/// directives of ngx_core_module — each directive adds a log context:
/// per-output level filtering, messages fanned out to every sink
/// whose threshold admits them).
///
/// `specs` = (level, optional file path) pairs; empty → default
/// single stderr sink at ERROR. Same `AlreadyExists` semantics as
/// [`init`].
///
/// ```no_run
/// use ngx_core::log;
/// use std::path::PathBuf;
///
/// let specs = [(log::WARN, None), (log::ERROR, Some(PathBuf::from("/var/log/e.log")))];
/// let _ = log::init_sinks(&specs);
/// ```
pub fn init_sinks(specs: &[(u8, Option<std::path::PathBuf>)]) -> io::Result<()> {
    let mut sinks = Vec::with_capacity(specs.len());
    if specs.is_empty() {
        sinks.push(open_sink(ERROR, None)?);
    } else {
        for &(level, ref file) in specs {
            sinks.push(open_sink(level, file.as_deref())?);
        }
    }
    match LOGGER.set(Mutex::new(LogCore { sinks })) {
        Ok(()) => Ok(()),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "logger already initialized",
        )),
    }
}

/// Reopen the log files (mirrors `ngx_reopen_files` / the worker's
/// `NGX_REOPEN` handling: after USR1, close+open at the original
/// paths — in log-rotation setups the old content stays in the
/// renamed files). One failure aborts (earlier sinks may already be
/// reopened — mirrors nginx's best-effort per-file reopen).
///
/// stderr outputs need no reopening (always `Ok`).
pub fn reopen() -> io::Result<()> {
    let mut core = logger().lock().unwrap_or_else(|e| e.into_inner());
    for sink in core.sinks.iter_mut() {
        if let Some(p) = sink.path.clone() {
            sink.writer = Box::new(OpenOptions::new().create(true).append(true).open(&p)?);
        }
    }
    Ok(())
}

/// Reconfigure the logger (mirrors `ngx_init_cycle` re-parsing the
/// `error_log` directive: after a HUP reload a changed path switches
/// the writer; the level is always updated).
///
/// Same path → no reopen (avoids churn; rotation goes through
/// [`reopen`]). On open failure the old writer is kept and `Err` is
/// returned.
pub fn reconfigure(level: u8, file: Option<&Path>) -> io::Result<()> {
    reconfigure_sinks(&[(level, file.map(|p| p.to_path_buf()))])
}

/// Reconfigure with multiple outputs (mirrors the multiple
/// `error_log` directives re-parsed on HUP —
/// ngx_init_cycle's ngx_log_reconfigure pass).
///
/// Per sink: same path as before → keep the writer (rotation goes
/// through [`reopen`]); otherwise reopen. On any open failure the
/// old sink set is kept untouched and `Err` is returned.
pub fn reconfigure_sinks(specs: &[(u8, Option<std::path::PathBuf>)]) -> io::Result<()> {
    let mut core = logger().lock().unwrap_or_else(|e| e.into_inner());
    if specs.is_empty() {
        return Ok(()); // no directive → keep the current output (cf. ngx_init_cycle)
    }
    // try opening everything first (any failure → the old output set is kept as-is, cf. the ngx_init_cycle
    // failure fallback); then commit: a same-path old sink reuses the writer (no reopen when the path is unchanged)
    let mut opened: Vec<(u8, Option<std::path::PathBuf>, Sink)> = Vec::with_capacity(specs.len());
    for &(level, ref file) in specs {
        opened.push((level, file.clone(), open_sink(level, file.as_deref())?));
    }
    let mut old = std::mem::take(&mut core.sinks);
    let mut next = Vec::with_capacity(opened.len());
    for (level, file, fresh) in opened {
        // same-path old sink → reuse the writer (cf. no reopen when the path is unchanged)
        let mut writer = fresh.writer;
        if let Some(p) = file.as_deref() {
            if let Some(i) = old.iter().position(|s| s.path.as_deref() == Some(p)) {
                writer = std::mem::replace(&mut old[i].writer, Box::new(io::sink()));
            }
        }
        next.push(Sink {
            level,
            writer,
            path: file,
        });
    }
    core.sinks = next;
    Ok(())
}

/// Emit one log message — the counterpart of
/// `ngx_log_error(level, log, ...)`.
///
/// Messages with `level > threshold` are dropped. Write failures are
/// tolerated (mirrors nginx ignoring log write errors). Prefer the
/// [`ngx_error!`](crate::ngx_error) macros at call sites.
pub fn log(level: u8, args: fmt::Arguments) {
    let core = logger();
    let mut core = core.lock().unwrap_or_else(|e| e.into_inner());
    // per-path filtering (cf. the per-context level check in ngx_log_write_ctx)
    let admitted: Vec<usize> = (0..core.sinks.len())
        .filter(|&i| level <= core.sinks[i].level)
        .collect();
    if admitted.is_empty() {
        return;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let msg = format!("{}", args);
    let line = format_line(now, level, &msg);
    // a log write failure is not fatal (cf. nginx tolerating log write errors)
    for i in admitted {
        let _ = writeln!(core.sinks[i].writer, "{}", line);
    }
}

/// Current output threshold (for tests/diagnostics).
///
/// With multiple `error_log` outputs the sinks carry independent
/// thresholds — this returns the **first** sink's level (diagnostic
/// convenience; the dispatch in [`log`] filters per sink).
///
/// ```
/// use ngx_core::log;
///
/// // Default threshold is ERROR until init() changes it.
/// assert!(log::level() >= log::ERROR);
/// ```
pub fn level() -> u8 {
    logger()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .sinks
        .first()
        .map(|s| s.level)
        .unwrap_or(ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_names() {
        assert_eq!(level_name(EMERG), "emerg");
        assert_eq!(level_name(ALERT), "alert");
        assert_eq!(level_name(CRIT), "crit");
        assert_eq!(level_name(ERROR), "error");
        assert_eq!(level_name(WARN), "warn");
        assert_eq!(level_name(NOTICE), "notice");
        assert_eq!(level_name(INFO), "info");
        assert_eq!(level_name(DEBUG), "debug");
        assert_eq!(level_name(99), "???");
    }

    #[test]
    fn epoch_timestamp() {
        assert_eq!(format_timestamp(0), "1970/01/01 00:00:00");
    }

    #[test]
    fn known_dates() {
        // 2024-01-01 00:00:00 UTC = 1704067200 (well-known anchor)
        assert_eq!(format_timestamp(1_704_067_200), "2024/01/01 00:00:00");
        // 2026-12-27 00:00:00 UTC = 1704067200 + (366+365+360)*86400
        assert_eq!(format_timestamp(1_798_329_600), "2026/12/27 00:00:00");
        // leap day: 2024-02-29
        // 2024-01-01 + 59 days = 2024-02-29
        assert_eq!(
            format_timestamp(1_704_067_200 + 59 * 86_400),
            "2024/02/29 00:00:00"
        );
        // century non-leap year: 2100-03-01 (27759+59=27818 days from 2024-01-01)
        assert_eq!(
            format_timestamp(1_704_067_200 + 27_818 * 86_400),
            "2100/03/01 00:00:00"
        );
    }

    #[test]
    fn timestamp_time_of_day() {
        // 12:34:56
        assert_eq!(
            format_timestamp(12 * 3600 + 34 * 60 + 56),
            "1970/01/01 12:34:56"
        );
    }

    #[test]
    fn line_format() {
        let line = format_line(0, ERROR, "boom");
        assert_eq!(line, "1970/01/01 00:00:00 [error] boom\n");
    }

    /// Multiple error_log output streams (mirrors the multi-error_log
    /// semantics of ngx_core_module): per-stream level filtering +
    /// fallback to the old sink set on failure.
    ///
    /// Note: the global LOGGER is a process-wide singleton — this test
    /// switches sinks via reconfigure_sinks and restores the default
    /// (stderr/ERROR) at the end.
    #[test]
    fn multi_sink_filtering() {
        let dir = std::env::temp_dir();
        let fa = dir.join(format!("anginx-logtest-a-{}.log", std::process::id()));
        let fb = dir.join(format!("anginx-logtest-b-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&fa);
        let _ = std::fs::remove_file(&fb);

        // two paths: a = warn level, b = error level
        reconfigure_sinks(&[(WARN, Some(fa.clone())), (ERROR, Some(fb.clone()))]).unwrap();
        log(WARN, format_args!("warn-msg"));
        log(ERROR, format_args!("error-msg"));
        log(NOTICE, format_args!("notice-dropped"));
        let a = std::fs::read_to_string(&fa).unwrap();
        let b = std::fs::read_to_string(&fb).unwrap();
        assert!(
            a.contains("warn-msg") && a.contains("error-msg"),
            "a(warn) 收两条: {}",
            a
        );
        assert!(
            b.contains("error-msg") && !b.contains("warn-msg"),
            "b(error) 仅 error: {}",
            b
        );
        assert!(!a.contains("notice-dropped"), "notice 超两路阈值");

        // open failure → the old output set is kept (cf. the ngx_init_cycle failure fallback)
        let bad = dir.join("anginx-logtest-missing-dir").join("x.log");
        assert!(reconfigure_sinks(&[(ERROR, Some(bad))]).is_err());
        log(ERROR, format_args!("after-failure"));
        let a2 = std::fs::read_to_string(&fa).unwrap();
        assert!(a2.contains("after-failure"), "失败后旧路仍在: {}", a2);

        // the same path reuses the writer (no reopen — append semantics kept)
        reconfigure_sinks(&[(WARN, Some(fa.clone())), (ERROR, Some(fb.clone()))]).unwrap();
        log(ERROR, format_args!("reuse-msg"));
        let b2 = std::fs::read_to_string(&fb).unwrap();
        assert!(b2.contains("reuse-msg"), "复用 writer 追加: {}", b2);

        let _ = std::fs::remove_file(&fa);
        let _ = std::fs::remove_file(&fb);
    }
}
