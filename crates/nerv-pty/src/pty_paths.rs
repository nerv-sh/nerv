//! Where a PTY session writes outside the shared nerv directories: its
//! log under `~/Library/Logs/nerv/pty/` (next to nervd's, where doctor and
//! uninstall look) and its IPC socket, removed when the session ends.

use std::path::{Path, PathBuf};

/// `<logs>/pty/<tty basename>.log` — `/dev/ttys001` becomes `ttys001.log`
/// rather than a `dev/` subdirectory. A name with no file part (`..`)
/// falls back to `session.log`, so the file never lands outside `pty/`.
pub fn log_file(logs: &Path, pty_name: &str) -> PathBuf {
    let base = Path::new(pty_name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("session");
    logs.join("pty").join(format!("{base}.log"))
}

/// The session's IPC socket file, removed when this value drops — at the
/// end of `figterm_main`, on success and on error alike.
pub struct SessionSocket(PathBuf);

impl SessionSocket {
    pub fn new(path: PathBuf) -> Self {
        SessionSocket(path)
    }
}

impl Drop for SessionSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pty_paths_log_is_tty_basename_under_logs_pty() {
        let logs = Path::new("/L");
        assert_eq!(
            log_file(logs, "/dev/ttys001"),
            PathBuf::from("/L/pty/ttys001.log")
        );
        assert_eq!(log_file(logs, "abc123"), PathBuf::from("/L/pty/abc123.log"));
        assert_eq!(
            log_file(logs, ".."),
            PathBuf::from("/L/pty/session.log"),
            "a name with no file part never climbs out of pty/"
        );
    }

    #[test]
    fn pty_paths_session_socket_removed_on_drop() {
        let path = std::env::temp_dir().join(format!(
            "nerv-pty-sock-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&path, "").expect("create socket stand-in");
        drop(SessionSocket::new(path.clone()));
        assert!(
            std::fs::symlink_metadata(&path).is_err(),
            "session socket left after the session ended"
        );
    }
}
