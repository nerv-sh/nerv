//! `nerv uninstall` against a temp HOME and TMPDIR, running the real
//! binary: every path nerv writes is created first, then uninstall must
//! leave none of them (uninstall-spec §1 "trace zero", §2 inventory).

use std::path::{Path, PathBuf};
use std::process::Command;

/// A temp HOME and TMPDIR holding every path nerv writes.
struct Fixture {
    home: tempfile::TempDir,
    tmp: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let f = Fixture {
            home: tempfile::tempdir().expect("home"),
            tmp: tempfile::tempdir().expect("tmpdir"),
        };
        for file in [
            "Library/Caches/nerv/frecency.tsv",
            "Library/Logs/nerv/nervd.log",
            ".config/nerv/nerv.toml",
            "Library/Application Support/nerv/settings.json",
            "Library/Application Support/nerv/data.sqlite3",
            "Library/Application Support/nerv/history",
        ] {
            touch(&f.home.path().join(file));
        }
        for file in ["nervrun/t/1.sock", "nervlog/nerv-pty/dev/ttys001.log"] {
            touch(&f.tmp.path().join(file));
        }
        f
    }

    fn home(&self, rel: &str) -> PathBuf {
        self.home.path().join(rel)
    }

    fn tmp(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }

    /// `nerv uninstall` with an empty environment but HOME and TMPDIR.
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nerv"));
        cmd.arg("uninstall")
            .args(args)
            .env_clear()
            .env("HOME", self.home.path())
            .env("TMPDIR", self.tmp.path())
            .env("PATH", "/usr/bin:/bin");
        cmd
    }

    fn uninstall(&self, args: &[&str]) -> std::process::Output {
        self.command(args).output().expect("run nerv uninstall")
    }
}

fn touch(path: &Path) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, "x").expect("write");
}

fn gone(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err()
}

#[test]
fn sweep_removes_every_nerv_path() {
    let f = Fixture::new();
    let out = f.uninstall(&[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    for left in [
        f.home("Library/Caches/nerv"),
        f.home("Library/Logs/nerv"),
        f.home(".config/nerv"),
        f.home("Library/Application Support/nerv"),
        f.tmp("nervrun"),
        f.tmp("nervlog"),
    ] {
        assert!(gone(&left), "uninstall left {}", left.display());
    }
}

#[test]
fn sweep_keep_config_keeps_config_and_settings_only() {
    let f = Fixture::new();
    let out = f.uninstall(&["--keep-config"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(f.home(".config/nerv/nerv.toml").exists());
    assert!(
        f.home("Library/Application Support/nerv/settings.json")
            .exists()
    );
    for left in [
        f.home("Library/Caches/nerv"),
        f.home("Library/Logs/nerv"),
        f.home("Library/Application Support/nerv/data.sqlite3"),
        f.home("Library/Application Support/nerv/history"),
        f.tmp("nervrun"),
        f.tmp("nervlog"),
    ] {
        assert!(
            gone(&left),
            "uninstall --keep-config left {}",
            left.display()
        );
    }
}

#[test]
fn sweep_keep_config_keeps_a_symlinked_data_dir_untouched() {
    let f = Fixture::new();
    let data = f.home("Library/Application Support/nerv");
    std::fs::remove_dir_all(&data).expect("drop fixture data dir");
    let elsewhere = tempfile::tempdir().expect("link target");
    touch(&elsewhere.path().join("keep-me.txt"));
    touch(&elsewhere.path().join("settings.json"));
    std::os::unix::fs::symlink(elsewhere.path(), &data).expect("symlink data dir");
    let out = f.uninstall(&["--keep-config"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        elsewhere.path().join("keep-me.txt").exists(),
        "--keep-config followed the data dir symlink and emptied its target"
    );
    assert!(
        std::fs::symlink_metadata(&data).is_ok_and(|m| m.file_type().is_symlink()),
        "--keep-config removed the data dir link, so settings.json is no longer where nerv reads it"
    );
}

#[test]
fn sweep_empty_home_deletes_nothing_relative_to_cwd() {
    let f = Fixture::new();
    let cwd = tempfile::tempdir().expect("cwd");
    touch(&cwd.path().join("Library/Caches/nerv/frecency.tsv"));
    let _ = f
        .command(&[])
        .env("HOME", "")
        .current_dir(cwd.path())
        .output()
        .expect("run nerv uninstall");
    assert!(
        cwd.path().join("Library/Caches/nerv/frecency.tsv").exists(),
        "an empty HOME resolved nerv paths against the working directory"
    );
}

/// A brew install: a prefix holding `var/log/nerv`, and a `launchctl`
/// stub first on PATH that records its arguments instead of touching the
/// real launchd.
struct Brew {
    prefix: tempfile::TempDir,
    stub_dir: tempfile::TempDir,
}

impl Brew {
    fn new() -> Self {
        Self::with_bootout_exit(0)
    }

    /// `launchctl` stub that exits `code` — non-zero plays a failed bootout.
    fn with_bootout_exit(code: i32) -> Self {
        let b = Brew {
            prefix: tempfile::tempdir().expect("prefix"),
            stub_dir: tempfile::tempdir().expect("stub dir"),
        };
        touch(&b.prefix.path().join("var/log/nerv/nervd.log"));
        let stub = b.stub_dir.path().join("launchctl");
        let calls = b.calls_path();
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\nexit {code}\n",
                calls.display()
            ),
        )
        .expect("write stub");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        b
    }

    fn calls_path(&self) -> PathBuf {
        self.stub_dir.path().join("calls")
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.calls_path()).unwrap_or_default()
    }

    fn uninstall(&self, f: &Fixture) -> std::process::Output {
        f.command(&[])
            .env("HOMEBREW_PREFIX", self.prefix.path())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.stub_dir.path().display()),
            )
            .output()
            .expect("run nerv uninstall")
    }
}

const SERVICE_PLIST: &str = "Library/LaunchAgents/homebrew.mxcl.nerv.plist";

#[test]
fn brew_service_is_booted_out_and_brew_logs_removed() {
    let f = Fixture::new();
    let b = Brew::new();
    touch(&f.home(SERVICE_PLIST));
    let out = b.uninstall(&f);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let calls = b.calls();
    assert!(
        calls.starts_with("bootout gui/") && calls.contains("homebrew.mxcl.nerv"),
        "launchctl calls: {calls:?}"
    );
    assert!(gone(&f.home(SERVICE_PLIST)), "service plist left");
    assert!(
        gone(&b.prefix.path().join("var/log/nerv")),
        "brew var/log/nerv left"
    );
    assert!(
        b.prefix.path().join("var/log").is_dir(),
        "removed past var/log/nerv"
    );
}

#[test]
fn brew_service_absent_leaves_launchctl_alone() {
    let f = Fixture::new();
    let b = Brew::new();
    let out = b.uninstall(&f);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(b.calls(), "", "launchctl called without a service plist");
    assert!(
        gone(&b.prefix.path().join("var/log/nerv")),
        "brew var/log/nerv left"
    );
}

#[test]
fn brew_service_failed_bootout_keeps_the_plist_and_warns() {
    let f = Fixture::new();
    let b = Brew::with_bootout_exit(5);
    touch(&f.home(SERVICE_PLIST));
    let out = b.uninstall(&f);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("brew services stop nerv"),
        "stderr: {stderr}"
    );
    assert!(
        f.home(SERVICE_PLIST).exists(),
        "plist removed while the service may still be loaded"
    );
}
