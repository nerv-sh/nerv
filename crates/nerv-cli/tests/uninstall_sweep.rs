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

    fn uninstall(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_nerv"))
            .arg("uninstall")
            .args(args)
            .env_clear()
            .env("HOME", self.home.path())
            .env("TMPDIR", self.tmp.path())
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("run nerv uninstall")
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
