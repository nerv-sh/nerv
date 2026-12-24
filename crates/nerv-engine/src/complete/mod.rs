//! complete — the high-level completion pipeline.
//!
//! Plumbing between `shell_parser` (tokenize the input line),
//! `spec_loader` (find the right Spec for the binary name), and
//! `spec_parser` (run the matcher to get cursor context), then emit
//! ranked [`Suggestion`]s based on the cursor context.
//!
//! v0.6 / M0-6 chunk 4 + M1 lazy: SpecRegistry now reads specs from
//! disk on first lookup and caches Arc<Spec> in a RwLock. Eager bulk
//! load is gone — startup is O(1), memory grows with use.
//!
//! Refs: PLAN.md §10 M0-6, docs/first-5-min.md §1-5

use crate::config::MatchMode;
use crate::ipc::{ReplaceSpan, Suggestion, SuggestionKind};
use crate::spec_loader::{SpecLoadError, load_spec_file};
use crate::spec_parser::{
    Annotation, CursorContext, Spec, Subcommand, TokenKind, find_subcommand, parse_arguments,
};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

/// Lazy spec set, keyed by binary name.
///
/// On lookup, checks the in-memory cache first; on miss, reads
/// `<dir>/<name>.json` from disk and inserts the parsed spec
/// (or `None` for a negative cache entry) into the cache so the
/// next lookup is O(1).
///
/// Hot-reload: each positive cache entry tracks the file's mtime.
/// On lookup, the file is stat'd; if mtime has advanced (user
/// reinstalled / regenerated the spec), the cache entry is dropped
/// and the spec is re-read. Adds ~1µs per lookup on top of the
/// HashMap hit (cheap compared to even the fastest UDS roundtrip).
/// Max positive (spec-bearing) entries the lazy lookup cache keeps resident.
/// Memory is really bounded by [`SPEC_CACHE_BYTE_BUDGET`]; this count is a
/// safety net against pathological churn, so it must sit above a day's
/// working set. At 16 it did not: a normal mix (git/cd/yarn/z/bat/vi/rm/
/// npx/aws/adb/mv/open/cp/mkdir/brew/pnpm/node …) is 17+ distinct specs, so
/// the ~120MB aws spec — well inside the byte budget — was evicted by
/// *count* and paid its ~200ms cold parse (one empty keystroke) again and
/// again (dogfood, 2026-08-25). Actively-used specs stay warm (every lookup
/// re-bumps their LRU order); eviction only fires once more than this many
/// *distinct* specs are in play, or the byte budget is exceeded. Negative
/// entries are byte-free and don't count. Only the lazy `lookup` / `insert`
/// paths evict; the eager `load_dir` scan (doctor, short-lived) is exempt.
const SPEC_CACHE_CAP: usize = 64;

/// Soft byte budget for positive entries, measured in decompressed
/// source-JSON bytes (the parsed tree runs roughly 2× that). The count
/// cap alone is blind to size — 16 cloud-scale specs would be GBs
/// resident (aws alone is 122MB of JSON). Eviction drops LRU entries
/// while EITHER bound is exceeded; the newest entry always survives, so
/// a single oversized spec still completes.
const SPEC_CACHE_BYTE_BUDGET: usize = 200 << 20;

/// How long a keystroke waits for a cold spec parse before deferring it
/// to the background (see `SpecRegistry::lookup`). All but two specs parse
/// well under this; only `aws` (~260ms, 7.4MB gz) and `gcloud` (~70ms)
/// exceed it, so those two defer — empty on the first keystroke, full on
/// the next — while the other ~700 land on the same keystroke. Nothing
/// ever blocks the prompt past this window. Mirrors `GENERATOR_SYNC_WAIT`:
/// 50ms sits below the ~100ms human "instant" threshold.
const SPEC_LOAD_SYNC_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

/// The three layer views [`SpecRegistry`] resolves from, kept behind
/// one lock so a runtime layer swap (nerv.toml `[derived]` hot-reload)
/// never shows a mixed generation. Built by [`split_layers`].
#[derive(Default)]
struct LayerSet {
    /// All layers, highest priority first (derived last when present).
    dirs: Vec<PathBuf>,
    /// `dirs` without the derive target: hand-written specs, probed on
    /// every keystroke by [`SpecRegistry::has_written_spec`].
    written_dirs: Vec<PathBuf>,
    /// Where `--help` derivations are written (`None` disables).
    derive_into: Option<PathBuf>,
}

type SpecWatcher = Box<dyn notify::Watcher + Send + Sync>;
/// Spec stems whose file changed, on their way from the watcher to
/// [`SpecRegistry::lookup`].
type PendingStems = Arc<std::sync::Mutex<std::collections::HashSet<String>>>;

pub struct SpecRegistry {
    /// All layer views (see [`LayerSet`]): one lock so a runtime swap
    /// never shows a mixed generation. Empty for in-code registries
    /// (`empty()` + `insert`).
    layers: std::sync::RwLock<LayerSet>,
    /// Arc-wrapped so a background parse thread (see `lookup`) can insert
    /// its result after the keystroke that spawned it has already
    /// returned. All `.read()`/`.write()` call sites are unchanged — the
    /// `Arc` derefs to the `RwLock`.
    cache: Arc<RwLock<HashMap<String, CacheEntry>>>,
    /// Monotonic counter stamped onto `CacheEntry.tick` at each access; the
    /// basis for LRU eviction order. Arc-shared with background parsers.
    next_tick: Arc<AtomicU64>,
    /// Binary names with a background parse currently in flight, so
    /// concurrent keystrokes on a cold spec don't each spawn a redundant
    /// (for `aws`, ~45MB) parse. A Drop guard in the populator clears the
    /// entry even on panic.
    inflight: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Spec stems (binary names) marked dirty by the FS watcher. Drained
    /// at lookup-time so any cached entry gets re-read from disk on the
    /// very next call. `None` when no watcher is active (e.g. empty
    /// registry, dir doesn't exist, or notify failed to start).
    pending_invalidations: Option<PendingStems>,
    /// Held to keep the watcher thread alive for the registry's lifetime.
    /// Dropping the watcher stops the FS event stream. Empty when it could
    /// not start, or (the daemon's registry) has not finished starting.
    _watcher: Arc<OnceLock<SpecWatcher>>,
    /// Where to write a spec derived from a command's own `--help` when
    /// no layer has one (`crate::derived`). `None` disables derivation
    /// entirely — nothing is ever spawned. Always the last entry of
    /// `dirs` when set, so a derived file is read back like any other.
    /// Lives in [`LayerSet`]; see `layers`.
    ///
    /// The live switch for that target. Checked at each derivation
    /// decision (not per keystroke) so nerv.toml `[derived]` applies
    /// from the next decision without a restart. `false` serves old
    /// derived files but derives nothing new.
    derive_gate: Arc<AtomicBool>,
    /// The last root spliced with one of its external subtrees, kept so
    /// the splice is not redone on every keystroke of the same command.
    /// One slot: a prompt is one command line at a time.
    spliced: Arc<RwLock<Option<SplicedRoot>>>,
}

impl std::fmt::Debug for SpecRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpecRegistry")
            .field("dirs", &self.layer_snapshot().0)
            .field("cache", &self.cache)
            .field("watcher_active", &self._watcher.get().is_some())
            .finish()
    }
}

impl Default for SpecRegistry {
    fn default() -> Self {
        Self {
            layers: std::sync::RwLock::new(LayerSet::default()),
            cache: Arc::new(RwLock::new(HashMap::new())),
            next_tick: Arc::new(AtomicU64::new(0)),
            inflight: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            pending_invalidations: None,
            _watcher: Arc::default(),
            derive_gate: Arc::new(AtomicBool::new(false)),
            spliced: Arc::new(RwLock::new(None)),
        }
    }
}

/// Memo for [`SpecRegistry::with_external`]: the two inputs that produced
/// a spliced root, identified by pointer.
///
/// Pointer identity is the whole freshness rule. Both halves come out of
/// the same cache that already handles mtime, staleness and eviction, so
/// a reloaded file arrives as a *different* `Arc` and the memo misses on
/// its own — no second copy of that logic to keep in step.
#[derive(Debug)]
struct SplicedRoot {
    root: Arc<Spec>,
    subtree: Arc<Spec>,
    spliced: Arc<Spec>,
}

#[derive(Debug)]
struct CacheEntry {
    /// Last-known mtime of the on-disk file. `None` = negative
    /// cache entry (file didn't exist last time we looked).
    mtime: Option<std::time::SystemTime>,
    /// `None` for negative entries OR parse failures (don't keep
    /// retrying a broken file every keystroke).
    spec: Option<Arc<Spec>>,
    /// Decompressed source-JSON length — the cheap footprint proxy the
    /// byte budget sums. 0 for negative entries and hand-inserted specs.
    bytes: usize,
    /// Registry tick at last access, for LRU eviction. Bumped on every
    /// cache hit — atomic so it mutates under the shared read lock.
    tick: AtomicU64,
}

impl SpecRegistry {
    /// Empty registry (useful for tests that build Specs in code).
    pub fn empty() -> Self {
        Self::default()
    }

    /// Build a registry rooted at `dir`. Disk reads are lazy.
    ///
    /// Also starts a filesystem watcher (FSEvents on macOS) that
    /// invalidates the cache when spec files change on disk —
    /// `build-specs` reinstall is picked up on the next lookup without
    /// restarting the daemon. The mtime check in `lookup` stays as a
    /// belt-and-suspenders fallback if the watcher fails or drops events.
    pub fn at_dir(dir: &Path) -> Self {
        Self::at_dirs(std::slice::from_ref(&dir.to_path_buf()))
    }

    /// Build a registry over `dirs`, highest priority first. Each stem is
    /// read from the first layer that has it (plain `.json` before `.json.gz`
    /// *within* a layer, then the next layer) — a user overlay file replaces
    /// the bundled one of the same name in full; there is no merge. One FS
    /// watcher covers every layer that exists at construction; a layer that
    /// is created later is still probed on lookup but not watched (restart
    /// the daemon — `docs/spec-conversion-policy.md` §6.1 "사용자 overlay").
    pub fn at_dirs(dirs: &[PathBuf]) -> Self {
        let (registry, pending) = Self::unwatched(dirs, None);
        if let Some(watcher) = start_spec_watcher(dirs, pending) {
            let _ = registry._watcher.set(watcher);
        }
        registry
    }

    /// The daemon's registry over a resolved layer set. When the layers
    /// include a derived dir, a stem no layer has is asked for its own
    /// `--help` and written there (`crate::derived`); the dir is both
    /// the last read layer and the write target, so the write is read
    /// straight back. Read-only consumers (doctor, `spec list`) use
    /// [`at_dirs`](Self::at_dirs) and never derive.
    ///
    /// The watcher starts on its own thread: registering with a busy
    /// `fseventsd` takes up to seconds, and the daemon has no socket until
    /// this returns. Until then the mtime check in [`lookup`](Self::lookup)
    /// sees every edit.
    pub fn for_layers(layers: &crate::paths::SpecLayers) -> Self {
        let dirs = layers.dirs();
        let (registry, pending) = Self::unwatched(&dirs, layers.derived.clone());
        let slot = registry._watcher.clone();
        std::thread::spawn(move || {
            if let Some(watcher) = start_spec_watcher(&dirs, pending) {
                let _ = slot.set(watcher);
            }
        });
        registry
    }

    /// Split `dirs` into the [`LayerSet`] views: everything in order,
    /// minus the derive target for the hand-written probe set. Shared
    /// by construction and [`set_derivation`](Self::set_derivation) so
    /// the order invariant (derived last) holds in both.
    fn split_layers(dirs: &[PathBuf], derive_into: Option<PathBuf>) -> LayerSet {
        LayerSet {
            written_dirs: dirs
                .iter()
                .filter(|d| Some(*d) != derive_into.as_ref())
                .cloned()
                .collect(),
            dirs: dirs.to_vec(),
            derive_into,
        }
    }

    /// Snapshot the layer views. One read lock; a poisoned lock degrades
    /// to empty layers (fail-closed: no specs), matching the cache's
    /// poison policy. The vectors are tiny (≤3 entries) — cheaper than
    /// holding the guard across FS stats.
    fn layer_snapshot(&self) -> (Vec<PathBuf>, Vec<PathBuf>, Option<PathBuf>) {
        self.layers
            .read()
            .map(|l| {
                (
                    l.dirs.clone(),
                    l.written_dirs.clone(),
                    l.derive_into.clone(),
                )
            })
            .unwrap_or_default()
    }

    /// Just the layer dirs (the common hot-path read): one lock, one
    /// small clone — not the whole triple. See [`layer_snapshot`](Self::layer_snapshot).
    fn dirs_cloned(&self) -> Vec<PathBuf> {
        self.layers
            .read()
            .map(|l| l.dirs.clone())
            .unwrap_or_default()
    }

    /// Retarget derivation at runtime (nerv.toml `[derived]` hot-reload).
    /// The old target is dropped wherever it sits and the new one
    /// appended last, rebuilding the order invariant instead of assuming
    /// it; the gate flips with the target. Cached entries stay — serving
    /// previously derived files while off is intended (the gate covers
    /// the next derivation decision, not old files).
    pub fn set_derivation(&self, derived: Option<PathBuf>) {
        let gate = derived.is_some();
        if let Ok(mut layers) = self.layers.write() {
            let mut dirs: Vec<PathBuf> = layers
                .dirs
                .iter()
                .filter(|d| Some(*d) != layers.derive_into.as_ref())
                .cloned()
                .collect();
            if let Some(dir) = derived.clone() {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
            *layers = Self::split_layers(&dirs, derived);
            self.derive_gate.store(gate, Ordering::Relaxed);
        }
    }

    /// Whether derivation decisions currently run (the live switch behind
    /// [`set_derivation`](Self::set_derivation)).
    pub fn derivation_enabled(&self) -> bool {
        self.derive_gate.load(Ordering::Relaxed)
    }

    /// A registry over `dirs` and the queue its watcher is to fill.
    fn unwatched(dirs: &[PathBuf], derive_into: Option<PathBuf>) -> (Self, PendingStems) {
        let pending = PendingStems::default();
        let registry = Self {
            layers: std::sync::RwLock::new(Self::split_layers(dirs, derive_into.clone())),
            cache: Arc::new(RwLock::new(HashMap::new())),
            next_tick: Arc::new(AtomicU64::new(0)),
            inflight: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            pending_invalidations: Some(pending.clone()),
            _watcher: Arc::default(),
            derive_gate: Arc::new(AtomicBool::new(derive_into.is_some())),
            spliced: Arc::new(RwLock::new(None)),
        };
        (registry, pending)
    }

    /// Build a registry over `dirs` (see `at_dirs`) and eagerly scan every
    /// layer for parse errors. Useful for `nerv doctor` so problems show up
    /// without waiting for a user keystroke. Returns the registry + every
    /// error encountered; positive results are kept in the cache so
    /// subsequent lookups are O(1). Layers are walked in priority order and
    /// a stem already taken by a higher layer is skipped in lower ones —
    /// including its parse errors, since that file is shadowed and never
    /// read at runtime. A missing layer contributes nothing (no error).
    pub fn load_dirs(dirs: &[PathBuf]) -> (Self, Vec<SpecLoadError>) {
        let registry = Self::at_dirs(dirs);
        let mut errors = Vec::new();
        let mut seen_stems = std::collections::HashSet::new();
        let mut cache = registry.cache.write().expect("cache poisoned");
        for (path, stem) in spec_files(dirs) {
            if !seen_stems.insert(stem.clone()) {
                continue;
            }
            let meta = path.metadata().ok();
            match load_spec_file(&path) {
                Ok(spec) => {
                    // Key by file stem, exactly as `lookup` does: the
                    // stem is the binary name a keystroke asks for. A
                    // spec whose `name` differs (appwrite's is "index")
                    // would otherwise miss the cache, take the lazy path,
                    // and trip the count-cap evict over this full scan.
                    let tick = registry.next_tick();
                    cache.insert(
                        stem,
                        CacheEntry {
                            mtime: meta.as_ref().and_then(|m| m.modified().ok()),
                            spec: Some(Arc::new(spec)),
                            // On-disk length (compressed for .gz) — close
                            // enough for a path that never evicts anyway.
                            bytes: meta.as_ref().map(|m| m.len() as usize).unwrap_or(0),
                            tick: AtomicU64::new(tick),
                        },
                    );
                    // No evict here: load_dirs is the eager full scan
                    // (doctor, short-lived), not the bounded lazy cache.
                }
                Err(e) => errors.push(e),
            }
        }
        drop(cache);
        (registry, errors)
    }

    /// Resolve a spec by binary name, loading from disk on first hit
    /// or when the file's mtime has advanced past the cached value.
    /// Returns `None` if the spec doesn't exist or failed to parse.
    ///
    /// **Lock-poison policy**: every `cache.read()` / `cache.write()`
    /// in this module discards `PoisonError` via `.ok()` /
    /// `if let Ok(...)`. The fallback path is graceful degradation —
    /// on a poisoned cache, lookup bypasses the cache and re-reads
    /// from disk on every call (slower, but correct). A poison can
    /// only fire if a worker panics while holding the lock; that
    /// panic itself surfaces via the daemon's stderr already.
    pub fn lookup(&self, name: &str) -> Option<Arc<Spec>> {
        // Drain any FS-watcher invalidations queued since the last
        // lookup. Each drained stem evicts its cache entry so the
        // next read goes back to disk.
        self.drain_invalidations();
        // Fast path: cache hit + mtime unchanged. Bump the entry's LRU tick
        // (atomic → safe under the shared read lock) so an actively-used spec
        // never evicts. Poisoned read → skip → background load (no
        // incorrectness). The `disk_mtime` stat runs under the read lock;
        // reads are shared, so it doesn't serialise concurrent lookups.
        //
        // A stale entry (mtime advanced) keeps its old spec as `stale`, served
        // while a background reload runs: a spec file changes rarely, and one
        // keystroke of the previous spec beats blocking the prompt on a
        // re-parse.
        let mut stale: Option<Arc<Spec>> = None;
        if let Ok(cache) = self.cache.read() {
            if let Some(entry) = cache.get(name) {
                if entry.mtime == self.disk_mtime(name) {
                    entry.tick.store(self.next_tick(), Ordering::Relaxed);
                    return entry.spec.clone();
                }
                stale = entry.spec.clone();
            }
        }
        // Cold or stale key: parse off the keystroke path. A cold `aws` parse
        // is ~260ms (7.4MB) — done synchronously it froze the first `aws `
        // keystroke inside the bridge's 500ms budget. Instead spawn the parse
        // on a background thread and wait only SPEC_LOAD_SYNC_WAIT: the ~700
        // fast specs land on this keystroke, the two big ones (aws, gcloud)
        // fall through to `stale`/None and land on the next. The in-flight
        // claim stops rapid cold typing (`aws s3api …`) from spawning several
        // ~45MB parses at once. Registries without a dir (in-code specs via
        // `insert`) have nothing to load → miss is `None`; bail before the
        // in-flight claim so we never leave a slot claimed with no populator
        // to release it.
        // One snapshot for the whole miss path (checked non-empty
        // below): a concurrent `set_derivation` swaps whole generations,
        // never mixes them, and the gate below is read live so the
        // disable half of a toggle applies even to a spawn already queued.
        let (dirs, _written, derive_into) = self.layer_snapshot();
        if dirs.is_empty() {
            return None;
        }
        let claimed = self
            .inflight
            .lock()
            .map(|mut s| s.insert(name.to_string()))
            .unwrap_or(false);
        if !claimed {
            return stale;
        }
        let cache = Arc::clone(&self.cache);
        let next_tick = Arc::clone(&self.next_tick);
        let inflight = Arc::clone(&self.inflight);
        let derive_into = derive_into.filter(|_| self.derivation_enabled());
        let release_name = name.to_string();
        let load_name = name.to_string();
        spawn_populator_and_maybe_wait(
            stale,
            SPEC_LOAD_SYNC_WAIT,
            move || {
                if let Ok(mut s) = inflight.lock() {
                    s.remove(&release_name);
                }
            },
            move || {
                let (mtime, spec, bytes) =
                    Self::load_or_derive(&dirs, derive_into.as_deref(), &load_name);
                if let Ok(mut cache) = cache.write() {
                    let tick = next_tick.fetch_add(1, Ordering::Relaxed);
                    cache.insert(
                        load_name.clone(),
                        CacheEntry {
                            mtime,
                            spec: spec.clone(),
                            bytes,
                            tick: AtomicU64::new(tick),
                        },
                    );
                    Self::evict_spec_overflow(&mut cache);
                }
                spec
            },
        )
    }

    /// Load one external subtree of `stem` — the payload behind a stub
    /// that `build-specs` moved to `<stem>/<sub>.json[.gz]`.
    ///
    /// Goes through [`lookup`](Self::lookup) with a path-shaped key, so
    /// the subtree gets the same cache, mtime check, LRU tick, byte
    /// budget and in-flight dedup as any other spec, and the composite
    /// key resolves to the nested file without a second resolver.
    ///
    /// The name is checked because the stub it comes from is data: a
    /// spec dropped into the overlay dir could name a subcommand
    /// `../../../etc/passwd`, and a stem-shaped key is the only thing
    /// `resolve_spec_file` is allowed to join onto a layer dir.
    pub fn lookup_external(&self, stem: &str, sub: &str) -> Option<Arc<Spec>> {
        if !is_plain_stem(stem) || !is_plain_stem(sub) {
            return None;
        }
        self.lookup(&format!("{stem}/{sub}"))
    }

    /// Return `root` with the external subtree this command line
    /// descends into spliced back in, or `root` itself when the line
    /// needs none.
    ///
    /// The result is structurally what the unsplit spec was, so nothing
    /// below this point — the parser, the walk, the emitters — can tell
    /// that the file was ever split.
    ///
    /// `words` are the tokens after the command word. The first one that
    /// names an external stub wins, rather than only `words[0]`: an
    /// option can sit in front of the subcommand (`aws --region x iam`),
    /// and a stub name matching some option's *value* costs one file
    /// read of a spec that then goes unused.
    pub fn with_external<'a>(
        &self,
        binary: &str,
        root: Arc<Spec>,
        words: impl Iterator<Item = &'a str>,
    ) -> Arc<Spec> {
        if !root.subcommands.iter().any(|s| s.external) {
            return root;
        }
        let Some(idx) = words
            .filter_map(|w| {
                root.subcommands
                    .iter()
                    .position(|s| s.external && (s.name == w || s.aliases.iter().any(|a| a == w)))
            })
            .next()
        else {
            return root;
        };
        let Some(subtree) = self.lookup_external(binary, &root.subcommands[idx].name) else {
            // Still parsing, or the file is gone. The stub completes as
            // an empty subcommand for this keystroke and the next one
            // gets the payload — the same deal every cold spec gets.
            return root;
        };
        if let Ok(memo) = self.spliced.read() {
            if let Some(m) = memo.as_ref() {
                if Arc::ptr_eq(&m.root, &root) && Arc::ptr_eq(&m.subtree, &subtree) {
                    return Arc::clone(&m.spliced);
                }
            }
        }
        // Cloning the root copies the stubs and the subcommands small
        // enough to have stayed inline (`aws`: 0.39 MB), and cloning the
        // subtree copies the payload (up to 6.85 MB). Both are far too
        // slow to redo per keystroke, which is what the memo is for.
        let mut whole = (*root).clone();
        whole.subcommands[idx] = (*subtree).clone();
        let spliced = Arc::new(whole);
        if let Ok(mut memo) = self.spliced.write() {
            *memo = Some(SplicedRoot {
                root,
                subtree,
                spliced: Arc::clone(&spliced),
            });
        }
        spliced
    }

    /// Whether a background load (parse, or `--help` derivation) for
    /// `name` is still running. A `lookup` that returned `None` while
    /// this is true is not a settled miss — the answer lands on a later
    /// keystroke — so the daemon's miss tally leaves it alone.
    pub fn is_loading(&self, name: &str) -> bool {
        self.inflight
            .lock()
            .map(|s| s.contains(name))
            .unwrap_or(false)
    }

    /// Next monotonic tick for LRU stamping.
    fn next_tick(&self) -> u64 {
        self.next_tick.fetch_add(1, Ordering::Relaxed)
    }

    /// Drop least-recently-used *positive* entries until both bounds hold:
    /// at most [`SPEC_CACHE_CAP`] entries AND at most
    /// [`SPEC_CACHE_BYTE_BUDGET`] summed source bytes. Negative entries
    /// (byte-free) never count or evict. The just-inserted entry holds the
    /// highest tick, so it is never the victim — the in-flight completion
    /// keeps its spec even when it alone busts the byte budget.
    fn evict_spec_overflow(cache: &mut HashMap<String, CacheEntry>) {
        loop {
            let positive = cache.values().filter(|e| e.spec.is_some()).count();
            let bytes: usize = cache
                .values()
                .filter(|e| e.spec.is_some())
                .map(|e| e.bytes)
                .sum();
            if positive <= SPEC_CACHE_CAP && bytes <= SPEC_CACHE_BYTE_BUDGET {
                break;
            }
            if positive <= 1 {
                break;
            }
            let victim = cache
                .iter()
                .filter(|(_, e)| e.spec.is_some())
                .min_by_key(|(_, e)| e.tick.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    cache.remove(&k);
                }
                None => break,
            }
        }
    }

    /// stat() the file backing `name` (plain or .gz form) and return
    /// its mtime. `None` if the file doesn't exist or stat fails.
    fn disk_mtime(&self, name: &str) -> Option<std::time::SystemTime> {
        Self::resolve_spec_file(&self.dirs_cloned(), name)
            .and_then(|(_, meta)| meta.modified().ok())
    }

    /// True when a layer above the derived one — overlay or bundled — has
    /// a file for `name`, parsed yet or not — a file that fails to parse
    /// still counts, so its command never falls back to the shell. Costs
    /// up to two extra `metadata()` calls per written layer on every
    /// keystroke past the command word. An in-code registry (no layers)
    /// counts what it holds as written.
    pub fn has_written_spec(&self, name: &str) -> bool {
        let (dirs, written, _) = self.layer_snapshot();
        if dirs.is_empty() {
            return self.cache.read().is_ok_and(|c| c.contains_key(name));
        }
        Self::resolve_spec_file(&written, name).is_some()
    }

    /// First on-disk file backing `name` across the layers, with the stat
    /// that found it: plain `.json` before `.json.gz` within a layer, higher
    /// layer before lower. This single probe order is what makes
    /// `disk_mtime` and the loader agree on *which* file a stem means. One
    /// `metadata()` per candidate — this runs on the keystroke fast path.
    fn resolve_spec_file(dirs: &[PathBuf], name: &str) -> Option<(PathBuf, fs::Metadata)> {
        // The key comes from the typed command word (or a `{stem}/{sub}`
        // composite), so a segment carrying a separator or a dot-segment
        // would join outside the layer dir. Every segment must be a bare
        // stem — composites stay legal because both sides are plain.
        if !name.split('/').all(is_plain_stem) {
            return None;
        }
        dirs.iter().find_map(|dir| {
            [
                dir.join(format!("{name}.json")),
                dir.join(format!("{name}.json.gz")),
            ]
            .into_iter()
            .find_map(|p| {
                let meta = p.symlink_metadata().ok()?;
                // A symlink inside the layer pointing out must not serve
                // outside bytes — fall through to the next layer. Plain
                // files in plain directories cannot leave it, and only a
                // link pays for the two `realpath`s that tell: done for
                // every file they were 40% of a keystroke's CPU.
                let linked = meta.is_symlink()
                    || p.ancestors()
                        .skip(1)
                        .take_while(|a| *a != dir.as_path())
                        .any(|a| a.symlink_metadata().map_or(true, |m| m.is_symlink()));
                if !linked {
                    return Some((p, meta));
                }
                let inside = fs::canonicalize(&p)
                    .ok()?
                    .starts_with(fs::canonicalize(dir).ok()?);
                let meta = inside.then(|| p.metadata().ok())??;
                Some((p, meta))
            })
        })
    }

    /// Load `name` from the layers; if no layer has it and derivation
    /// is on, ask the command for its own `--help`, write the result
    /// into the derived layer, and load that.
    ///
    /// This runs on the background populator thread, never on the
    /// keystroke path: a cold `--help` costs up to
    /// `derived::HELP_TIMEOUT`, far past the widget's budget. The
    /// keystroke that triggers it gets an empty result and the next one
    /// gets the spec — the same deal the big bundled specs already
    /// make.
    fn load_or_derive(
        dirs: &[PathBuf],
        derive_into: Option<&Path>,
        name: &str,
    ) -> (Option<std::time::SystemTime>, Option<Arc<Spec>>, usize) {
        // `<stem>/<sub>` is an external subtree, not a command: there is
        // nothing to run `--help` on, and spawning `aws/iam` would be
        // absurd even if there were.
        let derive_into = derive_into.filter(|_| is_plain_stem(name));
        if let Some(hit) = Self::resolve_spec_file(dirs, name) {
            // A file that exists but fails to parse is a negative entry
            // for its stem, not an invitation to overwrite it with a
            // derived guess — `load_at` returns `None` for it.
            return Self::load_at(hit);
        }
        let derived = derive_into.and_then(|dir| crate::derived::derive(name, dir));
        if derived.is_none() {
            return (None, None, 0);
        }
        Self::load_spec_from_dirs(dirs, name)
    }

    fn load_spec_from_dirs(
        dirs: &[PathBuf],
        name: &str,
    ) -> (Option<std::time::SystemTime>, Option<Arc<Spec>>, usize) {
        match Self::resolve_spec_file(dirs, name) {
            Some(hit) => Self::load_at(hit),
            None => (None, None, 0),
        }
    }

    /// Parse the file `resolve_spec_file` found. A parse failure is a
    /// negative entry for the stem — it shadows any lower layer, so a
    /// broken overlay file silences that one command rather than
    /// falling through to the bundled spec.
    fn load_at(
        (path, meta): (PathBuf, fs::Metadata),
    ) -> (Option<std::time::SystemTime>, Option<Arc<Spec>>, usize) {
        let mtime = meta.modified().ok();
        let (spec, bytes) = match crate::spec_loader::load_spec_file_with_size(&path) {
            Ok((spec, bytes)) => (Some(Arc::new(spec)), bytes),
            Err(_) => (None, 0),
        };
        (mtime, spec, bytes)
    }

    /// Move every queued FS-watcher invalidation into the cache:
    /// each stem maps to a cache entry that gets dropped, so the
    /// next `lookup(stem)` re-reads the spec file. No-op when no
    /// watcher is active.
    fn drain_invalidations(&self) {
        let Some(pending) = self.pending_invalidations.as_ref() else {
            return;
        };
        let Ok(mut pending) = pending.lock() else {
            return;
        };
        if pending.is_empty() {
            return;
        }
        let names: Vec<String> = pending.drain().collect();
        drop(pending);
        if let Ok(mut cache) = self.cache.write() {
            for name in &names {
                cache.remove(name);
            }
        }
    }

    /// Insert a spec into the cache directly. Used by tests that
    /// build Specs in code and by future hot-reload paths. The
    /// inserted entry has no mtime — so `lookup` will re-stat and
    /// potentially evict it if the dir is configured AND a file with
    /// the same name exists on disk.
    pub fn insert(&self, spec: Spec) {
        let key = spec.name.clone();
        if let Ok(mut cache) = self.cache.write() {
            let tick = self.next_tick();
            cache.insert(
                key,
                CacheEntry {
                    mtime: None,
                    spec: Some(Arc::new(spec)),
                    // Hand-built specs (tests, code) have no source file;
                    // they don't count toward the byte budget.
                    bytes: 0,
                    tick: AtomicU64::new(tick),
                },
            );
            Self::evict_spec_overflow(&mut cache);
        }
    }

    /// Count of positive cache entries. Does not include negative hits
    /// or specs that have not been looked up yet (lazy).
    pub fn len(&self) -> usize {
        self.cache
            .read()
            .map(|c| {
                c.iter()
                    .filter(|(k, v)| v.spec.is_some() && is_plain_stem(k))
                    .count()
            })
            .unwrap_or(0)
    }

    /// `true` when no positive specs are cached. Lazy registries
    /// can report empty until first lookup — use `dir_listing` to
    /// see what is actually available on disk.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The spec layers this registry reads, highest priority first.
    /// Callers that cache a derived view of the layer contents (the
    /// daemon's command-name list) stat these to know when to rebuild.
    pub fn layer_dirs(&self) -> Vec<PathBuf> {
        self.dirs_cloned()
    }

    /// Command names currently in the in-memory positive cache. Does not
    /// reflect disk contents — see [`Self::dir_listing`] for that.
    ///
    /// External subtrees (`<stem>/<sub>` keys) are not command names and
    /// are left out: they would show up as commands in `spec list` and,
    /// through `CommandNames`, as completions of the first token —
    /// `nerv _complete "ia"` would offer `iam`, which is no program.
    pub fn cached_names(&self) -> Vec<String> {
        self.cache
            .read()
            .map(|c| {
                c.iter()
                    .filter(|(k, v)| v.spec.is_some() && is_plain_stem(k))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Walk every spec layer and return the union of file-stem names of
    /// all `*.json` / `*.json.gz` present, sorted, one entry per stem no
    /// matter how many layers or forms carry it. Used by `nerv spec list`
    /// so the table reflects what's installed even before any lookup;
    /// which layer actually serves a stem is `stems_served_from`.
    pub fn dir_listing(&self) -> Vec<String> {
        if self.dirs_cloned().is_empty() {
            return self.cached_names();
        }
        self.listing_by_origin().into_keys().collect()
    }

    /// Stems whose backing file lives in `layer` *and* is the one the
    /// registry would read (not shadowed by a higher layer). One layer's
    /// view of [`stems_by_origin`](Self::stems_by_origin); a caller that
    /// wants several layers should take that map once instead.
    pub fn stems_served_from(&self, layer: &Path) -> Vec<String> {
        self.listing_by_origin()
            .into_iter()
            .filter(|(_, origin)| origin == layer)
            .map(|(stem, _)| stem)
            .collect()
    }

    /// Every installed stem → the layer that serves it, in one pass over
    /// the layers. `spec list` and doctor mark overlay and derived rows
    /// from this single map rather than scanning per layer.
    pub fn stems_by_origin(&self) -> std::collections::BTreeMap<String, PathBuf> {
        self.listing_by_origin()
    }

    /// One `read_dir` pass per layer, in priority order: stem → the layer
    /// that serves it (first layer listing the stem wins, matching the
    /// probe order of `resolve_spec_file`). Sorted by stem.
    fn listing_by_origin(&self) -> std::collections::BTreeMap<String, PathBuf> {
        let mut origin = std::collections::BTreeMap::new();
        // Borrowed from the lock: the listing holds owned paths, so the
        // generation is pinned for the walk. A concurrent swap waits.
        let Ok(layers) = self.layers.read() else {
            return origin;
        };
        for dir in &layers.dirs {
            for (_, stem) in spec_files(std::slice::from_ref(dir)) {
                origin.entry(stem).or_insert_with(|| dir.clone());
            }
        }
        origin
    }
}

/// Is `name` a bare stem — something that can be joined onto a layer dir
/// as one path component?
///
/// Guards the composite `<stem>/<sub>` key: everything else in the
/// registry treats a key as a file name, so a key carrying a separator
/// or a dot-segment would escape the spec dirs.
fn is_plain_stem(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\'])
        && !name.contains('\0')
}

/// Every spec file (`<stem>.json` / `<stem>.json.gz`) under `dirs`, in dir
/// order, as `(path, stem)`. A dir that can't be read yields nothing — a
/// missing overlay layer is normal, not an error.
fn spec_files(dirs: &[PathBuf]) -> impl Iterator<Item = (PathBuf, String)> + '_ {
    dirs.iter().flat_map(|dir| {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                spec_stem_from_path(&path).map(|stem| (path, stem))
            })
    })
}

/// Spawn one filesystem watcher over every layer in `dirs` and forward
/// changed-file events into `pending` as spec stems (a stem is layer-
/// agnostic: the drained lookup re-resolves which file wins). Returns
/// `None` when the watcher fails to start or no layer could be watched
/// (the registry stays correct via mtime polling so this is a soft
/// failure); a layer that doesn't exist yet is skipped, not fatal.
fn start_spec_watcher(dirs: &[PathBuf], pending: PendingStems) -> Option<SpecWatcher> {
    use notify::{EventKind, RecursiveMode, Watcher};

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(event) = res else {
            return;
        };
        // Only Create / Modify / Remove signal an actual cache
        // invalidation. Access / Metadata events would needlessly
        // drop entries (e.g. when `nerv doctor` stat's the file).
        if !matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
        ) {
            return;
        }
        let Ok(mut q) = pending.lock() else {
            return;
        };
        for path in &event.paths {
            if let Some(stem) = spec_stem_from_path(path) {
                q.insert(stem);
            }
        }
    })
    .ok()?;
    // NonRecursive: every spec layer is a flat directory.
    let watched = dirs
        .iter()
        .filter(|dir| watcher.watch(dir, RecursiveMode::NonRecursive).is_ok())
        .count();
    if watched == 0 {
        return None;
    }
    Some(Box::new(watcher))
}

/// Pull the spec stem out of a watched path, accepting both `<name>.json`
/// and `<name>.json.gz`. Returns `None` for paths that don't look like
/// spec files (rejects e.g. swap files, tmp files).
fn spec_stem_from_path(path: &Path) -> Option<String> {
    let name = path.file_name().and_then(|n| n.to_str())?;
    if let Some(stem) = name.strip_suffix(".json.gz") {
        return Some(stem.to_string());
    }
    if let Some(stem) = name.strip_suffix(".json") {
        return Some(stem.to_string());
    }
    None
}

/// Leading text of the `CompleteResult::reason` emitted when no layer
/// has a spec for the typed command. One owner for the string so the
/// daemon's miss tally ([`crate::misses`]) reads back exactly what the
/// engine wrote — see [`no_spec_binary`].
pub const NO_SPEC_REASON_PREFIX: &str = "no spec for ";

/// Leading text of the `CompleteResult::reason` emitted when the spec
/// for the typed command is still loading in the background — a
/// written spec parsing, or a `--help` derivation. One owner like
/// [`NO_SPEC_REASON_PREFIX`], deliberately NOT that prefix, so the
/// daemon's miss tally ([`no_spec_binary`]) never matches it: the cold
/// first keystroke is not a miss, and the widget can tell "loading,
/// rows land on the next key" apart from settled silence.
pub const LOADING_REASON_PREFIX: &str = "loading:";

/// Recover the loading kind (`spec` | `derived` | `generator`) from a
/// `loading:…` reason. `None` for every other reason. `generator` has
/// no producer yet — async generator paths will report it; the tally
/// and the widget already treat every `loading:*` alike.
pub fn loading_kind(reason: &str) -> Option<&str> {
    reason.strip_prefix(LOADING_REASON_PREFIX)
}

/// Icon on rows recalled from shell history (engine `History` template
/// and the daemon's history rows). `!` is the shell's own history
/// character (`!!`, `!git`); a row without one leaves a hole in the
/// popup's icon column next to spec rows that carry `$`.
pub const HISTORY_ICON: &str = "!";

/// Icon on directory rows read from the filesystem ([`filepaths_at`]).
/// The daemon groups rows by it: a row that carries it is a folder that
/// exists where the listing was read, without asking the disk again.
pub const FOLDER_ICON: &str = "📁";

/// Recover the command name from a "no spec for …" reason. `None` for
/// every other reason (empty input, quoted string, schema mismatch).
pub fn no_spec_binary(reason: &str) -> Option<&str> {
    reason.strip_prefix(NO_SPEC_REASON_PREFIX)
}

/// Shortest prefix that may pull in PATH executables. One character
/// would list hundreds of binaries with nothing to distinguish them;
/// the spec-stem source has no such floor because it is ~700 names.
const CMD_NAME_MIN_PATH_PREFIX: usize = 2;

/// Whether `prefix` may draw on the PATH source at all. One owner, so
/// the row list and the exact-name guard can never disagree about which
/// names exist.
fn path_prefix_allowed(prefix: &str) -> bool {
    prefix.chars().count() >= CMD_NAME_MIN_PATH_PREFIX
}

/// The command names offerable while the *first* token is still being
/// typed, in the order they should appear: names the user has accepted
/// before, then installed spec stems, then the rest of PATH.
///
/// Held by the daemon and handed to [`complete_in`] per request. It is
/// a plain name list on purpose: resolving a spec here would make every
/// partial (`ze`, `zep`) a cold miss — a parse, and with derivation on a
/// `--help` spawn for any prefix that happens to be a real binary.
#[derive(Debug, Clone, Default)]
pub struct CommandNames {
    frecent: Vec<String>,
    /// Shared, not owned: the daemon rebuilds this value on every
    /// first-token keystroke, and these two lists are ~700 and ~3,700
    /// entries. Copying them per keystroke is thousands of allocations
    /// for a list that changed only when a directory did.
    stems: Arc<Vec<String>>,
    path: Arc<Vec<String>>,
    /// Shell function·alias names registered by zsh sessions. Shared
    /// like the other two: the daemon swaps an `Arc` in place, and a
    /// first-token keystroke must not clone a few thousand names.
    shell: Arc<Vec<String>>,
    /// First words of commands that ran before. Not a source of names —
    /// a line in the history may name a tool long gone — but the reason a
    /// `PATH` name is offered from its first letter (`t` → `tig`), where
    /// [`path_prefix_allowed`] keeps the other few thousand out.
    ran: std::collections::HashSet<String>,
    /// The `PATH` list is not the current one: no scan has finished, or
    /// a directory changed since. A word missing from it may still be a
    /// real command, so nothing is called a typo until the scan lands.
    path_pending: bool,
}

impl CommandNames {
    /// Build from the three owned sources; the shell-name source stays
    /// empty (only the daemon fills it, via `from_shared`).
    pub fn from_parts(frecent: Vec<String>, stems: Vec<String>, path: Vec<String>) -> Self {
        Self::from_shared(frecent, Arc::new(stems), Arc::new(path), Arc::default())
    }

    /// Same, with the cached lists handed in by reference count —
    /// what a caller that rebuilds this per keystroke should use.
    pub fn from_shared(
        frecent: Vec<String>,
        stems: Arc<Vec<String>>,
        path: Arc<Vec<String>>,
        shell: Arc<Vec<String>>,
    ) -> Self {
        Self {
            frecent,
            stems,
            path,
            shell,
            ran: Default::default(),
            path_pending: false,
        }
    }

    /// Add the command words the history knows (see the field).
    pub fn with_ran(mut self, ran: std::collections::HashSet<String>) -> Self {
        self.ran = ran;
        self
    }

    /// Mark the `PATH` list as stale or not yet read (see the field).
    pub fn with_path_pending(mut self, pending: bool) -> Self {
        self.path_pending = pending;
        self
    }

    /// True when `name` is a command we know — the signal that the user
    /// has finished typing a name rather than started one.
    ///
    /// PATH is consulted only once the prefix is long enough to draw
    /// rows from it. Otherwise a one-letter binary (`/usr/bin/w` is
    /// real) would silence the popup for `w`, taking the `watch` and
    /// `which` spec rows with it.
    pub fn is_complete_name(&self, name: &str) -> bool {
        self.frecent.iter().any(|c| c == name)
            || self.stems.iter().any(|c| c == name)
            || (path_prefix_allowed(name) && self.path.iter().any(|c| c == name))
            || self.shell.iter().any(|c| c == name)
    }
}

/// Split a `PATH` value into directories, in order.
///
/// Empty entries mean "the current directory" in POSIX; they are
/// dropped, because offering whatever happens to be executable in the
/// cwd as a command name is a surprise, not a help. Entries that do not
/// exist are *kept*: a daemon runs for days, and a directory created
/// after it started (`~/.local/bin`, a fresh toolchain shim dir) would
/// otherwise stay invisible for the daemon's lifetime. Reading one is
/// already a no-op, and its appearance moves the stamp like any other
/// change.
pub fn path_dirs(path_var: &str) -> Vec<PathBuf> {
    path_var
        .split(':')
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// True when `name` can be typed at a prompt as-is. A row is inserted
/// verbatim, so an executable whose file name needs shell quoting —
/// `zsh (qterm)`, seen on a real `PATH` — would leave a broken line
/// behind. The allowed punctuation is what real command names use
/// (`git-cliff`, `python3.12`, `c++`, `zsh-5.9`). `=` is not among it:
/// a file called `FOO=bar` reads as an assignment, not a command.
fn is_typeable_command_name(name: &str) -> bool {
    let mut chars = name.chars();
    // A leading `-` or `:` would be read as a flag, not a command, once
    // the row is inserted — the punctuation below is only safe inside.
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphanumeric() || first == '_' || first == '.')
        && chars.all(|c| c.is_alphanumeric() || "_-.+@:,".contains(c))
}

/// Names of the executable files in `dirs`, sorted and deduplicated —
/// the command names a shell would find on `PATH`.
///
/// Symlinks are followed (most of a Homebrew `bin` is symlinks), and an
/// unreadable directory yields nothing: a stale `PATH` entry is normal,
/// not an error. This walks thousands of files, so callers keep it off
/// the keystroke path.
pub fn executables_in(dirs: &[PathBuf]) -> Vec<String> {
    use std::os::unix::fs::PermissionsExt;

    let mut seen = std::collections::HashSet::new();
    let mut names = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if seen.contains(&name) || !is_typeable_command_name(&name) {
                continue;
            }
            // `fs::metadata` (not `DirEntry::metadata`) so a symlink is
            // judged by its target.
            let Ok(meta) = fs::metadata(entry.path()) else {
                continue;
            };
            if meta.is_dir() || meta.permissions().mode() & 0o111 == 0 {
                continue;
            }
            seen.insert(name.clone());
            names.push(name);
        }
    }
    names.sort();
    names
}

/// Rows for the first token of the line. Pure: no filesystem, no spec
/// parsing — everything comes from `names`.
///
/// Returns nothing for an exact known name. The popup preselects the
/// first row for a partial token (CLAUDE.md §4), so keeping `gitk` on
/// screen after a complete `git` would make Enter insert the wrong
/// command.
pub fn complete_command_name(prefix: &str, names: &CommandNames) -> Vec<Suggestion> {
    if prefix.is_empty() || names.is_complete_name(prefix) {
        return vec![];
    }
    let with_path = path_prefix_allowed(prefix);
    let ran_on_path: Vec<String> = if with_path || names.ran.is_empty() {
        vec![]
    } else {
        let on_path = names.path.iter();
        on_path
            .filter(|n| n.starts_with(prefix) && names.ran.contains(n.as_str()))
            .cloned()
            .collect()
    };
    let sources = [
        (names.frecent.as_slice(), "recent"),
        (names.stems.as_slice(), "spec"),
        (
            if with_path {
                names.path.as_slice()
            } else {
                &[]
            },
            "bin",
        ),
        (ran_on_path.as_slice(), "bin"),
        // Shell names (alias·builtin·reserved word·function), the
        // session-local fourth source (plan slice 02). The widget
        // rewrites the generic label per kind — alias rows show the
        // expansion, builtins and reserved words say so.
        (names.shell.as_slice(), "shell function"),
    ];

    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::new();
    for (list, description) in sources {
        for name in list {
            if !name.starts_with(prefix) || !seen.insert(name.as_str()) {
                continue;
            }
            items.push(command_name_suggestion(name, description));
        }
    }
    if items.is_empty() {
        if let Some(name) = did_you_mean(prefix, names) {
            items.push(command_name_suggestion(name, "did you mean"));
        }
    }
    items
}

/// The name `input` most likely meant, when it matches nothing as a
/// prefix. `None` whenever nothing is close enough — a wrong guess is
/// worse than no row, because the popup preselects it.
///
/// Candidates are spec stems and previously accepted names only. PATH
/// holds thousands of names, so there is always *something* one edit
/// away there; drawing from it would turn every miss into a confident
/// wrong answer. Ties go to the earlier source, i.e. what the user has
/// actually run.
///
/// PATH still decides whether a correction is offered *at all*, through
/// the caller's exact-name check: a real binary is a complete name, not
/// a typo. While the daemon's first PATH scan is still running that
/// source is empty, so for that one window a real binary one edit from
/// a stem (`pnpm` against `npm`) can draw a correction it would not
/// draw a moment later.
/// Best damerau match within `budget` over `candidates` (first wins
/// ties). Shared by command-word and subcommand correction so the two
/// typo-selection loops cannot drift apart.
fn best_within_budget<'a>(
    input: &[char],
    budget: usize,
    candidates: impl Iterator<Item = &'a str>,
) -> Option<(usize, &'a str)> {
    let mut best: Option<(usize, &'a str)> = None;
    for name in candidates {
        let Some(distance) = damerau_levenshtein_within(input, name, budget) else {
            continue;
        };
        if best.is_none_or(|(b, _)| distance < b) {
            best = Some((distance, name));
        }
    }
    best
}

pub fn did_you_mean<'a>(input: &str, names: &'a CommandNames) -> Option<&'a str> {
    if names.path_pending {
        return None;
    }
    if input.chars().count() == 2 {
        return dropped_last_letter(input, &names.frecent);
    }
    let input: Vec<char> = input.chars().collect();
    let budget = typo_distance_budget(input.len())?;
    best_within_budget(
        &input,
        budget,
        names
            .frecent
            .iter()
            .chain(names.stems.iter())
            .map(|s| s.as_str()),
    )
    .map(|(_, name)| name)
}

/// Two-letter correction: the unique run name that is `input` plus one
/// trailing letter (`gi` → `git`). Contract = error-states §3.6.3.
fn dropped_last_letter<'a>(input: &str, frecent: &'a [String]) -> Option<&'a str> {
    let mut hits = frecent.iter().map(String::as_str).filter(|name| {
        name.strip_prefix(input)
            .is_some_and(|rest| rest.chars().count() == 1)
    });
    let first = hits.next()?;
    hits.next().is_none().then_some(first)
}

/// How many edits may separate a typo from the name it meant. The
/// tally's real typos are one edit at four to five characters
/// (`zpeh`, `yanr`, `gitp`); longer words earn a second because there
/// is more room to slip and far less chance of a coincidental match.
/// Below three characters every name is a near neighbour, so no edit
/// budget applies — command words get only [`dropped_last_letter`].
fn typo_distance_budget(len: usize) -> Option<usize> {
    match len {
        0..=2 => None,
        3..=5 => Some(1),
        _ => Some(2),
    }
}

/// Damerau-Levenshtein distance (optimal string alignment) between `a`
/// and `b`, or `None` once it is known to exceed `budget`.
///
/// Transpositions count as one edit, not two: swapped adjacent letters
/// are the dominant shape in the miss tally (`yanr` for `yarn`, `pmpm`
/// for `pnpm`), and plain Levenshtein would rate them as far off as two
/// unrelated substitutions.
fn damerau_levenshtein_within(a: &[char], b: &str, budget: usize) -> Option<usize> {
    // A length gap alone already costs that many edits. Counted before
    // allocating, because this runs against every known name and most
    // of them are rejected right here.
    if a.len().abs_diff(b.chars().count()) > budget {
        return None;
    }
    let b: Vec<char> = b.chars().collect();
    // Three rows rotate through these buffers; `prev2` holds row i-2,
    // which the transposition case reads. Sized up front so the
    // rotation below never hands out a short buffer.
    let mut prev2: Vec<usize> = vec![0; b.len() + 1];
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur: Vec<usize> = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        let mut row_best = cur[0];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                cur[j] = cur[j].min(prev2[j - 2] + 1);
            }
            row_best = row_best.min(cur[j]);
        }
        // Every later row can only grow, so a whole row over budget
        // settles it.
        if row_best > budget {
            return None;
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut cur);
    }
    let distance = prev[b.len()];
    (distance <= budget).then_some(distance)
}

/// One popup row for a command name. `source_ranked` because the order
/// above is already the ranking: the daemon's `rank_by_frecency` keys on
/// the line's first word, which here is the half-typed prefix itself.
fn command_name_suggestion(name: &str, description: &str) -> Suggestion {
    Suggestion {
        insertion: name.to_string(),
        display: name.to_string(),
        description: Some(description.to_string()),
        kind: SuggestionKind::Subcommand,
        priority: None,
        icon: None,
        source_ranked: true,
        replace: None,
    }
}

/// The correction for a finished command word that names nothing we
/// know (`zpeh li`). A real binary without a spec is a complete name,
/// not a typo, so it gets nothing and stays a miss. Neither is a path
/// (`./instal`): the user picked that file, and a bare name is not it.
fn command_word_correction(
    word: &str,
    names: &CommandNames,
    span: impl FnOnce() -> ReplaceSpan,
) -> Option<Suggestion> {
    if word.contains('/') || names.is_complete_name(word) {
        return None;
    }
    let name = did_you_mean(word, names)?;
    Some(Suggestion {
        replace: Some(span()),
        ..command_name_suggestion(name, "did you mean")
    })
}

/// One correction row for a mistyped subcommand or option token that
/// matched nothing (`git chekout` → `checkout`). Empty results only —
/// a prefix hit never draws a row (the existing philosophy: recall
/// beats guessing). The span covers the mistyped token so accepting
/// swaps it in place. Shaped like [`command_word_correction`].
fn subcommand_correction(
    node: &Subcommand,
    context: &CursorContext,
    prefix: &str,
    full_line: &str,
    base: usize,
    cursor: usize,
    tokens: &[Annotation],
) -> Option<Suggestion> {
    if prefix.is_empty() || prefix.contains('/') {
        return None;
    }
    // Arg values and exhausted positions are open-ended: nothing sane
    // to correct against (static enums aside — out of scope).
    if !matches!(
        context,
        CursorContext::Subcommand | CursorContext::OptionName
    ) {
        return None;
    }
    // The token decides the pool, not the node: a `--…` token corrects
    // against option names even when the node also has subcommands
    // (which is why the context alone would look in the wrong place).
    let dashed = prefix.starts_with('-');
    let mut candidates: Vec<(&str, SuggestionKind)> = vec![];
    if dashed {
        for o in &node.options {
            candidates.extend(o.names.iter().map(|n| (n.as_str(), SuggestionKind::Flag)));
        }
    } else {
        for s in &node.subcommands {
            candidates.push((s.name.as_str(), SuggestionKind::Subcommand));
            candidates.extend(
                s.aliases
                    .iter()
                    .map(|a| (a.as_str(), SuggestionKind::Subcommand)),
            );
        }
    }
    if candidates.is_empty() {
        return None;
    }
    let budget = typo_distance_budget(prefix.chars().count())?;
    let input: Vec<char> = prefix.chars().collect();
    let (_, name) = best_within_budget(&input, budget, candidates.iter().map(|(n, _)| *n))?;
    // An exact token (case-insensitively, like the no-op drop) is
    // complete, not a typo — never correct to itself or its case
    // variant.
    if name.eq_ignore_ascii_case(prefix) {
        return None;
    }
    let kind = candidates
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, k)| *k)
        .unwrap_or(SuggestionKind::Subcommand);
    // Byte span of the token under the cursor for in-place replacement.
    // Token spans are segment-relative, like the command-word path:
    // add both offsets or compound lines (`a && git chekout`) replace
    // the wrong range.
    let tok = tokens.iter().rev().find(|t| t.span.end == cursor)?;
    let start = base + tok.span.start;
    Some(Suggestion {
        insertion: name.to_string(),
        display: name.to_string(),
        description: Some("did you mean".into()),
        kind,
        priority: None,
        icon: None,
        source_ranked: true,
        replace: Some(char_span(
            full_line,
            start..start + (tok.span.end - tok.span.start),
        )),
    })
}

/// `bytes` of `line` as a character range.
fn char_span(line: &str, bytes: std::ops::Range<usize>) -> ReplaceSpan {
    let start = line[..bytes.start].chars().count();
    let end = start + line[bytes].chars().count();
    ReplaceSpan {
        start: start as u32,
        end: end as u32,
    }
}

/// Pipeline result: completion candidates at the cursor.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompleteResult {
    /// Ranked candidate list (prefix-filtered).
    pub items: Vec<Suggestion>,
    /// Optional reason when items is empty (debug aid).
    pub reason: Option<String>,
    /// The token under the cursor already names one of the candidates
    /// (`pnpm dev` with a `dev` script). The rows left are only longer
    /// names that extend it, so the widget should not preselect one:
    /// Enter means "run what I typed".
    pub token_complete: bool,
    /// No hand-written spec covers the command: it came from `--help`
    /// (the derived layer) or there is none. The ZLE widget may then ask
    /// the shell's own completion instead (docs/spec-conversion-policy.md
    /// §6.4). Decided by where the file lives, never by empty rows.
    pub unspecced: bool,
    /// The spec says the word at the cursor is a path ([`arg_takes_paths`]).
    /// The daemon then holds a history word to the same standard as the
    /// rows listed from disk: it has to exist.
    pub path_arg: bool,
}

/// Run the full pipeline against `line` + `cursor` byte offset.
/// Default match mode = prefix (the v1.0 contract).
pub fn complete(line: &str, cursor: usize, registry: &SpecRegistry) -> CompleteResult {
    complete_in(line, cursor, registry, None, MatchMode::Prefix, None)
}

/// Same as [`complete`], but uses `cwd` as the working-directory
/// context for filesystem-aware generators (e.g.
/// [`Generator::PackageJsonScripts`]). When `cwd` is `None`, falls
/// back to the daemon process's `current_dir()`.
pub fn complete_in(
    line: &str,
    cursor: usize,
    registry: &SpecRegistry,
    cwd: Option<&std::path::Path>,
    mode: MatchMode,
    names: Option<&dyn Fn() -> CommandNames>,
) -> CompleteResult {
    let cursor = clamp_cursor_to_char_boundary(line, cursor);
    // The request line as sent — correction spans are expressed against
    // it, not against the segment/wrapper-trimmed views below.
    let full_line = line;

    // Inside an unterminated quote the user is typing a free-text string
    // literal — a commit message, an `echo` argument, a `--foo="…` value.
    // There is nothing to complete, and the naive whitespace tokenizer
    // would split the quoted body into fake positional tokens (e.g.
    // `git commit -m "feat: update web` → a bogus `<pathspec>` arg that
    // surfaces filenames). Suppress, matching Fig/q.
    if cursor_in_open_quote(&line[..cursor]) {
        return CompleteResult {
            token_complete: false,
            unspecced: false,
            path_arg: false,
            items: vec![],
            reason: Some("inside quoted string".into()),
        };
    }

    // Scope to the command under the cursor, not the whole line. On a
    // compound line like `git checkout main && git p` the user is completing
    // the *last* segment (`git p` → push/pull), not re-parsing the entire
    // line as one `git` invocation. The shell_parser tree is quote-aware, so
    // a `&&`/`|`/`;` inside a string (`echo "a && b" && git p`) does NOT
    // split — a naive `rfind("&&")` would get that wrong.
    let seg_start = command_segment_start(&line[..cursor]).min(cursor);
    let line = &line[seg_start..];
    let cursor = cursor - seg_start;

    let tokens = tokenize(&line[..cursor]);

    if tokens.is_empty() {
        return CompleteResult {
            token_complete: false,
            unspecced: false,
            path_arg: false,
            items: vec![],
            reason: Some("empty input".into()),
        };
    }

    // Wrapper commands (`sudo docker r`, `env FOO=1 git p`, `watch -n1
    // kubectl …`) have no spec of their own — complete the command they
    // run instead of returning "no spec for sudo".
    let wrap_start = wrapped_command_start(&tokens).min(cursor);
    let line = &line[wrap_start..];
    let cursor = cursor - wrap_start;
    let tokens = if wrap_start > 0 {
        tokenize(&line[..cursor])
    } else {
        tokens
    };

    let prefix = current_prefix(&line[..cursor]);
    let binary = tokens[0].text.as_str();

    // Still typing the command name itself (`gi`, `zep`): offer command
    // *names*, never a spec. Looking one up would make every prefix a
    // cold miss — a PATH scan and, with derivation on, up to three
    // `--help` spawns for `ls` inside `lsof` — and would land in the
    // miss tally as junk. Neither reason below starts with
    // NO_SPEC_REASON_PREFIX, so the tally stays clean either way.
    if tokens.len() == 1 && prefix == binary {
        let names = names.map(|build| build());
        let names = names.as_ref();
        let items = names
            .map(|n| complete_command_name(&prefix, n))
            .unwrap_or_default();
        if !items.is_empty() {
            return CompleteResult {
                token_complete: false,
                unspecced: false,
                path_arg: false,
                items,
                reason: None,
            };
        }
        let done = names.is_some_and(|n| n.is_complete_name(&prefix));
        return CompleteResult {
            token_complete: false,
            unspecced: false,
            path_arg: false,
            items: vec![],
            reason: Some(if done {
                "command name complete".into()
            } else {
                "typing command name".to_string()
            }),
        };
    }

    let unspecced = !registry.has_written_spec(binary);

    let Some(spec) = registry.lookup(binary) else {
        // A command word we have never heard of is far more often a typo
        // than a tool without a spec (the miss tally was all typos). Offer
        // the correction; a non-empty answer also keeps it out of that
        // tally. The name list is built only here and on the first token,
        // never on an ordinary keystroke.
        //
        // Not while a load for it is still running: a real binary whose
        // `--help` is being derived is on no list yet, and guessing now
        // would hide the spec that lands a keystroke later.
        let settled = !registry.is_loading(binary);
        let word = seg_start + wrap_start + tokens[0].span.start;
        if let Some(row) = names.filter(|_| settled).and_then(|build| {
            command_word_correction(binary, &build(), || {
                char_span(full_line, word..word + binary.len())
            })
        }) {
            return CompleteResult {
                token_complete: false,
                unspecced,
                path_arg: false,
                items: vec![row],
                reason: None,
            };
        }
        return CompleteResult {
            token_complete: false,
            unspecced,
            path_arg: false,
            items: vec![],
            // Cold first keystroke: the parse or derivation this lookup
            // spawned lands a key later. Report `loading:*` — never the
            // `NO_SPEC_REASON_PREFIX` — so the miss tally stays clean
            // and the widget shows its one-line loading hint.
            reason: Some(if settled {
                format!("{NO_SPEC_REASON_PREFIX}{binary}")
            } else if !unspecced {
                // Same probe as above (`unspecced` IS `!has_written_spec`
                // for this binary): a written spec whose parse is still
                // in flight. One probe, not two — the filesystem could
                // change between them.
                format!("{LOADING_REASON_PREFIX}spec")
            } else {
                format!("{LOADING_REASON_PREFIX}derived")
            }),
        };
    };
    // An oversized spec keeps its big subcommands in their own files;
    // splice back the one this line descends into so everything below
    // sees the tree the unsplit spec had (spec-conversion-policy §6.3).
    let spec = registry.with_external(binary, spec, tokens.iter().skip(1).map(|t| t.text.as_str()));
    let spec_ref: &Spec = spec.as_ref();

    let result = parse_arguments(spec_ref, &tokens, cursor);
    let current = walk_to_current(spec_ref, &result.subcommand_path).unwrap_or(spec_ref);

    // Surface-form overrides — the state machine doesn't see the
    // partial token (it's after the cursor), so we adjust based on
    // what the user just typed:
    //
    // - prefix starts with `-` → emit options (TS reference behavior)
    // - prefix is empty/word AND current node has subcommands AND no
    //   positional arg consumed yet → emit subcommands. This handles
    //   roots like `git` that have BOTH subcommands AND a fallback
    //   `<alias>` positional — typing `git ` should suggest
    //   subcommands, not the alias arg's (empty) suggestion list.
    // Walk the subcommand chain so emit_options can pull in
    // persistent ancestor options (Fig parity for `--help` /
    // `--debug` declared at the root with isPersistent).
    let chain = crate::spec_parser::walk_chain(spec_ref, &result.subcommand_path);
    let ancestor_refs: Vec<&Subcommand> = chain.iter().rev().skip(1).copied().collect();

    let has_emittable_options = !current.options.is_empty()
        || ancestor_refs
            .iter()
            .any(|sc| sc.options.iter().any(|o| o.is_persistent));
    let prefix_is_option = prefix.starts_with('-') && has_emittable_options;
    let prefer_subcommands = !prefix.starts_with('-')
        && !current.subcommands.is_empty()
        && matches!(
            result.cursor_context,
            CursorContext::Subcommand | CursorContext::Arg
        );

    // Option-arg dispatch: when the parser tells us the cursor is
    // awaiting an option's argument value (e.g. `cargo run --bin
    // <here>`), iterate that option's args[idx] generators directly
    // — `emit_arg_candidates` would otherwise look at the surrounding
    // subcommand's positional args, which is the wrong slot.
    if let Some((opt_name, arg_idx)) = result.active_option_arg.as_ref() {
        // Inherited lookup, not just `current.options`: the parser
        // binds isPersistent ancestor options too (`kubectl get pods
        // -n <here>` with `-n` declared at the root), so the dispatch
        // must search the same scope or those args' generators
        // silently never run and the positional slot wins instead.
        if let Some(opt) =
            crate::spec_parser::find_option_inherited(spec_ref, &result.subcommand_path, opt_name)
        {
            if let Some(arg) = opt.args.get(*arg_idx) {
                let items =
                    emit_candidates_for_arg(arg, &prefix, cwd, Some(opt), mode, &tokens, unspecced);
                return CompleteResult {
                    token_complete: false,
                    unspecced,
                    path_arg: arg_takes_paths(arg, Some(opt)),
                    items,
                    reason: None,
                };
            }
        }
    }

    // Exact complete option name, no trailing space: advance to its argument
    // values rather than re-suggesting the flag itself (which the no-op drop
    // below strips to nothing, leaving an empty popup). Fig parity —
    // `aws --profile` + Tab surfaces the same profiles as `aws --profile ␣`,
    // instead of forcing the user to type the space first. Gated on:
    //   - exact name match (partial `--prof` still lists options normally),
    //   - the option takes an argument,
    //   - NOT requiresSeparator (those surface as `--opt=`; the arg follows
    //     the `=`, handled by the normal option path),
    //   - the arg actually yields candidates (else fall through so an empty
    //     generator doesn't swallow the option list).
    if prefix_is_option {
        if let Some(opt) =
            crate::spec_parser::find_option_inherited(spec_ref, &result.subcommand_path, &prefix)
        {
            if opt.names.iter().any(|n| n == &prefix)
                && !opt.requires_separator
                && !opt.args.is_empty()
            {
                let mut items = emit_candidates_for_arg(
                    &opt.args[0],
                    "",
                    cwd,
                    Some(opt),
                    mode,
                    &tokens,
                    unspecced,
                );
                if !items.is_empty() {
                    // The widget replaces the whole current token (`--profile`)
                    // with `insertion`, so the flag must ride along or it gets
                    // dropped — `aws lemon` instead of `aws --profile lemon`.
                    // `display` stays the bare value shown in the popup.
                    for it in &mut items {
                        it.insertion = format!("{prefix} {}", it.insertion);
                    }
                    return CompleteResult {
                        token_complete: false,
                        unspecced,
                        // The row carries the flag with it (`--file x`):
                        // not a word the history can be compared to.
                        path_arg: false,
                        items,
                        reason: None,
                    };
                }
            }
        }
    }

    let items = if prefix_is_option {
        emit_options_with_ancestors(
            current,
            &ancestor_refs,
            &prefix,
            mode,
            &result.consumed_options,
        )
    } else if prefer_subcommands {
        // yarn-style shorthand: `yarn web` should match both yarn
        // subcommands (none start with "web") and the root args
        // generator (npmScriptsGenerator → web:start, web:build:dev,
        // …). Merge whenever the level has args with dynamic source.
        let mut subs = emit_subcommands(current, &prefix, mode);
        if arg_has_dynamic_source(current) {
            subs.extend(emit_arg_candidates(
                current,
                result.subcommand_arg_index,
                &prefix,
                cwd,
                mode,
                &tokens,
                unspecced,
            ));
        }
        // Sort by priority first (script results get priority 75
        // and float above default-50 subcommands), then alpha.
        subs.sort_by(sort_by_priority_then_alpha);
        subs.dedup_by(|a, b| a.display == b.display);
        subs
    } else {
        match result.cursor_context {
            CursorContext::Subcommand => emit_subcommands(current, &prefix, mode),
            CursorContext::OptionName => emit_options_with_ancestors(
                current,
                &ancestor_refs,
                &prefix,
                mode,
                &result.consumed_options,
            ),
            CursorContext::Arg => emit_arg_candidates(
                current,
                result.subcommand_arg_index,
                &prefix,
                cwd,
                mode,
                &tokens,
                unspecced,
            ),
            CursorContext::Done => vec![],
        }
    };

    // Drop no-op completions: a suggestion whose insertion is exactly
    // the token already typed adds nothing. The user who typed
    // `git status` in full shouldn't see `status` re-offered — only the
    // "Immediately execute" sentinel (widget-side) plus any longer
    // matches (`status-v2`) remain. Empty prefix means the user is
    // browsing a fresh token (`git `), so keep everything.
    let (items, token_complete) = settle_typed_token(items, &prefix, mode);
    // Empty subcommand/option slot with a mistyped token: one
    // correction row, never alongside real rows (idea batch).
    let items = if items.is_empty() {
        subcommand_correction(
            current,
            &result.cursor_context,
            &prefix,
            full_line,
            seg_start + wrap_start,
            cursor,
            &tokens,
        )
        .into_iter()
        .collect()
    } else {
        items
    };
    // Only a plain positional slot: next to subcommands or option names
    // a history word is as likely one of those.
    let path_arg = !prefix_is_option
        && !prefer_subcommands
        && matches!(result.cursor_context, CursorContext::Arg)
        && result
            .subcommand_arg_index
            .and_then(|i| current.args.get(i))
            .is_some_and(|arg| arg_takes_paths(arg, None));

    CompleteResult {
        items,
        reason: None,
        token_complete,
        unspecced,
        path_arg,
    }
}

/// Case-insensitive `starts_with`, matching how fuzzy matching itself
/// compares (`fuzzy_subsequence_match`): the rows a query pulled in may
/// differ from it only in case.
///
/// Compared character by character, never by byte offset: a row is only
/// required to *contain* the token's letters, so `d한ev` reaches here
/// against `dev` and a `name[..token.len()]` slice would land mid-glyph
/// and panic (CLAUDE.md §4, UTF-8).
fn extends_token(name: &str, token: &str) -> bool {
    let mut name = name.chars();
    token
        .chars()
        .all(|t| name.next().is_some_and(|c| c.eq_ignore_ascii_case(&t)))
}

/// Word-boundary delimiters for fuzzy tiering: a match starting right
/// after one of these (or at 0) outranks a mid-word contiguous hit.
fn is_word_start(chars: &[char], pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    matches!(chars[pos - 1], '-' | '_' | '/' | '.' | ' ' | ':')
}

/// Fuzzy quality key for one `(name, query)` pair, best alignment wins.
///
/// Tiers mirror the plan (`starts_with` > word-boundary > contiguous >
/// gap sum), each stable so emitter order survives ties:
/// - 0: case-insensitive prefix (`extends_token`)
/// - 1: contiguous substring starting at a word boundary
/// - 2: contiguous substring anywhere else
/// - 3: non-contiguous fuzzy — ordered by total skipped chars
///   (gap sum), then by match start.
///
/// Works on `char`s, never byte offsets (CLAUDE.md §4, UTF-8): the
/// query only has to appear in order, so byte slicing could split a
/// multibyte glyph mid-row.
fn fuzzy_score(name: &str, query: &str) -> (u8, usize, usize) {
    if query.is_empty() {
        return (0, 0, 0);
    }
    if extends_token(name, query) {
        return (0, 0, 0);
    }
    let n: Vec<char> = name.chars().collect();
    let q: Vec<char> = query.chars().collect();
    if q.len() > n.len() {
        return (3, usize::MAX, usize::MAX);
    }
    // Contiguous tiers: earliest word-boundary start wins over a plain
    // earlier start elsewhere (boundary tier sorts first anyway).
    let mut boundary_start: Option<usize> = None;
    let mut plain_start: Option<usize> = None;
    for s in 0..=n.len() - q.len() {
        let hit = q
            .iter()
            .enumerate()
            .all(|(j, qc)| n[s + j].eq_ignore_ascii_case(qc));
        if hit {
            if is_word_start(&n, s) {
                boundary_start.get_or_insert(s);
                break;
            } else {
                plain_start.get_or_insert(s);
            }
        }
    }
    match (boundary_start, plain_start) {
        (Some(s), _) => return (1, 0, s),
        (None, Some(s)) => return (2, 0, s),
        _ => {}
    }
    // Fuzzy tier: DP over best (gap_sum, start) ending at each position.
    // `prev[i]` = best cost to match query[..j] ending exactly at name[i].
    let mut prev: Vec<Option<(usize, usize)>> = vec![None; n.len()];
    for (i, nc) in n.iter().enumerate() {
        if nc.eq_ignore_ascii_case(&q[0]) {
            prev[i] = Some((0, i));
        }
    }
    for qc in q.iter().skip(1) {
        let mut cur: Vec<Option<(usize, usize)>> = vec![None; n.len()];
        for (i, nc) in n.iter().enumerate() {
            if !nc.eq_ignore_ascii_case(qc) {
                continue;
            }
            let mut best: Option<(usize, usize)> = None;
            for (k, slot) in prev.iter().enumerate().take(i) {
                if let Some((cost, start)) = slot {
                    let cand = (cost + (i - k - 1), *start);
                    if best.is_none_or(|b| cand < b) {
                        best = Some(cand);
                    }
                }
            }
            cur[i] = best;
        }
        prev = cur;
    }
    prev.into_iter()
        .flatten()
        .min()
        .map_or((3, usize::MAX, usize::MAX), |(cost, start)| {
            (3, cost, start)
        })
}

/// What the row list means once the token is taken into account.
///
/// Two rules, both keyed on the token the user typed:
///
/// 1. A row whose insertion *is* the token adds nothing, so it goes —
///    the user who typed `git status` in full should see the sentinel,
///    not `status` again. When such a row existed, the token is settled,
///    and rows that merely contain its letters go with it: under fuzzy
///    matching `pnpm dev` also pulls in `predev` (p-r-e-d-e-v), and with
///    `dev` dropped that leftover would be the preselected row, so Enter
///    would insert `predev` instead of running the command. Rows that
///    *extend* the token (`dev:web`) are real next steps and stay.
/// 2. Under fuzzy matching an extending row outranks one that only
///    contains the letters, whatever the alphabet says. Within each
///    group rows score by [`fuzzy_score`] (prefix > word-boundary >
///    contiguous > gap sum). Stable, so ties keep the emitter order.
///
/// Both rules stand aside for rows a generator ranked itself (zoxide):
/// there the insertion is a path and the token an abbreviation of it, so
/// "extends the token" says nothing, and reordering would undo the
/// generator's own frecency. An empty token means a fresh word
/// (`git ⎵`), where every row is still a candidate.
///
/// Also returns whether the token was typed in full (rule 1 fired), so
/// the caller can tell the widget not to preselect a longer name.
fn settle_typed_token(
    mut items: Vec<Suggestion>,
    token: &str,
    mode: MatchMode,
) -> (Vec<Suggestion>, bool) {
    if token.is_empty() || items.iter().any(|s| s.source_ranked) {
        return (items, false);
    }
    let typed_in_full = items
        .iter()
        .any(|s| s.insertion.eq_ignore_ascii_case(token));
    items.retain(|s| !s.insertion.eq_ignore_ascii_case(token));
    if typed_in_full {
        items.retain(|s| extends_token(&s.insertion, token));
    }
    if mode == MatchMode::Fuzzy {
        let (mut extending, mut contains): (Vec<_>, Vec<_>) = items
            .into_iter()
            .partition(|s| extends_token(&s.insertion, token));
        extending.sort_by_cached_key(|s| fuzzy_score(&s.insertion, token));
        contains.sort_by_cached_key(|s| fuzzy_score(&s.insertion, token));
        extending.extend(contains);
        items = extending;
    }
    (items, typed_in_full)
}

/// True when the cursor (end of `text`) sits inside an unterminated
/// single or double quote. Mirrors POSIX shell quoting: single quotes
/// take no escapes, double quotes honor `\`, and a backslash outside any
/// quote escapes the next byte. `$'…'` is treated as a plain double-open
/// for this purpose (we only care whether a completion should fire).
fn cursor_in_open_quote(text: &str) -> bool {
    #[derive(PartialEq)]
    enum Q {
        None,
        Single,
        Double,
    }
    let mut state = Q::None;
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        match state {
            Q::None => match b {
                b'\'' => state = Q::Single,
                b'"' => state = Q::Double,
                b'\\' => {
                    bytes.next();
                }
                _ => {}
            },
            Q::Single => {
                if b == b'\'' {
                    state = Q::None;
                }
            }
            Q::Double => match b {
                b'"' => state = Q::None,
                b'\\' => {
                    bytes.next();
                }
                _ => {}
            },
        }
    }
    state != Q::None
}

/// Byte offset where the command under the cursor begins. On a compound line
/// the completion should target the last command segment, e.g. `git a && git b`
/// → the `git b` slice. Delegates to the quote-aware `shell_parser` tree so
/// separators inside quotes (`echo "a && b" && git c`) don't false-split.
/// Returns 0 for a simple command (whole prefix is one segment) or when no
/// command node is found (bare assignment, subshell — left as-is, same as
/// before this scoping existed).
fn command_segment_start(prefix: &str) -> usize {
    rightmost_command_start(&crate::shell_parser::parse(prefix)).unwrap_or(0)
}

fn rightmost_command_start(node: &crate::shell_parser::Node) -> Option<usize> {
    use crate::shell_parser::NodeKind;
    match node.kind {
        NodeKind::Command => Some(node.span.start),
        // Recurse into composition/wrapper nodes. `AssignmentList` covers the
        // env-prefix form (`FOO=bar git b`) — its trailing Command child wins.
        NodeKind::Program | NodeKind::List | NodeKind::Pipeline | NodeKind::AssignmentList => {
            node.children.iter().rev().find_map(rightmost_command_start)
        }
        _ => None,
    }
}

/// Leading commands that run *another* command: none of them has a spec
/// of its own in the shipped set, so `sudo docker r` used to resolve to
/// "no spec for sudo" and an empty popup. Completion targets the wrapped
/// command instead.
const WRAPPER_COMMANDS: &[&str] = &[
    "sudo", "doas", "env", "nice", "nohup", "time", "watch", "xargs", "command", "builtin", "exec",
];

/// Byte offset of the command a leading wrapper chain runs, or 0 when
/// there is nothing to strip. Skips the wrapper word, its `-`-leading
/// flags (`watch -n1`), and env assignments (`env FOO=1`), repeating for
/// chains (`sudo env FOO=1 git`). A flag that takes a separate value
/// (`sudo -u root git`) leaves the value in place — the spec lookup for
/// `root` just misses, which is no worse than the wrapper miss it
/// replaces. Returns 0 while the cursor is still inside the wrapper zone
/// (`sudo -u |`) so behavior there is unchanged.
fn wrapped_command_start(tokens: &[Annotation]) -> usize {
    let is_wrapper_operand = |t: &str| {
        t.starts_with('-')
            || t.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
    };
    let mut idx = 0;
    while idx < tokens.len() && WRAPPER_COMMANDS.contains(&tokens[idx].text.as_str()) {
        idx += 1;
        while idx < tokens.len() && is_wrapper_operand(&tokens[idx].text) {
            idx += 1;
        }
    }
    if idx == 0 || idx >= tokens.len() {
        0
    } else {
        tokens[idx].span.start
    }
}

/// Split on whitespace, except where a backslash escapes it: `My\ File`
/// is ONE token, not two.
///
/// This matters because the widget accepts completions using zsh's `(q)`
/// backslash quoting, so `cd My<Tab>` leaves `cd My\ Folder/` in the
/// buffer — the very next keystroke feeds that back here. Splitting it
/// would both lose the prefix and inflate the consumed-positional count.
///
/// Backslash form only. Quoted forms (`cat "My F`) keep the quote as a
/// literal prefix character and therefore match nothing, which is the
/// pre-existing behavior for an open quote.
fn tokenize(text: &str) -> Vec<Annotation> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut word_start: Option<usize> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            // Escape consumes the next byte whatever it is, so an
            // escaped space never breaks the word. A trailing lone
            // backslash falls through to the ordinary arm.
            b'\\' if i + 1 < bytes.len() => {
                word_start.get_or_insert(i);
                i += 2;
            }
            b' ' | b'\t' => {
                if let Some(ws) = word_start.take() {
                    out.push(Annotation {
                        span: ws..i,
                        text: text[ws..i].to_string(),
                        kind: TokenKind::Unknown,
                    });
                }
                i += 1;
            }
            _ => {
                word_start.get_or_insert(i);
                i += 1;
            }
        }
    }
    if let Some(ws) = word_start {
        out.push(Annotation {
            span: ws..text.len(),
            text: text[ws..].to_string(),
            kind: TokenKind::Unknown,
        });
    }
    out
}

/// Drop word-form backslash escapes: `My\ File` → `My File`. Candidate
/// names are literal, so the prefix has to be literal to match them.
fn unescape_word(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.extend(chars.next()),
            _ => out.push(c),
        }
    }
    out
}

/// Trailing partial word for prefix filtering. Empty when the cursor
/// sits after whitespace.
///
/// Derived from [`tokenize`] rather than scanning independently: the two
/// disagreeing about what a word is on escaped input is exactly the bug
/// this closes, so they share one definition. The last token reaching
/// the end of the text means the cursor is still inside it; anything
/// else means trailing whitespace, i.e. a fresh argument.
fn current_prefix(text: &str) -> String {
    match tokenize(text).last() {
        Some(tok) if tok.span.end == text.len() => unescape_word(&tok.text),
        _ => String::new(),
    }
}

/// Sort suggestions by Fig-style priority (higher first, default
/// 50), then alphabetically by display label. Used uniformly by
/// emit_subcommands / emit_options_with_ancestors /
/// emit_candidates_for_arg so the popup order matches Fig's rule:
/// higher priority floats up, ties resolve by name.
fn sort_by_priority_then_alpha(a: &Suggestion, b: &Suggestion) -> std::cmp::Ordering {
    let pa = a.priority.unwrap_or(50);
    let pb = b.priority.unwrap_or(50);
    pb.cmp(&pa).then_with(|| a.display.cmp(&b.display))
}

/// Fig parity filterStrategy matcher.
///
/// Precedence:
/// 1. Spec `filterStrategy: "substring"` always wins (per-arg override).
/// 2. Otherwise user [`MatchMode`] applies — `Fuzzy` enables case-insensitive
///    subsequence matching; `Prefix` is the v1.0 default.
fn matches_filter(name: &str, query: &str, strategy: Option<&str>, mode: MatchMode) -> bool {
    if let Some("substring") = strategy {
        return name.contains(query);
    }
    mode_match(name, query, mode)
}

/// Mode-aware name gate for subcommand / option / generator outputs
/// that don't carry a `filterStrategy` of their own.
fn matches_name(name: &str, prefix: &str, mode: MatchMode) -> bool {
    mode_match(name, prefix, mode)
}

/// The shared Prefix/Fuzzy decision. Under `Fuzzy`, subsequence matching
/// only kicks in for queries of **3+ chars**: a 1–2 char subsequence
/// (`l`, `ps`) matches almost everything and buries the real hit, so
/// short queries stay prefix. `.` / `..` are literal path tokens (never
/// abbreviations) and always stay prefix too. (Zoxide keeps its own
/// fuzzy-by-design path — this gate does not touch `z`.)
fn mode_match(name: &str, query: &str, mode: MatchMode) -> bool {
    match mode {
        MatchMode::Fuzzy if !is_dot_literal(query) && query.chars().count() >= 3 => {
            fuzzy_match_within(name, query, FUZZY_MAX_GAP)
        }
        // Prefix folds ASCII case like `ci_starts_with` (filepaths) and
        // fuzzy already do: `git Ch` reaches `checkout`. Not for options:
        // `-a` and `-A` are different flags, and offering one for the
        // other would have Enter replace what was typed.
        _ if query.starts_with('-') => name.starts_with(query),
        _ => ci_starts_with(name, query),
    }
}

/// `.` / `..` are literal path tokens (this dir / parent), never
/// abbreviations. Under fuzzy a bare `.` would subsequence-match every
/// path containing a dot (`git add .` → every `*.tsx`), so a dots-only
/// query always falls back to prefix semantics.
fn is_dot_literal(query: &str) -> bool {
    !query.is_empty() && query.chars().all(|c| c == '.')
}

/// Most characters a fuzzy query may skip between two of its letters.
/// With no bound `gco` matched `git remote add upstream co` as readily
/// as `git checkout`; 4 is deja's default ("smart") preset: `gco` → `git
/// checkout` has a gap of 4, `chk` → `checkout` of 2.
const FUZZY_MAX_GAP: usize = 4;

/// [`fuzzy_subsequence_match`] with at most `max_gap` characters skipped
/// between consecutive query letters. Searches every alignment, not just
/// the earliest: taking the first `a` of `aXXXXXab` for `ab` would see a
/// gap of 6 where the last `a` gives 0. `ok[i]` = some alignment of the
/// query so far ends at name position `i`; a query letter may follow any
/// such position within the next `max_gap + 1`. O(len(name) · len(query)).
fn fuzzy_match_within(name: &str, query: &str, max_gap: usize) -> bool {
    // Most candidates are not even a subsequence; that check allocates
    // nothing, so the search below runs only for the ones that are.
    if !fuzzy_subsequence_match(name, query) {
        return false;
    }
    let name: Vec<char> = name.chars().collect();
    let mut q = query.chars();
    let Some(first) = q.next() else {
        return true;
    };
    let mut ok: Vec<bool> = name
        .iter()
        .map(|c| c.eq_ignore_ascii_case(&first))
        .collect();
    for qc in q {
        let mut next = vec![false; name.len()];
        // Distance back to the nearest `ok` position, if within reach.
        let mut since: Option<usize> = None;
        for (i, c) in name.iter().enumerate() {
            if since.is_some_and(|d| d <= max_gap) && c.eq_ignore_ascii_case(&qc) {
                next[i] = true;
            }
            since = if ok[i] { Some(0) } else { since.map(|d| d + 1) };
        }
        ok = next;
        if !ok.contains(&true) {
            return false;
        }
    }
    ok.contains(&true)
}

/// Case-insensitive subsequence match — every char of `query` appears
/// in `name` in order, with arbitrary gaps. Empty query matches
/// everything (the `git ⎵` case stays valid).
fn fuzzy_subsequence_match(name: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let mut q = query.chars();
    let mut next = q.next();
    for nc in name.chars() {
        if let Some(qc) = next {
            if nc.eq_ignore_ascii_case(&qc) {
                next = q.next();
                if next.is_none() {
                    return true;
                }
            }
        }
    }
    next.is_none()
}

/// Fig parity getQueryTerm splitter. Given the raw typed token and
/// a string of delimiter chars (`","`, `"@"`, …), return
/// `(query, insert_prefix)` where `query` is the substring AFTER
/// the last delimiter (or whole token when no delim found), and
/// `insert_prefix` is the part to preserve in the insertion so
/// pressing Tab doesn't clobber the already-typed leading text.
fn split_by_query_term<'a>(prefix: &'a str, delims: Option<&str>) -> (&'a str, &'a str) {
    let Some(delims) = delims else {
        return (prefix, "");
    };
    if delims.is_empty() {
        return (prefix, "");
    }
    // Find last byte position where any delimiter char occurs.
    let mut last: Option<usize> = None;
    for (i, ch) in prefix.char_indices() {
        if delims.chars().any(|d| d == ch) {
            last = Some(i + ch.len_utf8());
        }
    }
    match last {
        Some(idx) => (&prefix[idx..], &prefix[..idx]),
        None => (prefix, ""),
    }
}

/// Fig parity icon sanitizer. Many specs reference Fig's icon
/// registry via `fig://icon?type=...` URLs which mean nothing in a
/// terminal. Strip those and accept only short visible glyphs
/// (typically a single emoji or one ASCII char). Anything longer
/// than 4 bytes is also rejected as defense against accidental
/// long-string injection that would distort popup row widths.
///
/// Width contract: the widget reserves exactly **2 cells** for any
/// non-ASCII glyph (so all rows align). To uphold that, non-ASCII
/// glyphs whose terminal-display width is not 2 (Latin-extended like
/// `à`, ambiguous-width like `⚠` without VS-16, zero-width marks,
/// etc.) are rejected too — they would render in 1 cell and shift
/// the row by 1. ASCII single chars use the 1-cell slot.
fn sanitize_icon(raw: Option<&str>) -> Option<String> {
    use unicode_width::UnicodeWidthStr;
    let s = raw?.trim();
    if s.is_empty() || s.starts_with("fig://") || s.len() > 4 {
        return None;
    }
    let w = UnicodeWidthStr::width(s);
    if s.is_ascii() {
        if w == 1 { Some(s.to_string()) } else { None }
    } else if w == 2 {
        Some(s.to_string())
    } else {
        None
    }
}

fn walk_to_current<'a>(root: &'a Spec, path: &[String]) -> Option<&'a Subcommand> {
    let mut node = root;
    for name in path.iter().skip(1) {
        node = find_subcommand(node, name)?;
    }
    Some(node)
}

/// Fig-style positional-argument hint for a subcommand, e.g.
/// `[remote] [branch]` (git push) or `<file>`. Optional args are
/// bracketed `[name]`, required args angle-bracketed `<name>`, variadic
/// args get a trailing `...`. Args with no name carry nothing to show
/// and are skipped. Returns "" when there is no named positional arg.
///
/// The hint is appended to the popup `display` only — never to
/// `insertion` (accepting `push` must not type the template) nor to the
/// ghost (which mirrors insertion). The widget renders the trailing
/// hint dimmer than the command name.
fn arg_hint(args: &[crate::spec_parser::Arg]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for a in args {
        let Some(name) = a.name.as_deref() else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let ellipsis = if a.is_variadic { "..." } else { "" };
        parts.push(if a.is_optional {
            format!("[{name}{ellipsis}]")
        } else {
            format!("<{name}{ellipsis}>")
        });
    }
    parts.join(" ")
}

fn emit_subcommands(node: &Subcommand, prefix: &str, mode: MatchMode) -> Vec<Suggestion> {
    let mut out: Vec<Suggestion> = node
        .subcommands
        .iter()
        .filter(|sc| !sc.hidden)
        .filter(|sc| name_or_aliases_match(&sc.name, &sc.aliases, prefix, mode))
        .map(|sc| {
            let hint = arg_hint(&sc.args);
            let display = if hint.is_empty() {
                sc.name.clone()
            } else {
                format!("{} {hint}", sc.name)
            };
            Suggestion {
                insertion: sc.name.clone(),
                display,
                description: sc.description.as_deref().map(String::from),
                kind: SuggestionKind::Subcommand,
                priority: sc.priority,
                icon: sanitize_icon(sc.icon.as_deref()),
                source_ranked: false,
                replace: None,
            }
        })
        .collect();
    out.sort_by(sort_by_priority_then_alpha);
    out
}

/// Emit option-name suggestions for `node`, including any
/// ancestor options whose `is_persistent` flag is set (Fig parity).
/// `ancestors` is leaf → root order of the chain ABOVE `node`;
/// pass an empty slice for a root-level emit.
/// `consumed` is the parser's already-typed option list for the current
/// level: a non-repeatable flag the user already typed is not offered
/// again (the parser would reject it anyway — same `can_consume_option`
/// rule the matcher applies).
fn emit_options_with_ancestors(
    node: &Subcommand,
    ancestors: &[&Subcommand],
    prefix: &str,
    mode: MatchMode,
    consumed: &[crate::spec_parser::Opt],
) -> Vec<Suggestion> {
    let emit = |opt: &crate::spec_parser::Opt| -> Vec<Suggestion> {
        // Fig parity: when `requiresSeparator` is set and the option
        // takes args, append `=` to the insertion so the cursor
        // continues into the arg in one keystroke (`--color=`).
        let needs_eq = opt.requires_separator && !opt.args.is_empty();
        opt.names
            .iter()
            .filter(|n| matches_name(n, prefix, mode))
            .map(|n| Suggestion {
                insertion: if needs_eq { format!("{n}=") } else { n.clone() },
                display: n.clone(),
                description: opt.description.as_deref().map(String::from),
                kind: SuggestionKind::Flag,
                priority: opt.priority,
                icon: sanitize_icon(opt.icon.as_deref()),
                source_ranked: false,
                replace: None,
            })
            .collect()
    };
    let mut out: Vec<Suggestion> = node
        .options
        .iter()
        .filter(|o| !o.hidden && crate::spec_parser::can_consume_option(o, consumed))
        .flat_map(&emit)
        .collect();
    for sc in ancestors {
        for opt in &sc.options {
            if !opt.is_persistent || opt.hidden {
                continue;
            }
            if !crate::spec_parser::can_consume_option(opt, consumed) {
                continue;
            }
            // Don't double-emit if leaf already declared the same flag.
            if opt
                .names
                .iter()
                .any(|n| node.options.iter().any(|local| local.names.contains(n)))
            {
                continue;
            }
            out.extend(emit(opt));
        }
    }
    out.sort_by(sort_by_priority_then_alpha);
    out.dedup_by(|a, b| a.display == b.display);
    out
}

/// `true` when the node's first positional arg carries either
/// suggestions or a generator we know how to drive. Used to decide
/// whether to merge arg candidates into a subcommand-context emit
/// (yarn-shorthand pattern: `yarn web<Tab>` → npm scripts).
fn arg_has_dynamic_source(node: &Subcommand) -> bool {
    let Some(arg) = node.args.first() else {
        return false;
    };
    if !arg.suggestions.is_empty() {
        return true;
    }
    arg.generators.iter().any(|g| {
        matches!(
            g,
            crate::spec_parser::Generator::Template { .. }
                | crate::spec_parser::Generator::PackageJsonScripts
        )
    })
}

/// A derived spec carries shape only: argument names with no generator
/// behind them. When the placeholder names a well-known value class,
/// borrow the matching native generator so long-tail commands complete
/// values, not just names. Pure table — the emit site decides when it
/// applies (derived specs only; authored specs never). Token equality
/// (not substring): `profile` must not match `file`.
fn fallback_generator_for_placeholder(name: Option<&str>) -> Option<crate::spec_parser::Generator> {
    use crate::spec_parser::Generator::*;
    // File/dir classes reuse the path-argument classifier (single
    // table, no drift): bracketed placeholders stripped first, since
    // `<file>` is not a bare word.
    let stripped = name?
        .trim()
        .trim_matches(['<', '>', '(', ')', '[', ']', '{', '}']);
    if let Some(folders_only) = infer_filepaths_kind(Some(stripped)) {
        return Some(Filepaths { folders_only });
    }
    let lower = stripped.to_ascii_lowercase();
    let has = |w: &str| {
        lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|t| t == w)
    };
    let any = |ws: &[&str]| ws.iter().any(|w| has(w));
    if any(&["branch", "branches"]) {
        Some(Template {
            script: vec!["git".into(), "branch".into(), "--list".into()],
        })
    } else if any(&["remote", "remotes"]) {
        Some(Template {
            script: vec!["git".into(), "remote".into()],
        })
    } else if any(&["host", "hosts", "hostname"]) {
        Some(SshHosts)
    } else {
        None
    }
}

/// `arg_index` is the parser's positional cursor — which slot the
/// consumed tokens have advanced to. Assuming slot 0 here is what made
/// `git push origin <Tab>` re-suggest remotes: the branch generator
/// sits in slot 1 and was never reachable. `None` (or an index past the
/// end) means the arg list is exhausted, so there is nothing to emit.
fn emit_arg_candidates(
    node: &Subcommand,
    arg_index: Option<usize>,
    prefix: &str,
    cwd: Option<&std::path::Path>,
    mode: MatchMode,
    tokens: &[Annotation],
    unspecced: bool,
) -> Vec<Suggestion> {
    let Some(arg) = arg_index.and_then(|i| node.args.get(i)) else {
        return vec![];
    };
    emit_candidates_for_arg(arg, prefix, cwd, None, mode, tokens, unspecced)
}

/// Whether [`emit_candidates_for_arg`] lists this argument from disk:
/// a `filepaths`/`folders` template or generator, or — when the spec
/// gives it no source at all — a name that says path (`docker build
/// <path>`, `--file`). An argument with another source besides is not
/// one: `git checkout`'s `branch, file, tag or commit` lists branches,
/// and falls back to files only when none matches.
fn arg_takes_paths(
    arg: &crate::spec_parser::Arg,
    enclosing_opt: Option<&crate::spec_parser::Opt>,
) -> bool {
    use crate::spec_parser::{Generator, TemplateKind};
    let listed = matches!(
        arg.template,
        Some(TemplateKind::Filepaths | TemplateKind::Folders)
    ) || arg
        .generators
        .iter()
        .any(|g| matches!(g, Generator::Filepaths { .. }));
    let other_source = arg
        .generators
        .iter()
        .any(|g| !matches!(g, Generator::Filepaths { .. }));
    let unsourced =
        arg.template.is_none() && arg.generators.is_empty() && arg.suggestions.is_empty();
    (listed && !other_source)
        || (unsourced
            && infer_filepaths_kind(arg.name.as_deref())
                .or_else(|| infer_filepaths_kind_from_opt_names(enclosing_opt))
                .is_some())
}

/// `enclosing_opt` lets the caller pass the OPTION wrapping the arg
/// when dispatching for `cargo run --bin <here>`-style option args.
/// Two uses: (a) description-extraction fallback sees the option's
/// `{a|b|c}` hints, and (b) name-based filepaths inference falls
/// back to the option flag name (`--file`, `-o`) when the arg name
/// itself is uninformative (`name: "string"`).
fn emit_candidates_for_arg(
    arg: &crate::spec_parser::Arg,
    prefix: &str,
    cwd: Option<&std::path::Path>,
    enclosing_opt: Option<&crate::spec_parser::Opt>,
    mode: MatchMode,
    tokens: &[Annotation],
    unspecced: bool,
) -> Vec<Suggestion> {
    let enclosing_description = enclosing_opt.and_then(|o| o.description.as_deref());
    // Fig parity getQueryTerm: when the arg declares delimiter chars
    // (e.g. ',' for `cargo search "tokio,serde"`), split the typed
    // token into context-prefix + query-prefix. Matches operate on
    // the query part; the insertion preserves the context prefix so
    // the existing typed text isn't clobbered on Tab.
    let (query, insert_prefix) = split_by_query_term(prefix, arg.get_query_term.as_deref());
    let strategy = arg.filter_strategy.as_deref();
    // Description-extracted enum suggestions (Tier A-ish). Many Fig
    // specs put `{a|b|c}` directly in the description text instead
    // of populating `suggestions[]` — recover those as candidates
    // when the spec didn't otherwise provide any. Conservative
    // pattern: braces + ≥2 pipe-separated alphanumeric tokens.
    let desc_for_extract = arg.description.as_deref().or(enclosing_description);
    let mut out: Vec<Suggestion> = desc_for_extract
        .and_then(extract_enum_from_description)
        .into_iter()
        .flatten()
        .filter(|s| matches_filter(s, query, strategy, mode))
        .map(|s| Suggestion {
            insertion: format!("{insert_prefix}{s}"),
            display: s,
            description: desc_for_extract.map(|d| d.to_string()),
            kind: SuggestionKind::Argument,
            priority: None,
            icon: None,
            source_ranked: false,
            replace: None,
        })
        .collect();

    // Static suggestions list (Tier A). Each entry may be a bare
    // string or a rich {name, description, displayName, insertValue,
    // icon, priority} object — we surface description / displayName
    // / insertValue here for Fig parity, fallback to .name for the
    // others.
    out.extend(
        arg.suggestions
            .iter()
            .filter(|s| matches_filter(&s.name, query, strategy, mode))
            .map(|s| {
                let base = s.insert_value.clone().unwrap_or_else(|| s.name.clone());
                Suggestion {
                    insertion: format!("{insert_prefix}{base}"),
                    display: s.display_name.clone().unwrap_or_else(|| s.name.clone()),
                    description: s.description.as_deref().map(String::from),
                    kind: SuggestionKind::Argument,
                    priority: s.priority,
                    icon: sanitize_icon(s.icon.as_deref()),
                    source_ranked: false,
                    replace: None,
                }
            }),
    );

    // `template:` field on the arg (separate from `generators:`).
    // Covers `cat`, `vim`, `ls`, `man`, etc. — most unix command
    // specs declare `template: filepaths` or `template: folders`
    // instead of a generator. The filesystem walker is the same
    // path used by Generator::Filepaths. Help templates have no
    // native handler yet.
    if let Some(folders_only) = match arg.template {
        Some(crate::spec_parser::TemplateKind::Folders) => Some(true),
        Some(crate::spec_parser::TemplateKind::Filepaths) => Some(false),
        _ => None,
    } {
        out.extend(filepath_suggestions(cwd, prefix, folders_only));
    }
    if matches!(
        arg.template,
        Some(crate::spec_parser::TemplateKind::History)
    ) {
        if let Some(entries) =
            cached_native_generator("<nerv:history>", None, shell_history_entries)
        {
            out.extend(
                entries
                    .into_iter()
                    .filter(|s| matches_name(s, prefix, mode))
                    .map(|s| Suggestion {
                        insertion: s.clone(),
                        display: s,
                        description: Some("history".into()),
                        kind: SuggestionKind::Argument,
                        priority: None,
                        icon: Some(HISTORY_ICON.into()),
                        source_ranked: false,
                        replace: None,
                    }),
            );
        }
    }

    // Tier B: spawn `Generator::Template` scripts and parse stdout
    // lines as candidates. Skipped under NERV_NO_GENERATORS=1 (tests,
    // sandboxed environments). Each cold generator detaches to its own
    // background populator (see cached_generator_lines), so multiple
    // generators on one arg already run concurrently — no explicit
    // prewarm pass needed.
    if std::env::var_os("NERV_NO_GENERATORS").is_none() {
        // Derived-shape fallback (idea batch): a generator-less arg on a
        // derived-like command borrows the matching native generator.
        // Gated on the statically-filled `out` being empty (never noise
        // next to real rows) and on `arg.generators` being empty (never
        // racing a real generator) — plus `unspecced`, computed once
        // per `complete_in`, so authored specs never take this path.
        let fallback = (unspecced && arg.generators.is_empty() && out.is_empty())
            .then(|| fallback_generator_for_placeholder(arg.name.as_deref()))
            .flatten();
        let n_generators = arg.generators.len() as u32 + u32::from(fallback.is_some());
        for (gi, g) in arg.generators.iter().chain(fallback.iter()).enumerate() {
            // Spec order is group order: `git checkout` lists branches, then
            // tags. Each generator gets its own band so its rows can't tie
            // with the next one's and be alpha-interleaved.
            let band = GENERATOR_BAND.saturating_mul(n_generators - gi as u32);
            match g {
                crate::spec_parser::Generator::Template { script } => {
                    if let Some(lines) = cached_template_generator(script, cwd) {
                        out.extend(
                            lines
                                .into_iter()
                                .map(|line| split_id_label(&line))
                                .filter(|(ins, _)| matches_name(ins, prefix, mode))
                                .enumerate()
                                .map(|(idx, (insertion, display))| Suggestion {
                                    insertion,
                                    display,
                                    description: None,
                                    kind: SuggestionKind::Argument,
                                    // Preserve the command's own output order
                                    // (`aws configure list-profiles` leads with
                                    // `default`; `git branch` by checkout order)
                                    // instead of re-alphabetising it. A distinct
                                    // descending priority defeats the alpha tie-
                                    // break in sort_by_priority_then_alpha, and
                                    // frecency still floats repeat picks on top.
                                    priority: Some(band - (idx as u32).min(GENERATOR_BAND - 1)),
                                    icon: None,
                                    source_ranked: false,
                                    replace: None,
                                }),
                        );
                    }
                }
                crate::spec_parser::Generator::PackageJsonScripts => {
                    if let Some(scripts) = package_json_scripts(cwd) {
                        out.extend(
                            scripts
                                .into_iter()
                                .filter(|(name, _)| matches_name(name, prefix, mode))
                                .map(|(name, cmd)| {
                                    // `!`-prefixed scripts are widely
                                    // used as visual headers/dividers
                                    // (e.g. `"!cli": "─── CLI scripts
                                    // ──"`). They're not meant to run.
                                    // Push them below subcommands so
                                    // real scripts surface first; keep
                                    // them visible at the bottom.
                                    let is_header = name.starts_with('!');
                                    Suggestion {
                                        insertion: name.clone(),
                                        display: name,
                                        description: Some(cmd),
                                        kind: SuggestionKind::Argument,
                                        priority: Some(if is_header { 25 } else { 75 }),
                                        // Q-style glyph: `$` colored
                                        // purple by the widget's ICON
                                        // escape. Visually distinct
                                        // from folder (📁) and bare
                                        // subcommand rows (blank).
                                        icon: Some("$".into()),
                                        source_ranked: false,
                                        replace: None,
                                    }
                                }),
                        );
                    }
                }
                crate::spec_parser::Generator::Filepaths { folders_only } => {
                    out.extend(filepath_suggestions(cwd, prefix, *folders_only));
                }
                crate::spec_parser::Generator::SshHosts => {
                    if let Some(hosts) =
                        cached_native_generator("<nerv:ssh-hosts>", None, ssh_hosts)
                    {
                        out.extend(
                            hosts
                                .into_iter()
                                .filter(|h| matches_name(h, prefix, mode))
                                .map(|h| Suggestion {
                                    insertion: h.clone(),
                                    display: h,
                                    description: Some("SSH host".into()),
                                    kind: SuggestionKind::Argument,
                                    priority: None,
                                    icon: None,
                                    source_ranked: false,
                                    replace: None,
                                }),
                        );
                    }
                }
                crate::spec_parser::Generator::GcloudConfig { field } => {
                    // The cache key includes the field: two flags over the
                    // same files are different reads, and the shared key
                    // would serve one flag's values for the other.
                    let tag = format!("<nerv:gcloud-config:{field}>");
                    let field = field.clone();
                    if let Some(values) =
                        cached_native_generator(&tag, None, move || gcloud_config_values(&field))
                    {
                        out.extend(
                            values
                                .into_iter()
                                .filter(|v| matches_name(v, prefix, mode))
                                .map(|v| Suggestion {
                                    insertion: v.clone(),
                                    display: v,
                                    description: Some("gcloud config".into()),
                                    kind: SuggestionKind::Argument,
                                    priority: None,
                                    icon: None,
                                    source_ranked: false,
                                    replace: None,
                                }),
                        );
                    }
                }
                crate::spec_parser::Generator::MakefileTargets => {
                    let owned_cwd = cwd.map(Path::to_path_buf);
                    if let Some(targets) =
                        cached_native_generator("<nerv:makefile>", cwd, move || {
                            makefile_targets(owned_cwd.as_deref())
                        })
                    {
                        out.extend(
                            targets
                                .into_iter()
                                .filter(|t| matches_name(t, prefix, mode))
                                .map(|t| Suggestion {
                                    insertion: t.clone(),
                                    display: t,
                                    description: Some("make target".into()),
                                    kind: SuggestionKind::Argument,
                                    priority: None,
                                    icon: None,
                                    source_ranked: false,
                                    replace: None,
                                }),
                        );
                    }
                }
                crate::spec_parser::Generator::ManPages => {
                    if let Some(pages) =
                        cached_native_generator("<nerv:man-pages>", None, man_pages)
                    {
                        out.extend(
                            pages
                                .into_iter()
                                .filter(|p| matches_name(p, prefix, mode))
                                .map(|p| Suggestion {
                                    insertion: p.clone(),
                                    display: p,
                                    description: Some("man page".into()),
                                    kind: SuggestionKind::Argument,
                                    priority: None,
                                    icon: None,
                                    source_ranked: false,
                                    replace: None,
                                }),
                        );
                    }
                }
                crate::spec_parser::Generator::PackageJsonDeps => {
                    if let Some(deps) = package_json_deps(cwd) {
                        out.extend(
                            deps.into_iter()
                                .filter(|(name, _)| matches_name(name, prefix, mode))
                                .map(|(name, kind)| Suggestion {
                                    insertion: name.clone(),
                                    display: name,
                                    description: Some(kind.into()),
                                    kind: SuggestionKind::Argument,
                                    priority: None,
                                    icon: None,
                                    source_ranked: false,
                                    replace: None,
                                }),
                        );
                    }
                }
                crate::spec_parser::Generator::KubectlResources => {
                    let key = vec![
                        "kubectl".to_string(),
                        "api-resources".to_string(),
                        "-o".to_string(),
                        "name".to_string(),
                    ];
                    // Cluster-global (~/.kube/config) — cwd-independent.
                    if let Some(lines) = cached_template_generator(&key, None) {
                        out.extend(
                            lines
                                .into_iter()
                                .filter(|s| matches_name(s, prefix, mode))
                                .map(|line| Suggestion {
                                    insertion: line.clone(),
                                    display: line,
                                    description: Some("k8s resource".into()),
                                    kind: SuggestionKind::Argument,
                                    priority: None,
                                    icon: None,
                                    source_ranked: false,
                                    replace: None,
                                }),
                        );
                    }
                }
                crate::spec_parser::Generator::CargoTargets { kind } => {
                    if let Some(targets) = cargo_targets(cwd, kind.as_deref()) {
                        out.extend(
                            targets
                                .into_iter()
                                .filter(|(name, _, _)| matches_name(name, prefix, mode))
                                .map(|(name, kind, path)| Suggestion {
                                    insertion: name.clone(),
                                    display: name,
                                    description: Some(if path.is_empty() {
                                        kind
                                    } else {
                                        format!("{kind} — {path}")
                                    }),
                                    kind: SuggestionKind::Argument,
                                    priority: None,
                                    icon: None,
                                    source_ranked: false,
                                    replace: None,
                                }),
                        );
                    }
                }
                crate::spec_parser::Generator::AwsList {
                    service,
                    verb,
                    lookup_flags,
                    parent_key,
                    id_field,
                } => {
                    let cmd = build_aws_list_command(service, verb, lookup_flags, tokens);
                    // AWS CLI reads ~/.aws, not cwd — keep the cache global.
                    if let Some(lines) = cached_template_generator(&cmd, None) {
                        let stdout = lines.join("\n");
                        if let Some(names) =
                            extract_aws_json_names(&stdout, parent_key, id_field.as_deref())
                        {
                            out.extend(
                                names
                                    .into_iter()
                                    .filter(|s| matches_name(s, prefix, mode))
                                    .map(|name| Suggestion {
                                        insertion: name.clone(),
                                        display: name,
                                        description: Some("aws".into()),
                                        kind: SuggestionKind::Argument,
                                        priority: None,
                                        icon: None,
                                        source_ranked: false,
                                        replace: None,
                                    }),
                            );
                        }
                    }
                }
                crate::spec_parser::Generator::ScriptWithJsonPath {
                    script,
                    parent_key,
                    id_field,
                } => {
                    // Feed the *raw* stdout to the explicit json-path
                    // extractor — `cached_template_generator` would have
                    // already mangled `{`/`[`-leading output via
                    // `extract_json_candidates`, leaving nothing for
                    // `parent_key`/`id_field` to navigate. AWS CLI reads
                    // ~/.aws, not cwd, so the raw cache stays global too.
                    if let Some(raw) = cached_script_raw(script) {
                        if let Some(names) =
                            extract_aws_json_names(&raw, parent_key, id_field.as_deref())
                        {
                            out.extend(
                                names
                                    .into_iter()
                                    .filter(|s| matches_name(s, prefix, mode))
                                    .map(|name| Suggestion {
                                        insertion: name.clone(),
                                        display: name,
                                        description: None,
                                        kind: SuggestionKind::Argument,
                                        priority: None,
                                        icon: None,
                                        source_ranked: false,
                                        replace: None,
                                    }),
                            );
                        }
                    }
                }
                #[cfg(feature = "quickjs")]
                crate::spec_parser::Generator::Custom {
                    source: Some(source),
                    ..
                } => {
                    // Tier C: run the captured closure in a QuickJS
                    // sandbox with the live token list (memoized per
                    // source/tokens/cwd), and surface returned strings.
                    // Soft-fail on any error (parse / throw / timeout /
                    // non-array) — the dispatcher just falls through to
                    // the next generator or the smart fallback.
                    let token_strs: Vec<String> = tokens.iter().map(|a| a.text.clone()).collect();
                    if let Some(cands) =
                        crate::tier_c::execute_custom_source_cached(source, &token_strs, cwd)
                    {
                        // Path / URL-style generators (aws `s3://…`, file
                        // paths) return candidates for the segment AFTER the
                        // last separator — the closure already accounts for
                        // the leading path. Match and insert against that
                        // tail so the token's prefix (`s3://`, `dir/`) is
                        // preserved instead of replaced. No separator → the
                        // whole token is the query (unchanged behaviour).
                        let (base, query) = match prefix.rfind('/') {
                            Some(i) => (&prefix[..=i], &prefix[i + 1..]),
                            None => ("", prefix),
                        };
                        out.extend(
                            cands
                                .into_iter()
                                .filter(|s| matches_name(s, query, mode))
                                .map(|s| Suggestion {
                                    insertion: format!("{base}{s}"),
                                    display: s,
                                    description: None,
                                    kind: SuggestionKind::Argument,
                                    priority: None,
                                    icon: None,
                                    source_ranked: false,
                                    replace: None,
                                }),
                        );
                    }
                }
                crate::spec_parser::Generator::ZoxideQuery => {
                    if let Some(rows) = zoxide_query() {
                        // z / zoxide are fuzzy by design — `z claud`
                        // should match `~/.claude` even though the
                        // folder name is `.claude`. rank_zoxide_matches
                        // keeps name hits ahead of path-only hits and
                        // frecency order within each; encode the rank as
                        // a descending priority so the emit-wide
                        // sort_by_priority_then_alpha preserves it
                        // instead of re-alphabetising (which buried the
                        // literal `encl` match under `app`/`apps`).
                        //
                        // Insert the FULL PATH, not the folder name:
                        // accepting `zeph` and running `z zeph` re-runs
                        // zoxide's own fuzzy match, which may land on a
                        // higher-scored sibling (`zeph-to`) instead of the
                        // dir the user picked. `z <absolute-existing-dir>`
                        // cd's there exactly. Display stays the short name.
                        for (rank, (name, path, _score)) in rank_zoxide_matches(rows, prefix, mode)
                            .into_iter()
                            .enumerate()
                        {
                            out.push(Suggestion {
                                insertion: shell_quote_arg(&path),
                                display: name,
                                description: Some(path),
                                kind: SuggestionKind::Argument,
                                priority: Some(10_000u32.saturating_sub(rank as u32)),
                                icon: None,
                                source_ranked: true,
                                replace: None,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Smart fallback: when the arg has no template / no generators /
    // no suggestions but the arg name semantically implies a path,
    // treat it as a filepaths/folders walk. Covers docker build
    // (arg.name = "path"), `find <path>`, and dozens of similar
    // unix-style specs where the spec author forgot the template
    // hint. Falls back to the enclosing option's flag name when the
    // arg name is uninformative (`docker build -f` has arg.name =
    // "string" but the option is `-f / --file`).
    // Only kicks in when nothing else fired.
    if out.is_empty() && std::env::var_os("NERV_NO_GENERATORS").is_none() {
        let kind = infer_filepaths_kind(arg.name.as_deref())
            .or_else(|| infer_filepaths_kind_from_opt_names(enclosing_opt));
        if let Some(folders_only) = kind {
            out.extend(filepath_suggestions(cwd, prefix, folders_only));
        }
    }

    out.sort_by(sort_by_priority_then_alpha);
    out.dedup_by(|a, b| a.display == b.display);
    out
}

/// Infer whether an arg with no explicit template / generators
/// should be treated as a path. Returns `Some(folders_only)` to
/// activate filepaths walk, or `None` to leave the arg empty.
///
/// Conservative — only matches exact lowercase single-word names
/// to avoid hijacking args like "filename for output" that mean
/// something more specific than a generic path picker.
///
/// A list name (`branch, file, tag or commit` — git checkout's first
/// slot) counts when any listed alternative is a path word, so a typed
/// path still completes there once no branch matches.
fn infer_filepaths_kind(name: Option<&str>) -> Option<bool> {
    let n = name?.trim().to_ascii_lowercase();
    let kind_of = |word: &str| match word.trim() {
        "path" | "paths" | "pathspec" | "file" | "files" | "filepath" | "filename" | "src"
        | "dest" | "source" | "destination" | "input" | "output" => Some(false),
        "dir" | "directory" | "folder" | "dirname" | "dirpath" => Some(true),
        _ => None,
    };
    kind_of(&n).or_else(|| {
        n.split(',')
            .flat_map(|piece| piece.split(" or "))
            .find_map(kind_of)
    })
}

/// Same idea as [`infer_filepaths_kind`] but consults the wrapping
/// option's flag names. Recovers args whose own `name` is generic
/// ("string") but whose option is unmistakably a path:
/// `-f / --file`, `-o / --output`, `-d / --directory`. Long names
/// take precedence — short flags (`-d` could be delete OR
/// directory) only count when no long form is present.
fn infer_filepaths_kind_from_opt_names(opt: Option<&crate::spec_parser::Opt>) -> Option<bool> {
    let opt = opt?;
    let names: Vec<String> = opt.names.iter().map(|n| n.to_ascii_lowercase()).collect();
    for n in &names {
        if let Some(long) = n.strip_prefix("--") {
            match long {
                "file" | "files" | "filename" | "filepath" | "input" | "output" | "log"
                | "log-file" | "input-file" | "output-file" => return Some(false),
                "dir" | "directory" | "folder" | "input-dir" | "output-dir" | "workdir"
                | "working-dir" | "chdir" => return Some(true),
                _ => {}
            }
        }
    }
    // Short flag fallback — only when no long-name disambiguation
    // exists. `-d` is ambiguous (delete vs directory) so we don't
    // accept it here; require an explicit long name.
    for n in &names {
        if n == "-f" {
            return Some(false);
        }
    }
    None
}

pub(crate) type GeneratorCacheKey = (Vec<String>, Option<PathBuf>);
pub(crate) type GeneratorCacheMap = HashMap<GeneratorCacheKey, GenEntry>;

/// One memoized generator result, with the lifetime it earned.
///
/// The TTL is not a constant because generators are not alike. `git
/// branch` answers in a millisecond and its answer changes whenever the
/// user branches, so a short window is right. `brew formulae` takes
/// most of a second to hand back a list of 16 000 names that changes a
/// few times a week; re-running it every 5 seconds is pure background
/// waste, and the cost of being briefly stale is nil. Rather than keep
/// a list of which commands are which — a list that would rot — the
/// entry keeps the TTL its own compute time earned.
#[derive(Debug, Clone)]
pub(crate) struct GenEntry {
    at: std::time::Instant,
    ttl: std::time::Duration,
    pub(crate) outcome: Option<Vec<String>>,
}

impl GenEntry {
    pub(crate) fn fresh(&self) -> bool {
        self.at.elapsed() < self.ttl
    }

    /// A compute that outran the keystroke window is a heavy one; give
    /// it the long TTL. Measuring beats naming: a fast generator on a
    /// huge repo becomes slow on its own, and this notices.
    fn ttl_for(elapsed: std::time::Duration) -> std::time::Duration {
        if elapsed >= GENERATOR_SYNC_WAIT {
            GENERATOR_CACHE_TTL_SLOW
        } else {
            GENERATOR_CACHE_TTL
        }
    }
}

/// Process-wide cache for Tier B generator results.
/// Key: `(script argv, spawn cwd)`. The cwd is part of the key because
/// cwd-sensitive generators (`git branch -a`, …) produce different
/// output per directory — keying on argv alone leaked one repo's
/// branches into another (Fig #2101 / #2026 / #2268). Value:
/// (insertion-time, memoized outcome). The outcome is `Option` so a
/// *miss* (`None`: generator timed out or errored) is cached too —
/// otherwise a command that consistently overruns `GENERATOR_TIMEOUT_MS`
/// (e.g. `brew outdated -q`, ~1.3s) re-spawns and blocks the daemon
/// ~800ms on every keystroke. TTL: 5s. Max entries: 64 (oldest-evicted
/// on overflow). Keeps per-keystroke completion calls from re-spawning
/// the same shell command (e.g. `git branch --list`).
static GENERATOR_CACHE: std::sync::LazyLock<std::sync::Mutex<GeneratorCacheMap>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

const GENERATOR_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// TTL for a generator whose compute outran [`GENERATOR_SYNC_WAIT`].
/// Those are the large, near-static lists (`brew formulae`, `docker
/// images`); at 5s the daemon re-ran them twelve times a minute in the
/// background for output that had not changed.
const GENERATOR_CACHE_TTL_SLOW: std::time::Duration = std::time::Duration::from_secs(60);
const GENERATOR_CACHE_MAX: usize = 64;

/// How long a keystroke waits for a cold generator before deferring it
/// to the background. Fast generators (git branch, ssh, pwd — all well
/// under this) still return on the *same* keystroke; only genuinely
/// slow ones (brew outdated ~1.3s, docker images, aws service calls)
/// detach and land on a later keystroke, so no keystroke ever blocks
/// noticeably. 50ms sits below the ~100ms human "instant" threshold.
const GENERATOR_SYNC_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

/// Priority span one generator's rows occupy in
/// [`emit_candidates_for_arg`]. Wider than any real generator's output
/// (rows past it share the band's floor), so every row of an earlier
/// generator outranks every row of a later one.
const GENERATOR_BAND: u32 = 10_000;

/// In-flight slots of [`cached_arm`] — a slot is usually the cache key,
/// and for Tier C the closure line without the token being typed — so
/// concurrent keystrokes don't spawn a second subprocess for the same
/// generator.
/// A Drop guard in the populator clears the entry even on panic.
static GENERATOR_INFLIGHT: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<GeneratorCacheKey>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Process-wide cache for `ScriptWithJsonPath` raw stdout, keyed by script
/// argv (no cwd: the script runs in the daemon cwd). The value is the
/// verbatim blob as a one-element list, not post-processed lines. Its own
/// map, not [`GENERATOR_CACHE`], so blobs (up to [`GENERATOR_MAX_BYTES`])
/// never evict Tier B entries. Policy [`ArmTtl::FixedHits`].
static SCRIPT_RAW_CACHE: std::sync::LazyLock<std::sync::Mutex<GeneratorCacheMap>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// How long a stored outcome of a [`cached_arm`] stays fresh.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ArmTtl {
    /// Hits and misses both earn their TTL from the compute time
    /// ([`GenEntry::ttl_for`]) — Tier B lists, which rarely change.
    Earned,
    /// Hits keep the fixed [`GENERATOR_CACHE_TTL`] so a change (a new
    /// workspace member, a new bucket) is never hidden for a minute; only
    /// misses earn the long TTL from an overrun.
    FixedHits,
    /// Every outcome, hit or miss, keeps [`GENERATOR_CACHE_TTL`] — Tier C
    /// closures, whose misses are often a passing network failure that
    /// should not hide the completion for a minute. Only Tier C uses it,
    /// so it exists only with the `quickjs` feature.
    #[cfg(feature = "quickjs")]
    Fixed,
}

impl ArmTtl {
    fn ttl(self, hit: bool, elapsed: std::time::Duration) -> std::time::Duration {
        match self {
            #[cfg(feature = "quickjs")]
            ArmTtl::Fixed => GENERATOR_CACHE_TTL,
            ArmTtl::FixedHits if hit => GENERATOR_CACHE_TTL,
            _ => GenEntry::ttl_for(elapsed),
        }
    }
}

/// Insert `outcome` (a hit or a memoized miss) into `cache` under
/// `key`, evicting the oldest entry past the size cap.
fn store_arm_result(
    cache: &std::sync::Mutex<GeneratorCacheMap>,
    ttl: ArmTtl,
    key: GeneratorCacheKey,
    outcome: Option<Vec<String>>,
    elapsed: std::time::Duration,
) {
    if let Ok(mut cache) = cache.lock() {
        if cache.len() >= GENERATOR_CACHE_MAX {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, e)| e.at)
                .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(
            key,
            GenEntry {
                at: std::time::Instant::now(),
                ttl: ttl.ttl(outcome.is_some(), elapsed),
                outcome,
            },
        );
    }
}

/// The shared non-blocking populator shell behind both the generator
/// TTL-memo and the spec-registry lazy loader. The caller has already
/// (a) checked its own cache for a fresh hit, (b) captured any positive
/// `stale` value to serve during a refresh, and (c) claimed the in-flight
/// slot. This runs `compute` — which performs its own store into the
/// caller's cache and returns the value to serve — on a background thread
/// with `release` Drop-guarded (runs even on panic, so a panicking
/// compute is retried, not wedged), then decides what to serve *this*
/// keystroke:
///
///   - a positive `stale` value in hand → serve it now and refresh in the
///     background (stale-while-revalidate — zero added latency; a slow
///     compute would otherwise burn the whole window on every refresh),
///   - otherwise (cold / previously-missed) → wait up to `window` so a
///     *fast* compute lands on this keystroke instead of flashing empty; a
///     slow one falls through to `None` and lands on a later keystroke.
///
/// `compute` stores before it returns, so by the time the recv below
/// unblocks the caller's cache is already fresh (deterministic fast path).
fn spawn_populator_and_maybe_wait<V, R>(
    stale: Option<V>,
    window: std::time::Duration,
    release: R,
    compute: impl FnOnce() -> Option<V> + Send + 'static,
) -> Option<V>
where
    V: Send + 'static,
    R: FnOnce() + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel::<Option<V>>();
    std::thread::spawn(move || {
        struct Guard<F: FnOnce()>(Option<F>);
        impl<F: FnOnce()> Drop for Guard<F> {
            fn drop(&mut self) {
                if let Some(f) = self.0.take() {
                    f();
                }
            }
        }
        let guard = Guard(Some(release));
        let out = compute();
        // Release before signalling: `compute` has already stored its
        // result, so once the caller wakes the key must read as settled
        // (`SpecRegistry::is_loading`), not as still in flight.
        drop(guard);
        let _ = tx.send(out);
    });
    if stale.is_some() {
        return stale;
    }
    // `stale` is `None` here (the branch above returned otherwise): a slow
    // compute that misses the window serves nothing this keystroke.
    rx.recv_timeout(window).unwrap_or(None)
}

/// The one cache-and-defer path every generator arm goes through (Tier B
/// templates, native walkers, raw script blobs, `cargo metadata`, Tier C
/// closures): the keystroke never waits on a slow compute.
///
/// Fresh hit in `cache` → serve it. Expired entry → serve it stale while a
/// background populator refreshes. No entry → `fallback` may name a stale
/// value from a neighbouring key (Tier C: the same closure one typed
/// character earlier); without one the keystroke waits at most
/// [`GENERATOR_SYNC_WAIT`] (see [`spawn_populator_and_maybe_wait`]). One
/// populator per `slot` at a time ([`GENERATOR_INFLIGHT`]) — usually the
/// key itself; Tier C passes the closure's slot so fast typing runs one
/// closure at a time, not one per character. A keystroke whose slot is
/// still computing serves the stale value or nothing.
pub(crate) fn cached_arm(
    cache: &'static std::sync::Mutex<GeneratorCacheMap>,
    ttl: ArmTtl,
    key: GeneratorCacheKey,
    slot: GeneratorCacheKey,
    fallback: impl FnOnce(&GeneratorCacheMap) -> Option<Vec<String>>,
    compute: impl FnOnce() -> Option<Vec<String>> + Send + 'static,
) -> Option<Vec<String>> {
    let mut stale: Option<Vec<String>> = None;
    if let Ok(map) = cache.lock() {
        match map.get(&key) {
            Some(entry) if entry.fresh() => return entry.outcome.clone(),
            Some(entry) => stale = entry.outcome.clone(),
            None => stale = fallback(&map),
        }
    }
    // Claim the in-flight slot. If a populator is already running for
    // this key, don't spawn another — serve stale now; the running
    // populator's result lands on a later keystroke.
    let claimed = GENERATOR_INFLIGHT
        .lock()
        .map(|mut s| s.insert(slot.clone()))
        .unwrap_or(false);
    if !claimed {
        return stale;
    }
    spawn_populator_and_maybe_wait(
        stale,
        GENERATOR_SYNC_WAIT,
        move || {
            if let Ok(mut s) = GENERATOR_INFLIGHT.lock() {
                s.remove(&slot);
            }
        },
        move || {
            let started = std::time::Instant::now();
            let outcome = compute();
            store_arm_result(cache, ttl, key, outcome.clone(), started.elapsed());
            outcome
        },
    )
}

/// [`cached_arm`] over [`GENERATOR_CACHE`] for Tier B / native generator
/// output.
fn cached_generator_lines(
    key: GeneratorCacheKey,
    compute: impl FnOnce() -> Option<Vec<String>> + Send + 'static,
) -> Option<Vec<String>> {
    cached_arm(
        &GENERATOR_CACHE,
        ArmTtl::Earned,
        key.clone(),
        key,
        |_| None,
        compute,
    )
}

/// Cached wrapper around [`execute_template_generator`]. Serves the
/// cached value on a TTL-fresh hit; otherwise defers the generator to
/// the background (see [`cached_generator_lines`]). Captures owned
/// copies of `script`/`cwd` so the populator closure is `'static`.
fn cached_template_generator(script: &[String], cwd: Option<&Path>) -> Option<Vec<String>> {
    let owned_script = script.to_vec();
    let owned_cwd = cwd.map(Path::to_path_buf);
    let key: GeneratorCacheKey = (owned_script.clone(), owned_cwd.clone());
    cached_generator_lines(key, move || {
        execute_template_generator(&owned_script, owned_cwd.as_deref())
    })
}

/// TTL-memo for the in-process native generators (man / ssh / history /
/// makefile). These don't spawn a subprocess but still walk the
/// filesystem — `man_pages` alone touches thousands of dirents across
/// MANPATH — and they used to re-run on *every keystroke*. Keyed under a
/// synthetic argv tag (angle brackets can't collide with a real command).
fn cached_native_generator(
    tag: &str,
    cwd: Option<&Path>,
    compute: impl FnOnce() -> Option<Vec<String>> + Send + 'static,
) -> Option<Vec<String>> {
    let key: GeneratorCacheKey = (vec![tag.to_string()], cwd.map(Path::to_path_buf));
    cached_generator_lines(key, compute)
}

/// Run a Tier B template generator script and return its stdout lines.
///
/// Hard-capped at 800ms wall time. The engine itself has a 25ms p95
/// budget for cached lookups, but the first call to any generator
/// inevitably costs whatever the underlying shell command takes.
/// 200ms was too tight for `brew list -1` (~450ms cold on a busy
/// machine) and `gh repo list` (network); 800ms covers those without
/// pushing UX into noticeably-laggy territory, and the 5s in-memory
/// cache means every keystroke after the first hits cache anyway.
const GENERATOR_TIMEOUT_MS: u64 = 800;

/// Upper bound on one generator's captured stdout. Mirrors
/// `derived::MAX_HELP_BYTES`: a time cap does not bound bytes, and a
/// fast producer would otherwise fill the daemon heap once per cache
/// miss. Consumers already tolerate truncation
/// (`String::from_utf8_lossy` at the call sites).
const GENERATOR_MAX_BYTES: u64 = 256 * 1024;

/// Drain a spawned child process's stdout into a single Vec under
/// [`GENERATOR_TIMEOUT_MS`]. On timeout, kill the child and return
/// `None`. Otherwise return the captured bytes (which may be empty
/// when the child wrote nothing).
///
/// A dedicated thread does the read so the pipe buffer (~64 KB on
/// macOS) never fills and blocks the child. An earlier `try_wait()` +
/// 10ms tick loop without reading the pipe deadlocked on commands
/// that wrote more than ~64 KB before exiting (e.g. `ps axo
/// pid,comm` on a busy machine: 1600+ lines / ~50 KB) — even when
/// the command itself finished in <100 ms.
///
/// `buf_cap` sets the initial Vec capacity; pick the rough expected
/// payload size to avoid reallocs (8 KB for line-shaped Fig
/// generators, 64 KB for blob payloads like `cargo metadata`).
///
/// Spawns `command` itself — stdin null, stdout piped, stderr null — in
/// its own process group, so the timeout kills what `sh -c` forked too
/// (a pipeline's `aws … | head`), not only the direct child. A killed
/// direct child alone leaves the grandchild holding the stdout pipe, and
/// the reader thread with it.
pub(crate) fn spawn_with_timeout(
    command: &mut std::process::Command,
    buf_cap: usize,
) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::Duration;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = Vec::with_capacity(buf_cap);
        let _ = stdout.take(GENERATOR_MAX_BYTES).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let deadline = std::time::Instant::now() + Duration::from_millis(GENERATOR_TIMEOUT_MS);
    match rx.recv_timeout(Duration::from_millis(GENERATOR_TIMEOUT_MS)) {
        Ok(buf) => {
            // Stdout closed, but the child may run on (`exec >&-; sleep`):
            // never wait past the same deadline, or the populator — and the
            // key's in-flight slot — would hang with it.
            reap_by(&mut child, deadline);
            Some(buf)
        }
        Err(_) => {
            kill_group(&mut child);
            let _ = child.wait();
            None
        }
    }
}

/// Reap `child` once it exits, or kill its group at `deadline`.
pub(crate) fn reap_by(child: &mut std::process::Child, deadline: std::time::Instant) {
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if std::time::Instant::now() < deadline => {
                // EOF can land just before the exit is reapable; poll
                // finely so a fast generator pays at most ~1ms here.
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            _ => {
                kill_group(child);
                let _ = child.wait();
                return;
            }
        }
    }
}

/// SIGKILL the process group [`spawn_with_timeout`] put `child` at the
/// head of. The child is not yet reaped, so its pid — the group id —
/// cannot have been reused. Falls back to killing the child alone if the
/// group signal fails.
pub(crate) fn kill_group(child: &mut std::process::Child) {
    if let Ok(pgid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: `killpg` only sends a signal. `pgid` is our own
        // unreaped child, spawned with `process_group(0)`, so the group
        // holds that child and what it forked — never the daemon.
        if unsafe { libc::killpg(pgid, libc::SIGKILL) } == 0 {
            return;
        }
    }
    let _ = child.kill();
}

/// Cap unbounded `git log` / `git rev-list` history walks so they stay
/// within the generator timeout on large repositories (Fig #2607).
/// `git rev-list --all --oneline` enumerates *every* commit, which on a
/// big repo runs past `GENERATOR_TIMEOUT_MS` and the child is killed →
/// zero candidates. Completion only ever shows a prefix-filtered handful,
/// so the 1000 most-recent commits are plenty. Left untouched when the
/// caller already bounds the walk, when a `--` pathspec separator is
/// present (appending would be read as a path), or for any non-history
/// git command.
fn cap_git_history(script: &[String]) -> Vec<String> {
    let is_git = script.first().map(|b| b == "git").unwrap_or(false);
    let walks_history = script.iter().any(|a| a == "log" || a == "rev-list");
    let has_pathspec_sep = script.iter().any(|a| a == "--");
    if !is_git || !walks_history || has_pathspec_sep {
        return script.to_vec();
    }
    let already_bounded = script.iter().any(|a| {
        a == "-n"
            || a == "--max-count"
            || a.starts_with("--max-count=")
            || (a.len() > 1 && a.starts_with('-') && a[1..].chars().all(|c| c.is_ascii_digit()))
    });
    if already_bounded {
        return script.to_vec();
    }
    let mut capped = script.to_vec();
    capped.push("--max-count=1000".to_string());
    capped
}

fn execute_template_generator(script: &[String], cwd: Option<&Path>) -> Option<Vec<String>> {
    use std::process::Command;
    if script.is_empty() {
        return None;
    }
    // Well-known recovery: `aws configure list-profiles` cold-starts the aws
    // CLI (~1s — past the 800ms generator timeout → the popup intermittently
    // came up empty, exactly the "aws --profile shows nothing" report). The
    // command only reads names out of ~/.aws, so do that directly: instant and
    // deterministic, no subprocess. Same pattern as ssh_hosts / package.json.
    if let [a, b, c] = script {
        if a == "aws" && b == "configure" && c == "list-profiles" {
            return aws_profiles();
        }
    }
    let capped = cap_git_history(script);
    let bin = capped.first()?;
    let args = &capped[1..];
    let mut command = Command::new(bin);
    command.args(args);
    // Spawn in the client shell's cwd so cwd-sensitive generators (git
    // branch/log/remote, …) reflect the user's repo, not nervd's process
    // directory (§4 IPC cwd invariant). None → inherit the daemon cwd.
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let buf = spawn_with_timeout(&mut command, 8192)?;
    // Don't gate on exit status alone — many Fig generators run
    // `find $i ...` over `$PATH`-derived dirs that may not all exist,
    // so the script exits non-zero on the missing-path case even
    // though stdout was usefully populated. If we got stdout bytes,
    // use them; only return None when there's truly nothing to parse.
    if buf.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&buf);
    // JSON-shaped payloads (`gh repo list --json=...`, `kubectl get -o
    // json`, etc.) need a different reader. Try to extract one
    // candidate per array element; bail to None when we can't make
    // sense of the structure.
    if let Some(first) = text.trim_start().chars().next() {
        if first == '[' || first == '{' {
            return extract_json_candidates(&text);
        }
    }
    // Dedupe while preserving order: `git remote -v` yields each remote
    // twice (fetch + push) → one `origin` after the first-column extract.
    let mut seen = std::collections::HashSet::new();
    let lines: Vec<String> = text
        .lines()
        .map(sanitize_generator_line)
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect();
    Some(lines)
}

/// Run a generator script and return its **raw** stdout, cached for
/// [`GENERATOR_CACHE_TTL`]. Unlike [`cached_template_generator`] this does no
/// post-processing: `Generator::ScriptWithJsonPath` needs the verbatim blob
/// so its explicit `parent_key`/`id_field` navigation runs. The template path
/// intercepts any `{`/`[`-leading output with `extract_json_candidates`,
/// which guesses at the array + label field — for a nested payload like
/// `cargo metadata` (`{packages:[…], workspace_members:[…], resolve:…}`) it
/// picks the wrong array and yields nothing, so the json-path generator must
/// bypass it. 64 KB initial capacity (cargo metadata clears 70 KB on real
/// workspaces); `read_to_end` grows past it regardless.
fn cached_script_raw(script: &[String]) -> Option<String> {
    let (bin, args) = script.split_first()?;
    let mut command = std::process::Command::new(bin);
    command.args(args);
    let key: GeneratorCacheKey = (script.to_vec(), None);
    cached_arm(
        &SCRIPT_RAW_CACHE,
        ArmTtl::FixedHits,
        key.clone(),
        key,
        |_| None,
        move || run_blob(command),
    )
    .and_then(|blob| blob.into_iter().next())
}

/// Spawn `command` with stdout piped and return its whole stdout as a
/// one-element list — the blob shape [`SCRIPT_RAW_CACHE`] and
/// [`CARGO_METADATA_CACHE`] store. Spawn failure, timeout and empty
/// output are all `None` (memoized as a miss).
fn run_blob(mut command: std::process::Command) -> Option<Vec<String>> {
    let buf = spawn_with_timeout(&mut command, 65_536)?;
    if buf.is_empty() {
        return None;
    }
    Some(vec![String::from_utf8_lossy(&buf).into_owned()])
}

/// Split a multi-column Tier B output line into `(insertion, display)`.
/// When the first whitespace-separated token looks like an id — a
/// numeric pid (`1234 /bin/zsh` from `ps axo pid,comm`) or a git commit
/// hash (`abc1234 fix(cli): …` from `git log --oneline`, Fig #2606) —
/// the bare id becomes the insertion and the original line stays as the
/// display label. Otherwise the full line is used as both — covers
/// single-column generators (`brew list -1`, `kubectl -o name`, branch
/// lists, etc.) where the label IS the insertion.
fn split_id_label(raw: &str) -> (String, String) {
    let trimmed = raw.trim_start();
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim_start();
    let id_like = !first.is_empty()
        && !rest.is_empty()
        && (first.chars().all(|c| c.is_ascii_digit()) || is_commit_hash(first));
    if id_like {
        (first.to_string(), trimmed.to_string())
    } else {
        (raw.to_string(), raw.to_string())
    }
}

/// A git short/long commit hash as emitted by `git log --oneline`:
/// 7–40 lowercase hex chars. Used by [`split_id_label`] to make the bare
/// hash the insertion while the `<hash> <subject>` line stays the display
/// (Fig #2606). Lowercase-only to avoid matching ALL-CAPS English words.
fn is_commit_hash(tok: &str) -> bool {
    (7..=40).contains(&tok.len())
        && tok
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// Convert a JSON payload from a Tier B generator (gh `--json=…`,
/// kubectl `-o json`, etc.) into a flat list of suggestion strings.
/// Strategy: look for an array (top-level or nested under a likely
/// key like `items` / `data`); for each object element pick the first
/// "label-shaped" string field (name → number → id → title → key); for
/// each scalar element take its string form. Returns `None` when the
/// payload doesn't fit any of those shapes — caller falls back to
/// empty suggestions, which beats dumping JSON noise.
fn extract_json_candidates(raw: &str) -> Option<Vec<String>> {
    // JSON-lines first: `docker ps --format '{{ json . }}'`,
    // `gh repo list --json …` (when piped). One object per line,
    // each starts with `{`. Single `serde_json::from_str` over the
    // whole payload fails because the chunks are concatenated, not
    // wrapped in `[...]`. Detect by checking that >50% of non-blank
    // lines start with `{` and that the first line parses.
    let trimmed = raw.trim();
    let mut maybe_jsonl = false;
    if trimmed.starts_with('{') {
        let lines: Vec<&str> = trimmed
            .lines()
            .map(str::trim_start)
            .filter(|s| !s.is_empty())
            .collect();
        // Accept any non-empty stream where every non-blank line is
        // an object — covers `docker ps --format '{{ json . }}'`
        // (which emits ONE line per container, often a single line).
        if !lines.is_empty() && lines.iter().all(|l| l.starts_with('{')) {
            maybe_jsonl = true;
        }
    }
    if maybe_jsonl {
        let labels: Vec<String> = trimmed
            .lines()
            .filter_map(|line| {
                let s = line.trim();
                if s.is_empty() {
                    return None;
                }
                let v: serde_json::Value = serde_json::from_str(s).ok()?;
                label_from_value(&v)
            })
            .collect();
        if !labels.is_empty() {
            return Some(labels);
        }
    }
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let arr = locate_array(&v)?;
    let labels: Vec<String> = arr.iter().filter_map(label_from_value).collect();
    if labels.is_empty() {
        return None;
    }
    Some(labels)
}

/// Find the most-likely-relevant JSON array. Top-level array wins;
/// otherwise the first array nested under `items` / `data` / `results`
/// (covers kubectl `-o json` → `{"items":[…]}` and similar wrappers).
fn locate_array(v: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
    if let serde_json::Value::Array(a) = v {
        return Some(a);
    }
    if let serde_json::Value::Object(obj) = v {
        for key in ["items", "data", "results"] {
            if let Some(serde_json::Value::Array(a)) = obj.get(key) {
                return Some(a);
            }
        }
    }
    None
}

/// Pick a single label string from one array element. Preferred
/// object-key order matches Fig spec postProcess conventions:
/// `name` (most generators), `number` (gh pr/issue), `id`, `title`,
/// `metadata.name` (kubernetes), `key`.
fn label_from_value(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        serde_json::Value::Object(obj) => {
            // Case-insensitive key match — docker emits `Names`,
            // kubectl emits `metadata.name`, gh emits `name`/`number`.
            // Build a lower-cased view so the same generator handles
            // all three without per-tool special-casing.
            let lower_keys: std::collections::HashMap<String, &serde_json::Value> = obj
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v))
                .collect();
            for key in [
                "name",
                "names",
                "unit",
                "unit_file",
                "number",
                "id",
                "title",
                "key",
            ] {
                if let Some(found) = lower_keys.get(key) {
                    if let Some(s) = scalar_to_string(found) {
                        return Some(s);
                    }
                }
            }
            // Kubernetes-style nested metadata.name fallback.
            if let Some(serde_json::Value::Object(meta)) = obj.get("metadata") {
                if let Some(found) = meta.get("name") {
                    if let Some(s) = scalar_to_string(found) {
                        return Some(s);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn scalar_to_string(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Mirror of `postPrecessGenerator(out, parentKey, idField)` from the
/// vendor aws specs: parse `stdout` as JSON, descend to `parent_key`,
/// then map each array element to either `element[id_field]` (when
/// `id_field` is `Some`) or the element itself (scalar).
///
/// When the value at `parent_key` is NOT an array but a single object,
/// the upstream closure emits a single suggestion from `elm[childKey]`.
/// Preserved here for parity.
fn extract_aws_json_names(
    stdout: &str,
    parent_key: &str,
    id_field: Option<&str>,
) -> Option<Vec<String>> {
    let root: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    let target = root.get(parent_key)?;
    match target {
        serde_json::Value::Array(items) => Some(
            items
                .iter()
                .filter_map(|elm| match id_field {
                    Some(key) => elm.get(key).and_then(scalar_to_string),
                    None => scalar_to_string(elm),
                })
                .collect(),
        ),
        single => id_field
            .and_then(|key| single.get(key))
            .and_then(scalar_to_string)
            .map(|s| vec![s]),
    }
}

/// Build the `aws <service> <verb> [<flag> <captured>]*` command line
/// from the currently-typed tokens. For each flag in `lookup_flags`,
/// scan the tokens for an exact match and grab the next token as its
/// value — mirroring the upstream closure's `tokens.indexOf(flag)`.
/// Flags whose token doesn't appear yet are dropped (the closure
/// would also call aws without them).
fn build_aws_list_command(
    service: &str,
    verb: &str,
    lookup_flags: &[String],
    tokens: &[Annotation],
) -> Vec<String> {
    let mut cmd: Vec<String> = vec!["aws".into(), service.into(), verb.into()];
    for flag in lookup_flags {
        if let Some(i) = tokens.iter().position(|t| t.text == *flag) {
            if let Some(next) = tokens.get(i + 1) {
                cmd.push(flag.clone());
                cmd.push(next.text.clone());
            }
        }
    }
    cmd
}

// ---------------------------------------------------------------------------
// Well-known generator: package.json scripts (npm/yarn/pnpm/bun/rushx/nr)
// ---------------------------------------------------------------------------

/// Per-file cache keyed on mtime, behind [`read_mtime_cached`].
pub(super) type MtimeCache<T> = std::sync::Mutex<HashMap<PathBuf, (FileStamp, T)>>;

/// What [`read_mtime_cached`] compares to decide a file was rewritten:
/// mtime and length, so a same-mtime rewrite of another size (`cp -p`)
/// still re-reads.
type FileStamp = (std::time::SystemTime, u64);

/// Parsed `package.json` files, shared by the scripts and deps generators.
static PACKAGE_JSON_CACHE: std::sync::LazyLock<MtimeCache<std::sync::Arc<serde_json::Value>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Read and parse `path` through `cache`, keyed on its mtime and length:
/// the same stamp answers from the cache without reading the file; a new
/// one is a rewrite, so read and parse again. A file that fails to parse
/// is not cached. At most [`GENERATOR_CACHE_MAX`] files are kept — a
/// long-lived daemon walks through many projects.
pub(super) fn read_mtime_cached<T: Clone>(
    cache: &MtimeCache<T>,
    path: &Path,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Option<T> {
    let meta = std::fs::metadata(path).ok()?;
    let stamp: FileStamp = (meta.modified().ok()?, meta.len());
    if let Ok(map) = cache.lock() {
        if let Some((seen, value)) = map.get(path) {
            if *seen == stamp {
                return Some(value.clone());
            }
        }
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let value = parse(&raw)?;
    if let Ok(mut map) = cache.lock() {
        if map.len() >= GENERATOR_CACHE_MAX && !map.contains_key(path) {
            let evict = map.keys().next().cloned();
            if let Some(evict) = evict {
                map.remove(&evict);
            }
        }
        map.insert(path.to_path_buf(), (stamp, value.clone()));
    }
    Some(value)
}

/// The parsed `package.json` at `path`, re-read only when it is rewritten.
fn package_json_value(path: &Path) -> Option<std::sync::Arc<serde_json::Value>> {
    read_mtime_cached(&PACKAGE_JSON_CACHE, path, |raw| {
        serde_json::from_str(raw).ok().map(std::sync::Arc::new)
    })
}

/// Walk up from CWD until a `package.json` is found, parse it, and
/// return its `scripts` entries as `(name, command)`. Cached per file
/// path keyed on mtime — re-parse only when the file is rewritten.
fn package_json_scripts(cwd: Option<&std::path::Path>) -> Option<Vec<(String, String)>> {
    if let Some(p) = cwd {
        return package_json_scripts_in(p);
    }
    let fallback = std::env::current_dir().ok()?;
    package_json_scripts_in(&fallback)
}

fn package_json_scripts_in(start: &std::path::Path) -> Option<Vec<(String, String)>> {
    let v = package_json_value(&find_package_json(start)?)?;
    let scripts_obj = v.get("scripts")?.as_object()?;
    let mut scripts: Vec<(String, String)> = scripts_obj
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
        .collect();
    scripts.sort_by(|a, b| a.0.cmp(&b.0));
    Some(scripts)
}

/// Collect the union of `dependencies` / `devDependencies` /
/// `optionalDependencies` keys from the nearest `package.json` above
/// `cwd`. Returns `(name, kind)` pairs where kind is the description
/// label (`dependency`, `devDependency`, `optionalDependency`).
fn package_json_deps(cwd: Option<&std::path::Path>) -> Option<Vec<(String, &'static str)>> {
    let start = cwd
        .map(std::path::Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())?;
    let v = package_json_value(&find_package_json(&start)?)?;
    let mut out: Vec<(String, &'static str)> = Vec::new();
    for (key, label) in &[
        ("dependencies", "dependency"),
        ("devDependencies", "devDependency"),
        ("optionalDependencies", "optionalDependency"),
    ] {
        if let Some(obj) = v.get(*key).and_then(|x| x.as_object()) {
            for k in obj.keys() {
                out.push((k.clone(), *label));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    Some(out)
}

/// Run `cargo metadata --format-version 1 --no-deps` in `cwd`, walk
/// `packages[*].targets[*]`, optionally filter by `kind`, and return
/// `(name, kind, src_path_relative_to_cwd)` tuples. Cached via the
/// shared `cached_template_generator` (5s TTL).
///
/// Recovery for the upstream `targetGenerator` closure in
/// vendor/withfig-autocomplete/src/cargo.ts — 78 unresolved customs.
fn cargo_targets(
    cwd: Option<&std::path::Path>,
    kind_filter: Option<&str>,
) -> Option<Vec<(String, String, String)>> {
    let start = cwd
        .map(std::path::Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())?;
    // Run cargo metadata in cwd. Bypass cached_template_generator's
    // JSON-auto-extract path (which would flatten `packages[*]` into
    // candidate strings) and parse the raw blob ourselves — we need
    // the nested `packages[*].targets[*].kind` structure.
    let raw = cached_cargo_metadata(&start)?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let packages = v.get("packages")?.as_array()?;
    let mut out: Vec<(String, String, String)> = Vec::new();
    for pkg in packages {
        let targets = pkg.get("targets").and_then(|t| t.as_array());
        let Some(targets) = targets else { continue };
        for t in targets {
            let name = t.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let src = t.get("src_path").and_then(|x| x.as_str()).unwrap_or("");
            let kinds: Vec<String> = t
                .get("kind")
                .and_then(|k| k.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            if let Some(filter) = kind_filter {
                if !kinds.iter().any(|k| k == filter) {
                    continue;
                }
            }
            if name.is_empty() {
                continue;
            }
            let kind_label = kinds.first().cloned().unwrap_or_else(|| "target".into());
            let rel = src
                .strip_prefix(&format!("{}/", start.display()))
                .unwrap_or(src)
                .to_string();
            out.push((name.to_string(), kind_label, rel));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    Some(out)
}

/// Per-cwd cache for `cargo metadata` raw output, keyed by the
/// canonicalized cwd under a synthetic tag. Policy [`ArmTtl::FixedHits`]:
/// a workspace refresh (new member added) is never hidden for a minute.
/// Lives separately from [`GENERATOR_CACHE`] because that cache splits
/// stdout by lines and routes `{`-prefixed payloads through
/// `extract_json_candidates` — both transforms would destroy the nested
/// `packages[*].targets[*]` structure cargo_targets needs.
static CARGO_METADATA_CACHE: std::sync::LazyLock<std::sync::Mutex<GeneratorCacheMap>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn cached_cargo_metadata(cwd: &std::path::Path) -> Option<String> {
    let canon = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let mut command = std::process::Command::new("cargo");
    command
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(&canon);
    let key: GeneratorCacheKey = (vec!["<nerv:cargo-metadata>".to_string()], Some(canon));
    cached_arm(
        &CARGO_METADATA_CACHE,
        ArmTtl::FixedHits,
        key.clone(),
        key,
        |_| None,
        move || run_blob(command),
    )
    .and_then(|blob| blob.into_iter().next())
}

/// Extract `{a|b|c}` enum-list suggestions from a Fig description
/// string. Many vendor specs document enum values inline (e.g. `gh
/// pr list --state "Filter by state: {open|closed|merged|all}"`)
/// without populating `arg.suggestions[]`. Recovering them here
/// turns a dead enum into useful completion.
///
/// Conservative rules to avoid false positives:
/// - Braces must contain ≥2 pipe-separated entries
/// - Each entry: 1+ chars from `[A-Za-z0-9_/.-]`
/// - Pipes and entries only — anything else (spaces, equals, etc.)
///   disqualifies the candidate group
///
/// Returns the first matching group only; if a description has
/// multiple enum lists, the first one wins (matches how a human
/// would scan-read the doc string).
fn extract_enum_from_description(desc: &str) -> Option<Vec<String>> {
    let bytes = desc.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'}' {
                j += 1;
            }
            if j < bytes.len() {
                let inner = &desc[i + 1..j];
                if inner.contains('|') {
                    let parts: Vec<&str> = inner.split('|').map(str::trim).collect();
                    let ok = parts.len() >= 2
                        && parts.iter().all(|p| {
                            !p.is_empty()
                                && p.chars().all(|c| {
                                    c.is_ascii_alphanumeric()
                                        || c == '_'
                                        || c == '/'
                                        || c == '.'
                                        || c == '-'
                                })
                        });
                    if ok {
                        return Some(parts.into_iter().map(|s| s.to_string()).collect());
                    }
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    None
}

/// Clamp `cursor` down to the nearest valid UTF-8 char boundary at or
/// before the requested byte offset. Prevents the `byte index is not
/// a char boundary` panic when zsh hands us a `$CURSOR` that lands
/// mid-glyph (e.g. Hangul / emoji / CJK input).
fn clamp_cursor_to_char_boundary(line: &str, cursor: usize) -> usize {
    let mut c = cursor.min(line.len());
    while c > 0 && !line.is_char_boundary(c) {
        c -= 1;
    }
    c
}
// Native candidate sources (zoxide, history, ssh, aws, makefile, man,
// filepaths) live in child modules; this file keeps the pipeline
// (registry, matching, emitters) plus the shared matcher helpers.
mod aws;
mod filepaths;
mod gcloud;
mod history;
mod makefile;
mod man;
mod ssh;
mod zoxide;

use self::aws::aws_profiles;
use self::filepaths::filepath_suggestions;
use self::gcloud::gcloud_config_values;
use self::history::shell_history_entries;
use self::makefile::makefile_targets;
use self::man::man_pages;
use self::ssh::ssh_hosts;
use self::zoxide::{rank_zoxide_matches, shell_quote_arg, zoxide_query};

#[cfg(test)]
use self::aws::parse_aws_profiles;
#[cfg(test)]
use self::filepaths::{DIR_SUMMARY_ROWS, dir_summary, filepaths_at, human_size};
#[cfg(test)]
use self::zoxide::{z_file_rows, z_history_file, zoxide_via_z_file};

/// ASCII case-insensitive prefix test for filename completion. Non-ASCII
/// bytes compare exactly, so UTF-8 names stay correct; only ASCII letters
/// fold. The caller ranks exact-case hits ahead of case-folded ones.
fn ci_starts_with(name: &str, filter: &str) -> bool {
    let (nb, fb) = (name.as_bytes(), filter.as_bytes());
    nb.len() >= fb.len() && nb.iter().zip(fb).all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn find_package_json(start: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut cur = start;
    loop {
        let candidate = cur.join("package.json");
        if candidate.is_file() {
            return Some(candidate);
        }
        cur = cur.parent()?;
    }
}

/// Trim shell-list cosmetics from a generator output line.
/// Covers the cases that cost the most to leave raw:
/// - leading ANSI color escapes (e.g. `\x1b[32malice\x1b[0m`)
/// - leading whitespace
/// - leading `* ` (git branch's current-branch marker)
/// - leading `+ ` (git worktree's locked-worktree marker)
/// - `remotes/` prefix on `git branch -a` remote-tracking refs, so the
///   usable ref (`origin/main`) is what gets inserted, not the raw
///   `remotes/origin/main` (Fig #2572 / #2501)
/// - the symbolic HEAD pointer line (`remotes/origin/HEAD -> origin/main`),
///   which is not a checkout target — dropped to an empty string so the
///   caller filters it out
/// - detached-HEAD / mid-rebase pseudo-entries (`(no branch, rebasing
///   feature-x)`, `(HEAD detached at abc1234)`), which are not checkout
///   targets either — also dropped (Fig #2463)
///
/// Keeps the rest of the line untouched — anything more aggressive
/// belongs in a JS post-process hook (Tier C, deferred).
fn sanitize_generator_line(raw: &str) -> String {
    let mut s = strip_ansi(raw);
    // A tab means a multi-column row — `git remote -v` emits
    // `origin\t<url> (fetch)`. The first column is the completion value;
    // keep only it. (A raw tab would also corrupt the tab-separated wire
    // format and tear the popup box.)
    if let Some((first, _)) = s.split_once('\t') {
        s = first.to_string();
    }
    s = s.trim().to_string();
    if let Some(rest) = s.strip_prefix("* ") {
        s = rest.trim_start().to_string();
    } else if let Some(rest) = s.strip_prefix("+ ") {
        s = rest.trim_start().to_string();
    }
    // git refnames never start with `(`, so a `(`-leading line is one of
    // git's parenthesised pseudo-branches (detached HEAD, rebase state).
    // ` -> ` also covers `git status --short` renames (`R old -> new`),
    // which have no single clean insertion.
    if s.starts_with('(') || s.contains(" -> ") {
        return String::new();
    }
    // `git add` runs `git status --short`, emitting `XY path` where XY is
    // a 1–2 char status code (`M`, `??`, `MM`, …). Keep only the path so
    // the insertion is `apps/x`, not `M apps/x` (which `git add` rejects).
    s = strip_git_status_marker(s);
    if let Some(rest) = s.strip_prefix("remotes/") {
        s = rest.to_string();
    }
    s
}

/// Strip a leading `git status --short` status code (`XY `) so the file
/// path alone is the completion value. A status code is 1–2 chars, all
/// from git's porcelain alphabet, followed by a space and a non-empty
/// path. Anything else (branch names, single tokens) is returned as-is.
fn strip_git_status_marker(s: String) -> String {
    let mut it = s.splitn(2, ' ');
    let code = it.next().unwrap_or("");
    let rest = it.next().unwrap_or("").trim_start();
    let is_status = (1..=2).contains(&code.len())
        && code.chars().all(|c| "MADRCU?!".contains(c))
        && !rest.is_empty();
    if is_status { rest.to_string() } else { s }
}

/// Remove ANSI CSI escape sequences (`\x1b[...m` etc.) without
/// pulling in a regex dep. Iterates bytes; preserves UTF-8 by
/// only skipping ESC + bracket-form sequences.
/// Drop CSI and OSC escape sequences. Generator output and derived
/// `--help` text both arrive with colour from tools that ignore
/// `NO_COLOR` / `TERM=dumb`.
pub(crate) fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // CSI … final byte in @–~
            Some('[') => {
                for nc in chars.by_ref() {
                    if ('@'..='~').contains(&nc) {
                        break;
                    }
                }
            }
            // OSC … BEL or ST
            Some(']') => {
                while let Some(nc) = chars.next() {
                    if nc == '\x07' {
                        break;
                    }
                    if nc == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            // Two-character escape: drop both.
            Some(_) | None => {}
        }
    }
    out
}

fn name_or_aliases_match(name: &str, aliases: &[String], prefix: &str, mode: MatchMode) -> bool {
    if matches_name(name, prefix, mode) {
        return true;
    }
    aliases.iter().any(|a| matches_name(a, prefix, mode))
}

/// Build the workspace fixture path — used by `nerv-daemon` e2e tests
/// to point at hand-authored JSON specs without touching real
/// `~/Library/Caches/nerv/specs/`.
pub fn workspace_fixture_specs_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("specs")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec_parser::{Arg, Opt, Subcommand};

    fn git_min() -> Spec {
        Subcommand {
            name: "git".into(),
            description: Some("VCS".into()),
            subcommands: vec![
                Subcommand {
                    name: "status".into(),
                    description: Some("status".into()),
                    ..Default::default()
                },
                Subcommand {
                    name: "checkout".into(),
                    aliases: vec!["co".into()],
                    args: vec![Arg {
                        name: Some("branch".into()),
                        suggestions: vec![
                            crate::spec_parser::RawSuggestion {
                                name: "main".into(),
                                ..Default::default()
                            },
                            crate::spec_parser::RawSuggestion {
                                name: "dev".into(),
                                ..Default::default()
                            },
                            crate::spec_parser::RawSuggestion {
                                name: "feature/x".into(),
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                Subcommand {
                    name: "commit".into(),
                    options: vec![Opt {
                        names: vec!["-m".into(), "--message".into()],
                        args: vec![Arg::default()],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    fn registry_with(spec: Spec) -> SpecRegistry {
        let r = SpecRegistry::empty();
        r.insert(spec);
        r
    }

    #[test]
    fn exact_option_with_arg_advances_to_values_without_space() {
        // Fig parity: typing a complete flag that takes an argument and
        // pressing Tab (no trailing space) surfaces the argument's values,
        // not the flag itself — which the no-op drop would otherwise strip to
        // an empty popup. `mycli --profile` + Tab → profile names, same as
        // `mycli --profile ␣`.
        let mk = |name: &str| crate::spec_parser::RawSuggestion {
            name: name.into(),
            ..Default::default()
        };
        let spec = Subcommand {
            name: "mycli".into(),
            options: vec![Opt {
                names: vec!["--profile".into()],
                args: vec![Arg {
                    suggestions: vec![mk("default"), mk("lemon"), mk("zeph")],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let reg = registry_with(spec);
        // Exact option name, no trailing space → advance to the arg values.
        let r = complete("mycli --profile", "mycli --profile".len(), &reg);
        // `display` is the bare value shown in the popup...
        let mut disp: Vec<&str> = r.items.iter().map(|s| s.display.as_str()).collect();
        disp.sort();
        assert_eq!(
            disp,
            vec!["default", "lemon", "zeph"],
            "popup shows bare argument values"
        );
        // ...but `insertion` carries the flag so the widget (which replaces
        // the whole `--profile` token) yields `--profile <value>`.
        let mut ins: Vec<&str> = r.items.iter().map(|s| s.insertion.as_str()).collect();
        ins.sort();
        assert_eq!(
            ins,
            vec!["--profile default", "--profile lemon", "--profile zeph"],
            "insertion keeps the flag so the buffer isn't corrupted"
        );
        // Partial option name is still being typed → list the option, do
        // NOT advance (user may be heading for `--profiles`).
        let r2 = complete("mycli --prof", "mycli --prof".len(), &reg);
        let got2: Vec<&str> = r2.items.iter().map(|s| s.insertion.as_str()).collect();
        assert_eq!(got2, vec!["--profile"], "partial flag lists the option");
    }

    #[test]
    fn parse_aws_profiles_merges_config_and_credentials() {
        // config: [default] + [profile NAME]; non-profile sections ignored.
        let config = "\
[default]
region = us-east-1
[profile lemon]
[sso-session corp]
[profile zeph]
[services s]
";
        // credentials: bare [NAME]; `lemon` dedups against config.
        let credentials = "\
[lemon]
[keys-only]
";
        let got = super::parse_aws_profiles(config, credentials);
        assert_eq!(
            got,
            vec!["default", "lemon", "zeph", "keys-only"],
            "config order first, credentials-only appended, deduped, non-profile sections dropped"
        );
        // Empty inputs → empty (aws_profiles maps this to None → fall through).
        assert!(super::parse_aws_profiles("", "").is_empty());
    }

    #[test]
    fn empty_input_returns_empty() {
        let r = complete("", 0, &registry_with(git_min()));
        assert!(r.items.is_empty());
    }

    #[test]
    fn unknown_binary_returns_empty_with_reason() {
        let r = complete("unknownbin foo", 14, &registry_with(git_min()));
        assert!(r.items.is_empty());
        assert!(r.reason.is_some());
    }

    #[test]
    fn git_space_emits_all_subcommands() {
        let r = complete("git ", 4, &registry_with(git_min()));
        // Assert on `insertion` (the bare name), not `display`: display
        // may carry a Fig-style arg hint ("checkout <branch>").
        let names: Vec<_> = r.items.iter().map(|s| s.insertion.as_str()).collect();
        assert_eq!(names, ["checkout", "commit", "status"]);
    }

    #[test]
    fn git_co_filters_by_prefix_in_subcommand_names() {
        let r = complete("git co", 6, &registry_with(git_min()));
        // `co` matches checkout (via alias starts_with) and commit (primary).
        let names: Vec<_> = r.items.iter().map(|s| s.insertion.as_str()).collect();
        assert_eq!(names, ["checkout", "commit"]);
    }

    /// M1: the cursor in the middle completes the prefix before it —
    /// `git co|--amend` (cursor 6) answers like `git co`, ignoring the
    /// text after the cursor. The widget splices the remainder back.
    #[test]
    fn mid_line_cursor_completes_the_prefix_before_it() {
        let end = complete("git co", 6, &registry_with(git_min()));
        let mid = complete("git co --amend", 6, &registry_with(git_min()));
        let end_names: Vec<_> = end.items.iter().map(|s| s.insertion.as_str()).collect();
        let mid_names: Vec<_> = mid.items.iter().map(|s| s.insertion.as_str()).collect();
        assert_eq!(mid_names, end_names);
        assert_eq!(mid_names, ["checkout", "commit"]);
    }

    /// M1: a byte cursor landing mid-glyph is clamped back to the
    /// boundary before it. `git 한글` is 6 chars / 10 bytes; byte 6 splits
    /// `한`, so the line completes as `git ` — every subcommand, not the
    /// none that a `한` prefix would leave.
    #[test]
    fn mid_cjk_cursor_clamps_to_the_boundary_before_it() {
        let line = "git 한글";
        assert!(!line.is_char_boundary(6));
        let reg = registry_with(git_min());
        let clamped = complete(line, 6, &reg);
        let at_space = complete("git ", 4, &reg);
        let names = |items: &[Suggestion]| -> Vec<String> {
            items.iter().map(|s| s.insertion.clone()).collect()
        };
        assert!(!at_space.items.is_empty());
        assert_eq!(names(&clamped.items), names(&at_space.items));
    }

    #[test]
    fn zoxide_ranks_name_prefix_then_substring_then_path() {
        // Rows come score-desc (frecency). The `enc` query:
        //   app       — name has no `enc`, path does (parent `encl`)
        //   evidence  — name substring `evidENCe`
        //   encl      — name prefix, lower raw score than the others
        //   ios       — path-only
        let rows = vec![
            ("app".to_string(), "/w/encl/apps/app".to_string(), 100.0),
            ("evidence".to_string(), "/w/encl/evidence".to_string(), 90.0),
            ("encl".to_string(), "/w/encl".to_string(), 80.0),
            ("ios".to_string(), "/w/encl/ios".to_string(), 70.0),
        ];
        let names: Vec<_> = rank_zoxide_matches(rows, "enc", MatchMode::Prefix)
            .into_iter()
            .map(|r| r.0)
            .collect();
        // Name prefix (encl) beats name substring (evidence) beats
        // path-only (app before ios by score), regardless of raw score.
        assert_eq!(names, ["encl", "evidence", "app", "ios"]);
    }

    #[test]
    fn sanitize_generator_line_keeps_first_tab_column() {
        // `git remote -v` → `origin\t<url> (fetch)`: keep only `origin`,
        // never the tab (which would tear the tab-separated wire format).
        assert_eq!(
            sanitize_generator_line("origin\tgit@github.com:x/y.git (fetch)"),
            "origin"
        );
        assert_eq!(sanitize_generator_line("plain-branch"), "plain-branch");
        assert_eq!(sanitize_generator_line("* current"), "current");
    }

    #[test]
    fn sanitize_strips_git_status_short_marker() {
        // `git add` file generator (`git status --short`): keep the path.
        assert_eq!(
            sanitize_generator_line("M apps/admin/chapter.tsx"),
            "apps/admin/chapter.tsx"
        );
        assert_eq!(sanitize_generator_line("?? new.rs"), "new.rs");
        assert_eq!(
            sanitize_generator_line("MM staged-then-edited"),
            "staged-then-edited"
        );
        // Renames have no single insertion → dropped.
        assert_eq!(sanitize_generator_line("R old.txt -> new.txt"), "");
        // Not a status line: real single tokens survive untouched.
        assert_eq!(sanitize_generator_line("main"), "main");
        assert_eq!(sanitize_generator_line("Makefile"), "Makefile");
    }

    #[test]
    fn dot_literal_query_never_fuzzy_explodes() {
        // `git add .` must not subsequence-match every dotted path.
        assert!(!matches_name("apps/chapter.tsx", ".", MatchMode::Fuzzy));
        assert!(matches_name(".gitignore", ".", MatchMode::Fuzzy));
        assert!(matches_name("..", "..", MatchMode::Fuzzy));
        // Non-dots query still fuzzy-matches under Fuzzy.
        assert!(matches_name("chapter.tsx", "ch", MatchMode::Fuzzy));
    }

    #[test]
    fn shell_quote_arg_quotes_only_when_needed() {
        assert_eq!(
            shell_quote_arg("/Users/tak/zeph-to/zeph"),
            "/Users/tak/zeph-to/zeph"
        );
        assert_eq!(shell_quote_arg("/tmp/a.b_c"), "/tmp/a.b_c");
        assert_eq!(shell_quote_arg("/My Docs/x"), "'/My Docs/x'");
        assert_eq!(shell_quote_arg("/a'b"), r"'/a'\''b'");
    }

    #[test]
    fn zoxide_fuzzy_mode_matches_name_by_subsequence() {
        // `z mz` under fuzzy finds `muzly` (m·u·z) by abbreviation, ranked
        // ahead of a path-only hit. Prefix mode ignores the subsequence.
        let rows = vec![
            ("muzly".to_string(), "/w/muzly".to_string(), 50.0),
            ("plugin".to_string(), "/w/mz-cache/plugin".to_string(), 40.0),
        ];
        let fuzzy: Vec<_> = rank_zoxide_matches(rows.clone(), "mz", MatchMode::Fuzzy)
            .into_iter()
            .map(|r| r.0)
            .collect();
        assert_eq!(fuzzy, ["muzly", "plugin"]);
        // Prefix mode: `muzly` has no `mz` substring → only the path hit.
        let prefix: Vec<_> = rank_zoxide_matches(rows, "mz", MatchMode::Prefix)
            .into_iter()
            .map(|r| r.0)
            .collect();
        assert_eq!(prefix, ["plugin"]);
    }

    #[test]
    fn zoxide_empty_query_preserves_frecency_order() {
        let rows = vec![
            ("b".to_string(), "/b".to_string(), 30.0),
            ("a".to_string(), "/a".to_string(), 20.0),
        ];
        let names: Vec<_> = rank_zoxide_matches(rows, "", MatchMode::Prefix)
            .into_iter()
            .map(|r| r.0)
            .collect();
        // No re-alphabetising — score order (b before a) is kept.
        assert_eq!(names, ["b", "a"]);
    }

    #[test]
    fn arg_hint_formats_optional_required_variadic() {
        use crate::spec_parser::Arg;
        let mk = |name: &str, opt: bool, var: bool| Arg {
            name: Some(name.into()),
            is_optional: opt,
            is_variadic: var,
            ..Default::default()
        };
        // git push: two optional args → "[remote] [branch]".
        assert_eq!(
            arg_hint(&[mk("remote", true, false), mk("branch", true, false)]),
            "[remote] [branch]"
        );
        // required → angle brackets; variadic → trailing "...".
        assert_eq!(arg_hint(&[mk("file", false, false)]), "<file>");
        assert_eq!(arg_hint(&[mk("path", false, true)]), "<path...>");
        assert_eq!(arg_hint(&[mk("arg", true, true)]), "[arg...]");
        // no named args → empty; unnamed args skipped.
        assert_eq!(arg_hint(&[]), "");
        assert_eq!(
            arg_hint(&[Arg {
                name: None,
                ..Default::default()
            }]),
            ""
        );
    }

    #[test]
    fn subcommand_display_carries_arg_hint_insertion_stays_bare() {
        // git_min's `checkout` has a (required, in-fixture) `branch` arg.
        let r = complete("git ", 4, &registry_with(git_min()));
        let checkout = r
            .items
            .iter()
            .find(|s| s.insertion == "checkout")
            .expect("checkout emitted");
        assert_eq!(checkout.insertion, "checkout");
        assert_eq!(checkout.display, "checkout <branch>");
        // A no-arg subcommand keeps a bare display.
        let status = r.items.iter().find(|s| s.insertion == "status").unwrap();
        assert_eq!(status.display, "status");
    }

    #[test]
    fn exact_token_match_is_dropped_as_noop() {
        // `git status` fully typed: the `status` subcommand is a no-op
        // completion (insertion == typed token) and must not appear.
        let r = complete("git status", 10, &registry_with(git_min()));
        assert!(
            !r.items.iter().any(|s| s.insertion == "status"),
            "exact match should be dropped, got: {:?}",
            r.items.iter().map(|s| &s.insertion).collect::<Vec<_>>()
        );
        // A partial token still completes: `git stat` keeps `status`.
        let r2 = complete("git stat", 8, &registry_with(git_min()));
        assert!(r2.items.iter().any(|s| s.insertion == "status"));
    }

    #[test]
    fn git_commit_emits_options() {
        let r = complete("git commit ", 11, &registry_with(git_min()));
        let names: Vec<_> = r.items.iter().map(|s| s.display.as_str()).collect();
        assert_eq!(names, ["--message", "-m"]);
    }

    #[test]
    fn git_commit_dash_dash_filters_long_options() {
        let r = complete("git commit --", 13, &registry_with(git_min()));
        let names: Vec<_> = r.items.iter().map(|s| s.display.as_str()).collect();
        assert_eq!(names, ["--message"]);
    }

    #[test]
    fn git_checkout_arg_emits_static_suggestions() {
        let r = complete("git checkout ", 13, &registry_with(git_min()));
        let names: Vec<_> = r.items.iter().map(|s| s.display.as_str()).collect();
        assert_eq!(names, ["dev", "feature/x", "main"]);
    }

    #[test]
    fn registry_load_dir_handles_missing_dir() {
        let (r, errs) = SpecRegistry::load_dirs(&[PathBuf::from("/tmp/nerv-nonexistent-xyz")]);
        assert!(r.is_empty());
        assert!(errs.is_empty());
    }

    /// The eager scan caches under the file stem — the key `lookup`
    /// asks for — not `spec.name`. appwrite's bundled spec is named
    /// "index"; keyed by name, `lookup("appwrite")` missed the cache,
    /// went lazy, and its insert tripped the count-cap evict over the
    /// whole scan, so `spec list` printed aws/gcloud as load errors.
    #[test]
    fn load_dirs_keys_the_cache_by_stem_not_spec_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("appwrite.json"), r#"{"name":"index"}"#).unwrap();
        let (r, errs) = SpecRegistry::load_dirs(&[dir.path().to_path_buf()]);
        assert!(errs.is_empty(), "{errs:?}");
        let cache = r.cache.read().unwrap();
        assert!(
            cache.contains_key("appwrite"),
            "{:?}",
            cache.keys().collect::<Vec<_>>()
        );
        assert!(!cache.contains_key("index"));
    }

    #[test]
    fn registry_load_dir_picks_up_workspace_fixtures() {
        let dir = workspace_fixture_specs_dir();
        let (r, errs) = SpecRegistry::load_dirs(&[dir]);
        assert!(errs.is_empty(), "fixture load errors: {errs:?}");
        for name in [
            "git", "echo", "docker", "kubectl", "npm", "cargo", "gh", "brew", "make",
        ] {
            assert!(r.lookup(name).is_some(), "fixture missing: {name}");
        }
    }

    #[test]
    fn template_generator_emits_stdout_lines() {
        use crate::spec_parser::{Arg, Generator, Subcommand};
        let spec = Subcommand {
            name: "x".into(),
            args: vec![Arg {
                name: Some("opt".into()),
                generators: vec![Generator::Template {
                    script: vec!["/usr/bin/printf".into(), "alpha\nbeta\ngamma\n".into()],
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let r = complete("x ", 2, &registry_with(spec));
        let names: Vec<_> = r.items.iter().map(|s| s.display.as_str()).collect();
        assert_eq!(names, ["alpha", "beta", "gamma"]);
    }

    #[test]
    fn template_generator_preserves_source_order_not_alpha() {
        // `aws configure list-profiles` leads with `default`; re-alpha-
        // sorting would bury it. Template output keeps the command's own
        // order (here `zebra` before `apple`), never alphabetical.
        use crate::spec_parser::{Arg, Generator, Subcommand};
        let spec = Subcommand {
            name: "x".into(),
            args: vec![Arg {
                name: Some("opt".into()),
                generators: vec![Generator::Template {
                    script: vec!["/usr/bin/printf".into(), "zebra\napple\nmango\n".into()],
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let r = complete("x ", 2, &registry_with(spec));
        let names: Vec<_> = r.items.iter().map(|s| s.display.as_str()).collect();
        assert_eq!(names, ["zebra", "apple", "mango"]);
    }

    /// `cargo run -p <Tab>` regression: a `ScriptWithJsonPath` generator
    /// whose script emits a nested JSON object (`{packages:[…], …}`) must
    /// navigate `parent_key`/`id_field` over the **raw** stdout. The arm
    /// used to route through `cached_template_generator`, which intercepts
    /// `{`-leading output with `extract_json_candidates` and guesses the
    /// wrong array — leaving the explicit json-path with nothing and the
    /// completion empty.
    #[test]
    fn script_with_json_path_navigates_nested_object() {
        use crate::spec_parser::{Arg, Generator, Subcommand};
        let spec = Subcommand {
            name: "x".into(),
            args: vec![Arg {
                name: Some("pkg".into()),
                generators: vec![Generator::ScriptWithJsonPath {
                    script: vec![
                        "/usr/bin/printf".into(),
                        // Mirrors `cargo metadata`: the target array is
                        // nested under `packages`, not at top level.
                        r#"{"packages":[{"name":"alpha"},{"name":"beta"}],"workspace_members":["x"]}"#
                            .into(),
                    ],
                    parent_key: "packages".into(),
                    id_field: Some("name".into()),
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let r = complete("x ", 2, &registry_with(spec));
        let names: Vec<_> = r.items.iter().map(|s| s.display.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);
    }

    /// `kubectl get pods -n <Tab>` regression: a persistent ROOT
    /// option bound mid-chain must dispatch to ITS arg's generator,
    /// not fall through to the subcommand's positional slot. The
    /// dispatch in `complete_in` used to look at `current.options`
    /// only, so root-declared persistent options silently lost their
    /// generators after any subcommand.
    #[test]
    fn persistent_root_option_arg_generator_runs_mid_chain() {
        use crate::spec_parser::{Arg, Generator, Opt, Subcommand};
        let spec = Subcommand {
            name: "k".into(),
            options: vec![Opt {
                names: vec!["-n".into(), "--namespace".into()],
                is_persistent: true,
                args: vec![Arg {
                    name: Some("namespace".into()),
                    generators: vec![Generator::Template {
                        script: vec!["/usr/bin/printf".into(), "ns-one\nns-two\n".into()],
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            subcommands: vec![Subcommand {
                name: "get".into(),
                args: vec![Arg {
                    name: Some("type".into()),
                    generators: vec![Generator::Template {
                        script: vec!["/usr/bin/printf".into(), "pos-only\n".into()],
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let line = "k get -n ";
        let r = complete(line, line.len(), &registry_with(spec));
        let names: Vec<_> = r.items.iter().map(|s| s.display.as_str()).collect();
        assert_eq!(
            names,
            ["ns-one", "ns-two"],
            "expected the -n option's generator, not the positional slot"
        );
    }

    /// `git push origin <Tab>` regression: once a positional token is
    /// consumed, completion must dispatch to the NEXT arg slot. The
    /// parser tracked the cursor correctly (`ArgState::advance`) but
    /// `ParserResult` dropped the index, so `emit_arg_candidates` fell
    /// back to `args.first()` forever — `git push origin ␣` re-ran the
    /// *remote* generator (suggesting `origin` again) instead of the
    /// branch one, and `grep <pat> ␣` never reached its filepaths arg.
    #[test]
    fn positional_dispatch_advances_to_the_second_arg() {
        use crate::spec_parser::{Arg, Generator, Subcommand};
        let two_positionals = |name: &str| Subcommand {
            name: name.into(),
            args: vec![
                Arg {
                    name: Some("remote".into()),
                    generators: vec![Generator::Template {
                        script: vec!["/usr/bin/printf".into(), "first-slot\n".into()],
                    }],
                    ..Default::default()
                },
                Arg {
                    name: Some("branch".into()),
                    generators: vec![Generator::Template {
                        script: vec!["/usr/bin/printf".into(), "second-slot\n".into()],
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let spec = two_positionals("x");
        let first = complete("x ", 2, &registry_with(spec.clone()));
        assert_eq!(
            first
                .items
                .iter()
                .map(|s| s.display.as_str())
                .collect::<Vec<_>>(),
            ["first-slot"],
            "empty line must still use args[0]"
        );

        let line = "x origin ";
        let second = complete(line, line.len(), &registry_with(spec));
        assert_eq!(
            second
                .items
                .iter()
                .map(|s| s.display.as_str())
                .collect::<Vec<_>>(),
            ["second-slot"],
            "after consuming args[0], completion must advance to args[1]"
        );
    }

    /// The case between the two above: a single NON-variadic arg that
    /// has been consumed. `compute_cursor_context` only reports `Arg`
    /// while `has_more()` holds, so an exhausted list never reaches arg
    /// dispatch — it falls through to subcommands/options/Done. Pinned
    /// because the `has_more()` gate on `subcommand_arg_index` would
    /// otherwise be the thing deciding it, silently.
    #[test]
    fn positional_dispatch_stops_at_an_exhausted_non_variadic_arg() {
        use crate::spec_parser::{Arg, Generator, Subcommand};
        let spec = Subcommand {
            name: "x".into(),
            args: vec![Arg {
                name: Some("only".into()),
                generators: vec![Generator::Template {
                    script: vec!["/usr/bin/printf".into(), "the-slot\n".into()],
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let open = complete("x ", 2, &registry_with(spec.clone()));
        assert_eq!(
            open.items
                .iter()
                .map(|s| s.display.as_str())
                .collect::<Vec<_>>(),
            ["the-slot"],
            "unconsumed slot still completes"
        );

        let line = "x taken ";
        let done = complete(line, line.len(), &registry_with(spec));
        assert!(
            done.items.is_empty(),
            "a consumed non-variadic arg must not re-offer slot 0: {:?}",
            done.items
                .iter()
                .map(|s| s.display.as_str())
                .collect::<Vec<_>>()
        );
    }

    /// The advance must SATURATE on a variadic tail rather than run off
    /// the end: `rm a b c<Tab>` keeps offering the variadic slot.
    #[test]
    fn positional_dispatch_saturates_on_variadic_tail() {
        use crate::spec_parser::{Arg, Generator, Subcommand};
        let spec = Subcommand {
            name: "x".into(),
            args: vec![Arg {
                name: Some("files".into()),
                is_variadic: true,
                generators: vec![Generator::Template {
                    script: vec!["/usr/bin/printf".into(), "vary\n".into()],
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let line = "x a b c ";
        let r = complete(line, line.len(), &registry_with(spec));
        assert_eq!(
            r.items
                .iter()
                .map(|s| s.display.as_str())
                .collect::<Vec<_>>(),
            ["vary"],
            "variadic slot must keep accepting tokens"
        );
    }

    // NOTE: NERV_NO_GENERATORS env-var kill switch is documented but
    // not unit-tested — setting/clearing env vars races with parallel
    // tests (cargo's default runner). Manually verified in the daemon
    // smoke-test path. See PRD v0.6 §0.2 for the contract.

    /// Derived-shape fallback table: placeholder names borrow the
    /// matching native generator. Token equality, not substring —
    /// `profile` must not match `file`.
    #[test]
    fn fallback_placeholder_table() {
        use crate::spec_parser::Generator::*;
        let cases: Vec<(Option<&str>, Option<String>)> = vec![
            (Some("<file>"), Some("Filepaths(false)".into())),
            (Some("[DIR]"), Some("Filepaths(true)".into())),
            (Some("<branch>"), Some("Template(git branch --list)".into())),
            (Some("remote"), Some("Template(git remote)".into())),
            (Some("host"), Some("SshHosts".into())),
            (Some("profile-name"), None),
            (Some(""), None),
            (None, None),
        ];
        for (name, want) in cases {
            let got = fallback_generator_for_placeholder(name).map(|g| match g {
                Filepaths { folders_only } => format!("Filepaths({folders_only})"),
                Template { script } => format!("Template({})", script.join(" ")),
                SshHosts => "SshHosts".into(),
                other => format!("UNEXPECTED({other:?})"),
            });
            assert_eq!(got, want, "placeholder {name:?}");
        }
    }

    /// End-to-end: a derived-like command (no written spec) completes
    /// live values for a generator-less `<file>` arg; the same setup
    /// through the authored path stays empty (bundled/overlay guard).
    #[test]
    fn derived_fallback_completes_files_only_when_derived_like() {
        use std::fs;
        let tmp = std::env::temp_dir().join(format!("nerv-pin-fallback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("frobnicator.txt"), "").unwrap();
        fs::write(tmp.join("other.txt"), "").unwrap();
        let arg = crate::spec_parser::Arg {
            name: Some("<file>".into()),
            is_optional: true,
            ..Default::default()
        };
        assert!(arg.generators.is_empty());
        // Derived-like: fallback fires.
        let out =
            emit_candidates_for_arg(&arg, "f", Some(&tmp), None, MatchMode::Prefix, &[], true);
        let got: Vec<_> = out.iter().map(|s| s.insertion.as_str()).collect();
        assert!(
            got.iter().any(|s| s.ends_with("frobnicator.txt")),
            "no file rows for derived-like arg: {got:?}"
        );
        assert!(
            !got.iter().any(|s| s.ends_with("other.txt")),
            "prefix `f` must filter: {got:?}"
        );
        // Authored path: same arg, no fallback rows.
        let out =
            emit_candidates_for_arg(&arg, "f", Some(&tmp), None, MatchMode::Prefix, &[], false);
        assert!(out.is_empty(), "authored path must stay empty: {out:?}");
        fs::remove_dir_all(&tmp).ok();
    }

    /// Empty subcommand slot with a typo offers the one fix
    /// (`git chekout` → `checkout`); a prefix hit never draws a
    /// correction row; an exact token never corrects to itself.
    #[test]
    fn subcommand_correction_on_empty_only() {
        let git = Subcommand {
            name: "git".into(),
            subcommands: vec![
                Subcommand {
                    name: "checkout".into(),
                    ..Default::default()
                },
                Subcommand {
                    name: "status".into(),
                    ..Default::default()
                },
            ],
            options: vec![crate::spec_parser::Opt {
                names: vec!["--message".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let r = SpecRegistry::empty();
        r.insert(git);
        let line = "git chekout";
        let out = complete_in(line, line.len(), &r, None, MatchMode::Prefix, None);
        assert_eq!(out.items.len(), 1, "{:?}", out.items);
        let row = &out.items[0];
        assert_eq!(row.insertion, "checkout");
        assert_eq!(row.description.as_deref(), Some("did you mean"));
        assert_eq!(
            row.replace,
            Some(ReplaceSpan { start: 4, end: 11 }),
            "acceptance must swap the mistyped token in place"
        );
        // Prefix hit: real rows, no correction row.
        let line = "git chec";
        let out = complete_in(line, line.len(), &r, None, MatchMode::Prefix, None);
        assert!(out.items.iter().any(|s| s.insertion == "checkout"));
        assert!(
            out.items
                .iter()
                .all(|s| s.description.as_deref() != Some("did you mean")),
            "prefix hits must not draw correction rows: {:?}",
            out.items
        );
        // Exact token: complete, not a typo — stays empty.
        let line = "git status";
        let out = complete_in(line, line.len(), &r, None, MatchMode::Prefix, None);
        assert!(
            out.items
                .iter()
                .all(|s| s.description.as_deref() != Some("did you mean")),
            "exact token must not correct to itself: {:?}",
            out.items
        );
        // Option slot typo.
        let line = "git --mesage";
        let out = complete_in(line, line.len(), &r, None, MatchMode::Prefix, None);
        assert!(
            out.items.iter().any(|s| s.insertion == "--message"),
            "option typo should correct: {:?}",
            out.items
        );
        // Compound line: the replace span is segment-relative, so the
        // offsets must be added or acceptance clobbers the wrong range.
        let line = "echo hi; git chekout";
        let out = complete_in(line, line.len(), &r, None, MatchMode::Prefix, None);
        let rows: Vec<_> = out
            .items
            .iter()
            .filter(|s| s.description.as_deref() == Some("did you mean"))
            .collect();
        assert_eq!(rows.len(), 1, "{:?}", out.items);
        assert_eq!(rows[0].insertion, "checkout");
        assert_eq!(
            rows[0].replace,
            Some(ReplaceSpan { start: 13, end: 20 }),
            "span must cover the token in the second segment"
        );
    }

    #[test]
    fn sanitize_strips_git_current_branch_marker() {
        assert_eq!(sanitize_generator_line("* main"), "main");
        assert_eq!(sanitize_generator_line("  feature-x"), "feature-x");
        assert_eq!(sanitize_generator_line("+ wt-locked"), "wt-locked");
        assert_eq!(sanitize_generator_line("regular"), "regular");
        assert_eq!(sanitize_generator_line(""), "");
    }

    #[test]
    fn sanitize_strips_remotes_prefix_and_head_pointer() {
        // `git branch -a` lists remote-tracking refs with a `remotes/`
        // prefix; the usable ref drops it (Fig #2572 / #2501).
        assert_eq!(
            sanitize_generator_line("  remotes/origin/main"),
            "origin/main"
        );
        assert_eq!(
            sanitize_generator_line("remotes/upstream/feature-x"),
            "upstream/feature-x"
        );
        // The symbolic HEAD pointer is not a checkout target — dropped.
        assert_eq!(
            sanitize_generator_line("  remotes/origin/HEAD -> origin/main"),
            ""
        );
        // Detached-HEAD / mid-rebase pseudo-branches dropped (Fig #2463).
        assert_eq!(
            sanitize_generator_line("* (no branch, rebasing feature-x)"),
            ""
        );
        assert_eq!(sanitize_generator_line("(HEAD detached at abc1234)"), "");
        // Local branches are untouched.
        assert_eq!(sanitize_generator_line("* main"), "main");
        assert_eq!(sanitize_generator_line("feature/foo"), "feature/foo");
    }

    #[test]
    fn cap_git_history_bounds_unbounded_walks() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // `rev-list --all` / bare `log` get a max-count appended (#2607).
        assert_eq!(
            cap_git_history(&s(&["git", "rev-list", "--all", "--oneline"])),
            s(&["git", "rev-list", "--all", "--oneline", "--max-count=1000"])
        );
        assert_eq!(
            cap_git_history(&s(&["git", "--no-optional-locks", "log", "--oneline"])).last(),
            Some(&"--max-count=1000".to_string())
        );
        // Already-bounded walks are left alone (-n, --max-count=, -5).
        assert_eq!(
            cap_git_history(&s(&["git", "log", "-n", "5", "--oneline"])),
            s(&["git", "log", "-n", "5", "--oneline"])
        );
        assert_eq!(
            cap_git_history(&s(&["git", "log", "--max-count=3"])),
            s(&["git", "log", "--max-count=3"])
        );
        assert_eq!(
            cap_git_history(&s(&["git", "log", "-5"])),
            s(&["git", "log", "-5"])
        );
        // A `--` pathspec separator means appending would be read as a
        // path — leave untouched.
        assert_eq!(
            cap_git_history(&s(&["git", "log", "--oneline", "--", "src/"])),
            s(&["git", "log", "--oneline", "--", "src/"])
        );
        // Non-history git commands and non-git commands untouched.
        assert_eq!(
            cap_git_history(&s(&["git", "branch", "-a"])),
            s(&["git", "branch", "-a"])
        );
        assert_eq!(cap_git_history(&s(&["docker", "ps"])), s(&["docker", "ps"]));
    }

    #[test]
    fn split_id_label_extracts_commit_hash() {
        // `git log --oneline` → bare hash inserted, full line displayed
        // (Fig #2606).
        let (ins, disp) = split_id_label("abc1234 fix(cli): handle remotes");
        assert_eq!(ins, "abc1234");
        assert_eq!(disp, "abc1234 fix(cli): handle remotes");
        // Numeric pid id behaviour is preserved.
        assert_eq!(split_id_label("1234 /bin/zsh").0, "1234");
        // Single-column candidates (branches, refs) stay whole — no
        // false-positive splitting on a hash-less first token.
        assert_eq!(split_id_label("main"), ("main".into(), "main".into()));
        assert_eq!(
            split_id_label("origin/feature remote-branch"),
            (
                "origin/feature remote-branch".into(),
                "origin/feature remote-branch".into()
            )
        );
        // A first token with a non-hex letter is not a hash.
        assert_eq!(
            split_id_label("zzghijk subject"),
            ("zzghijk subject".into(), "zzghijk subject".into())
        );
    }

    #[test]
    fn is_commit_hash_bounds() {
        assert!(is_commit_hash("abc1234")); // 7 chars, min
        assert!(is_commit_hash("0123456789abcdef0123456789abcdef01234567")); // 40, max
        assert!(!is_commit_hash("abc123")); // 6 chars, too short
        assert!(!is_commit_hash("ABC1234")); // uppercase — avoid ALL-CAPS words
        assert!(!is_commit_hash("ghi1234")); // g/h/i not hex
    }

    #[test]
    fn sanitize_strips_ansi_color_codes() {
        // git -c color.branch=always branch outputs something like:
        let raw = "\x1b[32m* main\x1b[0m";
        assert_eq!(sanitize_generator_line(raw), "main");
        let raw2 = "\x1b[31malice\x1b[0m";
        assert_eq!(sanitize_generator_line(raw2), "alice");
        let raw3 = "\x1b[1;33;40mfoo\x1b[m";
        assert_eq!(sanitize_generator_line(raw3), "foo");
    }

    #[test]
    fn template_generator_cached_on_repeat() {
        use crate::spec_parser::{Arg, Generator, Subcommand};
        use std::time::Instant;
        let spec = Subcommand {
            name: "x".into(),
            args: vec![Arg {
                name: Some("opt".into()),
                generators: vec![Generator::Template {
                    // Unique payload so we don't share a key with other
                    // tests that use the same static cache.
                    script: vec!["/usr/bin/printf".into(), "cache-test-uniq-abc\n".into()],
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let reg = registry_with(spec);

        // Cold call — populates cache.
        let _ = complete("x ", 2, &reg);
        // Warm call — should be faster (no spawn).
        let t0 = Instant::now();
        let r = complete("x ", 2, &reg);
        let elapsed = t0.elapsed();
        assert_eq!(r.items.len(), 1);
        assert_eq!(r.items[0].display, "cache-test-uniq-abc");
        // Spawn would take >1ms; cached path is microseconds. Use a
        // generous 5ms ceiling so this isn't flaky on slow CI.
        assert!(
            elapsed.as_millis() < 5,
            "expected cache hit <5ms, got {elapsed:?}"
        );
    }

    #[test]
    fn template_generator_is_cwd_keyed_and_runs_in_cwd() {
        // Two distinct real dirs; `pwd -P` reads getcwd() (not the stale
        // inherited $PWD), so its output reflects the cwd we spawn in. If
        // the generator ran in nervd's cwd, or the cache keyed on argv
        // alone (Fig #2101 / #2026 / #2268), both calls would match.
        let base = std::env::temp_dir();
        let dir_a = base.join("nerv_cwd_key_a");
        let dir_b = base.join("nerv_cwd_key_b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let script = vec!["/bin/pwd".to_string(), "-P".to_string()];
        let a = cached_template_generator(&script, Some(&dir_a));
        let b = cached_template_generator(&script, Some(&dir_b));
        assert!(a.is_some() && b.is_some(), "pwd should produce output");
        assert_ne!(
            a, b,
            "same argv in different cwd must not share a cache entry"
        );
    }

    /// Poll [`GENERATOR_CACHE`] until `key` holds a TTL-fresh entry, up
    /// to `timeout`. Waits for a detached populator to store its result
    /// (hit or memoized miss) before asserting on the now-warm cache —
    /// no fixed sleeps, so a loaded CI box can't race it.
    fn wait_for_generator_cache(key: &GeneratorCacheKey, timeout: std::time::Duration) {
        wait_for_arm_cache(&GENERATOR_CACHE, key, timeout);
    }

    /// [`wait_for_generator_cache`] over any [`cached_arm`] cache.
    fn wait_for_arm_cache(
        cache: &std::sync::Mutex<GeneratorCacheMap>,
        key: &GeneratorCacheKey,
        timeout: std::time::Duration,
    ) {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            let fresh = cache
                .lock()
                .is_ok_and(|c| c.get(key).is_some_and(|e| e.fresh()));
            if fresh {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn native_generator_memoizes_within_ttl() {
        // man/ssh/history/makefile walk the filesystem in-process; the
        // memo stops them re-running on every keystroke. compute now runs
        // on a detached populator, so use a Send counter and wait for the
        // store. The second call inside the TTL must hit the cache without
        // invoking compute again.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tag = "<nerv:test-memo-uniq>";
        let key: GeneratorCacheKey = (vec![tag.to_string()], None);
        let calls = Arc::new(AtomicUsize::new(0));
        let c1 = calls.clone();
        let _ = cached_native_generator(tag, None, move || {
            c1.fetch_add(1, Ordering::SeqCst);
            Some(vec!["alpha".to_string(), "beta".to_string()])
        });
        wait_for_generator_cache(&key, std::time::Duration::from_secs(2));
        let c2 = calls.clone();
        let b = cached_native_generator(tag, None, move || {
            c2.fetch_add(1, Ordering::SeqCst);
            Some(vec!["SHOULD-NOT-RUN".to_string()])
        });
        assert_eq!(
            b.as_deref(),
            Some(&["alpha".to_string(), "beta".to_string()][..]),
            "cache hit must replay first result"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "compute ran again within TTL"
        );
    }

    #[test]
    fn generator_miss_is_negatively_cached() {
        // A generator that times out returns None. The miss is memoized
        // (negative cache) so it isn't re-spawned every keystroke
        // (`brew outdated -q` at ~1.3s never fits the 800ms budget).
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tag = "<nerv:test-negcache-uniq>";
        let key: GeneratorCacheKey = (vec![tag.to_string()], None);
        let calls = Arc::new(AtomicUsize::new(0));
        let c1 = calls.clone();
        let _ = cached_native_generator(tag, None, move || {
            c1.fetch_add(1, Ordering::SeqCst);
            None
        });
        wait_for_generator_cache(&key, std::time::Duration::from_secs(2));
        let c2 = calls.clone();
        let b = cached_native_generator(tag, None, move || {
            c2.fetch_add(1, Ordering::SeqCst);
            None
        });
        assert!(b.is_none(), "cached miss must still return None");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "timed-out generator re-ran within TTL"
        );
    }

    /// A generator that took real time to answer keeps its result far
    /// longer than the default window. Before this, `brew formulae`
    /// (~600ms for a list that changes weekly) was re-run in the
    /// background twelve times a minute for the life of the daemon.
    #[test]
    fn a_slow_generator_stays_fresh_past_the_default_ttl() {
        use std::time::{Duration, Instant};
        let entry = GenEntry {
            // Older than the default TTL, younger than the slow one.
            at: Instant::now()
                .checked_sub(GENERATOR_CACHE_TTL + Duration::from_secs(5))
                .expect("clock far enough from boot"),
            ttl: GenEntry::ttl_for(Duration::from_millis(600)),
            outcome: Some(vec!["formula".to_string()]),
        };
        assert_eq!(entry.ttl, GENERATOR_CACHE_TTL_SLOW);
        assert!(entry.fresh(), "a slow generator must not expire in 5s");
    }

    /// A fast generator keeps the short window: `git branch` output
    /// changes whenever the user branches, and staleness there is
    /// visible and annoying.
    #[test]
    fn a_fast_generator_keeps_the_default_ttl() {
        use std::time::{Duration, Instant};
        let entry = GenEntry {
            at: Instant::now()
                .checked_sub(GENERATOR_CACHE_TTL + Duration::from_secs(1))
                .expect("clock far enough from boot"),
            ttl: GenEntry::ttl_for(Duration::from_millis(2)),
            outcome: Some(vec!["main".to_string()]),
        };
        assert_eq!(entry.ttl, GENERATOR_CACHE_TTL);
        assert!(!entry.fresh(), "a fast generator must expire on schedule");
    }

    /// The TTL is earned by the measured compute, so a generator that
    /// crosses the keystroke window — whatever it is called — gets the
    /// long one. This is the whole reason there is no name list.
    #[test]
    fn ttl_is_decided_by_measured_compute_time() {
        use std::time::Duration;
        assert_eq!(GenEntry::ttl_for(Duration::ZERO), GENERATOR_CACHE_TTL);
        assert_eq!(
            GenEntry::ttl_for(GENERATOR_SYNC_WAIT - Duration::from_millis(1)),
            GENERATOR_CACHE_TTL
        );
        assert_eq!(
            GenEntry::ttl_for(GENERATOR_SYNC_WAIT),
            GENERATOR_CACHE_TTL_SLOW
        );
        assert_eq!(
            GenEntry::ttl_for(Duration::from_secs(2)),
            GENERATOR_CACHE_TTL_SLOW
        );
    }

    /// End to end through the real memo: a compute that crosses the
    /// window is stored with the long TTL, so the entry is still fresh
    /// well past 5 seconds and no refresh is spawned.
    #[test]
    fn slow_compute_is_stored_with_the_long_ttl() {
        use std::time::Duration;
        let key: GeneratorCacheKey = (vec!["<nerv:test-slow-ttl>".to_string()], None);
        // Whether this keystroke serves the value or defers it depends on
        // scheduling (the sync window starts when the caller blocks, not
        // when the populator spawns) and is covered elsewhere; the claim
        // here is only what gets stored.
        let _ = cached_generator_lines(key.clone(), move || {
            std::thread::sleep(GENERATOR_SYNC_WAIT + Duration::from_millis(20));
            Some(vec!["slow".to_string()])
        });
        wait_for_generator_cache(&key, Duration::from_secs(5));
        let stored = GENERATOR_CACHE
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .expect("populator stored the result");
        assert_eq!(stored.ttl, GENERATOR_CACHE_TTL_SLOW, "{stored:?}");
        assert_eq!(stored.outcome.as_deref(), Some(&["slow".to_string()][..]));
    }

    #[test]
    fn revalidation_serves_stale_without_waiting_sync_window() {
        // Root-cause guard for the periodic ~100ms hitch on warm large
        // generators (brew/docker/aws): once a key has a positive value,
        // crossing the TTL boundary must NOT wait on the refresh — the
        // stale value is served while it runs in the background.
        // "Returns stale" alone doesn't discriminate (the pre-fix timeout
        // path also returned stale after the window), so the discriminator
        // is structural: the call must return while the 1.5s refresh is
        // provably still running (done flag unset). No wall-clock bounds —
        // absolute timing asserts flake under shared-CI scheduler stalls.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};
        let key: GeneratorCacheKey = (vec!["<nerv:test-stale-reval>".to_string()], None);
        // Seed an already-EXPIRED positive entry (timestamp older than
        // the TTL) so this call takes the revalidation path, not a fresh
        // hit.
        let expired = Instant::now()
            .checked_sub(GENERATOR_CACHE_TTL + Duration::from_secs(1))
            .expect("clock far enough from boot");
        GENERATOR_CACHE.lock().unwrap().insert(
            key.clone(),
            GenEntry {
                at: expired,
                ttl: GENERATOR_CACHE_TTL,
                outcome: Some(vec!["cached-stale".to_string()]),
            },
        );
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        let out = cached_generator_lines(key.clone(), move || {
            std::thread::sleep(Duration::from_millis(1500));
            d.store(true, Ordering::SeqCst);
            Some(vec!["fresh-should-not-block".to_string()])
        });
        assert_eq!(
            out.as_deref(),
            Some(&["cached-stale".to_string()][..]),
            "revalidation must serve the stale value, not wait for the refresh"
        );
        assert!(
            !done.load(Ordering::SeqCst),
            "revalidation returned only after the refresh finished — it \
             waited out the sync window instead of serving stale (pre-fix \
             behavior)"
        );
        // Let the background populator finish + release its in-flight slot
        // so it can't leak into an adjacent test sharing the process.
        wait_for_generator_cache(&key, Duration::from_secs(10));
    }

    #[test]
    fn populator_serves_fast_and_stale_but_defers_slow() {
        // The shared shell behind both the generator memo and the spec
        // loader. Three behaviours. Discrimination is STRUCTURAL, not
        // wall-clock: a shared CI runner can stall this thread past any
        // absolute bound (a `<120ms` assert flaked at 156ms on macos-14),
        // so each slow case instead checks "did the call return while the
        // compute was still running?" via a done flag, with the compute
        // sleep long enough (1.5s) that scheduler noise can't blur it.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        // (1) Fast compute, no stale → lands on THIS call. The generous
        //     window makes this deterministic: recv unblocks the moment
        //     the send happens, however slowly CI schedules the thread —
        //     the window only caps waiting, it never adds any.
        let out = spawn_populator_and_maybe_wait(
            None::<Vec<u8>>,
            Duration::from_secs(10),
            || {},
            || Some(vec![1u8, 2, 3]),
        );
        assert_eq!(out, Some(vec![1, 2, 3]), "fast compute must land in window");

        // (2) Slow compute, no stale → must return None while the compute
        //     is still running (what stops a cold `aws` parse from freezing
        //     the keystroke); the compute finishes in the background.
        let done = Arc::new(AtomicBool::new(false));
        let d2 = done.clone();
        let out = spawn_populator_and_maybe_wait(
            None::<u32>,
            Duration::from_millis(50),
            || {},
            move || {
                std::thread::sleep(Duration::from_millis(1500));
                d2.store(true, Ordering::SeqCst);
                Some(7u32)
            },
        );
        assert_eq!(out, None, "slow compute must defer, not block");
        assert!(
            !done.load(Ordering::SeqCst),
            "call returned only after the compute finished — it blocked"
        );
        let stop = Instant::now() + Duration::from_secs(10);
        while !done.load(Ordering::SeqCst) && Instant::now() < stop {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            done.load(Ordering::SeqCst),
            "background compute must still finish"
        );

        // (3) Slow compute WITH a positive stale value → serve stale while
        //     the refresh is still running (the mtime-reload case).
        let done = Arc::new(AtomicBool::new(false));
        let d3 = done.clone();
        let out = spawn_populator_and_maybe_wait(
            Some(99u32),
            Duration::from_millis(50),
            || {},
            move || {
                std::thread::sleep(Duration::from_millis(1500));
                d3.store(true, Ordering::SeqCst);
                Some(1u32)
            },
        );
        assert_eq!(out, Some(99), "stale must be served immediately");
        assert!(
            !done.load(Ordering::SeqCst),
            "stale path returned only after the refresh finished — it waited"
        );
    }

    #[test]
    fn multiple_cold_generators_run_concurrently() {
        // Two cold 400ms generators on one arg: detached populators run
        // them in parallel, so both land in the cache after ~max(400ms),
        // not ~sum(800ms). The first emit spawns both (returns nothing
        // within the 50ms sync window); once both are cached a second
        // emit collects them.
        use std::time::{Duration, Instant};
        let script = |tag: &str| {
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                format!("sleep 0.4; echo prewarm-{tag}"),
            ]
        };
        let arg = Arg {
            generators: vec![
                crate::spec_parser::Generator::Template {
                    script: script("conc-gen-a"),
                },
                crate::spec_parser::Generator::Template {
                    script: script("conc-gen-b"),
                },
            ],
            ..Default::default()
        };
        let ka: GeneratorCacheKey = (script("conc-gen-a"), None);
        let kb: GeneratorCacheKey = (script("conc-gen-b"), None);
        let t0 = Instant::now();
        // First emit spawns both populators concurrently.
        let _ = emit_candidates_for_arg(&arg, "", None, None, MatchMode::Prefix, &[], false);
        wait_for_generator_cache(&ka, Duration::from_secs(3));
        wait_for_generator_cache(&kb, Duration::from_secs(3));
        let warm_elapsed = t0.elapsed();
        // Both cached now — a second emit collects them.
        let out = emit_candidates_for_arg(&arg, "", None, None, MatchMode::Prefix, &[], false);
        assert_eq!(
            out.len(),
            2,
            "both generators must contribute once warm: {out:?}"
        );
        // Parallel, not serial: compare per-generator completion instants,
        // not the wall-clock total. The total mixes in spawn, scheduling
        // and poll overshoot, so a loaded CI box can push two concurrent
        // 400ms sleeps past any fixed total (observed 806ms vs the old
        // 800ms bound on a macos-14 runner, #71 merge CI red). Completion
        // skew is load-independent: run serially, the second 400ms sleep
        // cannot start before the first finishes, so the two cache-insert
        // instants land >= 400ms apart by construction; run in parallel
        // they land together up to scheduling jitter.
        let skew = GENERATOR_CACHE
            .lock()
            .map(|c| {
                let a = c.get(&ka).map(|e| e.at);
                let b = c.get(&kb).map(|e| e.at);
                a.zip(b).map(|(a, b)| {
                    a.saturating_duration_since(b)
                        .max(b.saturating_duration_since(a))
                })
            })
            .expect("generator cache lock must not be poisoned")
            .expect("both generator cache entries must exist after wait_for");
        assert!(
            skew < Duration::from_millis(400),
            "expected concurrent cold generators, completion skew was {skew:?} (total {warm_elapsed:?})"
        );
    }

    /// Emit `arg` once to start its cold generators, wait for every one to
    /// land in the cache, then emit again and return the displays.
    fn warm_arg_displays(arg: &Arg) -> Vec<String> {
        let _ = emit_candidates_for_arg(arg, "", None, None, MatchMode::Prefix, &[], false);
        for g in &arg.generators {
            if let crate::spec_parser::Generator::Template { script } = g {
                wait_for_generator_cache(
                    &(script.clone(), None),
                    std::time::Duration::from_secs(5),
                );
            }
        }
        emit_candidates_for_arg(arg, "", None, None, MatchMode::Prefix, &[], false)
            .into_iter()
            .map(|s| s.display)
            .collect()
    }

    fn sh_template(cmd: &str) -> crate::spec_parser::Generator {
        crate::spec_parser::Generator::Template {
            script: vec!["/bin/sh".into(), "-c".into(), cmd.into()],
        }
    }

    #[test]
    fn generators_list_in_spec_order_not_interleaved() {
        // `git checkout` = [branches, tags]. Each generator used to rank its
        // own rows 1000, 999, …, so rank-equal rows of the two tied and the
        // alpha tie-break interleaved them: `1.0 | main | 0.9 | feat`.
        let arg = Arg {
            generators: vec![
                sh_template("printf 'main\\nfeat\\n' # order-branches"),
                sh_template("printf '1.0\\n0.9\\n' # order-tags"),
            ],
            ..Default::default()
        };
        assert_eq!(warm_arg_displays(&arg), ["main", "feat", "1.0", "0.9"]);
    }

    #[test]
    fn a_long_generator_stays_ahead_of_the_next_one() {
        // More rows than one band holds must not spill past the next
        // generator's first row.
        let arg = Arg {
            generators: vec![
                sh_template("seq 1 10005 | sed 's/^/z/' # band-long"),
                sh_template("echo a-next # band-next"),
            ],
            ..Default::default()
        };
        let out = warm_arg_displays(&arg);
        // A timed-out long generator would leave only `a-next` and pass
        // vacuously — require its rows first.
        assert_eq!(out.len(), 10_006, "long generator did not land");
        assert_eq!(out.last().map(String::as_str), Some("a-next"));
    }

    #[test]
    fn generator_times_out_instead_of_hanging() {
        // A generator that would only emit after 2s must be killed at the
        // GENERATOR_TIMEOUT_MS bound and return None — never freeze the
        // prompt (the failure mode behind Fig #2102 / #1838). Also assert
        // we return well before the child's 2s, proving the kill fired.
        use std::time::Instant;
        let script = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "sleep 2; echo late".to_string(),
        ];
        let t0 = Instant::now();
        let out = execute_template_generator(&script, None);
        let elapsed = t0.elapsed();
        assert!(
            out.is_none(),
            "slow generator must time out to None, got {out:?}"
        );
        assert!(
            elapsed.as_millis() < 1500,
            "must return near the {GENERATOR_TIMEOUT_MS}ms timeout, not wait \
             for the child; got {elapsed:?}"
        );
    }

    #[test]
    fn template_generator_filters_by_prefix() {
        use crate::spec_parser::{Arg, Generator, Subcommand};
        let spec = Subcommand {
            name: "x".into(),
            args: vec![Arg {
                name: Some("opt".into()),
                generators: vec![Generator::Template {
                    script: vec![
                        "/usr/bin/printf".into(),
                        "main\ndev\nfeature-a\nfeature-b\n".into(),
                    ],
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let r = complete("x feat", 6, &registry_with(spec));
        let names: Vec<_> = r.items.iter().map(|s| s.display.as_str()).collect();
        assert_eq!(names, ["feature-a", "feature-b"]);
    }

    #[test]
    fn package_json_scripts_walks_up_and_parses() {
        use std::fs;
        let tmp = std::env::temp_dir().join(format!("nerv-pkg-{}", std::process::id()));
        let nested = tmp.join("a/b/c");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            tmp.join("package.json"),
            r#"{"name":"x","scripts":{"build":"tsc","test":"vitest","dev":"vite"}}"#,
        )
        .unwrap();

        let scripts = package_json_scripts_in(&nested).expect("scripts");
        let names: Vec<&str> = scripts.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["build", "dev", "test"]);
        let test_cmd = scripts.iter().find(|(n, _)| n == "test").unwrap();
        assert_eq!(test_cmd.1, "vitest");

        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn extract_json_top_level_array_of_strings() {
        let raw = r#"["alpha","beta","gamma"]"#;
        let out = extract_json_candidates(raw).expect("parsed");
        assert_eq!(out, ["alpha", "beta", "gamma"]);
    }

    #[test]
    fn extract_json_array_of_objects_picks_name_field() {
        let raw = r#"[{"name":"main","sha":"abc"},{"name":"dev","sha":"def"}]"#;
        let out = extract_json_candidates(raw).expect("parsed");
        assert_eq!(out, ["main", "dev"]);
    }

    #[test]
    fn extract_json_gh_pr_list_picks_number() {
        let raw = r#"[{"number":42,"title":"fix x","state":"OPEN"},{"number":17,"title":"add y"}]"#;
        let out = extract_json_candidates(raw).expect("parsed");
        assert_eq!(out, ["42", "17"]);
    }

    #[test]
    fn extract_json_kubectl_items_wrapper() {
        let raw = r#"{"items":[{"metadata":{"name":"pod-1"}},{"metadata":{"name":"pod-2"}}]}"#;
        let out = extract_json_candidates(raw).expect("parsed");
        assert_eq!(out, ["pod-1", "pod-2"]);
    }

    #[test]
    fn extract_json_malformed_returns_none() {
        assert!(extract_json_candidates("not json at all").is_none());
        // valid JSON, but no array we can find
        assert!(extract_json_candidates(r#"{"foo":"bar"}"#).is_none());
    }

    /// Insertions of a completion result, in order.
    fn insertions(r: &CompleteResult) -> Vec<String> {
        r.items.iter().map(|s| s.insertion.clone()).collect()
    }

    /// Complete `line` against a disk-backed registry, giving the
    /// background parse of the root and of any subtree time to land. A
    /// cold file answers the first call with nothing by design, so a
    /// single call would test the populator's timing.
    fn wait_for(registry: &SpecRegistry, line: &str) -> Vec<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let got = insertions(&complete(line, line.len(), registry));
            if !got.is_empty() || std::time::Instant::now() >= deadline {
                return got;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// A spec split into subtree files must complete exactly like the
    /// same spec in one piece — that is the whole contract of the split,
    /// and the only way to see it is to run both through `complete`.
    #[test]
    fn a_split_spec_completes_like_the_whole_one() {
        use std::fs;
        let tmp = std::env::temp_dir().join(format!("nerv-split-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("cloud")).unwrap();

        // Root with a stub, plus the payload in its own file.
        fs::write(
            tmp.join("cloud.json"),
            r#"{"name":"cloud","subcommands":[
                 {"name":"iam","description":"identities","external":true},
                 {"name":"tiny","description":"inline"}]}"#,
        )
        .unwrap();
        fs::write(
            tmp.join("cloud/iam.json"),
            r#"{"name":"iam","description":"identities","subcommands":[
                 {"name":"create-user"},{"name":"delete-user"}]}"#,
        )
        .unwrap();
        let split = SpecRegistry::at_dir(&tmp);

        // The same spec, unsplit.
        let whole = SpecRegistry::empty();
        whole.insert(
            crate::spec_loader::parse_spec_str(
                r#"{"name":"cloud","subcommands":[
                     {"name":"iam","description":"identities","subcommands":[
                       {"name":"create-user"},{"name":"delete-user"}]},
                     {"name":"tiny","description":"inline"}]}"#,
                std::path::Path::new("<test>"),
            )
            .unwrap(),
        );

        for line in ["cloud ", "cloud ia", "cloud iam ", "cloud iam create"] {
            let want = insertions(&complete(line, line.len(), &whole));
            let got = wait_for(&split, line);
            assert_eq!(got, want, "`{line}` must complete the same either way");
        }

        fs::remove_dir_all(&tmp).ok();
    }

    /// The subtree file is not a command. It must not reach the name
    /// list, `spec list`, or the cached-name count.
    #[test]
    fn an_external_subtree_is_not_a_command_name() {
        use std::fs;
        let tmp = std::env::temp_dir().join(format!("nerv-split-names-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("cloud")).unwrap();
        fs::write(
            tmp.join("cloud.json"),
            r#"{"name":"cloud","subcommands":[{"name":"iam","external":true}]}"#,
        )
        .unwrap();
        fs::write(
            tmp.join("cloud/iam.json"),
            r#"{"name":"iam","subcommands":[{"name":"create-user"}]}"#,
        )
        .unwrap();
        let r = SpecRegistry::at_dir(&tmp);
        wait_for(&r, "cloud iam ");

        assert!(
            r.lookup_external("cloud", "iam").is_some(),
            "the subtree must be loadable by its own accessor"
        );
        assert!(
            !r.cached_names()
                .iter()
                .any(|n| n.contains('/') || n == "iam")
        );
        assert_eq!(r.dir_listing(), vec!["cloud".to_string()]);
        assert_eq!(r.len(), 1, "one command is cached, not two");

        fs::remove_dir_all(&tmp).ok();
    }

    /// The splice memo is keyed by pointer identity, not by name. Two
    /// commands sharing the registry must not see each other's spliced
    /// root, and neither must two subtrees of the same command.
    #[test]
    fn the_splice_memo_does_not_serve_the_wrong_tree() {
        use std::fs;
        let tmp = std::env::temp_dir().join(format!("nerv-split-memo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("cloud")).unwrap();
        fs::create_dir_all(tmp.join("edge")).unwrap();
        fs::write(
            tmp.join("cloud.json"),
            r#"{"name":"cloud","subcommands":[
                 {"name":"iam","external":true},{"name":"s3","external":true}]}"#,
        )
        .unwrap();
        fs::write(
            tmp.join("cloud/iam.json"),
            r#"{"name":"iam","subcommands":[{"name":"create-user"}]}"#,
        )
        .unwrap();
        fs::write(
            tmp.join("cloud/s3.json"),
            r#"{"name":"s3","subcommands":[{"name":"ls"}]}"#,
        )
        .unwrap();
        fs::write(
            tmp.join("edge.json"),
            r#"{"name":"edge","subcommands":[{"name":"iam","external":true}]}"#,
        )
        .unwrap();
        fs::write(
            tmp.join("edge/iam.json"),
            r#"{"name":"iam","subcommands":[{"name":"rotate-key"}]}"#,
        )
        .unwrap();
        let r = SpecRegistry::at_dir(&tmp);

        // Alternate: each must answer with its own subtree every time,
        // not with whatever was spliced last.
        for _ in 0..3 {
            assert_eq!(wait_for(&r, "cloud iam "), vec!["create-user".to_string()]);
            assert_eq!(wait_for(&r, "cloud s3 "), vec!["ls".to_string()]);
            assert_eq!(wait_for(&r, "edge iam "), vec!["rotate-key".to_string()]);
        }

        fs::remove_dir_all(&tmp).ok();
    }

    /// A stub name is data — it comes out of a spec file, which a user
    /// can write. It must never be joined onto a layer dir as a path.
    ///
    /// Asserted over a window, not on one call: a cold lookup answers
    /// `None` while its background parse runs, so a single call would
    /// pass with the guard removed (it did — mutation, 2026-09-18). The
    /// positive control in the same window proves the window is long
    /// enough for a load to land.
    /// The primary lookup key comes from the typed command word, so it
    /// can carry separators — it must never join outside the layer dir.
    /// The composite `{stem}/{sub}` key stays legal: both segments are
    /// plain stems. Sync: `resolve_spec_file` answers directly, so no
    /// load window is needed.
    #[test]
    fn primary_lookup_key_cannot_escape_the_layer_dir() {
        use std::fs;
        let tmp = std::env::temp_dir().join(format!("nerv-resolve-escape-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        // Layer is `inner`; the escape target sits one level up from it.
        fs::create_dir_all(tmp.join("inner")).unwrap();
        fs::write(tmp.join("evil.json"), r#"{"name":"evil"}"#).unwrap();
        fs::write(tmp.join("inner/git.json"), r#"{"name":"git"}"#).unwrap();
        let dirs = vec![tmp.join("inner")];
        for bad in [
            "../evil",
            "/etc/passwd",
            "..",
            ".",
            "",
            "a/b/c",
            "a\\b",
            "a\0b",
        ] {
            assert!(
                SpecRegistry::resolve_spec_file(&dirs, bad).is_none(),
                "`{bad:?}` resolved — a typed word reached the filesystem as a path"
            );
        }
        // Legit keys still hit.
        assert!(SpecRegistry::resolve_spec_file(&dirs, "git").is_some());
        // Composite stem/sub still hits.
        fs::create_dir_all(tmp.join("inner/cloud")).unwrap();
        fs::write(tmp.join("inner/cloud/iam.json"), r#"{"name":"iam"}"#).unwrap();
        assert!(SpecRegistry::resolve_spec_file(&dirs, "cloud/iam").is_some());
        // A symlink inside the layer pointing out falls through.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.join("evil.json"), tmp.join("inner/link.json")).unwrap();
            assert!(
                SpecRegistry::resolve_spec_file(&dirs, "link").is_none(),
                "symlink served bytes from outside the layer"
            );
            // …to the next layer, not to a miss: the bundled twin serves.
            fs::create_dir_all(tmp.join("inner2")).unwrap();
            fs::write(tmp.join("inner2/link.json"), r#"{"name":"link"}"#).unwrap();
            let two = vec![tmp.join("inner"), tmp.join("inner2")];
            let (served, _) =
                SpecRegistry::resolve_spec_file(&two, "link").expect("fallthrough serves");
            assert_eq!(served, tmp.join("inner2/link.json"));
        }
        fs::remove_dir_all(&tmp).ok();
    }

    /// `complete_in` threads `cwd` to filesystem generators: `npm run`
    /// surfaces the scripts of the nearest `package.json` above `cwd`.
    /// A hand-built npm spec (the `insert` seam) with a
    /// `PackageJsonScripts` arg, completed with `cwd=Some(tmp)`.
    #[test]
    fn complete_in_uses_cwd_for_package_json_scripts() {
        use std::fs;
        let tmp = std::env::temp_dir().join(format!("nerv-pin-npm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(
            tmp.join("package.json"),
            r#"{"scripts":{"dev":"vite","build":"tsc"}}"#,
        )
        .unwrap();
        let npm = Subcommand {
            name: "npm".into(),
            subcommands: vec![Subcommand {
                name: "run".into(),
                args: vec![Arg {
                    name: Some("script".into()),
                    is_optional: true,
                    generators: vec![crate::spec_parser::Generator::PackageJsonScripts],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let r = SpecRegistry::empty();
        r.insert(npm);
        let line = "npm run d";
        let out = complete_in(line, line.len(), &r, Some(&tmp), MatchMode::Prefix, None);
        let got = insertions(&out);
        assert!(
            got.iter().any(|s| s == "dev"),
            "`dev` script missing for cwd {tmp:?}: {got:?}"
        );
        assert!(
            !got.iter().any(|s| s == "build"),
            "prefix `d` must filter `build` out: {got:?}"
        );
        fs::remove_dir_all(&tmp).ok();
    }

    /// `package_json_scripts` walks up to the nearest `package.json`
    /// and returns `None` (not a panic, not `/`'s) when there is none.
    #[test]
    fn package_json_scripts_walk_up_and_missing() {
        use std::fs;
        let tmp = std::env::temp_dir().join(format!("nerv-pin-walkup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("a").join("b")).unwrap();
        fs::write(
            tmp.join("a").join("package.json"),
            r#"{"scripts":{"lint":"eslint"}}"#,
        )
        .unwrap();
        let scripts = package_json_scripts(Some(&tmp.join("a").join("b")))
            .expect("walk-up finds a/package.json");
        assert!(scripts.iter().any(|(n, _)| n == "lint"));
        assert!(package_json_scripts(Some(&tmp.join("lonely"))).is_none());
        fs::remove_dir_all(&tmp).ok();
    }

    /// Slice 04 (perf A, item 4): a big directory lists every row, in the
    /// same order, but only the leading rows pay a `stat` for their size —
    /// the daemon shows at most 500 rows (`MAX_SUGGESTIONS`).
    #[test]
    fn listing_reads_bounded_filepaths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let total = 505;
        for i in 0..total {
            std::fs::write(dir.path().join(format!("f{i:04}")), b"x").unwrap();
        }
        let rows = filepaths_at(Some(dir.path()), "", false).expect("listing");
        assert_eq!(rows.len(), total, "every row stays");
        let names: Vec<&str> = rows.iter().map(|r| r.1.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "order unchanged");
        assert!(
            rows[..500].iter().all(|r| r.2.is_some()),
            "leading rows keep their size"
        );
        assert!(
            rows[500..].iter().all(|r| r.2.is_none()),
            "rows past the shown window must not be stat'ed"
        );
    }

    /// Slice 04 (perf A, item 7): `package_json_deps` re-reads the file
    /// only when its mtime moves, like `package_json_scripts`.
    #[test]
    fn listing_reads_bounded_package_json_deps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pkg = dir.path().join("package.json");
        std::fs::write(&pkg, r#"{"dependencies":{"alpha":"1"}}"#).unwrap();
        let stamp = std::fs::metadata(&pkg).unwrap().modified().unwrap();
        let names = |deps: Option<Vec<(String, &'static str)>>| {
            deps.unwrap_or_default()
                .into_iter()
                .map(|d| d.0)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(package_json_deps(Some(dir.path()))), ["alpha"]);
        // Same mtime: the cached parse answers, the file is not re-read.
        // Same length as before, so only the mtime can tell them apart.
        std::fs::write(&pkg, r#"{"dependencies":{"omega":"1"}}"#).unwrap();
        let f = std::fs::File::options().write(true).open(&pkg).unwrap();
        f.set_modified(stamp).unwrap();
        assert_eq!(names(package_json_deps(Some(dir.path()))), ["alpha"]);
        // A newer mtime is a rewrite: re-read.
        f.set_modified(stamp + std::time::Duration::from_secs(2))
            .unwrap();
        assert_eq!(names(package_json_deps(Some(dir.path()))), ["omega"]);
    }

    /// Slice 04 (perf A, item 7): the zsh-z `~/.z` fallback re-reads the
    /// file only when its mtime moves.
    #[test]
    fn listing_reads_bounded_z_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let z = dir.path().join("z");
        std::fs::write(&z, "/home/u/alpha|3|1700000000\n").unwrap();
        let stamp = std::fs::metadata(&z).unwrap().modified().unwrap();
        let paths = || {
            z_file_rows(&z)
                .unwrap_or_default()
                .into_iter()
                .map(|r| r.1)
                .collect::<Vec<_>>()
        };
        assert_eq!(paths(), ["/home/u/alpha"]);
        // Same length as before, so only the mtime can tell them apart.
        std::fs::write(&z, "/home/u/omega|3|1700000000\n").unwrap();
        let f = std::fs::File::options().write(true).open(&z).unwrap();
        f.set_modified(stamp).unwrap();
        assert_eq!(
            paths(),
            ["/home/u/alpha"],
            "same mtime answers from the cache"
        );
        f.set_modified(stamp + std::time::Duration::from_secs(2))
            .unwrap();
        assert_eq!(paths(), ["/home/u/omega"], "a newer mtime re-reads");
    }

    /// `zoxide_via_z_file` parses `path|score|time` rows; a missing file
    /// is `None`, and an emptied `ZSHZ_DATA` falls through without
    /// panicking. (Single test fn: the env var is process-global.)
    #[test]
    fn zoxide_file_parsing_handles_io_edges() {
        use std::env;
        use std::fs;
        let tmp = std::env::temp_dir().join(format!("nerv-pin-zoxide-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let zfile = tmp.join("z");
        fs::write(
            &zfile,
            "/home/u/proj|12.5|1700000000\n/home/u/other|3|1700000001\n",
        )
        .unwrap();
        let prev = env::var("ZSHZ_DATA").ok();
        unsafe { env::set_var("ZSHZ_DATA", &zfile) };
        let rows = zoxide_via_z_file().expect("readable z file parses");
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows.iter().any(|(_, p, _)| p.ends_with("proj")));
        unsafe { env::set_var("ZSHZ_DATA", tmp.join("absent")) };
        assert!(
            zoxide_via_z_file().is_none(),
            "missing z file must be None, not a panic"
        );
        unsafe { env::set_var("ZSHZ_DATA", "") };
        // Empty var falls through to $HOME/.z: the value depends on the
        // runner's HOME, so this pins only "does not panic".
        let _ = zoxide_via_z_file();
        let _ = z_history_file();
        match prev {
            Some(v) => unsafe { env::set_var("ZSHZ_DATA", v) },
            None => unsafe { env::remove_var("ZSHZ_DATA") },
        }
        fs::remove_dir_all(&tmp).ok();
    }

    /// An overrunning generator is killed at the timeout: `sleep 5`
    /// answers `None` in well under 5s (and `wait()` inside reaps it —
    /// no zombie by construction).
    #[test]
    fn spawn_with_timeout_kills_overrunning_child() {
        use std::process::Command;
        use std::time::{Duration, Instant};
        let start = Instant::now();
        assert!(spawn_with_timeout(Command::new("sh").args(["-c", "sleep 5"]), 8192).is_none());
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "overrunner not killed promptly"
        );
    }

    /// Slice 03 (perf A, item 6): a timeout kills the whole process group,
    /// not just `sh` — a grandchild holding the stdout pipe would
    /// otherwise outlive it along with the reader thread. The test reads
    /// the grandchild's pid from a file and waits for it to vanish.
    #[test]
    fn timeout_kills_process_group() {
        use std::process::Command;
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("pid");
        let mut command = Command::new("sh");
        command.arg("-c").arg(format!(
            "sleep 30 & echo $! > '{}'; wait",
            pid_file.display()
        ));
        assert!(spawn_with_timeout(&mut command, 8192).is_none());
        let pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .expect("sh wrote the grandchild pid")
            .trim()
            .parse()
            .expect("a pid");
        let stop = Instant::now() + Duration::from_secs(5);
        // SAFETY: signal 0 only probes whether the pid exists.
        let alive = || unsafe { libc::kill(pid, 0) } == 0;
        while alive() && Instant::now() < stop {
            std::thread::sleep(Duration::from_millis(20));
        }
        let survived = alive();
        if survived {
            // SAFETY: the pid is the test's own `sleep`; don't leak it.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(!survived, "the grandchild outlived the generator timeout");
    }

    /// A child that closes stdout and runs on must not hold the populator
    /// (and its key's in-flight slot) past the generator timeout.
    #[test]
    fn spawn_with_timeout_bounds_wait_after_eof() {
        use std::process::Command;
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let out = spawn_with_timeout(Command::new("sh").args(["-c", "exec >&-; sleep 5"]), 8192);
        assert_eq!(
            out,
            Some(Vec::new()),
            "the closed stdout is an empty capture"
        );
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "waited for the lingering child past the timeout"
        );
    }

    /// A generator emitting fast output must not fill the daemon heap:
    /// the capture stays bounded even when the child writes megabytes.
    #[test]
    fn spawn_with_timeout_bounds_fast_output() {
        use std::process::Command;
        let buf = spawn_with_timeout(
            Command::new("sh").args(["-c", "head -c 1000000 /dev/zero"]),
            8192,
        )
        .expect("a fast producer is captured");
        assert!(
            buf.len() <= 256 * 1024,
            "unbounded generator capture: {} bytes",
            buf.len()
        );
        assert!(!buf.is_empty());
    }
    /// `set_derivation` swaps the write target and flips the gate as
    /// one generation: enabling appends the target last, re-enabling
    /// never duplicates, disabling strips it back out. Pure path ops —
    /// no FS touch.
    #[test]
    fn set_derivation_swaps_target_and_gate() {
        let a = std::path::PathBuf::from("/tmp/nerv-pin-layers-a");
        let b = std::path::PathBuf::from("/tmp/nerv-pin-layers-b");
        let r = SpecRegistry::at_dirs(std::slice::from_ref(&a));
        assert!(!r.derivation_enabled());
        assert_eq!(r.layer_dirs(), vec![a.clone()]);
        r.set_derivation(Some(b.clone()));
        assert!(r.derivation_enabled());
        assert_eq!(r.layer_dirs(), vec![a.clone(), b.clone()]);
        r.set_derivation(Some(b.clone()));
        assert_eq!(r.layer_dirs(), vec![a.clone(), b.clone()]);
        r.set_derivation(None);
        assert!(!r.derivation_enabled());
        assert_eq!(r.layer_dirs(), vec![a.clone()]);
    }

    #[test]
    fn an_external_name_cannot_escape_the_spec_dir() {
        use std::fs;
        use std::time::{Duration, Instant};
        let tmp = std::env::temp_dir().join(format!("nerv-split-escape-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("cloud")).unwrap();
        // The escape target: one level up from the subtree dir.
        fs::write(tmp.join("git.json"), r#"{"name":"git"}"#).unwrap();
        fs::write(tmp.join("cloud.json"), r#"{"name":"cloud"}"#).unwrap();
        fs::write(tmp.join("cloud/iam.json"), r#"{"name":"iam"}"#).unwrap();
        let r = SpecRegistry::at_dir(&tmp);

        let window = Duration::from_millis(500);
        let deadline = Instant::now() + window;
        let mut control = false;
        while Instant::now() < deadline {
            control |= r.lookup_external("cloud", "iam").is_some();
            for bad in ["../git", "a/b", "..", ".", ""] {
                assert!(
                    r.lookup_external("cloud", bad).is_none(),
                    "`{bad}` resolved — a stub name reached the filesystem as a path"
                );
                assert!(r.lookup_external(bad, "iam").is_none(), "`{bad}` as a stem");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            control,
            "the window must be long enough for a real subtree to load"
        );

        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn lookup_hot_reloads_after_mtime_change() {
        use std::fs;
        use std::thread::sleep;
        use std::time::Duration;
        let tmp = std::env::temp_dir().join(format!("nerv-hot-reload-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("widget.json");
        fs::write(&path, r#"{"name":"widget","description":"v1"}"#).unwrap();

        let r = SpecRegistry::at_dir(&tmp);
        let v1 = r.lookup("widget").expect("v1");
        assert_eq!(v1.description.as_deref(), Some("v1"));

        // Bump mtime by at least 1s (filesystem coarse-grained on some
        // systems) and rewrite with v2 content.
        sleep(Duration::from_secs(1));
        fs::write(&path, r#"{"name":"widget","description":"v2"}"#).unwrap();

        // Reload is now off the keystroke path (stale-while-revalidate): the
        // first lookup after the mtime bump serves the old v1 spec while a
        // background thread re-parses, so v2 lands on a subsequent lookup.
        // Poll for it rather than asserting on the immediate return.
        let v2 = wait_for_lookup(&r, "widget", Duration::from_secs(2), |s| {
            s.as_ref()
                .is_some_and(|sp| sp.description.as_deref() == Some("v2"))
        })
        .expect("v2 should load after reload");
        assert_eq!(v2.description.as_deref(), Some("v2"));

        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn lazy_lookup_reads_from_disk_on_miss() {
        let dir = workspace_fixture_specs_dir();
        let r = SpecRegistry::at_dir(&dir);
        assert!(r.is_empty(), "registry should start empty (lazy)");
        // First lookup reads from disk + caches.
        let git = r.lookup("git").expect("git fixture should load");
        assert_eq!(git.name, "git");
        assert!(!r.is_empty(), "cache should populate after lookup");
        // Negative cache: missing binary stays missing without retry.
        assert!(r.lookup("nonexistent-binary").is_none());
        assert!(r.lookup("nonexistent-binary").is_none()); // 2nd hit ok too
    }

    /// Producer and consumer of the "no spec for …" reason must agree.
    /// The engine writes it here and the daemon's miss tally reads it
    /// back with `no_spec_binary`; if either side drifts, the tally
    /// silently stops counting. Round-trip through the real pipeline so
    /// the test breaks on a format change, not just on the helper.
    fn cmd_names() -> CommandNames {
        CommandNames::from_parts(
            vec!["zeph".into(), "git".into()],
            vec!["docker".into(), "git".into(), "gitk".into(), "zeph".into()],
            // `w` is a real one-letter binary on macOS.
            vec!["w".into(), "zcat".into(), "zsh".into()],
        )
    }

    /// Shell function·alias names are the fourth source of first-token
    /// candidates (plan slice 02): they complete like any other name,
    /// count as complete once fully typed, and carry the shell-function
    /// description (the widget rewrites alias rows to `alias → body`).
    #[test]
    fn shell_names_complete_from_the_fourth_source() {
        let names = CommandNames::from_shared(
            Vec::new(),
            Arc::new(vec![]),
            Arc::new(vec![]),
            Arc::new(vec!["p10k".to_string(), "g".to_string()]),
        );
        let items = complete_command_name("p1", &names);
        assert!(
            items.iter().any(
                |s| s.insertion == "p10k" && s.description.as_deref() == Some("shell function")
            ),
            "shell names must be offered with the shell-function desc: {items:?}"
        );
        // A fully typed shell name is complete → no rows (exit-4 silence).
        assert!(complete_command_name("p10k", &names).is_empty());
        assert!(names.is_complete_name("p10k"));
        // Nothing leaks into unrelated prefixes.
        assert!(complete_command_name("zzz", &names).is_empty());
    }

    fn cmd_complete(line: &str, names: &CommandNames) -> CompleteResult {
        let r = SpecRegistry::at_dir(&workspace_fixture_specs_dir());
        let out = complete_in(
            line,
            line.len(),
            &r,
            None,
            MatchMode::Prefix,
            Some(&|| names.clone()),
        );
        assert!(
            r.is_empty(),
            "the first-token path must not populate the spec cache"
        );
        out
    }

    /// While the command name itself is being typed the registry is not
    /// consulted at all — the rows come from the name list. A lookup
    /// would be a cold miss on every partial (`ze`, `zep`): a PATH scan
    /// and, with derivation on, a `--help` spawn for any prefix that
    /// happens to be a real binary.
    #[test]
    fn typing_the_command_name_does_not_look_up_a_spec() {
        let names = cmd_names();
        let out = cmd_complete("zep", &names);
        assert_eq!(
            out.items
                .iter()
                .map(|s| s.insertion.as_str())
                .collect::<Vec<_>>(),
            ["zeph"]
        );

        // A completed name followed by a space is the subcommand case.
        let r = SpecRegistry::at_dir(&workspace_fixture_specs_dir());
        let out = complete("git ", 4, &r);
        assert!(!out.items.is_empty(), "{:?}", out.reason);
    }

    /// PATH rows are the fallback source, so the scan must yield real
    /// commands only: a directory, a data file and an unreadable entry
    /// are not commands, and a name found twice is still one row.
    #[test]
    fn executables_in_keeps_only_runnable_names() {
        use std::os::unix::fs::PermissionsExt;

        let first = tempfile::tempdir().expect("tempdir");
        let second = tempfile::tempdir().expect("tempdir");
        let exe = |dir: &std::path::Path, name: &str| {
            let p = dir.join(name);
            std::fs::write(&p, "#!/bin/sh\n").expect("write");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        };
        exe(first.path(), "zeph");
        exe(first.path(), "git");
        // A real PATH carries these; inserting one verbatim would leave
        // a broken command line.
        exe(first.path(), "zsh (qterm)");
        exe(first.path(), "weird$name");
        exe(first.path(), "-x"); // would parse as a flag once inserted
        exe(first.path(), "FOO=bar"); // would parse as an assignment
        exe(second.path(), "zeph"); // shadowed by the earlier dir
        exe(second.path(), "brew");
        std::fs::write(first.path().join("notes.txt"), "data").expect("write");
        std::fs::create_dir(first.path().join("subdir")).expect("mkdir");
        // A symlink is judged by its target, like the shell does.
        std::os::unix::fs::symlink(first.path().join("git"), second.path().join("g")).expect("ln");

        let dirs = vec![first.path().to_path_buf(), second.path().to_path_buf()];
        assert_eq!(executables_in(&dirs), ["brew", "g", "git", "zeph"]);
    }

    /// An empty entry means the cwd, which is not a place to look for
    /// command names. A directory that does not exist *yet* is kept:
    /// the daemon outlives the shells that create them.
    #[test]
    fn path_dirs_drops_empty_entries_but_keeps_absent_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().to_string_lossy().to_string();
        let later = dir.path().join("not-yet");
        let parsed = path_dirs(&format!("{real}::{}", later.to_string_lossy()));
        assert_eq!(parsed, vec![dir.path().to_path_buf(), later.clone()]);
        // Reading one that is missing is a no-op, not an error.
        assert!(executables_in(&[later]).is_empty());
    }

    /// The name list costs a stat per spec layer plus the stem clone, so
    /// the engine builds it only where it can answer from it: the first
    /// token (including after `&&` and behind a wrapper) and a command
    /// word with no spec. An ordinary keystroke never pays for it.
    #[test]
    fn name_list_is_built_only_where_it_is_used() {
        use std::cell::Cell;
        let names = cmd_names();
        let r = SpecRegistry::at_dir(&workspace_fixture_specs_dir());
        let builds = |line: &str| {
            let calls = Cell::new(0);
            let build = || {
                calls.set(calls.get() + 1);
                names.clone()
            };
            let out = complete_in(line, line.len(), &r, None, MatchMode::Prefix, Some(&build));
            (calls.get(), out)
        };
        // `sudo doc` is two tokens, but the wrapper has no spec of its
        // own — the engine drops it and completes the command it runs.
        for line in ["gi", "git c && gi", "sudo doc", "env FOO=1 gi", "zpeh x"] {
            let (calls, out) = builds(line);
            assert_eq!(calls, 1, "{line:?} should build the list once");
            assert!(!out.items.is_empty(), "{line:?} should yield rows");
        }
        for line in ["git ", "git ch", "echo \"gi"] {
            assert_eq!(builds(line).0, 0, "{line:?} must not build the list");
        }
    }

    /// Without a name list (the plain `complete` entry point) the first
    /// token still yields nothing — and the reason must not look like a
    /// spec miss, or the daemon tally would record typo noise.
    #[test]
    fn command_name_without_a_name_list_is_still_empty() {
        let r = SpecRegistry::at_dir(&workspace_fixture_specs_dir());
        let out = complete("gi", 2, &r);
        assert!(out.items.is_empty());
        assert_eq!(out.reason.as_deref(), Some("typing command name"));
        assert_eq!(no_spec_binary(out.reason.as_deref().unwrap()), None);
        assert!(r.is_empty(), "no lookup may have populated the cache");
    }

    /// Frecent names first (the user picked them before), then spec
    /// stems in alpha order. A name carried by both sources appears
    /// once.
    #[test]
    fn command_name_orders_frecent_before_stems_and_dedupes() {
        let names = cmd_names();
        let out = cmd_complete("gi", &names);
        // `git` sits in both lists: it must appear once, and carry the
        // frecent label. Both stems are alphabetical, so the insertions
        // alone read the same under any source order.
        let rows: Vec<(&str, &str)> = out
            .items
            .iter()
            .map(|s| (s.insertion.as_str(), s.description.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(rows, [("git", "recent"), ("gitk", "spec")]);
    }

    /// One letter does not open the whole of `PATH`, only what ran before;
    /// and a line in the history is no proof its tool is still there.
    #[test]
    fn a_path_name_that_ran_before_is_offered_from_its_first_letter() {
        let path = ["tig", "tiff2pdf", "w"].map(String::from).to_vec();
        let names = CommandNames::from_parts(vec![], vec!["tar".into()], path)
            .with_ran(["tig", "tgone", "w"].map(String::from).into());
        let rows = |p: &str| -> Vec<String> {
            let out = complete_command_name(p, &names);
            out.into_iter().map(|s| s.insertion).collect()
        };
        assert_eq!(rows("t"), ["tar", "tig"]);
        assert_eq!(rows("ti"), ["tig", "tiff2pdf"]);
    }

    /// The whole point of the feature: the top of `misses.tsv` is typos
    /// (`zpeh` 14, `yanr` 5, `gitp` 5), which prefix matching can never
    /// reach. One row, labelled so the user sees it is a correction.
    #[test]
    fn a_typo_offers_the_name_it_meant() {
        let names = cmd_names();
        let out = cmd_complete("zpeh", &names);
        assert_eq!(
            out.items
                .iter()
                .map(|s| (s.insertion.as_str(), s.description.as_deref().unwrap_or("")))
                .collect::<Vec<_>>(),
            [("zeph", "did you mean")]
        );
    }

    /// Worked examples, not a re-derivation of the implementation:
    /// `kitten`/`sitting` is the textbook 3, `ab`/`ba` is the one
    /// transposition, and `ca`/`abc` is 3 under optimal string
    /// alignment (true Damerau would say 2) — pinning which variant
    /// this is.
    #[test]
    fn edit_distance_matches_worked_examples() {
        for (a, b, expected) in [
            ("abc", "abc", 0),
            ("ab", "ba", 1),
            ("kitten", "sitting", 3),
            ("ca", "abc", 3),
            ("", "abc", 3),
        ] {
            let a_chars: Vec<char> = a.chars().collect();
            assert_eq!(
                damerau_levenshtein_within(&a_chars, b, 9),
                Some(expected),
                "{a} -> {b}"
            );
        }
        // Over budget reports nothing rather than the distance.
        let kitten: Vec<char> = "kitten".chars().collect();
        assert_eq!(damerau_levenshtein_within(&kitten, "sitting", 2), None);
    }

    /// A transposition is the most common typo shape in the tally
    /// (`yanr`, `pmpm`), so plain Levenshtein would miss it.
    #[test]
    fn transposed_letters_are_one_edit_away() {
        let names = CommandNames::from_parts(vec![], vec!["yarn".into()], vec![]);
        assert_eq!(did_you_mean("yanr", &names), Some("yarn"));
        // Until the PATH scan lands, `yanr` could be a binary nobody has
        // listed yet (`pnpm` read as a typo of `npm` right after boot).
        let pending = names.clone().with_path_pending(true);
        assert_eq!(did_you_mean("yanr", &pending), None);
    }

    /// A correction only makes sense when prefix matching came up
    /// empty. Offering one alongside real matches would push a guess
    /// into a list the user is already narrowing.
    #[test]
    fn a_prefix_that_matches_gets_no_correction() {
        let names = cmd_names();
        let out = cmd_complete("gi", &names);
        assert!(!out.items.is_empty(), "the prefix must still match");
        assert!(
            out.items
                .iter()
                .all(|s| s.description.as_deref() != Some("did you mean")),
            "{:?}",
            out.items
        );
    }

    /// Two names the same distance away: the one the user has actually
    /// run wins, because it is the better guess about intent.
    #[test]
    fn a_tie_goes_to_the_name_the_user_has_run() {
        // `horn` and `yarn` are both one edit from `yorn`; only the
        // source order separates them.
        let names = CommandNames::from_parts(
            vec!["yarn".into()],
            vec!["horn".into(), "yarn".into()],
            vec![],
        );
        assert_eq!(did_you_mean("yorn", &names), Some("yarn"));
    }

    /// Six characters is where the budget widens to two edits — the
    /// boundary itself, not the lengths either side of it.
    #[test]
    fn six_characters_is_where_two_edits_are_allowed() {
        assert_eq!(typo_distance_budget(5), Some(1));
        assert_eq!(typo_distance_budget(6), Some(2));
        let names = CommandNames::from_parts(vec![], vec!["docker".into()], vec![]);
        // `dokcre` is two edits from `docker`; a five-letter input that
        // far away gets nothing.
        assert_eq!(did_you_mean("dokcre", &names), Some("docker"));
        let short = CommandNames::from_parts(vec![], vec!["brew".into()], vec![]);
        assert_eq!(did_you_mean("breq2", &short), None);
    }

    /// Short inputs are prefixes far more often than typos, and at two
    /// characters almost every name is one edit away.
    #[test]
    fn short_inputs_are_never_corrected() {
        let names = cmd_names();
        assert_eq!(did_you_mean("zp", &names), None);
        // Distance grows with length: two edits need a long input.
        assert_eq!(did_you_mean("dokcer2", &names), Some("docker"));
        assert_eq!(did_you_mean("dokce", &names), None);
    }

    /// Two letters get one shape only: a run name missing its last letter.
    #[test]
    fn two_letters_correct_only_a_run_name_missing_its_last_letter() {
        let run = |frecent: &[&str], stems: &[&str]| {
            CommandNames::from_parts(
                frecent.iter().map(|s| s.to_string()).collect(),
                stems.iter().map(|s| s.to_string()).collect(),
                vec![],
            )
        };
        assert_eq!(did_you_mean("gi", &run(&["git"], &[])), Some("git"));
        assert_eq!(did_you_mean("gi", &run(&[], &["git"])), None, "stems never");
        assert_eq!(did_you_mean("ig", &run(&["git"], &[])), None, "not a cut");
        assert_eq!(
            did_you_mean("gi", &run(&["gitk"], &[])),
            None,
            "one letter only"
        );
        assert_eq!(
            did_you_mean("gi", &run(&["git", "gix"], &[])),
            None,
            "ambiguous"
        );
        assert_eq!(did_you_mean("gi", &run(&["gi"], &[])), None, "no-op");
    }

    /// PATH is thousands of names, so something is always one edit away
    /// — a correction drawn from it would be a confident wrong answer.
    #[test]
    fn corrections_never_come_from_path() {
        let names = CommandNames::from_parts(vec![], vec![], vec!["zcat".into()]);
        assert_eq!(did_you_mean("zcta", &names), None);
    }

    /// The PATH floor governs the exact-name guard too. `w` is a real
    /// binary, but at one character PATH is not a source — silencing
    /// the popup there would take the `watch`/`which` rows with it.
    #[test]
    fn a_one_letter_path_binary_does_not_silence_the_popup() {
        let names = CommandNames::from_parts(
            vec![],
            vec!["watch".into(), "which".into()],
            vec!["w".into()],
        );
        let out = cmd_complete("w", &names);
        assert_eq!(
            out.items
                .iter()
                .map(|s| s.insertion.as_str())
                .collect::<Vec<_>>(),
            ["watch", "which"]
        );
    }

    /// An exactly-typed known name returns nothing. The popup's default
    /// selection is the first row for a partial token (CLAUDE.md §4), so
    /// leaving `gitk` on screen would make `git<Enter>` insert `gitk`.
    #[test]
    fn exact_command_name_offers_nothing() {
        let names = cmd_names();
        let out = cmd_complete("git", &names);
        assert!(out.items.is_empty(), "{:?}", out.items);
        assert_eq!(out.reason.as_deref(), Some("command name complete"));
        assert_eq!(no_spec_binary(out.reason.as_deref().unwrap()), None);
    }

    /// One character is enough for the spec-stem source — the stem list
    /// is ~700 entries. PATH holds thousands, so it needs two: a bare
    /// `z` would bury the known commands under every binary installed
    /// on the machine.
    #[test]
    fn single_char_command_name_prefix_skips_path() {
        let names = cmd_names();
        let out = cmd_complete("z", &names);
        assert_eq!(
            out.items
                .iter()
                .map(|s| s.insertion.as_str())
                .collect::<Vec<_>>(),
            ["zeph"]
        );

        // Two characters let PATH in, after the stems.
        let out = cmd_complete("zc", &names);
        assert_eq!(
            out.items
                .iter()
                .map(|s| (s.insertion.as_str(), s.description.as_deref().unwrap_or("")))
                .collect::<Vec<_>>(),
            [("zcat", "bin")]
        );
    }

    /// The engine already ordered these rows (frecency, then source).
    /// `rank_by_frecency` keys on the first word — which is the prefix
    /// being typed — so re-ranking would be meaningless noise.
    #[test]
    fn command_name_rows_are_source_ranked() {
        let names = cmd_names();
        let out = cmd_complete("gi", &names);
        assert!(!out.items.is_empty());
        assert!(out.items.iter().all(|s| s.source_ranked));
    }

    fn complete_after_space(line: &str, names: Option<&CommandNames>) -> CompleteResult {
        let r = SpecRegistry::at_dir(&workspace_fixture_specs_dir());
        match names {
            Some(n) => complete_in(
                line,
                line.len(),
                &r,
                None,
                MatchMode::Prefix,
                Some(&|| n.clone()),
            ),
            None => complete_in(line, line.len(), &r, None, MatchMode::Prefix, None),
        }
    }

    fn only_correction(out: &CompleteResult) -> (&str, Option<ReplaceSpan>) {
        assert_eq!(out.items.len(), 1, "{:?}", out);
        let row = &out.items[0];
        assert_eq!(row.description.as_deref(), Some("did you mean"));
        (row.insertion.as_str(), row.replace)
    }

    /// Past the space a typo'd command word still gets its correction,
    /// and the row names the span of the command word so accepting it
    /// keeps the arguments (`zpeh li` → `zeph li`).
    #[test]
    fn unknown_command_word_after_space_offers_a_correction() {
        let names = cmd_names();
        let out = complete_after_space("zpeh li", Some(&names));
        assert_eq!(
            only_correction(&out),
            ("zeph", Some(ReplaceSpan { start: 0, end: 4 }))
        );
        assert_eq!(out.reason, None);
    }

    /// A wrapper stays put: only the wrapped command word is replaced.
    #[test]
    fn correction_span_skips_wrapper_commands() {
        let names = cmd_names();
        let out = complete_after_space("sudo zpeh x", Some(&names));
        assert_eq!(
            only_correction(&out),
            ("zeph", Some(ReplaceSpan { start: 5, end: 9 }))
        );
    }

    /// The span counts characters: the widget indexes `$BUFFER` by
    /// character, and `한` before the segment is three bytes.
    #[test]
    fn correction_span_is_in_characters() {
        let names = cmd_names();
        let out = complete_after_space("echo 한 && zpeh x", Some(&names));
        assert_eq!(
            only_correction(&out),
            ("zeph", Some(ReplaceSpan { start: 10, end: 14 }))
        );
    }

    /// A real binary without a spec is not a typo, however close it is
    /// to a known name — it keeps the "no spec" reason, which is what
    /// the miss tally counts.
    #[test]
    fn a_known_command_word_gets_no_correction() {
        let names = CommandNames::from_parts(vec![], vec!["zeph".into()], vec!["zepf".into()]);
        let out = complete_after_space("zepf x", Some(&names));
        assert!(out.items.is_empty(), "{:?}", out.items);
        assert_eq!(no_spec_binary(out.reason.as_deref().unwrap()), Some("zepf"));
    }

    /// A command run by path is the file the user chose, never a name
    /// typo — `./zeph` (two edits from `zeph`) must not become `zeph`.
    #[test]
    fn a_path_command_word_gets_no_correction() {
        let names = cmd_names();
        for line in ["./zeph x", "b/zeph x"] {
            let out = complete_after_space(line, Some(&names));
            assert!(out.items.is_empty(), "{line:?}: {:?}", out.items);
        }
    }

    /// A word whose spec is still loading (a real binary mid-`--help`
    /// derivation) is not a settled unknown, so it gets no guess.
    #[test]
    fn a_command_word_still_loading_gets_no_correction() {
        let names = cmd_names();
        let r = SpecRegistry::at_dir(&workspace_fixture_specs_dir());
        r.inflight.lock().unwrap().insert("zpeh".into());
        let line = "zpeh x";
        let out = complete_in(
            line,
            line.len(),
            &r,
            None,
            MatchMode::Prefix,
            Some(&|| names.clone()),
        );
        assert!(r.is_loading("zpeh"));
        assert!(out.items.is_empty(), "{:?}", out.items);
        // M2: a loading word reports `loading:*`, not a settled miss —
        // the miss tally (`no_spec_binary`) must not match it.
        let reason = out.reason.expect("loading carries a reason");
        assert_eq!(loading_kind(&reason), Some("derived"));
        assert_eq!(no_spec_binary(&reason), None);
    }

    fn fuzzy_spec_dir(name: &str, subcommands: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let subs: Vec<String> = subcommands
            .iter()
            .map(|s| format!("{{\"name\": \"{s}\"}}"))
            .collect();
        std::fs::write(
            dir.path().join(format!("{name}.json")),
            format!(
                "{{\"name\": \"{name}\", \"subcommands\": [{}]}}",
                subs.join(", ")
            ),
        )
        .expect("write spec");
        dir
    }

    fn fuzzy_rows(dir: &tempfile::TempDir, line: &str) -> Vec<String> {
        let r = SpecRegistry::at_dir(dir.path());
        complete_in(line, line.len(), &r, None, MatchMode::Fuzzy, None)
            .items
            .into_iter()
            .map(|s| s.insertion)
            .collect()
    }

    /// Fuzzy matching lets a fully typed name pull in rows that merely
    /// contain its letters (`dev` → `predev`). The typed name itself is
    /// dropped as a no-op, so that leftover would be the preselected row
    /// and Enter would insert it instead of running the command.
    #[test]
    fn a_fully_typed_token_drops_rows_that_only_contain_its_letters() {
        let dir = fuzzy_spec_dir("pn", &["dev", "predev"]);
        assert!(fuzzy_rows(&dir, "pn dev").is_empty());
    }

    /// The widget preselects the first row for a partial token, so it
    /// has to learn when the token is not partial at all: `pn dev` names
    /// a script even though `dev:web` is still offered.
    #[test]
    fn a_fully_typed_token_is_reported_complete() {
        let dir = fuzzy_spec_dir("pn", &["dev", "dev:web"]);
        let r = SpecRegistry::at_dir(dir.path());
        for mode in [MatchMode::Prefix, MatchMode::Fuzzy] {
            let done = complete_in("pn dev", 6, &r, None, mode, None);
            assert_eq!(done.items.len(), 1, "{mode:?}");
            assert!(done.token_complete, "{mode:?}");
            let partial = complete_in("pn de", 5, &r, None, mode, None);
            assert!(!partial.token_complete, "{mode:?}");
            let fresh = complete_in("pn ", 3, &r, None, mode, None);
            assert!(!fresh.token_complete, "{mode:?}");
        }
    }

    /// Names that continue what was typed are real next steps, so an
    /// exact hit must not take them down with the noise.
    #[test]
    fn a_fully_typed_token_keeps_rows_that_extend_it() {
        let dir = fuzzy_spec_dir("pn", &["dev", "dev:web", "predev"]);
        assert_eq!(fuzzy_rows(&dir, "pn dev"), ["dev:web"]);
    }

    /// Without an exact hit the subsequence match is the whole point of
    /// fuzzy mode and stays.
    #[test]
    fn an_unfinished_token_keeps_its_subsequence_matches() {
        let dir = fuzzy_spec_dir("pn", &["dev", "predev"]);
        assert_eq!(fuzzy_rows(&dir, "pn pdv"), ["predev"]);
    }

    /// A row that continues the token beats one that merely contains its
    /// letters. `adev` sorts first alphabetically, so only the ranking
    /// rule can put `devx` on top.
    #[test]
    fn rows_that_extend_the_token_rank_above_subsequence_matches() {
        let dir = fuzzy_spec_dir("pn", &["adev", "devx"]);
        assert_eq!(fuzzy_rows(&dir, "pn dev"), ["devx", "adev"]);
    }

    /// M4 slice 01: fuzzy ranks tighter matches above alpha order.
    /// `cln` matches both `clean` (skips `ea`) and `clone` (skips `o`);
    /// alpha puts `clean` first, but `clone` skips fewer letters overall,
    /// so it must win. Same start, gap sum decides.
    #[test]
    fn fuzzy_ranks_tighter_match_above_alpha_order() {
        let dir = fuzzy_spec_dir("git", &["clean", "clone"]);
        assert_eq!(fuzzy_rows(&dir, "git cln"), ["clone", "clean"]);
    }

    /// M4 slice 01 (plan success criterion): `chk` must surface `checkout`
    /// above `changelog`. `changelog` carries no `k`, so it cannot match
    /// and must not bury the real hit.
    #[test]
    fn fuzzy_chk_surfaces_checkout_above_changelog() {
        let dir = fuzzy_spec_dir("git", &["checkout", "changelog"]);
        let rows = fuzzy_rows(&dir, "git chk");
        assert_eq!(rows, ["checkout"]);
    }

    /// The ordering itself: both rows match `chk`, and the one that
    /// sorts first by name skips more letters. Alpha order alone put
    /// `chaback` on top.
    #[test]
    fn fuzzy_orders_two_matches_by_what_they_skip() {
        let dir = fuzzy_spec_dir("git", &["chaback", "checkout"]);
        assert_eq!(fuzzy_rows(&dir, "git chk"), ["checkout", "chaback"]);
    }

    /// Tier order: extends the token, then a whole run at a word start,
    /// then a whole run anywhere, then scattered letters.
    #[test]
    fn fuzzy_score_tiers_are_ordered() {
        assert_eq!(fuzzy_score("dev:web", "dev").0, 0);
        assert_eq!(fuzzy_score("pre-dev", "dev").0, 1);
        assert_eq!(fuzzy_score("adev", "dev").0, 2);
        assert_eq!(fuzzy_score("dxexv", "dev").0, 3);
        assert!(fuzzy_score("pre-dev", "dev") < fuzzy_score("adev", "dev"));
        assert!(fuzzy_score("adev", "dev") < fuzzy_score("dxexv", "dev"));
        // Within the scattered tier, fewer skipped letters first.
        assert!(fuzzy_score("checkout", "chk") < fuzzy_score("chaback", "chk"));
    }

    /// M4 slice 01: a mixed response containing a generator-ranked row
    /// keeps engine order (source_ranked early-return, no rescoring).
    #[test]
    fn fuzzy_scoring_leaves_mixed_source_ranked_order_alone() {
        use crate::ipc::Suggestion;
        let row = |insertion: &str, ranked: bool| Suggestion {
            insertion: insertion.into(),
            display: insertion.into(),
            source_ranked: ranked,
            ..Default::default()
        };
        let items = vec![
            row("checkout", false),
            row("/z/aaa", true),
            row("commit", false),
        ];
        let (settled, complete) = settle_typed_token(items.clone(), "cot", MatchMode::Fuzzy);
        assert_eq!(settled, items);
        assert!(!complete);
    }

    /// M4 slice 01 (review focus): prefix users see no reorder — scoring
    /// runs only under `Fuzzy`, so the default path stays alpha.
    #[test]
    fn prefix_mode_order_is_untouched_by_fuzzy_scoring() {
        let dir = fuzzy_spec_dir("git", &["checkout", "commit"]);
        let r = SpecRegistry::at_dir(dir.path());
        let rows: Vec<String> = complete_in("git c", 5, &r, None, MatchMode::Prefix, None)
            .items
            .into_iter()
            .map(|s| s.insertion)
            .collect();
        assert_eq!(rows, ["checkout", "commit"]);
    }

    /// The rules key on the token, not on the mode: a spec that asked
    /// for substring matching (`filterStrategy`) pulls in the same noise
    /// under the default prefix mode, and Enter would insert it.
    #[test]
    fn a_fully_typed_token_settles_a_substring_arg_under_prefix_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("pn.json"),
            r#"{"name": "pn", "args": [{"name": "script",
               "filterStrategy": "substring",
               "suggestions": ["dev", "predev", "dev:web"]}]}"#,
        )
        .expect("write spec");
        let r = SpecRegistry::at_dir(dir.path());
        let rows = |line: &str| -> Vec<String> {
            complete_in(line, line.len(), &r, None, MatchMode::Prefix, None)
                .items
                .into_iter()
                .map(|s| s.insertion)
                .collect()
        };
        // Unfinished: substring keeps its promise.
        assert_eq!(rows("pn dev:"), ["dev:web"]);
        assert!(rows("pn red").contains(&"predev".to_string()));
        // Finished: only what continues the token survives.
        assert_eq!(rows("pn dev"), ["dev:web"]);
    }

    /// Fuzzy matching is case-insensitive, so the token it settles has
    /// to be too — a `Dev` script typed as `dev` is finished.
    #[test]
    fn settling_the_token_ignores_case_like_the_matcher_does() {
        let dir = fuzzy_spec_dir("pn", &["Dev", "predev"]);
        assert!(fuzzy_rows(&dir, "pn dev").is_empty());
    }

    /// A row only has to contain the token's letters to get here, so the
    /// comparison must not index into it by byte — `d한ev` would slice
    /// mid-glyph and take the daemon down with it.
    #[test]
    fn settling_the_token_survives_multibyte_rows() {
        assert!(!extends_token("d한ev", "dev"));
        assert!(extends_token("dev한", "dev"));
        assert!(extends_token("Dev:web", "dev"));
        assert!(!extends_token("de", "dev"));

        let dir = fuzzy_spec_dir("pn", &["d한ev", "dev"]);
        assert!(fuzzy_rows(&dir, "pn dev").is_empty());
    }

    /// zoxide ranks its own rows and its insertions are paths, not
    /// continuations of the abbreviation typed — both rules stand aside.
    #[test]
    fn rows_a_generator_ranked_itself_are_left_alone() {
        let row = |insertion: &str| Suggestion {
            insertion: insertion.into(),
            display: insertion.into(),
            source_ranked: true,
            ..Default::default()
        };
        let items = vec![row("dev"), row("/home/me/dev"), row("/srv/predev")];
        let (settled, complete) = settle_typed_token(items.clone(), "dev", MatchMode::Fuzzy);
        assert_eq!(settled, items);
        assert!(!complete);
    }

    /// Nothing close enough → the plain "no spec" empty, still tallied.
    #[test]
    fn an_unknown_word_with_no_neighbour_stays_a_miss() {
        let names = cmd_names();
        let out = complete_after_space("nosuchbin x", Some(&names));
        assert!(out.items.is_empty());
        assert_eq!(
            no_spec_binary(out.reason.as_deref().unwrap()),
            Some("nosuchbin")
        );
        // Without a name list there is nothing to correct against.
        let out = complete_after_space("zpeh x", None);
        assert!(out.items.is_empty());
        assert_eq!(no_spec_binary(out.reason.as_deref().unwrap()), Some("zpeh"));
    }

    /// Rows that complete the token under the cursor never carry a span.
    #[test]
    fn ordinary_rows_have_no_replace_span() {
        let names = cmd_names();
        let out = complete_after_space("git ", Some(&names));
        assert!(!out.items.is_empty());
        assert!(out.items.iter().all(|s| s.replace.is_none()));
    }

    /// A stem-backed row says so, so the user can tell which commands
    /// nerv will keep helping with after the space.
    #[test]
    fn command_name_rows_describe_their_source() {
        let names = cmd_names();
        let out = cmd_complete("do", &names);
        assert_eq!(out.items[0].description.as_deref(), Some("spec"));
    }

    #[test]
    fn no_spec_reason_round_trips_through_no_spec_binary() {
        let r = SpecRegistry::at_dir(&workspace_fixture_specs_dir());
        let out = complete("nosuchbin ", 10, &r);
        assert!(out.items.is_empty());
        let reason = out.reason.expect("miss carries a reason");
        assert_eq!(no_spec_binary(&reason), Some("nosuchbin"));

        // Every other empty reason must NOT look like a miss, or the
        // tally would record noise under a bogus name.
        let empty = complete("", 0, &r).reason.expect("reason");
        assert_eq!(no_spec_binary(&empty), None);
    }

    /// M2: a still-loading empty never looks like a settled miss. No
    /// `loading:*` reason may start with [`NO_SPEC_REASON_PREFIX`], or
    /// the first cold keystroke lands in the miss tally as noise — and
    /// the widget could not tell loading apart from a real miss.
    #[test]
    fn loading_reasons_stay_out_of_the_miss_tally_prefix() {
        for kind in ["spec", "derived", "generator"] {
            let reason = format!("{LOADING_REASON_PREFIX}{kind}");
            assert_eq!(no_spec_binary(&reason), None);
            assert_eq!(loading_kind(&reason), Some(kind));
        }
        assert_eq!(loading_kind("no spec for aws"), None);
    }

    /// M2: the cold first keystroke reports loading, not a miss. With a
    /// parse in flight for a name no layer has a file for, the reason
    /// is `loading:derived` — and still no correction guess.
    #[test]
    fn cold_first_keystroke_reports_loading_not_a_miss() {
        let names = cmd_names();
        let r = SpecRegistry::at_dir(&workspace_fixture_specs_dir());
        r.inflight.lock().unwrap().insert("zpeh".into());
        let line = "zpeh x";
        let out = complete_in(
            line,
            line.len(),
            &r,
            None,
            MatchMode::Prefix,
            Some(&|| names.clone()),
        );
        assert!(r.is_loading("zpeh"));
        assert!(out.items.is_empty(), "{:?}", out.items);
        let reason = out.reason.expect("loading carries a reason");
        assert_eq!(reason, format!("{LOADING_REASON_PREFIX}derived"));
        assert_eq!(no_spec_binary(&reason), None);
    }

    #[test]
    fn current_prefix_trailing_space_is_empty() {
        assert_eq!(current_prefix("git "), "");
        assert_eq!(current_prefix("git st"), "st");
        assert_eq!(current_prefix("git checkout ma"), "ma");
        assert_eq!(current_prefix(""), "");
    }

    /// The pair that the old `ends_with(' ')` check collapsed: an
    /// ESCAPED trailing space is still inside the word being typed,
    /// while a real one starts a fresh argument. Getting these
    /// backwards is what made `cd My\ <Tab>` go dead.
    #[test]
    fn current_prefix_distinguishes_escaped_from_real_trailing_space() {
        assert_eq!(current_prefix(r"cd My\ "), "My ");
        assert_eq!(current_prefix("cd Foo "), "");
    }

    /// A backslash-escaped space keeps the word whole, and the prefix
    /// comes back literal so it can match a real filename.
    #[test]
    fn current_prefix_unescapes_the_word_form() {
        assert_eq!(current_prefix(r"cat My\ F"), "My F");
        assert_eq!(current_prefix(r"cat My\ File.txt"), "My File.txt");
        assert_eq!(
            current_prefix(r"cd ~/Application\ Sup"),
            "~/Application Sup"
        );
        // Quoting is deliberately NOT interpreted: only the backslash
        // form round-trips through the widget, so an unescaped space
        // inside quotes still splits and the prefix is just the tail.
        // Identical to the old `rfind(' ')` behavior — quoted input is
        // untouched by this change.
        assert_eq!(current_prefix("cat \"My F"), "F");
        // Trailing lone backslash: nothing to escape, drop it.
        assert_eq!(current_prefix(r"cat My\"), "My");
    }

    /// Token boundaries must agree with the prefix rule — an escaped
    /// space is not a token break, so the positional cursor doesn't
    /// over-advance on a path with a space in it.
    #[test]
    fn tokenize_does_not_split_on_escaped_space() {
        let toks = tokenize(r"cat My\ File.txt");
        let texts: Vec<&str> = toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, ["cat", r"My\ File.txt"]);

        // Spans still index the ORIGINAL text, escapes included.
        assert_eq!(&r"cat My\ File.txt"[toks[1].span.clone()], r"My\ File.txt");

        // An unescaped space still splits.
        let plain = tokenize("cat My File.txt");
        assert_eq!(plain.len(), 3);
    }

    #[test]
    fn tokenize_collapses_spaces() {
        let toks = tokenize("git  status");
        assert_eq!(toks.len(), 2);
        assert_eq!(toks[0].text, "git");
        assert_eq!(toks[1].text, "status");
    }

    #[test]
    fn command_segment_start_scopes_to_last_command() {
        // Simple command — whole prefix is one segment.
        assert_eq!(command_segment_start("git p"), 0);
        // Compound: complete the segment after the separator.
        assert_eq!(command_segment_start("git checkout main && git p"), 21);
        assert_eq!(command_segment_start("ls && git p"), 6);
        assert_eq!(command_segment_start("echo hi; git p"), 9);
        assert_eq!(command_segment_start("git a | git p"), 8);
        // Quote-aware: the `&&` *inside* the string must NOT split. A naive
        // rfind("&&") would return the wrong offset here.
        let quoted = r#"echo "a && b" && git p"#;
        assert_eq!(command_segment_start(quoted), quoted.rfind("git").unwrap());
        // Env-prefix: the trailing Command child of the assignment list wins.
        assert_eq!(command_segment_start("FOO=bar git p"), 8);
        // Trailing operator: fresh (empty) right-hand command, so the slice
        // lands just past `&&` (whitespace-only tail) — the left command is
        // NOT re-listed.
        assert!(command_segment_start("git status && ") >= "git status &&".len());
    }

    #[test]
    fn cursor_in_open_quote_detects_state() {
        // Open double quote — cursor inside a commit message.
        assert!(cursor_in_open_quote(r#"git commit -m "feat: update web"#));
        // Closed again — back outside.
        assert!(!cursor_in_open_quote(r#"git commit -m "feat: done""#));
        // Open single quote.
        assert!(cursor_in_open_quote("echo 'hello wor"));
        // No quotes at all.
        assert!(!cursor_in_open_quote("git checkout ma"));
        // Escaped quote outside stays outside.
        assert!(!cursor_in_open_quote(r#"echo \""#));
        // Escaped quote inside a double string doesn't close it.
        assert!(cursor_in_open_quote(r#"echo "a\"b"#));
        // Single quotes take no escapes — the \ is literal, ' still closes.
        assert!(!cursor_in_open_quote(r#"echo 'a\'"#));
    }

    // Both env-mutating tests below share HOME/HISTFILE in the same
    // process. Serialize them so parallel runs don't race.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn ssh_hosts_parses_known_hosts_and_config() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let ssh_dir = tmp.path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        std::fs::write(
            ssh_dir.join("known_hosts"),
            "# comment\n\
             github.com,140.82.112.4 ssh-rsa AAAA...\n\
             [example.com]:2222 ssh-ed25519 AAAA...\n\
             |1|salt|hash ssh-rsa AAAA...\n",
        )
        .unwrap();
        std::fs::write(
            ssh_dir.join("config"),
            "Host alpha\n  HostName 10.0.0.1\nHost beta gamma\n  User x\nHost *\nInclude inc.conf\n",
        )
        .unwrap();
        std::fs::write(ssh_dir.join("inc.conf"), "Host included\n  Port 22\n").unwrap();

        let home = tmp.path().to_path_buf();
        // SAFETY: single-threaded test; sets HOME for the helper.
        unsafe { std::env::set_var("HOME", &home) };
        let hosts = ssh_hosts().unwrap();
        assert!(hosts.contains(&"github.com".to_string()));
        assert!(hosts.contains(&"example.com".to_string()));
        assert!(hosts.contains(&"alpha".to_string()));
        assert!(hosts.contains(&"beta".to_string()));
        assert!(hosts.contains(&"gamma".to_string()));
        assert!(hosts.contains(&"included".to_string()));
        assert!(!hosts.iter().any(|h| h.contains('*')));
    }

    #[test]
    fn history_entries_handles_nonutf8_zsh_extended_format() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let hist = tmp.path().join(".zsh_history");
        // EXTENDED_HISTORY prefix + invalid UTF-8 bytes mixed in.
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(b": 1700000000:0;curl https://example.com\n");
        bytes.extend_from_slice(b": 1700000001:0;git log\n");
        bytes.extend_from_slice(&[0xff, 0xfe, b'\n']); // bad utf-8 line
        bytes.extend_from_slice(b": 1700000002:0;ssh root@gamma\n");
        std::fs::write(&hist, bytes).unwrap();

        unsafe {
            std::env::set_var("HISTFILE", &hist);
            std::env::remove_var("ZDOTDIR");
        }
        let entries = shell_history_entries().unwrap();
        assert!(entries.iter().any(|s| s == "https://example.com"));
        assert!(entries.iter().any(|s| s == "git"));
        assert!(entries.iter().any(|s| s == "ssh"));
    }

    #[test]
    fn history_entries_caps_at_200_newest_first() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let hist = tmp.path().join(".zsh_history");
        let mut content = String::new();
        for i in 0..250 {
            content.push_str(&format!(": 1700000000:0;cmd{i} arg{i}\n"));
        }
        std::fs::write(&hist, content).unwrap();

        let prev_hist = std::env::var_os("HISTFILE");
        let prev_zdot = std::env::var_os("ZDOTDIR");
        unsafe {
            std::env::set_var("HISTFILE", &hist);
            std::env::remove_var("ZDOTDIR");
        }
        let entries = shell_history_entries().unwrap();
        match prev_hist {
            Some(v) => unsafe { std::env::set_var("HISTFILE", v) },
            None => unsafe { std::env::remove_var("HISTFILE") },
        }
        match prev_zdot {
            Some(v) => unsafe { std::env::set_var("ZDOTDIR", v) },
            None => unsafe { std::env::remove_var("ZDOTDIR") },
        }
        assert_eq!(entries.len(), 200);
        assert_eq!(entries[0], "cmd249");
        assert_eq!(entries[1], "arg249");
    }

    #[test]
    fn extract_enum_simple_pipe_list() {
        let got = extract_enum_from_description("Filter by state: {open|closed|merged|all}");
        assert_eq!(
            got,
            Some(vec![
                "open".into(),
                "closed".into(),
                "merged".into(),
                "all".into(),
            ])
        );
    }

    #[test]
    fn extract_enum_with_spaces_around_pipes() {
        let got = extract_enum_from_description("Mode: {auto | always | never}");
        assert_eq!(
            got,
            Some(vec!["auto".into(), "always".into(), "never".into()])
        );
    }

    #[test]
    fn extract_enum_ignores_single_value_braces() {
        // `{foo}` is not an enum — likely a placeholder.
        assert_eq!(extract_enum_from_description("Path: {file}"), None);
    }

    #[test]
    fn extract_enum_ignores_braces_with_disallowed_chars() {
        // `{a b|c d}` has spaces inside entries — not an enum list.
        assert_eq!(extract_enum_from_description("usage: {a b|c d}"), None);
    }

    #[test]
    fn extract_enum_no_braces_returns_none() {
        assert_eq!(extract_enum_from_description("just a description"), None);
    }

    #[test]
    fn human_size_small_bytes() {
        assert_eq!(human_size(0), "0B");
        assert_eq!(human_size(512), "512B");
        assert_eq!(human_size(1023), "1023B");
    }

    #[test]
    fn human_size_kilobytes_use_one_decimal_under_100() {
        assert_eq!(human_size(1024), "1.00K");
        assert_eq!(human_size(2048), "2.00K");
        assert_eq!(human_size(15 * 1024), "15.0K");
    }

    #[test]
    fn human_size_at_unit_boundary_uses_no_decimals_above_100() {
        assert_eq!(human_size(150 * 1024), "150K");
        assert_eq!(human_size(5 * 1024 * 1024), "5.00M");
    }

    #[test]
    fn human_size_giga_scale() {
        assert_eq!(human_size(2 * 1024 * 1024 * 1024), "2.00G");
    }

    #[test]
    fn infer_filepaths_kind_file_names() {
        assert_eq!(infer_filepaths_kind(Some("path")), Some(false));
        assert_eq!(infer_filepaths_kind(Some("File")), Some(false));
        assert_eq!(infer_filepaths_kind(Some(" filename ")), Some(false));
    }

    #[test]
    fn infer_filepaths_kind_folder_names() {
        assert_eq!(infer_filepaths_kind(Some("dir")), Some(true));
        assert_eq!(infer_filepaths_kind(Some("DIRECTORY")), Some(true));
        assert_eq!(infer_filepaths_kind(Some("folder")), Some(true));
    }

    #[test]
    fn infer_filepaths_kind_list_names() {
        assert_eq!(
            infer_filepaths_kind(Some("branch, file, tag or commit")),
            Some(false)
        );
        assert_eq!(infer_filepaths_kind(Some("pathspec")), Some(false));
        assert_eq!(infer_filepaths_kind(Some("branch or tag")), None);
    }

    #[test]
    fn infer_filepaths_kind_unknown_returns_none() {
        assert_eq!(infer_filepaths_kind(Some("image")), None);
        assert_eq!(infer_filepaths_kind(Some("filename for output")), None);
        assert_eq!(infer_filepaths_kind(None), None);
    }

    #[test]
    fn infer_from_opt_long_file_name() {
        let opt = Opt {
            names: vec!["-f".into(), "--file".into()],
            ..Default::default()
        };
        assert_eq!(infer_filepaths_kind_from_opt_names(Some(&opt)), Some(false));
    }

    #[test]
    fn infer_from_opt_long_directory_name() {
        let opt = Opt {
            names: vec!["--directory".into()],
            ..Default::default()
        };
        assert_eq!(infer_filepaths_kind_from_opt_names(Some(&opt)), Some(true));
    }

    #[test]
    fn infer_from_opt_short_d_is_ambiguous_so_none() {
        let opt = Opt {
            names: vec!["-d".into()],
            ..Default::default()
        };
        assert_eq!(infer_filepaths_kind_from_opt_names(Some(&opt)), None);
    }

    fn sug(name: &str, prio: Option<u32>) -> Suggestion {
        Suggestion {
            insertion: name.into(),
            display: name.into(),
            description: None,
            kind: SuggestionKind::Argument,
            priority: prio,
            icon: None,
            source_ranked: false,
            replace: None,
        }
    }

    #[test]
    fn priority_sort_higher_first() {
        let mut v = vec![sug("a", Some(50)), sug("b", Some(75)), sug("c", Some(25))];
        v.sort_by(sort_by_priority_then_alpha);
        assert_eq!(v[0].display, "b");
        assert_eq!(v[1].display, "a");
        assert_eq!(v[2].display, "c");
    }

    #[test]
    fn priority_sort_default_50_ties_break_alpha() {
        let mut v = [sug("zeta", None), sug("alpha", None)];
        v.sort_by(sort_by_priority_then_alpha);
        assert_eq!(v[0].display, "alpha");
        assert_eq!(v[1].display, "zeta");
    }

    #[test]
    fn priority_sort_explicit_50_equals_none() {
        let mut v = [sug("a", None), sug("b", Some(50))];
        v.sort_by(sort_by_priority_then_alpha);
        // Same priority → alpha sort wins
        assert_eq!(v[0].display, "a");
        assert_eq!(v[1].display, "b");
    }

    #[test]
    fn infer_from_opt_short_f_alone_treats_as_file() {
        let opt = Opt {
            names: vec!["-f".into()],
            ..Default::default()
        };
        assert_eq!(infer_filepaths_kind_from_opt_names(Some(&opt)), Some(false));
    }

    #[test]
    fn emit_appends_eq_for_requires_separator_with_args() {
        let node = Subcommand {
            name: "ls".into(),
            options: vec![Opt {
                names: vec!["--color".into()],
                requires_separator: true,
                args: vec![Arg::default()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let out = emit_options_with_ancestors(&node, &[], "--c", MatchMode::Prefix, &[]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].insertion, "--color=");
        assert_eq!(out[0].display, "--color", "display stays clean");
    }

    #[test]
    fn emit_does_not_append_eq_when_no_args() {
        // requires_separator on a flag-only option is meaningless;
        // make sure we don't tack on `=` when there's nothing after.
        let node = Subcommand {
            name: "ls".into(),
            options: vec![Opt {
                names: vec!["--flag".into()],
                requires_separator: true,
                args: vec![],
                ..Default::default()
            }],
            ..Default::default()
        };
        let out = emit_options_with_ancestors(&node, &[], "--f", MatchMode::Prefix, &[]);
        assert_eq!(out[0].insertion, "--flag");
    }

    #[test]
    fn emit_no_eq_when_separator_not_required() {
        let node = Subcommand {
            name: "ls".into(),
            options: vec![Opt {
                names: vec!["--color".into()],
                requires_separator: false,
                args: vec![Arg::default()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let out = emit_options_with_ancestors(&node, &[], "--c", MatchMode::Prefix, &[]);
        assert_eq!(out[0].insertion, "--color");
    }

    #[test]
    fn wrapped_command_start_strips_wrappers() {
        let t = |s: &str| tokenize(s);
        assert_eq!(wrapped_command_start(&t("git p")), 0);
        assert_eq!(wrapped_command_start(&t("sudo docker r")), 5);
        assert_eq!(wrapped_command_start(&t("env FOO=1 git p")), 10);
        assert_eq!(wrapped_command_start(&t("sudo env FOO=1 git p")), 15);
        assert_eq!(wrapped_command_start(&t("watch -n1 kubectl get")), 10);
        // Cursor still inside the wrapper zone — nothing to strip yet.
        assert_eq!(wrapped_command_start(&t("sudo")), 0);
        assert_eq!(wrapped_command_start(&t("sudo -u")), 0);
        // Separate-value flag: the value is taken as the command — a miss,
        // but no worse than the wrapper miss. Documents the heuristic.
        assert_eq!(wrapped_command_start(&t("sudo -u root git p")), 8);
    }

    #[test]
    fn sudo_wrapped_command_completes_end_to_end() {
        let reg = registry_with(git_min());
        let line = "sudo git st";
        let r = complete(line, line.len(), &reg);
        assert!(
            r.items.iter().any(|s| s.insertion == "status"),
            "expected git status through sudo, got: {:?}",
            r.items.iter().map(|s| &s.display).collect::<Vec<_>>()
        );
    }

    #[test]
    fn emit_drops_consumed_non_repeatable_keeps_repeatable() {
        let rm = Opt {
            names: vec!["--rm".into()],
            ..Default::default()
        };
        let volume = Opt {
            names: vec!["-v".into(), "--volume".into()],
            is_repeatable: true,
            ..Default::default()
        };
        let node = Subcommand {
            name: "run".into(),
            options: vec![rm.clone(), volume.clone()],
            ..Default::default()
        };
        let consumed = [rm, volume];
        let out = emit_options_with_ancestors(&node, &[], "-", MatchMode::Prefix, &consumed);
        let names: Vec<&str> = out.iter().map(|s| s.display.as_str()).collect();
        assert!(
            !names.contains(&"--rm"),
            "already-typed non-repeatable flag re-offered: {names:?}"
        );
        assert!(
            names.contains(&"-v"),
            "repeatable flag must survive: {names:?}"
        );
    }

    #[test]
    fn typed_non_repeatable_flag_not_resuggested_end_to_end() {
        let spec = Subcommand {
            name: "docker".into(),
            subcommands: vec![Subcommand {
                name: "run".into(),
                options: vec![
                    Opt {
                        names: vec!["--rm".into()],
                        ..Default::default()
                    },
                    Opt {
                        names: vec!["--detach".into()],
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let reg = registry_with(spec);
        let line = "docker run --rm --";
        let r = complete(line, line.len(), &reg);
        let names: Vec<&str> = r.items.iter().map(|s| s.display.as_str()).collect();
        assert!(names.contains(&"--detach"), "{names:?}");
        assert!(!names.contains(&"--rm"), "typed flag re-offered: {names:?}");
    }

    #[test]
    fn sanitize_icon_strips_fig_urls() {
        assert_eq!(sanitize_icon(Some("fig://icon?type=string")), None);
        assert_eq!(sanitize_icon(Some("fig://template?color=red")), None);
    }

    #[test]
    fn sanitize_icon_keeps_emoji_and_short_glyph() {
        assert_eq!(sanitize_icon(Some("📦")), Some("📦".into()));
        assert_eq!(sanitize_icon(Some(">")), Some(">".into()));
    }

    #[test]
    fn sanitize_icon_drops_empty_and_long() {
        assert_eq!(sanitize_icon(None), None);
        assert_eq!(sanitize_icon(Some("")), None);
        assert_eq!(sanitize_icon(Some("   ")), None);
        assert_eq!(sanitize_icon(Some("toolong")), None);
    }

    #[test]
    fn sanitize_icon_rejects_one_cell_nonascii() {
        // Widget reserves 2 cells for any non-ASCII glyph; chars that
        // render in 1 cell on a default terminal (Latin-extended,
        // ambiguous-width per UAX #11) would shift the row by 1.
        // ⚠ (U+26A0, no VS-16) and à (U+00E0) are width 1.
        assert_eq!(sanitize_icon(Some("\u{26A0}")), None);
        assert_eq!(sanitize_icon(Some("\u{00E0}")), None);
    }

    #[test]
    fn sanitize_icon_keeps_two_cell_glyphs() {
        // CJK ideograph (3-byte) and supplementary emoji (4-byte) are
        // both width 2 — the canonical "wide" slot.
        assert_eq!(sanitize_icon(Some("\u{4E2D}")), Some("\u{4E2D}".into())); // 中
        assert_eq!(sanitize_icon(Some("📦")), Some("📦".into()));
        assert_eq!(sanitize_icon(Some("📝")), Some("📝".into()));
    }

    #[test]
    fn sanitize_icon_rejects_multichar_ascii() {
        // Width 2 ASCII string like "ok" would have been allowed by the
        // old byte-length check (2 ≤ 4) and the widget would still draw
        // one slot, mangling alignment. Force single ASCII char.
        assert_eq!(sanitize_icon(Some("ok")), None);
        assert_eq!(sanitize_icon(Some(">>")), None);
    }

    #[test]
    fn subcommand_icon_propagates_to_suggestion() {
        let node = Subcommand {
            name: "git".into(),
            subcommands: vec![Subcommand {
                name: "commit".into(),
                icon: Some("📝".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let out = emit_subcommands(&node, "com", MatchMode::Prefix);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].icon.as_deref(), Some("📝"));
    }

    #[test]
    fn emit_subcommands_fuzzy_mode_matches_subsequence() {
        let node = Subcommand {
            name: "git".into(),
            subcommands: vec![
                Subcommand {
                    name: "commit".into(),
                    ..Default::default()
                },
                Subcommand {
                    name: "checkout".into(),
                    ..Default::default()
                },
                Subcommand {
                    name: "config".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        // Prefix mode: "co" matches commit + config (not checkout).
        let prefix = emit_subcommands(&node, "co", MatchMode::Prefix);
        let prefix_names: Vec<&str> = prefix.iter().map(|s| s.display.as_str()).collect();
        assert_eq!(prefix_names, vec!["commit", "config"]);

        // Fuzzy mode: "cmt" matches commit (c-o-m-m-i-T → c-m-t).
        let fuzzy = emit_subcommands(&node, "cmt", MatchMode::Fuzzy);
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(fuzzy[0].display, "commit");

        // Fuzzy mode (3+ chars): "chk" matches checkout but NOT commit/config.
        let fuzzy_chk = emit_subcommands(&node, "chk", MatchMode::Fuzzy);
        assert_eq!(fuzzy_chk.len(), 1);
        assert_eq!(fuzzy_chk[0].display, "checkout");

        // Short (1–2 char) fuzzy queries stay PREFIX — `ck` no longer
        // subsequence-matches checkout (would bury the real hit).
        let short = emit_subcommands(&node, "ck", MatchMode::Fuzzy);
        assert!(
            short.is_empty(),
            "2-char fuzzy must be prefix, got {short:?}"
        );
    }

    #[test]
    fn emit_subcommands_fuzzy_mode_matches_aliases() {
        let node = Subcommand {
            name: "git".into(),
            subcommands: vec![Subcommand {
                name: "checkout".into(),
                aliases: vec!["co".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        // Prefix "co" hits the alias.
        let prefix = emit_subcommands(&node, "co", MatchMode::Prefix);
        assert_eq!(prefix.len(), 1);
        // Fuzzy "chk" (3+ chars) hits the canonical name via subsequence.
        let fuzzy = emit_subcommands(&node, "chk", MatchMode::Fuzzy);
        assert_eq!(fuzzy.len(), 1);
    }

    #[test]
    fn fuzzy_match_caps_the_gap_between_letters() {
        // gap = characters skipped between two matched letters.
        assert!(fuzzy_match_within("git checkout", "gco", 4));
        assert!(fuzzy_match_within("checkout", "chk", 4));
        assert!(fuzzy_match_within("commit", "cmt", 4));
        // The only `c` is 21 characters past the only `g`.
        assert!(!fuzzy_match_within("git remote add upstream co", "gco", 4));
        assert!(fuzzy_match_within("abcdefab", "ab", 0));
        // Exactly the bound passes, one more fails.
        assert!(fuzzy_match_within("a1234b", "ab", 4));
        assert!(!fuzzy_match_within("a12345b", "ab", 4));
        // The earliest alignment is not the only one: the first `a`
        // is 6 away from `b`, the second is adjacent.
        assert!(fuzzy_match_within("aXXXXXab", "ab", 4));
        assert!(fuzzy_match_within("Checkout", "CHK", 4));
        assert!(fuzzy_match_within("anything", "", 4));
        assert!(!fuzzy_match_within("ab", "abc", 4));
    }

    /// Case is folded for words, never for options: `-A` is not `-a`.
    #[test]
    fn prefix_folds_case_for_words_but_not_for_options() {
        assert!(mode_match("checkout", "Ch", MatchMode::Prefix));
        assert!(mode_match("-a", "-a", MatchMode::Prefix));
        assert!(!mode_match("-a", "-A", MatchMode::Prefix));
        assert!(!mode_match("--all", "--AL", MatchMode::Prefix));
        assert!(mode_match("--all", "--al", MatchMode::Prefix));
    }

    #[test]
    fn fuzzy_mode_rejects_sprawling_matches_zoxide_keeps_them() {
        assert!(mode_match("checkout", "chk", MatchMode::Fuzzy));
        assert!(!mode_match(
            "git-remote-add-upstream-co",
            "gco",
            MatchMode::Fuzzy
        ));
        // zoxide stays fuzzy-by-design with no gap bound: through its real
        // ranking path, a 3-letter query still finds the sprawling name.
        let rows = vec![(
            "git-remote-add-upstream-co".to_string(),
            "/w/git-remote-add-upstream-co".to_string(),
            10.0,
        )];
        let hits = rank_zoxide_matches(rows, "gco", MatchMode::Fuzzy);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn fuzzy_subsequence_match_basics() {
        assert!(fuzzy_subsequence_match("checkout", "chk"));
        assert!(fuzzy_subsequence_match("checkout", ""));
        assert!(fuzzy_subsequence_match("checkout", "checkout"));
        assert!(!fuzzy_subsequence_match("checkout", "checkouts"));
        assert!(!fuzzy_subsequence_match("checkout", "xyz"));
        // Out-of-order: query 't' before 'c' in name → fail.
        assert!(!fuzzy_subsequence_match("checkout", "tc"));
    }

    #[test]
    fn split_by_query_term_no_delim_returns_whole_prefix() {
        let (q, ip) = split_by_query_term("tokio,serde", None);
        assert_eq!(q, "tokio,serde");
        assert_eq!(ip, "");
    }

    #[test]
    fn split_by_query_term_after_last_delim() {
        let (q, ip) = split_by_query_term("tokio,serde,async", Some(","));
        assert_eq!(q, "async");
        assert_eq!(ip, "tokio,serde,");
    }

    #[test]
    fn split_by_query_term_multi_delim_set() {
        // delim set "@,": last `@` wins for `pkg@1.0,foo@`
        let (q, ip) = split_by_query_term("pkg@1.0,foo@", Some("@,"));
        assert_eq!(q, "");
        assert_eq!(ip, "pkg@1.0,foo@");
    }

    #[test]
    fn split_by_query_term_no_match_returns_whole() {
        let (q, ip) = split_by_query_term("tokio", Some(","));
        assert_eq!(q, "tokio");
        assert_eq!(ip, "");
    }

    #[test]
    fn arg_with_get_query_term_preserves_prefix_in_insertion() {
        use crate::spec_parser::{Arg, RawSuggestion};
        let arg = Arg {
            get_query_term: Some(",".into()),
            suggestions: vec![
                RawSuggestion {
                    name: "serde".into(),
                    ..Default::default()
                },
                RawSuggestion {
                    name: "async-trait".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let out =
            emit_candidates_for_arg(&arg, "tokio,se", None, None, MatchMode::Prefix, &[], false);
        // Only "serde" matches "se" prefix.
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].display, "serde");
        // Insertion preserves the pre-comma context.
        assert_eq!(out[0].insertion, "tokio,serde");
    }

    #[test]
    fn dir_summary_empty_returns_empty_label() {
        let tmp = std::env::temp_dir().join(format!("nerv-test-empty-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        assert_eq!(dir_summary(&tmp), "empty");
        let _ = std::fs::remove_dir(&tmp);
    }

    #[test]
    fn dir_summary_skips_dotfiles_and_pluralizes() {
        let tmp = std::env::temp_dir().join(format!("nerv-test-count-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("a.txt"), "x").unwrap();
        std::fs::write(tmp.join("b.txt"), "x").unwrap();
        std::fs::write(tmp.join(".hidden"), "x").unwrap();
        assert_eq!(dir_summary(&tmp), "2 items");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn dir_summary_singular_for_one_item() {
        let tmp = std::env::temp_dir().join(format!("nerv-test-one-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("only.txt"), "x").unwrap();
        assert_eq!(dir_summary(&tmp), "1 item");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn matches_filter_prefix_is_default() {
        assert!(matches_filter("foobar", "foo", None, MatchMode::Prefix));
        assert!(!matches_filter("foobar", "bar", None, MatchMode::Prefix));
    }

    #[test]
    fn matches_filter_prefix_is_case_insensitive() {
        // S-batch slice 01: `git Ch` must reach `checkout` under Prefix.
        assert!(matches_filter("checkout", "Ch", None, MatchMode::Prefix));
        assert!(matches_filter("Checkout", "ch", None, MatchMode::Prefix));
        assert!(!matches_filter("checkout", "Hk", None, MatchMode::Prefix));
        // Shorter name than query still fails.
        assert!(!matches_filter("ch", "Che", None, MatchMode::Prefix));
    }

    /// Slice 01 (perf A, item 2): a cold `ScriptWithJsonPath` script must
    /// not hold the keystroke while it runs. Structural, not wall-clock:
    /// the script touches a marker only after its sleep, so the call must
    /// return while the marker is still absent, and the blob must land for
    /// a later call.
    #[test]
    fn keystroke_never_blocks_script_raw() {
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("done");
        let script = vec![
            "sh".to_string(),
            "-c".to_string(),
            format!("sleep 0.6; touch '{}'; echo ok", marker.display()),
        ];
        let first = cached_script_raw(&script);
        assert!(
            !marker.exists(),
            "the call returned only after the script finished — it blocked"
        );
        assert_eq!(
            first, None,
            "a cold slow script serves nothing this keystroke"
        );
        let stop = Instant::now() + Duration::from_secs(10);
        let mut got = None;
        while got.is_none() && Instant::now() < stop {
            std::thread::sleep(Duration::from_millis(20));
            got = cached_script_raw(&script);
        }
        assert_eq!(
            got.as_deref(),
            Some("ok\n"),
            "the blob lands for a later keystroke"
        );
    }

    /// Concurrent cold keystrokes on one raw script start one child, not
    /// one each: the blob caches share `cached_arm`'s in-flight slot.
    #[test]
    fn script_raw_cold_calls_spawn_once() {
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("runs");
        let done = dir.path().join("done");
        let script = vec![
            "sh".to_string(),
            "-c".to_string(),
            format!(
                "echo run >> '{}'; sleep 0.3; touch '{}'; echo ok",
                log.display(),
                done.display()
            ),
        ];
        for _ in 0..3 {
            let _ = cached_script_raw(&script);
        }
        let stop = Instant::now() + Duration::from_secs(10);
        while !done.exists() && Instant::now() < stop {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(done.exists(), "the script never finished");
        let runs = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(runs.lines().count(), 1, "one child per cold script");
    }

    /// S-batch slice 02: a script that cannot spawn is a negative cache
    /// entry — the second call returns from cache without spawning.
    #[test]
    fn script_raw_caches_spawn_failures() {
        let script = vec!["nerv-nonexistent-binary-xyz".to_string()];
        let key: GeneratorCacheKey = (script.clone(), None);
        assert_eq!(cached_script_raw(&script), None);
        wait_for_arm_cache(&SCRIPT_RAW_CACHE, &key, std::time::Duration::from_secs(10));
        assert_eq!(cached_script_raw(&script), None);
        let cache = SCRIPT_RAW_CACHE.lock().unwrap();
        let entry = cache.get(&key).expect("negative entry stored");
        assert_eq!(entry.outcome, None);
        // A fast failure earns the short TTL, never the 60s slow one.
        assert_eq!(entry.ttl, GENERATOR_CACHE_TTL);
    }

    /// S-batch slice 02: outside a workspace `cargo metadata` fails, and
    /// the failure must not re-spawn on every keystroke.
    #[test]
    fn cargo_metadata_caches_failures_outside_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let canon = dir.path().canonicalize().unwrap();
        let key: GeneratorCacheKey = (vec!["<nerv:cargo-metadata>".to_string()], Some(canon));
        assert_eq!(cached_cargo_metadata(dir.path()), None);
        wait_for_arm_cache(
            &CARGO_METADATA_CACHE,
            &key,
            std::time::Duration::from_secs(10),
        );
        assert_eq!(cached_cargo_metadata(dir.path()), None);
        let cache = CARGO_METADATA_CACHE.lock().unwrap();
        let entry = cache.get(&key).expect("negative entry stored");
        assert_eq!(entry.outcome, None);
    }

    /// S-batch slice 02 (review focus S2): TTL ownership — a fast compute
    /// earns the short window, only an overrun earns 60s. Fast failures
    /// therefore cannot hide a `cargo metadata` refresh for a minute.
    #[test]
    fn ttl_for_earns_slow_ttl_only_on_overrun() {
        use std::time::Duration;
        assert_eq!(
            GenEntry::ttl_for(Duration::from_millis(0)),
            GENERATOR_CACHE_TTL
        );
        assert_eq!(
            GenEntry::ttl_for(GENERATOR_SYNC_WAIT - Duration::from_millis(1)),
            GENERATOR_CACHE_TTL
        );
        assert_eq!(
            GenEntry::ttl_for(GENERATOR_SYNC_WAIT),
            GENERATOR_CACHE_TTL_SLOW
        );
        assert_eq!(
            GenEntry::ttl_for(Duration::from_secs(10)),
            GENERATOR_CACHE_TTL_SLOW
        );
    }

    #[test]
    fn matches_filter_substring_matches_anywhere() {
        assert!(matches_filter(
            "foobar",
            "oob",
            Some("substring"),
            MatchMode::Prefix
        ));
        assert!(matches_filter(
            "foobar",
            "bar",
            Some("substring"),
            MatchMode::Prefix
        ));
        assert!(matches_filter(
            "foobar",
            "foo",
            Some("substring"),
            MatchMode::Prefix
        ));
        assert!(!matches_filter(
            "foobar",
            "xyz",
            Some("substring"),
            MatchMode::Prefix
        ));
    }

    #[test]
    fn matches_filter_fuzzy_strategy_is_prefix_under_prefix_mode() {
        // Spec declares `filterStrategy: "fuzzy"` but user runs default
        // prefix mode → behaves like prefix (no surprise subsequence).
        assert!(matches_filter(
            "foobar",
            "foo",
            Some("fuzzy"),
            MatchMode::Prefix
        ));
        assert!(!matches_filter(
            "foobar",
            "bar",
            Some("fuzzy"),
            MatchMode::Prefix
        ));
        assert!(!matches_filter(
            "foobar",
            "fbr",
            Some("fuzzy"),
            MatchMode::Prefix
        ));
    }

    #[test]
    fn matches_filter_fuzzy_mode_does_subsequence() {
        // User opts in via `[matching] mode = "fuzzy"`.
        assert!(matches_filter("checkout", "chk", None, MatchMode::Fuzzy));
        assert!(matches_filter("commit", "cmt", None, MatchMode::Fuzzy));
        assert!(matches_filter("foobar", "fbr", None, MatchMode::Fuzzy));
        // Out-of-order chars still fail.
        assert!(!matches_filter("foobar", "rba", None, MatchMode::Fuzzy));
    }

    #[test]
    fn matches_filter_substring_strategy_overrides_fuzzy_mode() {
        // Per-arg `filterStrategy: "substring"` is a strong override —
        // it must beat user fuzzy mode so spec authors keep control.
        assert!(matches_filter(
            "foobar",
            "oob",
            Some("substring"),
            MatchMode::Fuzzy
        ));
        assert!(!matches_filter(
            "foobar",
            "xyz",
            Some("substring"),
            MatchMode::Fuzzy
        ));
    }

    #[test]
    fn matches_filter_fuzzy_mode_is_case_insensitive() {
        assert!(matches_filter("Checkout", "chk", None, MatchMode::Fuzzy));
        assert!(matches_filter("checkout", "CHK", None, MatchMode::Fuzzy));
    }

    #[test]
    fn substring_filter_works_on_arg_suggestions() {
        use crate::spec_parser::{Arg, RawSuggestion};
        let arg = Arg {
            filter_strategy: Some("substring".into()),
            suggestions: vec![
                RawSuggestion {
                    name: "foobar".into(),
                    ..Default::default()
                },
                RawSuggestion {
                    name: "barfoo".into(),
                    ..Default::default()
                },
                RawSuggestion {
                    name: "xyz".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let out = emit_candidates_for_arg(&arg, "foo", None, None, MatchMode::Prefix, &[], false);
        // Both "foobar" and "barfoo" contain "foo".
        let names: Vec<_> = out.iter().map(|s| s.display.as_str()).collect();
        assert!(names.contains(&"foobar"));
        assert!(names.contains(&"barfoo"));
        assert!(!names.contains(&"xyz"));
    }

    #[test]
    fn opt_icon_strips_fig_url() {
        let node = Subcommand {
            name: "git".into(),
            options: vec![Opt {
                names: vec!["--all".into()],
                icon: Some("fig://icon?type=command".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let out = emit_options_with_ancestors(&node, &[], "--a", MatchMode::Prefix, &[]);
        assert_eq!(out[0].icon, None, "fig:// URL must not leak");
    }

    // --- Edge case coverage (tech-debt sweep) ---

    #[test]
    fn sanitize_icon_at_exact_4_byte_boundary() {
        // Common 4-byte emoji should pass.
        assert_eq!(sanitize_icon(Some("📦")), Some("📦".into()));
        assert_eq!(sanitize_icon(Some("📁")), Some("📁".into()));
        // 5+ bytes (emoji + ASCII) must not.
        assert_eq!(sanitize_icon(Some("📦x")), None);
        // 3-byte CJK char passes (≤4).
        assert_eq!(sanitize_icon(Some("文")), Some("文".into()));
    }

    #[test]
    fn sanitize_icon_trims_whitespace() {
        assert_eq!(sanitize_icon(Some("  📦  ")), Some("📦".into()));
        assert_eq!(sanitize_icon(Some("\t$\n")), Some("$".into()));
    }

    #[test]
    fn split_by_query_term_handles_multibyte_delim() {
        // CJK delim char (3 bytes). Make sure byte-position split
        // doesn't fall inside a char boundary.
        let (q, ip) = split_by_query_term("foo,bar", Some(","));
        assert_eq!(q, "bar");
        assert_eq!(ip, "foo,");
        // Empty prefix.
        let (q, ip) = split_by_query_term("", Some(","));
        assert_eq!(q, "");
        assert_eq!(ip, "");
        // Trailing delim → empty query, full insert prefix.
        let (q, ip) = split_by_query_term("foo,", Some(","));
        assert_eq!(q, "");
        assert_eq!(ip, "foo,");
    }

    #[test]
    fn split_by_query_term_utf8_safe_with_emoji() {
        // Emoji before delim — split must land at char boundary.
        let (q, ip) = split_by_query_term("📦,bar", Some(","));
        assert_eq!(q, "bar");
        assert_eq!(ip, "📦,");
    }

    #[test]
    fn split_by_query_term_empty_delim_string_returns_whole() {
        let (q, ip) = split_by_query_term("foo,bar", Some(""));
        assert_eq!(q, "foo,bar");
        assert_eq!(ip, "");
    }

    #[test]
    fn matches_filter_empty_query_matches_anything() {
        assert!(matches_filter("foobar", "", None, MatchMode::Prefix));
        assert!(matches_filter(
            "foobar",
            "",
            Some("substring"),
            MatchMode::Prefix
        ));
        assert!(matches_filter("", "", None, MatchMode::Prefix));
        // Fuzzy mode preserves the same property.
        assert!(matches_filter("foobar", "", None, MatchMode::Fuzzy));
    }

    #[test]
    fn matches_filter_substring_empty_string_in_empty_name() {
        assert!(matches_filter("", "", Some("substring"), MatchMode::Prefix));
        assert!(!matches_filter(
            "",
            "foo",
            Some("substring"),
            MatchMode::Prefix
        ));
    }

    #[test]
    fn extract_aws_json_names_array_with_id_field() {
        // The canonical aws shape: parent_key resolves to an array of
        // objects, each carrying an `Arn` (or similar) ID field.
        let raw = r#"{"OpenIDConnectProviderList":[{"Arn":"arn:aws:iam::1:oidc/A"},{"Arn":"arn:aws:iam::1:oidc/B"}]}"#;
        let out = extract_aws_json_names(raw, "OpenIDConnectProviderList", Some("Arn")).unwrap();
        assert_eq!(out, vec!["arn:aws:iam::1:oidc/A", "arn:aws:iam::1:oidc/B"]);
    }

    #[test]
    fn extract_aws_json_names_array_without_id_field() {
        // When `id_field` is None the upstream closure emits each
        // element as a bare scalar — mirror that.
        let raw = r#"{"Buckets":["a","b","c"]}"#;
        let out = extract_aws_json_names(raw, "Buckets", None).unwrap();
        assert_eq!(out, vec!["a", "b", "c"]);
    }

    #[test]
    fn extract_aws_json_names_single_object_with_id_field() {
        // The non-array branch — Fig's helper folds a single object
        // into a one-item list when parent_key is not an array.
        let raw = r#"{"Function":{"Arn":"arn:aws:lambda::1:f/MyFn"}}"#;
        let out = extract_aws_json_names(raw, "Function", Some("Arn")).unwrap();
        assert_eq!(out, vec!["arn:aws:lambda::1:f/MyFn"]);
    }

    #[test]
    fn extract_aws_json_names_missing_parent_returns_none() {
        let raw = r#"{"Other":[]}"#;
        assert!(extract_aws_json_names(raw, "Buckets", None).is_none());
    }

    #[test]
    fn extract_aws_json_names_invalid_json_returns_none() {
        assert!(extract_aws_json_names("not json", "Any", None).is_none());
    }

    #[test]
    fn extract_aws_json_names_skips_elements_missing_id_field() {
        // Defensive: an aws CLI response with sparse objects shouldn't
        // panic; missing fields drop the entry.
        let raw = r#"{"Items":[{"Id":"a"},{"NoId":"x"},{"Id":"b"}]}"#;
        let out = extract_aws_json_names(raw, "Items", Some("Id")).unwrap();
        assert_eq!(out, vec!["a", "b"]);
    }

    #[test]
    fn spec_stem_from_path_strips_extensions() {
        assert_eq!(
            spec_stem_from_path(Path::new("/tmp/specs/git.json")),
            Some("git".to_string())
        );
        assert_eq!(
            spec_stem_from_path(Path::new("/tmp/specs/docker.json.gz")),
            Some("docker".to_string())
        );
        assert!(spec_stem_from_path(Path::new("/tmp/specs/.swap")).is_none());
        assert!(spec_stem_from_path(Path::new("/tmp/specs/git.json.bak")).is_none());
    }

    /// Two-layer helper: (overlay, bundled) tempdirs + a registry over
    /// `[overlay, bundled]`. Files are written by the caller.
    fn two_layers() -> (tempfile::TempDir, tempfile::TempDir) {
        (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap())
    }

    /// A user overlay file with the same stem as a bundled spec replaces it
    /// wholesale — the bundled subcommands do not leak through (no merge).
    #[test]
    fn overlay_layer_wins_same_stem_wholesale() {
        let (overlay, bundled) = two_layers();
        std::fs::write(
            bundled.path().join("foo.json"),
            r#"{"name":"foo","subcommands":[{"name":"alpha"},{"name":"beta"}]}"#,
        )
        .unwrap();
        std::fs::write(
            overlay.path().join("foo.json"),
            r#"{"name":"foo","subcommands":[{"name":"omega"}]}"#,
        )
        .unwrap();
        let reg =
            SpecRegistry::at_dirs(&[overlay.path().to_path_buf(), bundled.path().to_path_buf()]);
        let foo = reg.lookup("foo").expect("overlay foo must load");
        let names: Vec<_> = foo.subcommands.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["omega"], "overlay replaces, never merges");
    }

    /// A stem that exists only in the overlay resolves, and the listing is
    /// the union of both layers without duplicates.
    #[test]
    fn overlay_only_stem_loads_and_listing_is_union() {
        let (overlay, bundled) = two_layers();
        std::fs::write(bundled.path().join("foo.json"), r#"{"name":"foo"}"#).unwrap();
        std::fs::write(bundled.path().join("bar.json.gz"), b"not-read").unwrap();
        std::fs::write(overlay.path().join("bar.json"), r#"{"name":"bar"}"#).unwrap();
        std::fs::write(overlay.path().join("claude.json"), r#"{"name":"claude"}"#).unwrap();
        let reg =
            SpecRegistry::at_dirs(&[overlay.path().to_path_buf(), bundled.path().to_path_buf()]);
        assert_eq!(
            reg.lookup("claude").expect("overlay-only stem").name,
            "claude"
        );
        // `bar`: overlay plain .json beats the bundled .json.gz.
        assert_eq!(reg.lookup("bar").expect("bar").name, "bar");
        assert_eq!(reg.dir_listing(), ["bar", "claude", "foo"]);
        assert_eq!(
            reg.stems_served_from(overlay.path()),
            ["bar", "claude"],
            "only stems actually read from the overlay are attributed to it"
        );
    }

    /// A broken overlay file shadows its stem (negative, like E2) but
    /// leaves every other spec untouched.
    #[test]
    fn broken_overlay_file_is_isolated_to_its_stem() {
        let (overlay, bundled) = two_layers();
        std::fs::write(bundled.path().join("foo.json"), r#"{"name":"foo"}"#).unwrap();
        std::fs::write(bundled.path().join("baz.json"), r#"{"name":"baz"}"#).unwrap();
        std::fs::write(overlay.path().join("foo.json"), "{ this is not json").unwrap();
        let reg =
            SpecRegistry::at_dirs(&[overlay.path().to_path_buf(), bundled.path().to_path_buf()]);
        assert!(
            reg.lookup("foo").is_none(),
            "broken overlay shadows the bundled foo"
        );
        assert_eq!(
            reg.lookup("baz").expect("unrelated spec still loads").name,
            "baz"
        );
    }

    /// The eager scan (doctor) honours the same shadowing: a lower-layer
    /// file for a stem already taken is neither loaded nor reported.
    #[test]
    fn load_dirs_first_layer_shadows_lower_including_errors() {
        let (overlay, bundled) = two_layers();
        std::fs::write(bundled.path().join("foo.json"), "{ broken bundled").unwrap();
        std::fs::write(bundled.path().join("bar.json"), r#"{"name":"bar"}"#).unwrap();
        std::fs::write(
            overlay.path().join("foo.json"),
            r#"{"name":"foo","subcommands":[{"name":"omega"}]}"#,
        )
        .unwrap();
        let (reg, errs) =
            SpecRegistry::load_dirs(&[overlay.path().to_path_buf(), bundled.path().to_path_buf()]);
        assert!(
            errs.is_empty(),
            "shadowed broken file must not be reported: {errs:?}"
        );
        assert_eq!(reg.len(), 2);
        assert_eq!(reg.lookup("foo").unwrap().subcommands[0].name, "omega");
    }

    /// A layer that doesn't exist (typical: no overlay dir yet) is probed
    /// harmlessly and the watcher still runs on the layers that do.
    #[test]
    fn missing_layer_is_not_fatal() {
        let bundled = tempfile::tempdir().unwrap();
        std::fs::write(bundled.path().join("foo.json"), r#"{"name":"foo"}"#).unwrap();
        let ghost = bundled.path().join("no-such-overlay");
        let reg = SpecRegistry::at_dirs(&[ghost, bundled.path().to_path_buf()]);
        assert_eq!(reg.lookup("foo").expect("bundled still serves").name, "foo");
        assert!(
            reg._watcher.get().is_some(),
            "watcher must survive one bad layer"
        );
    }

    /// Editing an overlay file while the registry is live lands on the next
    /// lookup — the single watcher covers both layers.
    #[test]
    fn overlay_edit_reloads_on_next_lookup() {
        let (overlay, bundled) = two_layers();
        std::fs::write(bundled.path().join("foo.json"), r#"{"name":"foo"}"#).unwrap();
        let spec_path = overlay.path().join("foo.json");
        std::fs::write(
            &spec_path,
            r#"{"name":"foo","subcommands":[{"name":"alpha"}]}"#,
        )
        .unwrap();
        let reg =
            SpecRegistry::at_dirs(&[overlay.path().to_path_buf(), bundled.path().to_path_buf()]);
        assert_eq!(reg.lookup("foo").unwrap().subcommands.len(), 1);
        std::fs::write(
            &spec_path,
            r#"{"name":"foo","subcommands":[{"name":"alpha"},{"name":"beta"}]}"#,
        )
        .unwrap();
        let after = wait_for_lookup(&reg, "foo", std::time::Duration::from_secs(3), |got| {
            got.as_ref().is_some_and(|s| s.subcommands.len() == 2)
        });
        assert_eq!(
            after.expect("foo").subcommands.len(),
            2,
            "overlay edit not picked up"
        );
    }

    #[test]
    fn fs_watcher_invalidates_cache_on_spec_change() {
        let tmp = tempfile::tempdir().unwrap();
        let spec_path = tmp.path().join("foo.json");
        std::fs::write(
            &spec_path,
            r#"{"name":"foo","subcommands":[{"name":"alpha"}]}"#,
        )
        .unwrap();
        let reg = SpecRegistry::at_dir(tmp.path());
        let first = reg.lookup("foo").expect("initial load failed");
        assert_eq!(first.subcommands.len(), 1);
        assert_eq!(first.subcommands[0].name, "alpha");

        // Rewrite the spec. The FS watcher should mark `foo` dirty so
        // the next lookup re-reads from disk with the new subcommand
        // list. macOS FSEvents coalesces at 500ms — wait long enough.
        std::fs::write(
            &spec_path,
            r#"{"name":"foo","subcommands":[{"name":"alpha"},{"name":"beta"}]}"#,
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut second = reg.lookup("foo").unwrap();
        while second.subcommands.len() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
            second = reg.lookup("foo").unwrap();
        }
        assert_eq!(second.subcommands.len(), 2);
    }

    /// Poll `lookup(name)` until the closure says "good enough" or the
    /// deadline expires. macOS FSEvents coalesces events at ~500ms so
    /// a single immediate read after writing a file is not enough.
    fn wait_for_lookup<F>(
        reg: &SpecRegistry,
        name: &str,
        deadline: std::time::Duration,
        ok: F,
    ) -> Option<std::sync::Arc<Spec>>
    where
        F: Fn(&Option<std::sync::Arc<Spec>>) -> bool,
    {
        let stop = std::time::Instant::now() + deadline;
        loop {
            let got = reg.lookup(name);
            if ok(&got) {
                return got;
            }
            if std::time::Instant::now() >= stop {
                return got;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    #[test]
    fn fs_watcher_invalidates_on_spec_removal() {
        // A spec file disappearing from the cache dir (e.g. `build-specs`
        // running with a smaller --only filter) must drop the in-memory
        // entry so subsequent lookups miss. Watcher Remove events feed
        // the same `pending` set as Modify, so the path under test is
        // the same drain → cache.remove → load_spec_from_dir → None flow.
        let tmp = tempfile::tempdir().unwrap();
        let spec_path = tmp.path().join("ephemeral.json");
        std::fs::write(&spec_path, r#"{"name":"ephemeral"}"#).unwrap();

        let reg = SpecRegistry::at_dir(tmp.path());
        let first = reg.lookup("ephemeral").expect("initial load failed");
        assert_eq!(first.name, "ephemeral");

        std::fs::remove_file(&spec_path).unwrap();
        let after = wait_for_lookup(
            &reg,
            "ephemeral",
            std::time::Duration::from_secs(3),
            |got| got.is_none(),
        );
        assert!(after.is_none(), "expected None after removal");
    }

    #[test]
    fn fs_watcher_picks_up_late_arriving_spec() {
        // Lazy SpecRegistry: a lookup that misses populates a negative
        // cache entry. When the user runs `build-specs` mid-session and
        // a brand-new file appears, the FS watcher's Create event must
        // evict the negative entry so the very next lookup re-reads
        // from disk and finds the new spec.
        let tmp = tempfile::tempdir().unwrap();
        let reg = SpecRegistry::at_dir(tmp.path());
        assert!(reg.lookup("late").is_none(), "dir starts empty");

        let spec_path = tmp.path().join("late.json");
        std::fs::write(&spec_path, r#"{"name":"late"}"#).unwrap();

        let after = wait_for_lookup(&reg, "late", std::time::Duration::from_secs(3), |got| {
            got.is_some()
        });
        assert!(after.is_some(), "expected late.json to be picked up");
        assert_eq!(after.unwrap().name, "late");
    }

    #[test]
    fn fs_watcher_reloads_gzipped_spec_files() {
        // Production caches ship as `*.json.gz` (10× smaller). The
        // watcher's stem extractor strips `.json.gz` the same as `.json`
        // and `load_spec_from_dir` falls back to the gz path when plain
        // doesn't exist. End-to-end: rewriting a `.json.gz` should
        // re-render the cached spec on the next lookup.
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let spec_path = tmp.path().join("gz_spec.json.gz");
        let write_gz = |path: &std::path::Path, body: &str| {
            let f = std::fs::File::create(path).unwrap();
            let mut enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
            enc.write_all(body.as_bytes()).unwrap();
            enc.finish().unwrap();
        };
        write_gz(
            &spec_path,
            r#"{"name":"gz_spec","subcommands":[{"name":"v1"}]}"#,
        );

        let reg = SpecRegistry::at_dir(tmp.path());
        let first = reg.lookup("gz_spec").expect("initial gz load failed");
        assert_eq!(first.subcommands[0].name, "v1");

        write_gz(
            &spec_path,
            r#"{"name":"gz_spec","subcommands":[{"name":"v2"}]}"#,
        );
        let second = wait_for_lookup(&reg, "gz_spec", std::time::Duration::from_secs(3), |got| {
            got.as_ref()
                .is_some_and(|s| s.subcommands.first().is_some_and(|c| c.name == "v2"))
        })
        .expect("expected reload");
        assert_eq!(second.subcommands[0].name, "v2");
    }

    #[test]
    fn drain_invalidations_is_noop_without_watcher() {
        // SpecRegistry::default / empty has no watcher → no pending
        // queue. drain_invalidations must early-return without touching
        // the cache. Verified indirectly: lookup against an in-memory
        // inserted spec still returns it after a drain pass.
        let reg = SpecRegistry::empty();
        let spec = Spec {
            name: "in_memory".into(),
            ..Default::default()
        };
        reg.insert(spec);
        // Force drain via lookup — must NOT evict our entry.
        let got = reg
            .lookup("in_memory")
            .expect("in-memory entry must survive");
        assert_eq!(got.name, "in_memory");
    }

    /// The lazy cache is LRU-bounded so an always-on daemon can't accumulate
    /// every spec ever completed (a single aws spec is ~290MB). Inserting more
    /// than the cap evicts the least-recently-used positive entries; the most
    /// recent survive.
    #[test]
    fn lru_cache_evicts_oldest_beyond_cap() {
        // Empty registry (no dir) → lookup won't re-stat/evict these
        // in-memory entries via mtime; only the cap governs.
        let reg = SpecRegistry::empty();
        let total = SPEC_CACHE_CAP + 3;
        for i in 0..total {
            reg.insert(Spec {
                name: format!("spec{i}"),
                ..Default::default()
            });
        }
        // Positive entries are bounded to the cap.
        assert_eq!(reg.len(), SPEC_CACHE_CAP);
        // The three oldest were evicted; the newest is still cached.
        assert!(
            reg.lookup("spec0").is_none(),
            "oldest positive entry should be evicted"
        );
        assert!(
            reg.lookup(&format!("spec{}", total - 1)).is_some(),
            "most-recent entry must survive"
        );
    }

    /// A positive cache entry as the lazy loader would insert it, with
    /// `bytes` standing in for the source-JSON size the byte budget sums.
    fn positive_entry(reg: &SpecRegistry, name: &str, bytes: usize) -> CacheEntry {
        CacheEntry {
            mtime: None,
            spec: Some(Arc::new(Spec {
                name: name.into(),
                ..Default::default()
            })),
            bytes,
            tick: AtomicU64::new(reg.next_tick()),
        }
    }

    /// The byte budget evicts LRU entries even when the entry COUNT is
    /// under the cap — 16 cloud-scale specs would otherwise be GBs.
    #[test]
    fn byte_budget_evicts_oldest_before_count_cap() {
        let reg = SpecRegistry::empty();
        let mut cache = HashMap::new();
        // Three 80MB (source bytes) entries: sum 240MB > 200MB budget,
        // count 3 « SPEC_CACHE_CAP.
        for i in 0..3 {
            cache.insert(
                format!("cloud{i}"),
                positive_entry(&reg, &format!("cloud{i}"), 80 << 20),
            );
        }
        SpecRegistry::evict_spec_overflow(&mut cache);
        assert!(!cache.contains_key("cloud0"), "oldest must evict on bytes");
        assert!(cache.contains_key("cloud1") && cache.contains_key("cloud2"));
    }

    /// A single spec bigger than the whole budget still completes — the
    /// newest entry is never the victim.
    #[test]
    fn byte_budget_never_evicts_sole_entry() {
        let reg = SpecRegistry::empty();
        let mut cache = HashMap::new();
        cache.insert(
            "megacloud".to_string(),
            positive_entry(&reg, "megacloud", 300 << 20),
        );
        SpecRegistry::evict_spec_overflow(&mut cache);
        assert!(cache.contains_key("megacloud"));
    }

    /// A spec the user keeps completing against must never evict, even as
    /// many other specs churn through — re-access bumps its LRU tick.
    #[test]
    fn lru_cache_keeps_actively_used_spec() {
        let reg = SpecRegistry::empty();
        reg.insert(Spec {
            name: "hot".into(),
            ..Default::default()
        });
        // Churn well past the cap, re-touching "hot" between each insert.
        for i in 0..(SPEC_CACHE_CAP * 2) {
            reg.insert(Spec {
                name: format!("cold{i}"),
                ..Default::default()
            });
            assert!(reg.lookup("hot").is_some(), "actively-used spec evicted");
        }
    }

    /// Regression (2026-08-25): a day's working set — one cloud-scale spec
    /// plus twenty small ones — fits the byte budget with room to spare, so
    /// the *count* cap must not be what throws the big spec out. At cap 16
    /// `aws` was evicted by ordinary `git`/`cd`/`yarn` churn and re-paid its
    /// ~200ms cold parse (an empty first keystroke) every time.
    #[test]
    fn count_cap_survives_daily_working_set() {
        let reg = SpecRegistry::empty();
        let mut cache = HashMap::new();
        // Oldest entry: the big one (aws-sized source, 122MB < 200MB budget).
        cache.insert("aws".to_string(), positive_entry(&reg, "aws", 122 << 20));
        // Then twenty small specs (≤ 1MB each), touched after aws.
        for i in 0..20 {
            cache.insert(
                format!("small{i}"),
                positive_entry(&reg, &format!("small{i}"), 1 << 20),
            );
        }
        SpecRegistry::evict_spec_overflow(&mut cache);
        assert!(
            cache.contains_key("aws"),
            "big spec inside the byte budget must survive small-spec churn"
        );
        assert_eq!(cache.len(), 21, "nothing should evict under either bound");
    }

    #[test]
    fn build_aws_list_command_no_flags() {
        let cmd = build_aws_list_command("ec2", "describe-instances", &[], &[]);
        assert_eq!(cmd, vec!["aws", "ec2", "describe-instances"]);
    }

    #[test]
    fn build_aws_list_command_with_matching_flag() {
        let tokens = vec![
            Annotation {
                text: "lambda".into(),
                span: 0..6,
                kind: TokenKind::Unknown,
            },
            Annotation {
                text: "list-layer-versions".into(),
                span: 7..26,
                kind: TokenKind::Unknown,
            },
            Annotation {
                text: "--layer-name".into(),
                span: 27..39,
                kind: TokenKind::Unknown,
            },
            Annotation {
                text: "MyLayer".into(),
                span: 40..47,
                kind: TokenKind::Unknown,
            },
        ];
        let cmd = build_aws_list_command(
            "lambda",
            "list-layer-versions",
            &["--layer-name".into()],
            &tokens,
        );
        assert_eq!(
            cmd,
            vec![
                "aws",
                "lambda",
                "list-layer-versions",
                "--layer-name",
                "MyLayer"
            ]
        );
    }

    #[test]
    fn build_aws_list_command_skips_missing_flags() {
        // Token list lacks `--region` — the flag is silently dropped
        // (mirrors the upstream `tokens.indexOf` continue branch).
        let tokens = vec![Annotation {
            text: "ecs".into(),
            span: 0..3,
            kind: TokenKind::Unknown,
        }];
        let cmd = build_aws_list_command("ecs", "list-clusters", &["--region".into()], &tokens);
        assert_eq!(cmd, vec!["aws", "ecs", "list-clusters"]);
    }

    #[test]
    fn build_aws_list_command_drops_trailing_flag_without_value() {
        // The flag is the last token — no value after it. Drop the
        // flag rather than emit a half-baked command.
        let tokens = vec![Annotation {
            text: "--layer-name".into(),
            span: 0..12,
            kind: TokenKind::Unknown,
        }];
        let cmd = build_aws_list_command(
            "lambda",
            "list-layer-versions",
            &["--layer-name".into()],
            &tokens,
        );
        assert_eq!(cmd, vec!["aws", "lambda", "list-layer-versions"]);
    }

    /// Only the leading rows read their directory: a folder of many
    /// subfolders must not cost a `read_dir` per row on every keystroke.
    #[test]
    fn only_leading_directory_rows_are_summarized() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for i in 0..DIR_SUMMARY_ROWS + 4 {
            let sub = tmp.path().join(format!("d{i:02}"));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join("f"), "").unwrap();
        }
        let rows = filepaths_at(Some(tmp.path()), "", true).unwrap();
        let descs: Vec<&str> = rows.iter().map(|r| r.2.as_deref().unwrap()).collect();
        assert_eq!(descs.len(), DIR_SUMMARY_ROWS + 4);
        assert!(descs[..DIR_SUMMARY_ROWS].iter().all(|d| *d == "1 item"));
        assert!(descs[DIR_SUMMARY_ROWS..].iter().all(|d| *d == "dir"));
    }

    /// Files that sort ahead of the folders do not use up the counts:
    /// the daemon shows folders first.
    #[test]
    fn files_sorting_first_do_not_use_up_the_summaries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for i in 0..DIR_SUMMARY_ROWS + 4 {
            std::fs::write(tmp.path().join(format!("A{i:02}")), "").unwrap();
        }
        std::fs::create_dir_all(tmp.path().join("zdir")).unwrap();
        let rows = filepaths_at(Some(tmp.path()), "", false).unwrap();
        let zdir = rows.iter().find(|r| r.0 == "zdir/").expect("zdir row");
        assert_eq!(zdir.2.as_deref(), Some("empty"));
    }

    #[test]
    fn dir_summary_handles_unreadable_dir() {
        // Nonexistent path → fallback "dir".
        let p = std::path::PathBuf::from("/this/does/not/exist/anywhere");
        assert_eq!(dir_summary(&p), "dir");
    }

    #[test]
    fn dir_summary_truncates_at_cap() {
        // Create a dir with > 200 entries; should report `n+ items`.
        let tmp = std::env::temp_dir().join(format!("nerv-cap-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        for i in 0..210u32 {
            std::fs::write(tmp.join(format!("f{i}")), "x").unwrap();
        }
        let s = dir_summary(&tmp);
        assert!(s.ends_with("+ items"), "expected truncated label: {s}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Tier C closure dispatch — only compiled under `--features
    /// quickjs`. Default builds skip these (the arm itself is feature-
    /// gated; without it the `Custom` variant falls through to the
    /// catch-all and emits zero candidates, which the
    /// `custom_without_feature_falls_through` test below verifies).
    #[cfg(feature = "quickjs")]
    mod tier_c_dispatch {
        use super::*;
        use crate::spec_parser::{Arg, Generator, Subcommand};

        fn spec_with_custom(source: &str) -> Subcommand {
            Subcommand {
                name: "x".into(),
                args: vec![Arg {
                    name: Some("opt".into()),
                    generators: vec![Generator::Custom {
                        description_hint: None,
                        source: Some(source.into()),
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }
        }

        #[test]
        fn closure_returns_string_array() {
            // Engine post-sorts emitted candidates alphabetically;
            // assert on the sorted set rather than insertion order.
            let src = r#"(() => ["main", "dev", "feature/x"])()"#;
            let r = complete("x ", 2, &registry_with(spec_with_custom(src)));
            let mut names: Vec<_> = r.items.iter().map(|s| s.display.as_str()).collect();
            names.sort();
            assert_eq!(names, ["dev", "feature/x", "main"]);
        }

        #[test]
        fn closure_sees_tokens_via_global() {
            // Closures that capture the live token list reach it via
            // `globalThis.__nerv_tokens`. The closure derives a suggestion
            // from the last token (`gi` → `gi-branch`); the distinct suffix
            // keeps it clear of the no-op filter (which drops a suggestion
            // equal to the already-typed prefix).
            let src =
                "(tokens => [tokens[tokens.length - 1] + '-branch'])(globalThis.__nerv_tokens)";
            let r = complete("x gi", 4, &registry_with(spec_with_custom(src)));
            let names: Vec<_> = r.items.iter().map(|s| s.display.as_str()).collect();
            // Tokens are ["x", "gi"]; the closure returns ["gi-branch"],
            // which starts with the prefix "gi" and survives both the
            // prefix gate and the no-op filter.
            assert_eq!(names, ["gi-branch"]);
        }

        #[test]
        fn closure_throw_falls_through_silently() {
            let src = r#"(() => { throw new Error("boom") })()"#;
            let r = complete("x ", 2, &registry_with(spec_with_custom(src)));
            assert!(r.items.is_empty());
        }

        #[test]
        fn closure_with_no_source_is_skipped() {
            // Generator::Custom without `source` — the Tier C arm
            // doesn't match, so no candidates emit. The smart
            // filepaths fallback might fire if arg.name implies a
            // path; here arg name is "opt" so nothing kicks in.
            let spec = Subcommand {
                name: "x".into(),
                args: vec![Arg {
                    name: Some("opt".into()),
                    generators: vec![Generator::Custom {
                        description_hint: None,
                        source: None,
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            };
            let r = complete("x ", 2, &registry_with(spec));
            assert!(r.items.is_empty());
        }

        #[test]
        fn closure_extracts_name_from_object_array() {
            // Fig closures often return `[{name, description}]` — the
            // tier_c extractor reads the `name` field.
            let src = r#"(() => [{ name: "alpha" }, { name: "beta" }])()"#;
            let r = complete("x ", 2, &registry_with(spec_with_custom(src)));
            let names: Vec<_> = r.items.iter().map(|s| s.display.as_str()).collect();
            assert_eq!(names, ["alpha", "beta"]);
        }
    }

    /// When the `quickjs` feature is OFF (default), a `Generator::Custom`
    /// with `source: Some(...)` still parses cleanly and emits no
    /// candidates. This locks in the wire-compat guarantee: converter
    /// JSON written by a quickjs-aware build is still loadable by the
    /// quickjs-free default binary.
    #[cfg(not(feature = "quickjs"))]
    #[test]
    fn custom_with_source_loads_in_default_build() {
        use crate::spec_parser::{Arg, Generator, Subcommand};
        let spec = Subcommand {
            name: "x".into(),
            args: vec![Arg {
                name: Some("opt".into()),
                generators: vec![Generator::Custom {
                    description_hint: None,
                    source: Some(r#"(() => ["unused"])()"#.into()),
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let r = complete("x ", 2, &registry_with(spec));
        // Default build: no Tier C arm, no candidates. (smart
        // filepaths fallback ignores arg.name = "opt".)
        assert!(r.items.is_empty());
    }

    #[test]
    fn filepath_icons_assigned_per_kind() {
        // Symlinks > dirs > files in the icon precedence chain.
        let tmp = std::env::temp_dir().join(format!("nerv-fp-icons-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::create_dir_all(tmp.join("subdir")).unwrap();
        std::fs::write(tmp.join("file.txt"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.join("file.txt"), tmp.join("link")).unwrap();
        let rows = filepaths_at(Some(&tmp), "", false).unwrap();
        let by_name: std::collections::HashMap<_, _> = rows
            .into_iter()
            .map(|(_, display, _, icon)| (display, icon))
            .collect();
        assert_eq!(by_name.get("subdir/"), Some(&Some("📁".into())));
        assert_eq!(by_name.get("file.txt"), Some(&Some("📄".into())));
        #[cfg(unix)]
        assert_eq!(by_name.get("link"), Some(&Some("🔗".into())));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn filepaths_offers_dot_and_dotdot_on_leading_dot() {
        // `open .` / `idea .` / `cd ..` — `.` and `..` should complete
        // to `./` and `../` (trailing slash keeps them distinct from the
        // typed token, which the no-op filter would otherwise drop).
        let tmp = std::env::temp_dir().join(format!("nerv-fp-dot-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join(".hidden"), "x").unwrap();
        let displays = |prefix: &str| -> Vec<String> {
            filepaths_at(Some(&tmp), prefix, false)
                .unwrap()
                .into_iter()
                .map(|(_, d, _, _)| d)
                .collect()
        };

        // Empty prefix: no `.`/`..` noise, and dotfiles stay hidden.
        let empty = displays("");
        assert!(!empty.contains(&"./".to_string()));
        assert!(!empty.contains(&"../".to_string()));

        // Leading dot: both current and parent dir, plus the dotfile.
        let dot = displays(".");
        assert!(dot.contains(&"./".to_string()));
        assert!(dot.contains(&"../".to_string()));
        assert!(dot.contains(&".hidden".to_string()));

        // `..`: parent only — `.` does not start with `..`.
        let dotdot = displays("..");
        assert!(dotdot.contains(&"../".to_string()));
        assert!(!dotdot.contains(&"./".to_string()));

        // Insertion carries the trailing slash (survives the no-op filter).
        let rows = filepaths_at(Some(&tmp), ".", false).unwrap();
        let dot_row = rows.iter().find(|(_, d, _, _)| d == "./").unwrap();
        assert_eq!(dot_row.0, "./");
        assert_eq!(dot_row.2, Some("current directory".to_string()));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn filepaths_case_insensitive_but_exact_case_ranks_first() {
        // macOS's default FS is case-insensitive, so `cat de` must reach
        // `DEEP_LINKING.md` — but the case the user actually typed leads.
        let tmp = std::env::temp_dir().join(format!("nerv-fp-ci-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::create_dir_all(tmp.join("deep-linking")).unwrap();
        std::fs::write(tmp.join("DEEP_LINKING.md"), "x").unwrap();
        let displays = |prefix: &str| -> Vec<String> {
            filepaths_at(Some(&tmp), prefix, false)
                .unwrap()
                .into_iter()
                .map(|(_, d, _, _)| d)
                .collect()
        };
        let pos = |v: &[String], s: &str| v.iter().position(|d| d == s).unwrap();

        // Lowercase query: both match; the lowercase dir ranks first.
        let lower = displays("de");
        assert!(lower.contains(&"deep-linking/".to_string()));
        assert!(lower.contains(&"DEEP_LINKING.md".to_string()));
        assert!(pos(&lower, "deep-linking/") < pos(&lower, "DEEP_LINKING.md"));

        // Uppercase query: both match; the uppercase file ranks first.
        let upper = displays("DE");
        assert!(upper.contains(&"deep-linking/".to_string()));
        assert!(upper.contains(&"DEEP_LINKING.md".to_string()));
        assert!(pos(&upper, "DEEP_LINKING.md") < pos(&upper, "deep-linking/"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
