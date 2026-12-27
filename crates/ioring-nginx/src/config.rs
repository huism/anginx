//! 配置文件加载。
//!
//! 对照 nginx `src/core/nginx.c` 的 `ngx_init_cycle`（读配置文件部分）：
//! 文件读取 → 词法 → 语法 → Directive 树。
//! 指令语义解释（worker_processes/events/http 等）由后续里程碑按指令名分派。

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use ngx_conf::{parse, tokenize, Directive, LexError, ParseError};

#[derive(Debug)]
pub enum ConfigError {
    /// 文件读取失败（对照 nginx "open() ... failed"）
    Io(std::io::Error),
    /// 词法错误
    Lex(LexError),
    /// 语法错误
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

/// 已加载的配置。
#[derive(Debug)]
pub struct LoadedConfig {
    /// 来源文件路径（对照 nginx cycle->conf_file）
    pub path: PathBuf,
    /// 指令树
    pub directives: Vec<Directive>,
}

/// 加载并解析配置文件。
pub fn load(path: &Path) -> Result<LoadedConfig, ConfigError> {
    let text = fs::read_to_string(path)?;
    let tokens = tokenize(&text).map_err(ConfigError::Lex)?;
    let directives = parse(&tokens).map_err(ConfigError::Parse)?;
    Ok(LoadedConfig {
        path: path.to_path_buf(),
        directives,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_config(name: &str, content: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "ioring-nginx-test-{}-{}.conf",
            std::process::id(),
            name
        ));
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
}
