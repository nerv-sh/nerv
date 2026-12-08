//! Who owns the socket and PID file at a shared path.
//!
//! Two daemons can meet at one socket path: one started by `nerv start`
//! and one by hand or by `brew services`, or an old binary left running
//! across an upgrade. A daemon used to remove the path when it started
//! and again when it stopped, whatever was there. The live daemon then
//! kept listening on a socket file nobody could reach, and its PID file
//! was gone, so `nerv stop` could not find it either.

use std::os::unix::net::UnixStream as StdStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn nervd_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nervd"))
}

fn fixture_specs_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("nerv-engine")
        .join("tests")
        .join("fixtures")
        .join("specs")
}

fn spawn(dir: &Path) -> std::process::Child {
    std::process::Command::new(nervd_bin())
        .env("NERV_SOCK", dir.join("nervd.sock"))
        .env("NERV_PID", dir.join("nervd.pid"))
        .env("NERV_SPECS_DIR", fixture_specs_dir())
        .env("NERV_FRECENCY_FILE", "-")
        .env("NERV_MISSES_FILE", "-")
        .env("NERV_HISTORY_FILE", "-")
        .env("NERV_PATH_SCAN", "0")
        .env("NERV_LOG", "warn")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn nervd")
}

/// Wait until the daemon has bound the socket and written its PID file.
fn wait_ready(dir: &Path, pid: u32) {
    for _ in 0..50 {
        let pid_file = std::fs::read_to_string(dir.join("nervd.pid")).unwrap_or_default();
        if pid_file.trim() == pid.to_string() && StdStream::connect(dir.join("nervd.sock")).is_ok()
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("nervd {pid} did not become ready");
}

fn sigterm_and_wait(child: &mut std::process::Child) {
    // SAFETY: plain `kill(2)` on a child this test owns.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    child.wait().expect("wait nervd");
}

/// A daemon stopping must leave a socket and PID file that are no longer
/// its own: a newer daemon took the path over while it ran.
#[test]
fn stopping_daemon_leaves_a_newer_owners_socket_and_pid() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    let mut old = spawn(dir);
    wait_ready(dir, old.id());

    // The takeover a newer daemon does: a new socket file at the same
    // path, and its own PID.
    let sock = dir.join("nervd.sock");
    std::fs::remove_file(&sock).expect("remove old socket file");
    let newer = std::os::unix::net::UnixListener::bind(&sock).expect("bind newer");
    std::fs::write(dir.join("nervd.pid"), "424242\n").expect("newer pid");

    sigterm_and_wait(&mut old);

    assert!(
        StdStream::connect(&sock).is_ok(),
        "the newer owner's socket must still be reachable"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("nervd.pid")).expect("pid file kept"),
        "424242\n"
    );
    drop(newer);
}

/// A daemon started while another one serves the path must not take the
/// path over: the running one keeps serving and keeps its PID file. The
/// newcomer exits 0 — `brew services` restarts nervd only after a failed
/// exit, so an error here would loop.
#[test]
fn second_daemon_leaves_a_live_daemon_alone() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    let mut first = spawn(dir);
    wait_ready(dir, first.id());

    let mut second = spawn(dir);
    let status = (0..50).find_map(|_| {
        let s = second.try_wait().expect("try_wait");
        if s.is_none() {
            std::thread::sleep(Duration::from_millis(100));
        }
        s
    });
    if status.is_none() {
        let _ = second.kill();
        let _ = second.wait();
    }

    let pid_file = std::fs::read_to_string(dir.join("nervd.pid")).unwrap_or_default();
    let reachable = StdStream::connect(dir.join("nervd.sock")).is_ok();
    sigterm_and_wait(&mut first);

    assert!(
        status.is_some_and(|s| s.success()),
        "second daemon must step aside and exit 0, got {status:?}"
    );
    assert_eq!(
        pid_file.trim(),
        first.id().to_string(),
        "PID file must stay the first daemon's"
    );
    assert!(reachable, "the first daemon must stay reachable");
}

/// A socket file left by a daemon that died without cleaning up is
/// still replaced: only a live listener is protected.
#[test]
fn stale_socket_file_is_replaced() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    // A socket file nobody listens on any more.
    drop(std::os::unix::net::UnixListener::bind(dir.join("nervd.sock")).expect("bind stale"));
    assert!(dir.join("nervd.sock").exists());

    let mut daemon = spawn(dir);
    wait_ready(dir, daemon.id());
    sigterm_and_wait(&mut daemon);
    assert!(
        !dir.join("nervd.sock").exists(),
        "its own socket is removed on stop"
    );
    assert!(
        !dir.join("nervd.pid").exists(),
        "its own PID file is removed on stop"
    );
}
