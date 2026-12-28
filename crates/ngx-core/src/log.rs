//! 日志系统。
//!
//! 对照 nginx `src/core/ngx_log.c` / `ngx_log.h`：
//! - 级别数值对齐 nginx（emerg=1 .. debug=8，数值越小越严重）
//! - 输出格式对照 `ngx_log_error`：`YYYY/MM/DD HH:MM:SS [level] message`
//! - M1 简化：全局单 logger、UTC 时间戳（nginx 用 localtime，见 architecture.md 未决问题）

use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// 对照 ngx_log.h 的级别常量（数值一致）。
pub const EMERG: u8 = 1;
pub const ALERT: u8 = 2;
pub const CRIT: u8 = 3;
pub const ERROR: u8 = 4;
pub const WARN: u8 = 5;
pub const NOTICE: u8 = 6;
pub const INFO: u8 = 7;
pub const DEBUG: u8 = 8;

/// 级别名，对照 nginx 错误行中的 `[error]` 等字样。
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

/// Unix 时间戳 → `YYYY/MM/DD HH:MM:SS`（UTC）。
///
/// 日期换算采用 Howard Hinnant civil-from-days 算法。
/// 对照：nginx `ngx_log.c` 使用 `localtime_r`；M1 先 UTC（未决问题）。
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

/// days since 1970-01-01 → (year, month, day)，Gregorian。
/// pub 供 ngx-http 的 HTTP Date 头格式化复用（同一换算）。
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

/// 完整日志行（含换行），对照 `ngx_log_error` 输出。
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

/// 初始化全局 logger（仅首次生效，对照 nginx 启动时解析 error_log 指令）。
///
/// `file` 为 None 时输出到 stderr；Some 时以追加模式打开。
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

/// 重开日志文件（对照 `ngx_reopen_files`/worker 的 NGX_REOPEN 处理：
/// USR1 后按原路径 close+open——日志轮转场景旧内容留在改名后的文件）。
/// stderr 输出无需重开（恒为 Ok）。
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

/// 重配置 logger（对照 ngx_init_cycle 对 error_log 指令的重新解析：
/// HUP reload 后路径变化 → 切换 writer；级别恒更新。同路径不重开
/// ——避免无谓 churn；轮转场景走 [`reopen`]）。
/// 打开失败 → 保留旧 writer 并返回 Err。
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

/// 输出一条日志，对照 `ngx_log_error(level, log, ...)`。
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

/// 当前输出阈值（测试/诊断用）。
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
