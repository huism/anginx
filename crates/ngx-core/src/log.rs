//! # Logging system
//!
//! Mirrors nginx `src/core/ngx_log.c` / `ngx_log.h`:
//!
//! - Level values match nginx (`EMERG`=1 .. `DEBUG`=8 — smaller means
//!   more severe)
//! - Line format mirrors `ngx_log_error`:
//!   `YYYY/MM/DD HH:MM:SS [level] message`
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

/// 全局 logger 核心。
struct LogCore {
    /// 输出阈值：level <= 阈值 才输出（数值越小越严重）。
    level: u8,
    writer: Box<dyn Write + Send>,
    /// 日志文件路径（对照 ngx_log_t->file.name——USR1 reopen 按路径重开）。
    path: Option<std::path::PathBuf>,
}

static LOGGER: OnceLock<Mutex<LogCore>> = OnceLock::new();

fn logger() -> &'static Mutex<LogCore> {
    LOGGER.get_or_init(|| {
        Mutex::new(LogCore {
            level: ERROR, // 对照 nginx 默认 error_log 级别
            writer: Box::new(io::stderr()),
            path: None,
        })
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
    let writer: Box<dyn Write + Send> = match file {
        None => Box::new(io::stderr()),
        Some(p) => Box::new(OpenOptions::new().create(true).append(true).open(p)?),
    };
    let core = LogCore {
        level,
        writer,
        path: file.map(|p| p.to_path_buf()),
    };
    match LOGGER.set(Mutex::new(core)) {
        Ok(()) => Ok(()),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "logger already initialized",
        )),
    }
}

/// Reopen the log file (mirrors `ngx_reopen_files` / the worker's
/// `NGX_REOPEN` handling: after USR1, close+open at the original
/// path — in log-rotation setups the old content stays in the
/// renamed file).
///
/// stderr output needs no reopening (always `Ok`).
pub fn reopen() -> io::Result<()> {
    let mut core = logger().lock().unwrap_or_else(|e| e.into_inner());
    match core.path.clone() {
        None => Ok(()),
        Some(p) => {
            let f = OpenOptions::new().create(true).append(true).open(&p)?;
            core.writer = Box::new(f);
            Ok(())
        }
    }
}

/// Reconfigure the logger (mirrors `ngx_init_cycle` re-parsing the
/// `error_log` directive: after a HUP reload a changed path switches
/// the writer; the level is always updated).
///
/// Same path → no reopen (avoids churn; rotation goes through
/// [`reopen`]). On open failure the old writer is kept and `Err` is
/// returned.
pub fn reconfigure(level: u8, file: Option<&Path>) -> io::Result<()> {
    let mut core = logger().lock().unwrap_or_else(|e| e.into_inner());
    let changed = match (core.path.as_deref(), file) {
        (None, None) => false,
        (Some(a), Some(b)) => a != b,
        _ => true,
    };
    core.level = level;
    if !changed {
        return Ok(());
    }
    let writer: Box<dyn Write + Send> = match file {
        None => Box::new(io::stderr()),
        Some(p) => Box::new(OpenOptions::new().create(true).append(true).open(p)?),
    };
    core.writer = writer;
    core.path = file.map(|p| p.to_path_buf());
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
    if level > core.level {
        return;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let msg = format!("{}", args);
    // 日志写失败不致命（对照 nginx 容忍 log 写错误）
    let _ = writeln!(core.writer, "{}", format_line(now, level, &msg));
}

/// Current output threshold (for tests/diagnostics).
///
/// ```
/// use ngx_core::log;
///
/// // Default threshold is ERROR until init() changes it.
/// assert!(log::level() >= log::ERROR);
/// ```
pub fn level() -> u8 {
    logger().lock().unwrap_or_else(|e| e.into_inner()).level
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
        // 2024-01-01 00:00:00 UTC = 1704067200（公认锚点）
        assert_eq!(format_timestamp(1_704_067_200), "2024/01/01 00:00:00");
        // 2026-12-27 00:00:00 UTC = 1704067200 + (366+365+360)*86400
        assert_eq!(format_timestamp(1_798_329_600), "2026/12/27 00:00:00");
        // 闰日：2024-02-29
        // 2024-01-01 + 59 天 = 2024-02-29
        assert_eq!(
            format_timestamp(1_704_067_200 + 59 * 86_400),
            "2024/02/29 00:00:00"
        );
        // 世纪年非闰：2100-03-01（2024-01-01 起算 27759+59=27818 天）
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
}
