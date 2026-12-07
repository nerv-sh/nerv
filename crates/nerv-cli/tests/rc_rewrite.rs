//! `nerv init` / `nerv uninstall` must never rewrite a user's rc from a
//! read that failed, and must keep a dotfiles-managed (symlinked) rc a
//! symlink. Each test runs the real binary against a temp `$HOME`.

use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Output};

const START: &str = "# >>> nerv >>>";

fn nerv(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nerv"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("run nerv")
}

fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

/// An rc with one non-UTF-8 byte (a Latin-1 comment) used to read as
/// "", so init replaced the whole file with the marker block.
#[test]
fn init_leaves_a_non_utf8_rc_untouched() {
    let home = tempfile::tempdir().unwrap();
    let rc = home.path().join(".zshrc");
    let original: &[u8] = b"# caf\xe9 latin-1 comment\nalias ll='ls -la'\n";
    std::fs::write(&rc, original).unwrap();

    let out = nerv(home.path(), &["init", "zsh"]);

    assert!(out.status.success(), "init failed: {}", text(&out.stderr));
    assert_eq!(std::fs::read(&rc).unwrap(), original, "rc bytes changed");
    assert!(
        text(&out.stdout).contains(START),
        "block still printed for eval"
    );
    assert!(text(&out.stderr).contains(".zshrc"), "the skip is reported");
}

/// A start marker with no end marker (hand-damaged rc): stripping it
/// drops everything to EOF, so init must leave the file alone.
#[test]
fn init_leaves_an_unterminated_marker_rc_untouched() {
    let home = tempfile::tempdir().unwrap();
    let rc = home.path().join(".zshrc");
    let original = format!("user code\n{START}\n# Version: 0.0.1\neval x\nmore user code\n");
    std::fs::write(&rc, &original).unwrap();

    let out = nerv(home.path(), &["init", "zsh"]);

    assert!(out.status.success(), "init failed: {}", text(&out.stderr));
    assert_eq!(std::fs::read_to_string(&rc).unwrap(), original);
    assert!(text(&out.stderr).contains(".zshrc"), "the skip is reported");
}

fn dotfiles_rc(home: &Path, content: &str) -> std::path::PathBuf {
    let repo = home.join("dotfiles");
    std::fs::create_dir(&repo).unwrap();
    let real = repo.join("zshrc");
    std::fs::write(&real, content).unwrap();
    symlink(&real, home.join(".zshrc")).unwrap();
    real
}

fn is_symlink(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .unwrap()
        .file_type()
        .is_symlink()
}

/// Init updating an old block writes through the link: the link stays
/// and the repo file gets the new block.
#[test]
fn init_update_keeps_a_symlinked_rc_a_symlink() {
    let home = tempfile::tempdir().unwrap();
    let old = format!(
        "alias ll=ls\n{START}\n# Version: 0.0.1\neval \"$(/old/nerv init zsh --shell-script)\"\n# <<< nerv <<<\n"
    );
    let real = dotfiles_rc(home.path(), &old);

    let out = nerv(home.path(), &["init", "zsh"]);

    assert!(out.status.success(), "init failed: {}", text(&out.stderr));
    assert!(is_symlink(&home.path().join(".zshrc")), "link replaced");
    let after = std::fs::read_to_string(&real).unwrap();
    assert!(
        after.starts_with("alias ll=ls\n"),
        "user line kept: {after}"
    );
    assert!(!after.contains("0.0.1"), "old block replaced: {after}");
    assert_eq!(after.matches(START).count(), 1);
}

/// Uninstall strips the block through the link too.
#[test]
fn uninstall_keeps_a_symlinked_rc_a_symlink() {
    let home = tempfile::tempdir().unwrap();
    let with_block = format!("alias ll=ls\n{START}\n# Version: 0.0.1\neval x\n# <<< nerv <<<\n");
    let real = dotfiles_rc(home.path(), &with_block);

    let out = nerv(home.path(), &["uninstall"]);

    assert!(
        out.status.success(),
        "uninstall failed: {}",
        text(&out.stdout)
    );
    assert!(is_symlink(&home.path().join(".zshrc")), "link replaced");
    assert_eq!(std::fs::read_to_string(&real).unwrap(), "alias ll=ls\n");
}

/// An rc uninstall cannot read is a failure, never "no marker blocks".
#[test]
fn uninstall_does_not_claim_no_blocks_after_a_read_failure() {
    let home = tempfile::tempdir().unwrap();
    let rc = home.path().join(".zshrc");
    let mut original = b"# caf\xe9\n".to_vec();
    original.extend_from_slice(format!("{START}\neval x\n# <<< nerv <<<\n").as_bytes());
    std::fs::write(&rc, &original).unwrap();

    let out = nerv(home.path(), &["uninstall"]);
    let all = text(&out.stdout) + &text(&out.stderr);

    assert!(
        !out.status.success(),
        "a skipped rc must fail the run: {all}"
    );
    assert!(!all.contains("no marker blocks found"), "{all}");
    assert_eq!(std::fs::read(&rc).unwrap(), original);
}
