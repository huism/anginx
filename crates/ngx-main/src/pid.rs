//! The pid file (mirrors nginx `src/core/ngx_cycle.c`:
//! ngx_create_pidfile / ngx_delete_pidfile / the pid-reading part of
//! ngx_signal_process).
//!
//! Semantics: written at master startup (TRUNCATE + "%P%N", i.e.
//! pid + newline); removed on exit (missing is tolerated); read and
//! parsed for `-s` (trailing CR/LF stripped, then decimal).
//!
//! Deviation note: nginx creates the pid directory in
//! ngx_create_paths — this implementation's create_dir_all on the
//! parent is equivalent.

use std::fs;
use std::io;
use std::path::Path;

/// Write the pid file (mirrors ngx_create_pidfile: TRUNCATE + pid +
/// newline).
pub fn write(path: &Path, pid: u32) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, format!("{}\n", pid))
}

/// Read the pid (mirrors ngx_signal_process: read the file, strip
/// trailing CR/LF, parse as decimal; invalid content reports
/// "invalid PID number").
pub fn read(path: &Path) -> io::Result<i32> {
    let text = fs::read_to_string(path)?;
    let trimmed = text.trim_end_matches(['\r', '\n']);
    trimmed.parse::<i32>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "invalid PID number \"{}\" in \"{}\"",
                trimmed,
                path.display()
            ),
        )
    })
}

/// Remove the pid file (mirrors ngx_delete_pidfile: failure only
/// warns; a missing file is tolerated).
pub fn remove(path: &Path) {
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ioring-pid-test-{}-{}", std::process::id(), name))
    }

    #[test]
    fn write_read_roundtrip() {
        let p = tmp_path("rt");
        let _ = fs::remove_file(&p);
        write(&p, 4242).unwrap();
        assert_eq!(read(&p).unwrap(), 4242);
        // file content is "4242\n" (cf. "%P%N")
        assert_eq!(fs::read_to_string(&p).unwrap(), "4242\n");
        remove(&p);
        assert!(!p.exists());
    }

    #[test]
    fn read_strips_crlf() {
        let p = tmp_path("crlf");
        fs::write(&p, "1234\r\n").unwrap();
        assert_eq!(read(&p).unwrap(), 1234);
        fs::write(&p, "5678\n").unwrap();
        assert_eq!(read(&p).unwrap(), 5678);
        remove(&p);
    }

    #[test]
    fn read_invalid_pid() {
        let p = tmp_path("invalid");
        fs::write(&p, "not-a-pid\n").unwrap();
        let e = read(&p).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("invalid PID number"));
        remove(&p);
    }

    #[test]
    fn write_creates_parent_dirs() {
        let dir = tmp_path("nested");
        let p = dir.join("logs").join("nginx.pid");
        let _ = fs::remove_dir_all(&dir);
        write(&p, 99).unwrap();
        assert_eq!(read(&p).unwrap(), 99);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn remove_missing_is_tolerated() {
        remove(Path::new("/tmp/ioring-pid-definitely-missing"));
        // passing means no panic (cf. the tolerant semantics of ngx_delete_pidfile)
    }
}
