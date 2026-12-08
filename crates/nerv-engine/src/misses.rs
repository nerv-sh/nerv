//! misses — local tally of commands that produced an empty popup.
//!
//! When completion returns `no spec for <name>`, the daemon records the
//! name here. `nerv doctor` reads the tally back and shows the commands
//! the user types most often but has no spec for, which is the signal
//! for writing an overlay spec (`~/.config/nerv/specs/`).
//!
//! Persisted to `~/Library/Caches/nerv/misses.tsv`, one row per command:
//!
//! ```text
//! <name>\t<count>\t<last_unix>
//! ```
//!
//! Strictly local: the file lives in the cache dir, is never
//! transmitted anywhere, and `nerv uninstall` removes it with the rest
//! of the cache (`docs/uninstall-spec.md` §2). This is diagnostics, not
//! telemetry (PLAN §4 비목표).
//!
//! Write-side mirrors [`crate::frecency::FrecencyStore`]: an in-memory
//! table plus [`MissCounter::flush_if_dirty`], which callers invoke
//! freely. Two policies make that safe — writes are throttled to one
//! per [`MIN_FLUSH_INTERVAL`] (a miss happens on every keystroke of a
//! spec-less command) and go through [`crate::paths::write_atomic`],
//! so `nerv doctor` reading concurrently never sees a half-written
//! tally. Daemon shutdown calls [`MissCounter::flush_now`] to persist
//! the last window.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::frecency::now_unix;

/// Upper bound on tracked command names. The tally only ever feeds a
/// top-5 doctor row, so an unbounded file would be pure waste — a
/// typo'd command name is recorded exactly like a real one. On
/// overflow the least-recorded entry is dropped (ties broken by the
/// older timestamp), which keeps the commands the user actually types.
pub const MAX_ENTRIES: usize = 200;

/// Shortest gap between two on-disk writes. Every keystroke against a
/// spec-less command is a `record`, so an unthrottled flush would
/// rewrite the whole file once per keypress — inside the completion the
/// widget is waiting on. The tally is advisory, so trading the last few
/// seconds of counts on an abrupt kill for one write per window is the
/// right side of that deal.
const MIN_FLUSH_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
struct Entry {
    count: u32,
    last_unix: u64,
}

/// Everything a flush has to see consistently, under one lock: the
/// rows, whether they changed since the last write, and when that
/// write was. Three separate mutexes would let a `record` slip between
/// "read dirty" and "clear dirty" and be lost.
#[derive(Debug, Default)]
struct State {
    table: HashMap<String, Entry>,
    dirty: bool,
    /// Bumped by every `record`. A flush clears `dirty` only if nothing
    /// was recorded while the lock was released for the write —
    /// otherwise that record would sit unflushed until the next one.
    version: u64,
    /// When the last successful write finished. `None` until the first
    /// one, so the opening flush of a session is never delayed.
    last_flush: Option<Instant>,
}

#[derive(Debug, Default)]
pub struct MissCounter {
    path: Option<PathBuf>,
    state: Mutex<State>,
}

impl MissCounter {
    /// In-memory counter with no backing file — the `NERV_MISSES_FILE=-`
    /// form, and the default for tests.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Load (or initialise) a counter backed by `path`. A missing file
    /// is an empty tally; malformed rows are skipped individually so a
    /// corrupted file can never break completion. An oversized file is
    /// trimmed to the most-recorded names here (not trickled out one
    /// per `record`), mirroring the frecency store.
    pub fn load(path: &std::path::Path) -> Self {
        let mut map: HashMap<String, Entry> = HashMap::new();
        // Unreadable ≠ empty: see `FrecencyStore::load`.
        let mut saved = true;
        match crate::paths::read_store_lines(path) {
            Ok(lines) => {
                for line in lines.iter().flatten() {
                    if let Some((name, entry)) = parse_row(line) {
                        map.insert(name, entry);
                    }
                }
            }
            Err(e) => {
                eprintln!(
                    "[nerv] cannot read {} ({e}) — spec misses from this session will not be saved",
                    path.display()
                );
                saved = false;
            }
        }
        let dirty = map.len() > MAX_ENTRIES;
        if dirty {
            let mut rows: Vec<_> = map.into_iter().collect();
            rows.sort_by(|a, b| {
                b.1.count
                    .cmp(&a.1.count)
                    .then(b.1.last_unix.cmp(&a.1.last_unix))
            });
            rows.truncate(MAX_ENTRIES);
            map = rows.into_iter().collect();
        }
        Self {
            path: saved.then(|| path.to_path_buf()),
            state: Mutex::new(State {
                table: map,
                dirty,
                ..Default::default()
            }),
        }
    }

    /// Record one empty-popup command. Names that can't be a real
    /// executable stem (too short, path-like, or carrying the TSV
    /// delimiters) are ignored rather than stored.
    pub fn record(&self, name: &str) {
        if !crate::paths::is_command_stem(name) {
            return;
        }
        let now = now_unix();
        let Ok(mut st) = self.state.lock() else {
            crate::paths::warn_poison_once("miss record");
            return;
        };
        if !st.table.contains_key(name) && st.table.len() >= MAX_ENTRIES {
            evict_one(&mut st.table);
        }
        let e = st.table.entry(name.to_string()).or_insert(Entry {
            count: 0,
            last_unix: now,
        });
        e.count = e.count.saturating_add(1);
        e.last_unix = now;
        st.dirty = true;
        st.version = st.version.wrapping_add(1);
    }

    /// The `n` most-recorded commands, highest count first. Ties break
    /// on the more recent timestamp, then the name, so the row is
    /// stable across runs.
    pub fn top_n(&self, n: usize) -> Vec<(String, u32)> {
        let Ok(st) = self.state.lock() else {
            crate::paths::warn_poison_once("miss tally");
            return Vec::new();
        };
        let mut rows: Vec<(&String, &Entry)> = st.table.iter().collect();
        rows.sort_by(|a, b| {
            b.1.count
                .cmp(&a.1.count)
                .then(b.1.last_unix.cmp(&a.1.last_unix))
                .then(a.0.cmp(b.0))
        });
        rows.into_iter()
            .take(n)
            .map(|(name, e)| (name.clone(), e.count))
            .collect()
    }

    /// Write the tally back to disk if it changed since the last flush
    /// *and* [`MIN_FLUSH_INTERVAL`] has passed since the last write.
    /// Safe to call on every request — that is the intended cadence.
    /// Best-effort: a write failure must never break completion.
    pub fn flush_if_dirty(&self) {
        self.flush_inner(false);
    }

    /// Flush regardless of the interval, for a caller that knows this is
    /// the last chance (daemon shutdown, end of a test).
    pub fn flush_now(&self) {
        self.flush_inner(true);
    }

    /// Plan slice 03: drop rows for names the daemon now knows are shell
    /// functions or aliases. The version-skew era tallied such words as
    /// spec-less misses — the old daemon had no shell-name source — and
    /// doctor would go on advising overlay specs for functions the shell
    /// completes itself, which is always wrong advice. The decision
    /// source comes from the caller (the daemon owns the registration
    /// state); everything not named here survives byte-identical, so a
    /// spec-less PATH binary keeps its row. An empty decision source is
    /// a no-op: before any registration nothing may be classified, and
    /// names are memory-only, so the post-registration pass is the one
    /// that decides (the order-inversion guard). The rewrite goes through
    /// [`crate::paths::write_atomic`] like every other tally write.
    /// Returns the number of rows dropped.
    pub fn prune(&self, shell_names: &HashSet<String>) -> usize {
        if shell_names.is_empty() {
            return 0;
        }
        self.prune_with(&|name| !shell_names.contains(name))
    }

    /// Drop every row for which `keep` returns false, returning how many
    /// went. The general form of [`Self::prune`]: the daemon uses it at
    /// startup for rows that can never be a spec gap (a name that is not
    /// on `PATH`, or a shell builtin with no binary at all), so a tally
    /// written by an older build stops steering doctor's advice.
    ///
    /// Kept rows survive with their counts and timestamps; the rewrite
    /// goes through the same atomic, immediate flush as `prune` (doctor
    /// may read right after). No match → no write, so a fresh install
    /// does not create an empty file.
    pub fn prune_with(&self, keep: &dyn Fn(&str) -> bool) -> usize {
        let Ok(mut st) = self.state.lock() else {
            return 0;
        };
        let before = st.table.len();
        st.table.retain(|name, _| keep(name));
        let removed = before - st.table.len();
        if removed == 0 {
            return 0;
        }
        st.dirty = true;
        drop(st);
        // Force: the throttled cadence must not sit on the cleanup for
        // 5 seconds while doctor reads the old rows.
        self.flush_now();
        removed
    }

    fn flush_inner(&self, force: bool) {
        let Some(path) = &self.path else {
            return;
        };
        // Serialize the rows under the lock, then release it before the
        // write. `record` runs inside the completion the widget is
        // waiting on; it must never queue behind an fsync.
        let (out, version) = {
            let Ok(st) = self.state.lock() else {
                return;
            };
            if !st.dirty {
                return;
            }
            if !force
                && st
                    .last_flush
                    .is_some_and(|t| t.elapsed() < MIN_FLUSH_INTERVAL)
            {
                return;
            }
            let mut out = String::new();
            for (name, entry) in st.table.iter() {
                out.push_str(name);
                out.push('\t');
                out.push_str(&entry.count.to_string());
                out.push('\t');
                out.push_str(&entry.last_unix.to_string());
                out.push('\n');
            }
            (out, st.version)
        };
        if crate::paths::write_atomic(path, &out).is_ok() {
            if let Ok(mut st) = self.state.lock() {
                if st.version == version {
                    st.dirty = false;
                }
                st.last_flush = Some(Instant::now());
            }
        }
    }

    /// Live entry count — diagnostics only.
    pub fn len(&self) -> usize {
        self.state.lock().map(|st| st.table.len()).unwrap_or(0)
    }

    /// Whether anything has been recorded.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Drop the least-recorded entry (oldest wins the tie).
fn evict_one(table: &mut HashMap<String, Entry>) {
    let victim = table
        .iter()
        .min_by(|a, b| {
            a.1.count
                .cmp(&b.1.count)
                .then(a.1.last_unix.cmp(&b.1.last_unix))
        })
        .map(|(k, _)| k.clone());
    if let Some(k) = victim {
        table.remove(&k);
    }
}

fn parse_row(line: &str) -> Option<(String, Entry)> {
    let mut parts = line.splitn(3, '\t');
    let name = parts.next()?.to_string();
    let count: u32 = parts.next()?.parse().ok()?;
    let last_unix: u64 = parts.next()?.parse().ok()?;
    if !crate::paths::is_command_stem(&name) {
        return None;
    }
    Some((name, Entry { count, last_unix }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_path(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "nerv-misses-{tag}-{}-{}.tsv",
            std::process::id(),
            now_unix()
        ));
        p
    }

    #[test]
    fn record_then_top_n_reports_the_command() {
        let c = MissCounter::empty();
        c.record("zeph");
        assert_eq!(c.top_n(5), vec![("zeph".to_string(), 1)]);
    }

    #[test]
    fn counts_accumulate_and_sort_by_count_desc() {
        let c = MissCounter::empty();
        for _ in 0..3 {
            c.record("aic2");
        }
        c.record("zeph");
        for _ in 0..7 {
            c.record("aicommit2");
        }
        assert_eq!(
            c.top_n(2),
            vec![("aicommit2".to_string(), 7), ("aic2".to_string(), 3)]
        );
    }

    #[test]
    fn top_n_truncates_to_n() {
        let c = MissCounter::empty();
        for name in ["a1", "b2", "c3", "d4", "e5", "f6"] {
            c.record(name);
        }
        assert_eq!(c.top_n(5).len(), 5);
    }

    #[test]
    fn path_like_and_short_names_are_ignored() {
        let c = MissCounter::empty();
        for bad in ["", "x", "./foo", "/usr/bin/ls", "a\tb", "a\nb", "-flag"] {
            c.record(bad);
        }
        assert!(c.is_empty(), "rejected names must not be stored");
    }

    /// Plan slice 03: pruning clears skew-left rows for names the daemon
    /// now knows are shell functions — and ONLY those. A spec-less PATH
    /// binary (`zztool`) is a real overlay target; doctor must keep
    /// advising it, so its row survives byte-identical.
    #[test]
    fn prune_removes_registered_shell_names_keeps_other_rows() {
        let path = tmp_path("prune-shell");
        let seed = "p10k\t3\t1700000000\nzztool\t2\t1700000100\n";
        std::fs::write(&path, seed).expect("seed");
        let c = MissCounter::load(&path);
        let shell: std::collections::HashSet<String> = ["p10k".to_string()].into_iter().collect();
        let removed = c.prune(&shell);
        assert_eq!(removed, 1, "only the registered shell-function row goes");
        let out = std::fs::read_to_string(&path).expect("read back");
        assert_eq!(
            out, "zztool\t2\t1700000100\n",
            "PATH-binary rows must survive byte-identical"
        );
        std::fs::remove_file(&path).ok();
    }

    /// The order-inversion guard: pruning before any registration (empty
    /// shell-name set) must touch nothing. A `p10k` row removed then
    /// would be lost for the whole session — names are memory-only, so
    /// the post-registration pass is the one that gets to decide.
    #[test]
    fn prune_with_empty_shell_set_is_a_noop() {
        let path = tmp_path("prune-noop");
        let seed = "p10k\t3\t1700000000\nzztool\t2\t1700000100\n";
        std::fs::write(&path, seed).expect("seed");
        let c = MissCounter::load(&path);
        let removed = c.prune(&std::collections::HashSet::new());
        assert_eq!(removed, 0);
        assert_eq!(
            std::fs::read_to_string(&path).expect("read back"),
            seed,
            "an empty decision source must not rewrite the tally"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn dotted_and_plus_names_are_recordable() {
        let c = MissCounter::empty();
        c.record("aws.cli");
        c.record("g++");
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn flush_then_load_round_trips() {
        let path = tmp_path("roundtrip");
        let c = MissCounter::load(&path);
        c.record("zeph");
        c.record("zeph");
        c.record("aic2");
        c.flush_if_dirty();

        let reloaded = MissCounter::load(&path);
        assert_eq!(
            reloaded.top_n(5),
            vec![("zeph".to_string(), 2), ("aic2".to_string(), 1)]
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A second `flush_if_dirty` inside the interval does not touch the
    /// file — the guard against one full rewrite per keystroke. The
    /// in-memory count keeps climbing, so nothing is lost, only deferred.
    #[test]
    fn flush_is_throttled_within_the_interval() {
        let path = tmp_path("throttle");
        let c = MissCounter::load(&path);
        // Sampled around record AND flush: the row carries the record
        // time, and either sample can straddle a second boundary
        // (CI 2026-10-11: file …275 vs assertion …276), so the
        // timestamp is bounded, not exact.
        let before = now_unix();
        c.record("zeph");
        c.flush_if_dirty();
        let after = now_unix();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        let ts = on_disk
            .strip_prefix("zeph\t1\t")
            .and_then(|s| s.strip_suffix('\n'))
            .and_then(|s| s.parse::<u64>().ok())
            .expect("first flush writes one zeph row");
        assert!(
            (before..=after.max(before)).contains(&ts),
            "flush timestamp {ts} falls between samples {before} and {after}",
        );

        c.record("zeph");
        c.record("aic2");
        c.flush_if_dirty();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(on_disk.lines().count(), 1, "throttled: {on_disk:?}");
        assert_eq!(c.top_n(2).len(), 2, "counts still accrue in memory");

        // A forced flush is the shutdown path — it ignores the interval.
        c.flush_now();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(on_disk.lines().count(), 2, "{on_disk:?}");
        assert_eq!(
            MissCounter::load(&path).top_n(1),
            vec![("zeph".to_string(), 2)]
        );
        let _ = std::fs::remove_file(&path);
    }

    /// The write replaces the file by rename, never by truncating it in
    /// place. `nerv doctor` reads this file from another process while
    /// the daemon may be writing, so a reader holding the old file must
    /// keep seeing a whole tally rather than a half-written one. A
    /// held descriptor keeps the old inode across a rename; under a
    /// truncate-in-place write it would observe the new bytes.
    #[test]
    fn flush_replaces_the_file_by_rename_not_truncation() {
        use std::io::Read;
        let path = tmp_path("atomic");
        let c = MissCounter::load(&path);
        c.record("zeph");
        c.flush_now();

        let mut held = std::fs::File::open(&path).expect("open pre-flush file");
        c.record("aic2");
        c.flush_now();

        let mut seen = String::new();
        held.read_to_string(&mut seen).expect("read held fd");
        assert_eq!(
            seen.lines().count(),
            1,
            "held descriptor must still see the pre-flush file: {seen:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().lines().count(),
            2,
            "the path itself must point at the new file"
        );
        let tmp = path.with_file_name(format!(
            "{}.nerv-tmp",
            path.file_name().unwrap().to_str().unwrap()
        ));
        assert!(!tmp.exists(), "temp file must be renamed away");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn empty_counter_never_writes_a_file() {
        let path = tmp_path("nofile");
        let c = MissCounter::empty();
        c.record("zeph");
        c.flush_if_dirty();
        assert!(!path.exists());
    }

    #[test]
    fn flush_is_a_noop_when_not_dirty() {
        let path = tmp_path("clean");
        let c = MissCounter::load(&path);
        c.flush_if_dirty();
        assert!(!path.exists(), "a clean counter must not create the file");
    }

    #[test]
    fn corrupt_rows_are_skipped_not_fatal() {
        let path = tmp_path("corrupt");
        std::fs::write(
            &path,
            "zeph\t4\t1700000000\ngarbage\nbad\tcount\tx\n./nope\t9\t1700000000\naic2\t2\t1700000001\n",
        )
        .unwrap();
        let c = MissCounter::load(&path);
        assert_eq!(
            c.top_n(5),
            vec![("zeph".to_string(), 4), ("aic2".to_string(), 2)]
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn entry_count_is_bounded_and_keeps_the_frequent_names() {
        let c = MissCounter::empty();
        // One heavily-recorded name plus MAX_ENTRIES of one-shot noise.
        for _ in 0..50 {
            c.record("zeph");
        }
        for i in 0..MAX_ENTRIES + 20 {
            c.record(&format!("noise{i}"));
        }
        assert!(c.len() <= MAX_ENTRIES, "len was {}", c.len());
        assert_eq!(c.top_n(1), vec![("zeph".to_string(), 50)]);
    }

    /// An oversized file is trimmed on load (not trickled out one per
    /// record): a typo-storm file must not stay resident. Keeps the
    /// most-recorded names, like the `record`-path eviction.
    #[test]
    fn load_trims_oversized_file() {
        let path = std::env::temp_dir().join(format!("nerv-misses-big-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut text = String::from("zeph\t50\t1700000000\n");
        for i in 0..500 {
            text.push_str(&format!("noise{i}\t1\t1700000000\n"));
        }
        std::fs::write(&path, &text).unwrap();
        let c = MissCounter::load(&path);
        assert!(c.len() <= MAX_ENTRIES, "len was {}", c.len());
        assert_eq!(c.top_n(1), vec![("zeph".to_string(), 50)]);
        let _ = std::fs::remove_file(&path);
    }

    /// A poisoned lock degrades to an empty tally with a stderr trace.
    #[test]
    fn poisoned_lock_returns_empty_tally() {
        let c = MissCounter::empty();
        c.record("zeph");
        assert_eq!(c.top_n(1), vec![("zeph".to_string(), 1)]);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = c.state.lock().unwrap();
            panic!("poison the mutex");
        }));
        assert!(r.is_err());
        assert!(c.top_n(5).is_empty());
    }

    /// Startup cleanup: rows for names that cannot run (not on PATH, or
    /// shell builtins) are advisory junk — doctor would advise an
    /// overlay spec for `cd`. Everything else keeps its count, and the
    /// rewrite lands on disk immediately (doctor may read next).
    #[test]
    fn prune_with_drops_rows_the_predicate_rejects_and_keeps_the_rest() {
        let path = tmp_path("prune-with");
        let c = MissCounter::load(&path);
        for _ in 0..3 {
            c.record("kept");
        }
        c.record("junk");
        c.record("cd");
        c.flush_now();

        let dropped = c.prune_with(&|name| name != "junk" && name != "cd");
        assert_eq!(dropped, 2);
        assert_eq!(c.top_n(5), vec![("kept".to_string(), 3)]);
        assert_eq!(
            MissCounter::load(&path).top_n(5),
            vec![("kept".to_string(), 3)],
            "prune must not wait for the 5s flush throttle"
        );

        // Nothing left to drop → no rewrite, no count.
        assert_eq!(c.prune_with(&|name| name != "junk"), 0);
        let _ = std::fs::remove_file(&path);
    }

    /// A fresh install has no tally file. The startup prune must not
    /// create one just to store nothing.
    #[test]
    fn prune_with_on_a_missing_tally_creates_no_file() {
        let path = tmp_path("prune-empty");
        let c = MissCounter::load(&path);
        assert_eq!(c.prune_with(&|_| false), 0);
        assert!(!path.exists(), "no rows → nothing to write");
    }
}

#[cfg(test)]
mod read_safety_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn store_read_safety_misses_keeps_rows_around_a_bad_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("misses.tsv");
        let mut bytes = b"zeph\t4\t100\n".to_vec();
        bytes.extend_from_slice(b"\xff\t1\t1\n");
        bytes.extend_from_slice(b"aic2\t2\t100\n");
        std::fs::write(&path, bytes).unwrap();

        let m = MissCounter::load(&path);

        assert_eq!(m.len(), 2, "rows lost: {:?}", m.top_n(5));
    }

    #[test]
    fn store_read_safety_misses_unreadable_file_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("misses.tsv");
        std::fs::write(&path, "zeph\t4\t100\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();

        let m = MissCounter::load(&path);
        m.record("other");
        m.flush_now();

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "zeph\t4\t100\n");
    }
}
