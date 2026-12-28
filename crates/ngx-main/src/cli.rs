//! Command-line parsing.
//!
//! Mirrors the getopt handling in nginx `src/core/nginx.c` (option
//! string "hv?Vtqe:c:p:sg:"): since M8, -s (send a signal to the
//! master: stop/quit/reopen/reload, mirroring the signals table of
//! ngx_os_signal_process); -g global directive string (mirrors
//! ngx_conf_params → cycle->conf_param).
//! Decision: merged short options (getopt style, e.g. `-tc`) are
//! not supported yet; implement on demand.

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Options {
    /// `-c`: configuration file path
    pub config: Option<String>,
    /// `-p`: prefix path
    pub prefix: Option<String>,
    /// `-e`: error log file path
    pub error_log: Option<String>,
    /// `-t`: test the configuration
    pub test: bool,
    /// `-q`: suppress non-error messages while testing
    pub quiet: bool,
    /// `-v`: show version
    pub version: bool,
    /// `-V`: show version and build information
    pub version_full: bool,
    /// `-h` / `-?`: help
    pub help: bool,
    /// `-s`: signal name for the master process
    /// (stop/quit/reopen/reload)
    pub signal: Option<String>,
    /// `-d`: daemon mode (mirrors ngx_daemon)
    pub daemon: bool,
    /// `-g`: global directive string (mirrors ngx_conf_params →
    /// cycle->conf_param — ngx_conf_param processes the in-memory
    /// string with the same parser; both `-g"value"` and
    /// `-g "value"` forms are supported)
    pub conf_param: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    /// Unknown option
    UnknownOption(String),
    /// Option missing its argument value
    MissingArgument(String),
    /// Positional argument (nginx rejects these)
    UnexpectedArgument(String),
    /// Invalid `-s` signal name (mirrors ngx_os_signal_process: no
    /// match → error)
    InvalidSignal(String),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::UnknownOption(o) => write!(f, "unknown option '{}'", o),
            CliError::MissingArgument(o) => write!(f, "option '{}' requires an argument", o),
            CliError::UnexpectedArgument(a) => write!(f, "unexpected argument '{}'", a),
            CliError::InvalidSignal(s) => write!(f, "invalid signal '{}'", s),
        }
    }
}

impl std::error::Error for CliError {}

/// Parse command-line arguments (excluding argv[0]).
pub fn parse(args: &[String]) -> Result<Options, CliError> {
    let mut opts = Options::default();
    let mut i = 0;

    /// 取选项参数值
    macro_rules! next_arg {
        ($opt:expr) => {{
            i += 1;
            match args.get(i) {
                Some(v) => v.clone(),
                None => return Err(CliError::MissingArgument($opt.to_string())),
            }
        }};
    }

    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-c" => opts.config = Some(next_arg!("-c")),
            "-p" => opts.prefix = Some(next_arg!("-p")),
            "-e" => opts.error_log = Some(next_arg!("-e")),
            "-t" => opts.test = true,
            "-q" => opts.quiet = true,
            "-v" => opts.version = true,
            "-V" => opts.version_full = true,
            "-h" | "-?" => opts.help = true,
            "-d" => opts.daemon = true,
            "-g" => opts.conf_param = Some(next_arg!("-g")),
            // -g"value" 合并形（对照 nginx `if (*p)` 分支）
            other if other.starts_with("-g") && other.len() > 2 => {
                opts.conf_param = Some(other[2..].to_string())
            }
            "-s" => {
                let sig = next_arg!("-s");
                // 对照 ngx_os_signal_process signals 表的 -s 可用名
                if !matches!(sig.as_str(), "stop" | "quit" | "reopen" | "reload") {
                    return Err(CliError::InvalidSignal(sig));
                }
                opts.signal = Some(sig);
            }
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(CliError::UnknownOption(other.to_string()))
            }
            other => return Err(CliError::UnexpectedArgument(other.to_string())),
        }
        i += 1;
    }

    Ok(opts)
}

/// Help text (mirrors the nginx `-h` output style).
pub fn help_text() -> String {
    concat!(
        "nginx: usage: iouring-nginx [-?hvVtqde] [-s signal] [-e file] [-c file] [-p prefix] [-g directives]\n",
        "\n",
        "Options:\n",
        "  -d: run in daemon mode (fork, setsid, stdio to /dev/null)\n",
        "  -s signal: send signal to a master process: stop, quit, reopen, reload\n",
        "  -v: show version and exit\n",
        "  -V: show version and build info, then exit\n",
        "  -t: test configuration and exit\n",
        "  -q: suppress non-error messages during configuration testing\n",
        "  -e file: set an error log file to write to\n",
        "  -c file: set an alternative configuration file\n",
        "  -p prefix: set an alternative prefix path\n",
        "  -g directives: set global directives out of configuration file\n",
    )
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_flag() {
        let o = parse(&["-d".to_string()]).unwrap();
        assert!(o.daemon);
        let h = help_text();
        assert!(h.contains("-d:"), "help 应含 -d 说明");
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn empty_args() {
        let o = parse(&args(&[])).unwrap();
        assert_eq!(o, Options::default());
    }

    #[test]
    fn simple_flags() {
        let o = parse(&args(&["-t", "-q"])).unwrap();
        assert!(o.test && o.quiet);
    }

    #[test]
    fn options_with_values() {
        let o = parse(&args(&[
            "-c",
            "/etc/nginx.conf",
            "-p",
            "/usr/local",
            "-e",
            "logs/e.log",
        ]))
        .unwrap();
        assert_eq!(o.config.as_deref(), Some("/etc/nginx.conf"));
        assert_eq!(o.prefix.as_deref(), Some("/usr/local"));
        assert_eq!(o.error_log.as_deref(), Some("logs/e.log"));
    }

    /// -g global directive string (contrast ngx_conf_params: two forms,
    /// `-g "value"` and `-g"value"`; missing argument → error)
    #[test]
    fn conf_param_option() {
        let o = parse(&args(&["-g", "worker_processes 4;"])).unwrap();
        assert_eq!(o.conf_param.as_deref(), Some("worker_processes 4;"));
        // merged form (getopt `if (*p)` branch)
        let o = parse(&args(&["-gerror_log /tmp/e.log notice;"])).unwrap();
        assert_eq!(
            o.conf_param.as_deref(),
            Some("error_log /tmp/e.log notice;")
        );
        // missing argument
        let err = parse(&args(&["-g"])).unwrap_err();
        assert!(matches!(err, CliError::MissingArgument(_)));
        assert!(help_text().contains("-g directives"));
    }

    #[test]
    fn help_variants() {
        assert!(parse(&args(&["-h"])).unwrap().help);
        assert!(parse(&args(&["-?"])).unwrap().help);
    }

    #[test]
    fn version_flags() {
        assert!(parse(&args(&["-v"])).unwrap().version);
        assert!(parse(&args(&["-V"])).unwrap().version_full);
    }

    #[test]
    fn missing_argument() {
        let e = parse(&args(&["-c"])).unwrap_err();
        assert_eq!(e, CliError::MissingArgument("-c".into()));
    }

    #[test]
    fn unknown_option() {
        let e = parse(&args(&["-z"])).unwrap_err();
        assert_eq!(e, CliError::UnknownOption("-z".into()));
    }

    #[test]
    fn signal_option() {
        for s in ["stop", "quit", "reopen", "reload"] {
            let o = parse(&args(&["-s", s])).unwrap();
            assert_eq!(o.signal.as_deref(), Some(s));
        }
    }

    #[test]
    fn invalid_signal_option() {
        let e = parse(&args(&["-s", "bogus"])).unwrap_err();
        assert_eq!(e, CliError::InvalidSignal("bogus".into()));
    }

    #[test]
    fn unexpected_positional() {
        let e = parse(&args(&["foo"])).unwrap_err();
        assert_eq!(e, CliError::UnexpectedArgument("foo".into()));
    }

    #[test]
    fn lone_dash_is_unexpected() {
        // "-" 长度为 1，不算选项前缀，按位置参数报错（对照 getopt 行为）
        let e = parse(&args(&["-"])).unwrap_err();
        assert!(matches!(e, CliError::UnexpectedArgument(_)));
    }
}
