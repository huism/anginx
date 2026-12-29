//! Command-line parsing.
//!
//! Mirrors the getopt handling in nginx `src/core/nginx.c` (option
//! string "hv?Vtqe:c:p:sg:"): -s (send a signal to the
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

    /// Take the option's argument value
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
            "-s" => {
                let sig = next_arg!("-s");
                set_signal(&mut opts, sig)?;
            }
            // getopt merged short options (cf. the nginx getopt loop: `-tc`,
            // `-qV`, `-cfile`, `-g"value"` etc. — an option with an argument
            // consumes the remaining characters; if empty, takes the next argv)
            other if other.starts_with('-') && !other.starts_with("--") && other.len() > 2 => {
                let chars: Vec<char> = other[1..].chars().collect();
                let mut j = 0;
                while j < chars.len() {
                    let c = chars[j];
                    j += 1;
                    match c {
                        'h' | '?' => opts.help = true,
                        'V' => opts.version_full = true,
                        'v' => opts.version = true,
                        't' => opts.test = true,
                        'q' => opts.quiet = true,
                        'd' => opts.daemon = true,
                        'c' | 'p' | 'e' | 's' | 'g' => {
                            let rest: String = chars[j..].iter().collect();
                            let val = if rest.is_empty() {
                                i += 1;
                                match args.get(i) {
                                    Some(v) => v.clone(),
                                    None => {
                                        return Err(CliError::MissingArgument(format!("-{}", c)))
                                    }
                                }
                            } else {
                                rest
                            };
                            j = chars.len(); // remaining characters consumed
                            match c {
                                'c' => opts.config = Some(val),
                                'p' => opts.prefix = Some(val),
                                'e' => opts.error_log = Some(val),
                                's' => set_signal(&mut opts, val)?,
                                _ => opts.conf_param = Some(val),
                            }
                        }
                        _ => return Err(CliError::UnknownOption(format!("-{}", c))),
                    }
                }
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

/// `-s` signal-name setup (available names mirror the
/// ngx_os_signal_process signals table).
fn set_signal(opts: &mut Options, sig: String) -> Result<(), CliError> {
    if !matches!(sig.as_str(), "stop" | "quit" | "reopen" | "reload") {
        return Err(CliError::InvalidSignal(sig));
    }
    opts.signal = Some(sig);
    Ok(())
}

/// Help text (mirrors the nginx `-h` output style).
pub fn help_text() -> String {
    concat!(
        "anginx: usage: anginx [-?hvVtqde] [-s signal] [-e file] [-c file] [-p prefix] [-g directives]\n",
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
    fn merged_short_options() {
        // getopt merged forms (cf. the nginx getopt loop): boolean runs
        let o = parse(&args(&["-tq"])).unwrap();
        assert!(o.test && o.quiet);
        // argument options consume the remaining characters
        let o = parse(&args(&["-c/etc/nginx.conf"])).unwrap();
        assert_eq!(o.config.as_deref(), Some("/etc/nginx.conf"));
        // boolean + argument mix (-tc file: c has nothing left → take the next argv)
        let o = parse(&args(&["-tc", "conf.conf"])).unwrap();
        assert!(o.test);
        assert_eq!(o.config.as_deref(), Some("conf.conf"));
        // -g"value" merged form (regression: the original dedicated-branch semantics)
        let o = parse(&args(&["-gworker_processes 2;"])).unwrap();
        assert_eq!(o.conf_param.as_deref(), Some("worker_processes 2;"));
        // -s merged form + signal validation
        let o = parse(&args(&["-sstop"])).unwrap();
        assert_eq!(o.signal.as_deref(), Some("stop"));
        assert!(parse(&args(&["-sbin"])).is_err());
        // unknown character inside a merged run → that character reports unknown option
        let e = parse(&args(&["-tz"])).unwrap_err();
        assert!(
            matches!(e, CliError::UnknownOption(ref s) if s == "-z"),
            "{:?}",
            e
        );
        // argument option with empty remainder and no next argv → missing argument
        let e = parse(&args(&["-c"])).unwrap_err();
        assert!(matches!(e, CliError::MissingArgument(_)), "{:?}", e);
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
        // "-" has length 1 and is not an option prefix — reported as a positional argument (cf. getopt behavior)
        let e = parse(&args(&["-"])).unwrap_err();
        assert!(matches!(e, CliError::UnexpectedArgument(_)));
    }
}
