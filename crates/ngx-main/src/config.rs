//! Configuration file loading.
//!
//! Mirrors the config-reading part of `ngx_init_cycle` in nginx
//! `src/core/nginx.c`: file read → lexing → parsing → Directive
//! tree. Directive semantics (worker_processes/events/http, etc.)
//! are dispatched by name through the module registry.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use ngx_conf::{parse, tokenize, Directive, LexError, ParseError};

#[derive(Debug)]
pub enum ConfigError {
    /// File read failure (mirrors nginx "open() ... failed")
    Io(std::io::Error),
    /// Lexical error
    Lex(LexError),
    /// Syntax error
    Parse(ParseError),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "{}", e),
            ConfigError::Lex(e) => write!(f, "{}", e),
            ConfigError::Parse(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<std::io::Error> for ConfigError {
    fn from(e: std::io::Error) -> Self {
        ConfigError::Io(e)
    }
}

/// A loaded configuration.
#[derive(Debug)]
pub struct LoadedConfig {
    /// Source file path (mirrors nginx cycle->conf_file)
    pub path: PathBuf,
    /// Directive tree
    pub directives: Vec<Directive>,
}

/// Load and parse a configuration file.
pub fn load(path: &Path) -> Result<LoadedConfig, ConfigError> {
    let text = fs::read_to_string(path)?;
    let tokens = tokenize(&text).map_err(ConfigError::Lex)?;
    let directives = parse(&tokens).map_err(ConfigError::Parse)?;
    Ok(LoadedConfig {
        path: path.to_path_buf(),
        directives,
    })
}

/// Load and parse a configuration file plus the `-g` global
/// directive string (mirrors ngx_init_cycle: ngx_conf_param runs
/// first — the in-memory string goes through the same
/// tokenizer/parser — then ngx_conf_parse reads the file).
///
/// Merge semantics (deviation note): `-g` directives are appended
/// after the file directives — this project's lookup takes the first
/// hit, so for a same-named scalar directive the file value wins
/// (mirroring nginx's later-parse-overrides rule: the file is parsed
/// last → the file wins, same semantics); a duplicated block
/// directive (e.g. two http blocks) makes nginx report "directive is
/// duplicate", while here the `-g` block is ignored (first hit).
pub fn load_with_param(path: &Path, param: Option<&str>) -> Result<LoadedConfig, ConfigError> {
    // the -g string is parsed first (cf. ngx_conf_param running upfront — syntax
    // errors surface before file errors)
    let g_directives = match param {
        Some(p) if !p.trim().is_empty() => {
            let tokens = tokenize(p).map_err(ConfigError::Lex)?;
            parse(&tokens).map_err(ConfigError::Parse)?
        }
        _ => Vec::new(),
    };
    let mut cfg = load(path)?;
    cfg.directives.extend(g_directives);
    Ok(cfg)
}

// the following three functions are only called from the Linux run path (run_http / signal_process);
// on non-Linux platforms only unit tests reference them — dead_code is silenced per platform to
// keep zero cross-platform warnings (the functions are platform-independent; tests work everywhere).

/// First argument of a main-context directive (cf. the
/// worker_processes/pid entries of ngx_core_module — process-model
/// directives).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn main_directive<'d>(directives: &'d [Directive], name: &str) -> Option<&'d str> {
    directives
        .iter()
        .find(|d| d.name == name)
        .and_then(|d| d.args.first())
        .map(|s| s.as_str())
}

/// worker_processes parsing (mirrors ngx_core_module: default 1;
/// "auto" → CPU parallelism; < 1 is an error — cf. "worker_processes
/// must be greater than 0").
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_worker_processes(value: Option<&str>) -> Result<usize, String> {
    match value {
        None => Ok(1),
        Some("auto") => Ok(std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)),
        Some(v) => {
            let n = v
                .parse::<usize>()
                .map_err(|_| format!("invalid value \"{}\" in worker_processes", v))?;
            if n == 0 {
                return Err("worker_processes must be greater than 0".to_string());
            }
            Ok(n)
        }
    }
}

/// All error_log directives → output list (mirrors the multi-error_log
/// semantics of ngx_core_module: each directive is one output stream
/// with an independent level; declaration order is preserved).
/// Empty list = no directive (caller falls back to the default stderr).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_error_logs(directives: &[Directive]) -> Result<Vec<(PathBuf, Option<u8>)>, String> {
    directives
        .iter()
        .filter(|d| d.name == "error_log")
        .map(parse_error_log_one)
        .collect()
}

/// Parse a single error_log directive (path + optional level).
fn parse_error_log_one(d: &Directive) -> Result<(PathBuf, Option<u8>), String> {
    let path = match d.args.first() {
        Some(p) => PathBuf::from(p.as_str()),
        None => return Err("no path specified in \"error_log\"".to_string()),
    };
    let level = match d.args.get(1) {
        None => None,
        Some(v) => {
            let l = match v.as_str() {
                "debug" => ngx_core::log::DEBUG,
                "info" => ngx_core::log::INFO,
                "notice" => ngx_core::log::NOTICE,
                "warn" => ngx_core::log::WARN,
                "error" => ngx_core::log::ERROR,
                "crit" => ngx_core::log::CRIT,
                "alert" => ngx_core::log::ALERT,
                "emerg" => ngx_core::log::EMERG,
                other => return Err(format!("invalid level in \"error_log\", \"{}\"", other)),
            };
            Some(l)
        }
    };
    Ok((path, level))
}

/// Default `worker_connections` (deviation note: nginx defaults
/// vary by build/platform 512/768/1024 — this project fixes 1024).
pub const DEFAULT_WORKER_CONNECTIONS: usize = 1024;

/// worker_connections parsing (cf. the events block of
/// ngx_events_module: `events { worker_connections N; }`; default
/// 1024; < 1 is an error — cf. "worker_connections must be greater
/// than 0").
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_worker_connections(directives: &[Directive]) -> Result<usize, String> {
    let events = directives.iter().find(|d| d.name == "events");
    let wc = events
        .and_then(|ev| ev.block.as_deref())
        .and_then(|b| b.iter().find(|d| d.name == "worker_connections"));
    match wc.and_then(|d| d.args.first()) {
        None => Ok(DEFAULT_WORKER_CONNECTIONS),
        Some(v) => {
            let n = v
                .parse::<usize>()
                .map_err(|_| format!("invalid value \"{}\" in worker_connections", v))?;
            if n == 0 {
                return Err("worker_connections must be greater than 0".to_string());
            }
            Ok(n)
        }
    }
}

/// pid file path (cf. ngx_core_module default "logs/nginx.pid",
/// relative to prefix; absolute paths are taken as-is).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn resolve_pid_path(directives: &[Directive], prefix: Option<&str>) -> PathBuf {
    let rel = main_directive(directives, "pid").unwrap_or("logs/nginx.pid");
    let p = Path::new(rel);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        match prefix {
            Some(pre) => Path::new(pre).join(p),
            None => p.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_config(name: &str, content: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("anginx-test-{}-{}.conf", std::process::id(), name));
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn load_valid_config() {
        let path = tmp_config(
            "valid",
            "worker_processes auto;\nevents { worker_connections 1024; }\n",
        );
        let cfg = load(&path).unwrap();
        assert_eq!(cfg.directives.len(), 2);
        assert_eq!(cfg.directives[0].name, "worker_processes");
        fs::remove_file(&path).ok();
    }

    #[test]
    fn load_missing_file() {
        let err = load(Path::new("/nonexistent/nginx.conf")).unwrap_err();
        assert!(matches!(err, ConfigError::Io(_)));
    }

    /// -g global directive string (cf. ngx_conf_param): parsed and
    /// merged into the directive tree; a same-named scalar file value
    /// takes effect (first-hit lookup — cf. nginx where the file
    /// directive wins); syntax errors in the string surface first.
    /// error_log directive parsing (contrast ngx_core_module: path + optional level;
    /// invalid level name -> Err)
    #[test]
    fn parse_error_log_directive() {
        let path = tmp_config("errlog", "error_log /tmp/e1.log warn;\n");
        let cfg = load(&path).unwrap();
        let list = parse_error_logs(&cfg.directives).unwrap();
        assert_eq!(list.len(), 1);
        let (p, l) = list.into_iter().next().unwrap();
        assert_eq!(p, PathBuf::from("/tmp/e1.log"));
        assert_eq!(l, Some(ngx_core::log::WARN));

        // no level -> None
        let path2 = tmp_config("errlog2", "error_log /tmp/e2.log;\n");
        let cfg2 = load(&path2).unwrap();
        let (_, l2) = parse_error_logs(&cfg2.directives).unwrap()[0];
        assert_eq!(l2, None);

        // no directive -> Ok(None)
        let path3 = tmp_config("errlog3", "worker_processes 1;\n");
        let cfg3 = load(&path3).unwrap();
        assert!(parse_error_logs(&cfg3.directives).unwrap().is_empty());

        // invalid level name -> Err
        let path4 = tmp_config("errlog4", "error_log /tmp/e4.log bogus;\n");
        let cfg4 = load(&path4).unwrap();
        assert!(parse_error_logs(&cfg4.directives).is_err());

        for p in [&path, &path2, &path3, &path4] {
            fs::remove_file(p).ok();
        }
    }

    /// Multiple `error_log` directives → output list (mirrors
    /// ngx_core_module's repeatable error_log: each directive adds a
    /// log context with its own level; declaration order kept).
    #[test]
    fn parse_error_logs_multiple() {
        let path = tmp_config(
            "errlog-multi",
            "error_log /tmp/m1.log warn;\nerror_log /tmp/m2.log;\nworker_processes 1;\n",
        );
        let cfg = load(&path).unwrap();
        let list = parse_error_logs(&cfg.directives).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(
            list[0],
            (PathBuf::from("/tmp/m1.log"), Some(ngx_core::log::WARN))
        );
        assert_eq!(list[1], (PathBuf::from("/tmp/m2.log"), None));
        // no directives → empty list
        let path2 = tmp_config("errlog-none", "worker_processes 1;\n");
        let cfg2 = load(&path2).unwrap();
        assert!(parse_error_logs(&cfg2.directives).unwrap().is_empty());
        // invalid level anywhere → Err
        let path3 = tmp_config(
            "errlog-bad",
            "error_log /tmp/m3.log;\nerror_log /tmp/m4.log zz;\n",
        );
        let cfg3 = load(&path3).unwrap();
        assert!(parse_error_logs(&cfg3.directives).is_err());
        for p in [&path, &path2, &path3] {
            fs::remove_file(p).ok();
        }
    }

    #[test]
    fn load_with_param_merges() {
        let path = tmp_config(
            "gparam",
            "worker_processes 2;\nevents { worker_connections 512; }\n",
        );
        // -g supplementary directives + same-name override attempt
        let cfg = load_with_param(
            &path,
            Some("worker_processes 99; error_log /tmp/x.log notice;"),
        )
        .unwrap();
        // file directives first → first hit = file value (cf. nginx: later parse wins)
        assert_eq!(
            main_directive(&cfg.directives, "worker_processes"),
            Some("2")
        );
        // -g-only directives merged in
        assert_eq!(
            main_directive(&cfg.directives, "error_log"),
            Some("/tmp/x.log")
        );
        // total directive count = 2 file + 2 -g
        assert_eq!(cfg.directives.len(), 4);

        // empty string / None → equivalent to load
        let cfg2 = load_with_param(&path, Some("  ")).unwrap();
        assert_eq!(cfg2.directives.len(), 2);

        // -g string syntax error (surfaces before file parsing — cf. ngx_conf_param upfront)
        let err = load_with_param(&path, Some("worker_processes 2")).unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
        fs::remove_file(&path).ok();
    }

    #[test]
    fn load_syntax_error() {
        let path = tmp_config("bad", "events { worker_connections;\n");
        let err = load(&path).unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
        fs::remove_file(&path).ok();
    }

    #[test]
    fn load_lex_error() {
        let path = tmp_config("lex", "foo \"unterminated\n");
        let err = load(&path).unwrap_err();
        assert!(matches!(err, ConfigError::Lex(_)));
        fs::remove_file(&path).ok();
    }

    #[test]
    fn main_directive_lookup() {
        let path = tmp_config(
            "maindir",
            "worker_processes 4;\npid run/nginx.pid;\nevents { }\n",
        );
        let cfg = load(&path).unwrap();
        assert_eq!(
            main_directive(&cfg.directives, "worker_processes"),
            Some("4")
        );
        assert_eq!(
            main_directive(&cfg.directives, "pid"),
            Some("run/nginx.pid")
        );
        assert_eq!(main_directive(&cfg.directives, "missing"), None);
        fs::remove_file(&path).ok();
    }

    #[test]
    fn worker_processes_parsing() {
        assert_eq!(parse_worker_processes(None).unwrap(), 1);
        assert_eq!(
            parse_worker_processes(Some("auto")).unwrap(),
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        );
        assert_eq!(parse_worker_processes(Some("3")).unwrap(), 3);
        assert!(parse_worker_processes(Some("bogus")).is_err());
    }

    #[test]
    fn worker_connections_parsing() {
        let path = tmp_config(
            "wconn",
            "worker_processes 1;\nevents { worker_connections 64; }\n",
        );
        let cfg = load(&path).unwrap();
        assert_eq!(parse_worker_connections(&cfg.directives).unwrap(), 64);
        fs::remove_file(&path).ok();

        // default: no events block / no worker_connections → 1024
        let path2 = tmp_config("wconn2", "worker_processes 1;\n");
        let cfg2 = load(&path2).unwrap();
        assert_eq!(
            parse_worker_connections(&cfg2.directives).unwrap(),
            DEFAULT_WORKER_CONNECTIONS
        );
        fs::remove_file(&path2).ok();

        // illegal value / 0
        let path3 = tmp_config("wconn3", "events { worker_connections 0; }\n");
        let cfg3 = load(&path3).unwrap();
        assert!(parse_worker_connections(&cfg3.directives).is_err());
        fs::remove_file(&path3).ok();
    }

    #[test]
    fn pid_path_resolution() {
        let path = tmp_config("pidpath", "pid /var/run/nginx.pid;\n");
        let cfg = load(&path).unwrap();
        assert_eq!(
            resolve_pid_path(&cfg.directives, Some("/etc/nginx")),
            PathBuf::from("/var/run/nginx.pid")
        );
        fs::remove_file(&path).ok();

        let path2 = tmp_config("pidpath2", "pid run/nginx.pid;\n");
        let cfg2 = load(&path2).unwrap();
        assert_eq!(
            resolve_pid_path(&cfg2.directives, Some("/opt/pfx")),
            PathBuf::from("/opt/pfx/run/nginx.pid")
        );
        // default: logs/nginx.pid (cf. ngx_core_module)
        let path3 = tmp_config("pidpath3", "events { }\n");
        let cfg3 = load(&path3).unwrap();
        assert_eq!(
            resolve_pid_path(&cfg3.directives, None),
            PathBuf::from("logs/nginx.pid")
        );
        fs::remove_file(&path2).ok();
        fs::remove_file(&path3).ok();
    }
}
