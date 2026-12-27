//! 命令行解析。
//!
//! 对照 nginx `src/core/nginx.c` 的 getopt 处理（选项串 "hv?Vtqe:c:p:s:"）：
//! M1 支持 -c/-p/-e/-t/-q/-v/-V/-h；-s（发信号给 master）留待 M8。
//! 决策：暂不支持 getopt 合并短选项（如 `-tc`），需要时再实现。

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// -c：配置文件路径
    pub config: Option<String>,
    /// -p：prefix 路径
    pub prefix: Option<String>,
    /// -e：错误日志文件路径
    pub error_log: Option<String>,
    /// -t：测试配置
    pub test: bool,
    /// -q：测试时抑制非错误消息
    pub quiet: bool,
    /// -v：显示版本
    pub version: bool,
    /// -V：显示版本与编译信息
    pub version_full: bool,
    /// -h / -?：帮助
    pub help: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            config: None,
            prefix: None,
            error_log: None,
            test: false,
            quiet: false,
            version: false,
            version_full: false,
            help: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    /// 未知选项
    UnknownOption(String),
    /// 选项缺少参数值
    MissingArgument(String),
    /// 位置参数（nginx 不接受）
    UnexpectedArgument(String),
    /// 暂不支持的选项（如 -s，M8 实现）
    Unsupported(String),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::UnknownOption(o) => write!(f, "unknown option '{}'", o),
            CliError::MissingArgument(o) => write!(f, "option '{}' requires an argument", o),
            CliError::UnexpectedArgument(a) => write!(f, "unexpected argument '{}'", a),
            CliError::Unsupported(o) => write!(f, "option '{}' is not supported yet", o),
        }
    }
}

impl std::error::Error for CliError {}

/// 解析命令行参数（不含 argv[0]）。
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
            "-s" => return Err(CliError::Unsupported("-s".into())),
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(CliError::UnknownOption(other.to_string()))
            }
            other => return Err(CliError::UnexpectedArgument(other.to_string())),
        }
        i += 1;
    }

    Ok(opts)
}

/// 帮助文本（对照 nginx -h 输出风格）。
pub fn help_text() -> String {
    concat!(
        "nginx: usage: ioring-nginx [-?hvVtq] [-e file] [-c file] [-p prefix]\n",
        "\n",
        "Options:\n",
        "  -s signal: send signal to a master process: stop, quit, reopen, reload\n",
        "  -v: show version and exit\n",
        "  -V: show version and build info, then exit\n",
        "  -t: test configuration and exit\n",
        "  -q: suppress non-error messages during configuration testing\n",
        "  -e file: set an error log file to write to\n",
        "  -c file: set an alternative configuration file\n",
        "  -p prefix: set an alternative prefix path\n",
    )
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn unsupported_signal_option() {
        let e = parse(&args(&["-s", "quit"])).unwrap_err();
        assert_eq!(e, CliError::Unsupported("-s".into()));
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
