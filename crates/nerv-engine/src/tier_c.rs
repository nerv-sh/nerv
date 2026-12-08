//! Tier C closure executor — opt-in via `feature = "quickjs"`.
//!
//! Runs the JS body of a `Generator::Custom { source: Some(...) }`
//! inside a fresh [`nerv_quickjs::Sandbox`] and coerces the result
//! into a list of candidate strings the engine can surface.
//!
//! Scope of this module:
//!  - Provide one entry point — [`execute_custom_source`] — that the
//!    generator dispatcher in `complete.rs` can call when (a) the
//!    `quickjs` feature is on AND (b) the Custom variant carries an
//!    inline `source` string.
//!  - Strict execution budget: 200ms by default, matching the Tier B
//!    `script` runner. Stale shell completions are worse than missing
//!    ones.
//!  - Fig runtime shims: the sandbox is primed with the TS async helpers
//!    (`__awaiter`/`__generator`), a real `executeShellCommand` /
//!    `executeCommand` host binding (spawns the spec-defined command in
//!    the client cwd — same trust boundary as a Tier B `script`, except
//!    that a user token holding shell syntax interpolated into the
//!    command is refused: [`interpolates_shell_syntax`]), and
//!    the live `tokens` array via `globalThis.__nerv_tokens`. Closures
//!    that reach for anything else (`process`, `fetch`, filesystem) throw
//!    and we treat that as a soft failure (no candidates).
//!
//! Module is gated by `cfg(feature = "quickjs")` at the declaration
//! site in `lib.rs`; no inner `#![cfg(...)]` needed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use nerv_quickjs::Sandbox;

use crate::complete::{ArmTtl, GeneratorCacheKey, GeneratorCacheMap};
use serde_json::Value;

/// 200ms ceiling on Tier C closure runtime. Matches the Tier B script
/// runner so a single slow closure can't blow the whole 25ms input
/// latency budget — it just yields zero candidates and the dispatcher
/// falls through to the next generator.
pub const DEFAULT_BUDGET: Duration = Duration::from_millis(200);

/// Execute a captured Custom closure with the live `tokens` list and the
/// client `cwd`. The source is an expression that resolves to the
/// closure's return value (the converter emits closure-call form). The
/// sandbox is primed with the TS async shims, a real `executeShellCommand`
/// host binding (spawns in `cwd`, same trust as a Tier B script), and the
/// token array. Returns the extracted candidate strings, or `None` on any
/// failure (parse / throw / timeout / non-settling promise / non-array).
pub fn execute_custom_source(
    source: &str,
    tokens: &[String],
    cwd: Option<&Path>,
) -> Option<Vec<String>> {
    execute_with_budget(source, tokens, cwd, DEFAULT_BUDGET)
}

/// [`execute_custom_source`] behind [`TIER_C_CACHE`] through
/// [`crate::complete::cached_arm`] — what the generator dispatcher calls.
/// The keystroke never waits on the closure: a cold key waits at most the
/// arm's sync window, an expired one serves its stale answer, and a key
/// one typed character past a cached one serves that neighbour's answer
/// ([`shorter_token_result`]) while the exact key fills in the background.
pub fn execute_custom_source_cached(
    source: &str,
    tokens: &[String],
    cwd: Option<&Path>,
) -> Option<Vec<String>> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut hasher);
    let mut argv = Vec::with_capacity(tokens.len() + 2);
    argv.push("<nerv:tier-c>".to_string());
    argv.push(format!("{:016x}", hasher.finish()));
    argv.extend(tokens.iter().cloned());
    // One populator per closure line: the slot drops the token being
    // typed, so fast typing runs the closure once at a time instead of a
    // thread, a sandbox and a shell call per character.
    let slot: GeneratorCacheKey = (
        argv[..argv.len().saturating_sub(1).max(2)].to_vec(),
        cwd.map(Path::to_path_buf),
    );
    let key: GeneratorCacheKey = (argv, cwd.map(Path::to_path_buf));
    let probe = key.clone();
    let (src, toks, dir) = (
        source.to_string(),
        tokens.to_vec(),
        cwd.map(Path::to_path_buf),
    );
    crate::complete::cached_arm(
        &TIER_C_CACHE,
        ArmTtl::Fixed,
        key,
        slot,
        move |map| shorter_token_result(map, &probe),
        move || execute_custom_source(&src, &toks, dir.as_deref()),
    )
}

/// Process-wide memo of closure results, keyed by (source hash, tokens,
/// cwd) under a synthetic tag. Its own map so per-keystroke Tier C keys
/// never evict Tier B entries. Misses (`None`) are memoized too.
static TIER_C_CACHE: std::sync::LazyLock<std::sync::Mutex<GeneratorCacheMap>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// The fresh answer of the same closure, earlier tokens and cwd while the
/// last token was shorter — the user typed past it. Never reaches back
/// across a `/` in the last token (another path segment lists other
/// entries). The dispatcher prefix-filters candidates against the typed
/// tail, so the shorter token's (wider) answer narrows to what still fits.
fn shorter_token_result(map: &GeneratorCacheMap, key: &GeneratorCacheKey) -> Option<Vec<String>> {
    let (argv, cwd) = key;
    // Tag and hash, then at least one token.
    if argv.len() < 3 {
        return None;
    }
    let last = argv.last()?;
    let floor = last.rfind('/').map_or(0, |i| i + 1);
    let mut probe = (argv.clone(), cwd.clone());
    for (i, _) in last.char_indices().rev() {
        if i < floor {
            break;
        }
        *probe.0.last_mut()? = last[..i].to_string();
        if let Some(entry) = map.get(&probe).filter(|e| e.fresh()) {
            if entry.outcome.is_some() {
                return entry.outcome.clone();
            }
        }
    }
    None
}

/// Lower-level entry point that lets the caller dial the budget. Tests
/// use this to assert the timeout path.
pub fn execute_with_budget(
    source: &str,
    tokens: &[String],
    cwd: Option<&Path>,
    budget: Duration,
) -> Option<Vec<String>> {
    run_in_sandbox(source, tokens, cwd, budget)
        .ok()
        .and_then(|v| extract_string_candidates(&v))
}

/// Shared sandbox pipeline. Surfaces the failing stage as a string so a
/// diagnostic harness can bucket errors; production callers ignore it.
fn run_in_sandbox(
    source: &str,
    tokens: &[String],
    cwd: Option<&Path>,
    budget: Duration,
) -> Result<Value, String> {
    let sandbox = Sandbox::new().map_err(|e| format!("init: {e}"))?;
    sandbox
        .install_ts_helpers()
        .map_err(|e| format!("helpers: {e}"))?;
    // Real shell host binding: closures that `await executeShellCommand(…)`
    // spawn the spec-defined command in the client cwd (200ms/drain cap).
    let exec_cwd: Option<PathBuf> = cwd.map(Path::to_path_buf);
    let exec_tokens = tokens.to_vec();
    sandbox
        .set_shell_exec(move |cmd| {
            if interpolates_shell_syntax(&cmd, &exec_tokens) {
                return String::new();
            }
            run_shell(&cmd, exec_cwd.as_deref())
        })
        .map_err(|e| format!("exec-bind: {e}"))?;
    let bind = format!(
        "globalThis.__nerv_tokens = {};\n",
        serde_json::to_string(tokens).map_err(|e| format!("tokens: {e}"))?
    );
    sandbox
        .eval_isolated(&bind)
        .map_err(|e| format!("tokens-eval: {e}"))?;
    sandbox
        .eval_resolved(&wrap_source(source), budget)
        .map_err(|e| format!("eval: {e}"))
}

/// Diagnostic entry point for the recovery-measurement harness. Returns
/// the raw JSON value or the failing-stage string. Not used in
/// production — only `tests/measure_tierc.rs` calls it.
pub fn execute_debug(
    source: &str,
    tokens: &[String],
    cwd: Option<&Path>,
    budget: Duration,
) -> Result<Value, String> {
    run_in_sandbox(source, tokens, cwd, budget)
}

/// Characters that make `sh -c` do more than run one command with its
/// arguments: separators, pipes, substitution, redirection, quoting,
/// escapes, globs, braces and comments. Line breaks and other controls
/// are caught by `is_control`.
const SHELL_SYNTAX: &[char] = &[
    ';', '&', '|', '`', '$', '<', '>', '(', ')', '\\', '\'', '"', '*', '?', '[', ']', '{', '}', '#',
];

/// Whether `cmd` may carry shell syntax the user typed. Vendor closures
/// build their command by string interpolation (`aws ecs list-tasks
/// --cluster ${param}`), often from a piece of the token (aws s3 cuts it
/// at the last `/`), so such syntax would run as shell code at completion
/// time, before the user pressed Enter — even from a pasted line.
///
/// Fail-closed: when a token holds a shell-syntax char and the command
/// holds that same char anywhere, the call is refused — whether the
/// closure pasted the whole token, a slice of it, or the spec's own text
/// happens to use the char. The call then answers empty, a soft failure
/// the closure already handles. Commands built from plain tokens run.
fn interpolates_shell_syntax(cmd: &str, tokens: &[String]) -> bool {
    tokens.iter().any(|t| {
        t.chars()
            .filter(|&c| SHELL_SYNTAX.contains(&c) || c.is_control())
            .any(|c| cmd.contains(c))
    })
}

type ShellCacheKey = (String, Option<PathBuf>);
type ShellCacheMap = std::collections::HashMap<ShellCacheKey, (std::time::Instant, String)>;

/// Process-wide cache of `executeShellCommand` stdout, keyed by
/// (command, cwd). Tier C closures shell out to real commands (`aws s3
/// ls`, `ssh -G`, …) that cost hundreds of ms — mostly network. Without
/// this every keystroke that re-runs the closure re-spawns the same
/// command; the 5s TTL means only the first keystroke of a burst pays,
/// the rest hit cache. Same policy as the Tier B `GENERATOR_CACHE`.
static SHELL_CACHE: std::sync::LazyLock<std::sync::Mutex<ShellCacheMap>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
const SHELL_CACHE_TTL: Duration = Duration::from_secs(5);
const SHELL_CACHE_MAX: usize = 64;

/// Spawn `sh -c <cmd>` in `cwd` and return its stdout (empty on failure
/// or timeout), memoised for [`SHELL_CACHE_TTL`]. The command text
/// originates from the vendored spec closure — the same trust boundary
/// as a Tier B `script` generator — but closures interpolate the user's
/// tokens into it, so the binding checks [`interpolates_shell_syntax`]
/// before calling this.
fn run_shell(cmd: &str, cwd: Option<&Path>) -> String {
    let key: ShellCacheKey = (cmd.to_string(), cwd.map(Path::to_path_buf));
    if let Ok(cache) = SHELL_CACHE.lock() {
        if let Some((stamp, out)) = cache.get(&key) {
            if stamp.elapsed() < SHELL_CACHE_TTL {
                return out.clone();
            }
        }
    }
    let out = spawn_shell(cmd, cwd);
    if let Ok(mut cache) = SHELL_CACHE.lock() {
        if cache.len() >= SHELL_CACHE_MAX {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(key, (std::time::Instant::now(), out.clone()));
    }
    out
}

fn spawn_shell(cmd: &str, cwd: Option<&Path>) -> String {
    let mut command = std::process::Command::new("sh");
    command.arg("-c").arg(cmd);
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    crate::complete::spawn_with_timeout(&mut command, 8192)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

/// Wrap user `source` so it can read tokens via a stable name. The
/// converter is expected to emit closure-call form already (so the
/// expression resolves to the return value), e.g.:
///
/// ```text
/// (async (tokens, exec) => tokens.map(t => t.toUpperCase()))(
///   globalThis.__nerv_tokens, () => Promise.resolve(""),
/// )
/// ```
///
/// This function is a no-op trim/wrap; we keep it as a seam so a
/// future converter pass can change the shape without recompiling the
/// engine.
fn wrap_source(source: &str) -> String {
    source.to_string()
}

/// Walk a serde_json::Value into a flat candidate list. Accepted shapes
/// mirror what real Fig closures return:
///   - `["a", "b"]`                        → ["a", "b"]
///   - `[{ name: "a" }, { name: "b" }]`    → ["a", "b"]
///   - anything else                       → None
fn extract_string_candidates(v: &Value) -> Option<Vec<String>> {
    let arr = v.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            out.push(s.to_string());
        } else if let Some(obj) = item.as_object() {
            if let Some(name) = obj.get("name").and_then(|n| n.as_str()) {
                out.push(name.to_string());
            }
        }
        // Silently skip unrecognised shapes — same policy the engine
        // applies to generators that emit `null` items.
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_string_array() {
        let src = r#"["main", "dev"]"#;
        let got = execute_custom_source(src, &[], None);
        assert_eq!(got, Some(vec!["main".into(), "dev".into()]));
    }

    #[test]
    fn extracts_object_array_via_name_field() {
        let src = r#"[{ name: "alpha" }, { name: "beta" }]"#;
        let got = execute_custom_source(src, &[], None);
        assert_eq!(got, Some(vec!["alpha".into(), "beta".into()]));
    }

    #[test]
    fn skips_unrecognised_items() {
        // Mix valid strings, objects with `name`, and unrecognised
        // values. Output preserves the valid ones in order.
        let src = r#"["good", 42, { other: 1 }, { name: "also" }, null]"#;
        let got = execute_custom_source(src, &[], None).unwrap();
        assert_eq!(got, vec!["good".to_string(), "also".to_string()]);
    }

    #[test]
    fn tokens_are_visible_to_closure() {
        // The closure can read the array we pinned via globalThis.
        let src = "globalThis.__nerv_tokens.map(t => t.toUpperCase())";
        let got = execute_custom_source(src, &["git".to_string(), "co".to_string()], None);
        assert_eq!(got, Some(vec!["GIT".into(), "CO".into()]));
    }

    #[test]
    fn returns_none_on_non_array_result() {
        let src = r#""just a string""#;
        let got = execute_custom_source(src, &[], None);
        assert_eq!(got, None);
    }

    #[test]
    fn returns_none_on_thrown_error() {
        let src = r#"throw new Error("nope")"#;
        let got = execute_custom_source(src, &[], None);
        assert_eq!(got, None);
    }

    #[test]
    fn budget_kills_infinite_loop() {
        // Pin the budget to a small value so the test stays fast.
        let src = "while (true) {}";
        let got = execute_with_budget(src, &[], None, Duration::from_millis(50));
        assert_eq!(got, None);
    }

    #[test]
    fn closure_shells_out_via_exec_binding() {
        // End-to-end: an async closure runs a real command through the
        // host binding and splits stdout into candidates.
        let src = r#"(async () => { const o = await executeShellCommand("printf 'main\ndev\nfeat'"); return o.split("\n"); })()"#;
        let got = execute_custom_source(src, &[], None);
        assert_eq!(got, Some(vec!["main".into(), "dev".into(), "feat".into()]));
    }

    #[test]
    fn host_bindings_throw_softly() {
        // The sandbox shims console / process / executeShellCommand, but
        // not the browser/network surface — a closure reaching for `fetch`
        // throws and we fall through to None rather than crash.
        let src = "fetch('https://example.com').then(r => [r])";
        let got = execute_custom_source(src, &[], None);
        assert_eq!(got, None);
    }

    /// The production entry (`execute_custom_source_cached`, what the
    /// generator dispatcher calls) serves repeat lines deterministically
    /// — same result twice — without the caller touching the memo.
    /// The pid tag keeps the process-wide cache key unique to this test.
    #[test]
    fn cached_public_path_serves_repeat_lines() {
        let tag = format!("/* pin-pub-{} */", std::process::id());
        let src = format!(
            r#"{tag}(async () => {{ const o = await executeShellCommand("printf 'main\ndev'"); return o.split("\n"); }})()"#
        );
        let tokens: Vec<String> = vec![];
        // The first keystroke may defer to the background (slice 02).
        let first = settle(&src, &tokens, None);
        let second = execute_custom_source_cached(&src, &tokens, None);
        assert_eq!(first, Some(vec!["main".into(), "dev".into()]));
        assert_eq!(second, first);
    }

    /// …and a failing closure stays failing through the cache (its
    /// `None` is memoized per TTL, so a 200ms-burning closure blocks
    /// once per burst, not once per keystroke).
    #[test]
    fn cached_public_path_memoizes_failure() {
        let tag = format!("/* pin-pub-fail-{} */", std::process::id());
        let src = format!(r#"{tag}throw new Error("nope")"#);
        let tokens: Vec<String> = vec![];
        assert_eq!(execute_custom_source_cached(&src, &tokens, None), None);
        assert_eq!(execute_custom_source_cached(&src, &tokens, None), None);
    }

    /// `run_shell` failure contract: non-zero exit with no output and an
    /// impossible cwd both answer `""` (never a panic, never stale
    /// bytes); `pwd` under two dirs proves the cache is keyed per cwd.
    /// Pid-scoped dirs: the process-wide SHELL_CACHE key must not leak
    /// across tests.
    #[test]
    fn run_shell_failure_and_cwd_contract() {
        let base = std::env::temp_dir().join(format!("nerv-pin-sh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let a = base.join("a");
        let b = base.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        assert_eq!(run_shell("exit 3", None), "");
        assert_eq!(run_shell("echo hi", Some(&base.join("absent"))), "");
        let out_a = run_shell("pwd", Some(&a));
        let out_b = run_shell("pwd", Some(&b));
        assert!(out_a.trim_end().ends_with("/a"), "{out_a:?}");
        assert!(out_b.trim_end().ends_with("/b"), "{out_b:?}");
        std::fs::remove_dir_all(&base).ok();
    }

    /// Slice 03 (security A, item 2): vendor closures interpolate the
    /// user's token into `executeShellCommand` (`aws ecs list-tasks
    /// --cluster ${param}`). A token holding shell syntax must not run as
    /// shell code at completion time — the call answers empty instead.
    #[test]
    fn tier_c_token_guard_refuses_interpolated_shell_syntax() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("pwn");
        let src = r#"(async () => { const t = globalThis.__nerv_tokens; const o = await executeShellCommand("echo " + t[1]); return [o.trim() || "empty"]; })()"#;
        for evil in [
            format!("x;touch '{}'", marker.display()),
            format!("x$(touch '{}')", marker.display()),
            format!("x|touch '{}'", marker.display()),
        ] {
            let tokens = vec!["tool".to_string(), evil.clone()];
            assert_eq!(
                execute_custom_source(src, &tokens, None),
                Some(vec!["empty".to_string()]),
                "{evil}"
            );
            assert!(!marker.exists(), "the token ran as shell code: {evil}");
        }
    }

    /// aws s3 cuts the token at its last `/` before interpolating it, so
    /// the whole token never appears in the command — the guard must
    /// still refuse.
    #[test]
    fn tier_c_token_guard_refuses_a_slice_of_the_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("pwn");
        let src = r#"(async () => { const t = globalThis.__nerv_tokens; const last = t[t.length - 1]; const o = await executeShellCommand("echo " + last.slice(0, last.lastIndexOf("/") + 1)); return [o.trim() || "empty"]; })()"#;
        let evil = format!("s3://b/x;touch '{}';/a", marker.display());
        let tokens = vec!["aws".to_string(), evil];
        assert_eq!(
            execute_custom_source(src, &tokens, None),
            Some(vec!["empty".to_string()])
        );
        assert!(!marker.exists(), "a slice of the token ran as shell code");
    }

    /// A token without shell syntax still reaches the command.
    #[test]
    fn tier_c_token_guard_keeps_plain_tokens() {
        let src = r#"(async () => { const t = globalThis.__nerv_tokens; const o = await executeShellCommand("echo " + t[1]); return [o.trim()]; })()"#;
        for plain in ["s3://bucket/dir/", "--flag=value", "my-cluster_1"] {
            let tokens = vec!["tool".to_string(), plain.to_string()];
            assert_eq!(
                execute_custom_source(src, &tokens, None),
                Some(vec![plain.to_string()])
            );
        }
    }

    #[test]
    fn process_env_shim_is_readable() {
        // `process.env` is seeded from the daemon env so path-building
        // closures work (`environmentVariables` aliases it too).
        let src = "[typeof process.env, typeof environmentVariables, typeof console.log]";
        let got = execute_custom_source(src, &[], None).unwrap();
        assert_eq!(got, vec!["object", "object", "function"]);
    }

    /// Slice 02 (perf A, item 1): a cold Tier C closure whose shell call
    /// is slow must not hold the keystroke. Structural: the shell touches
    /// a marker only after its sleep, so the call must return while the
    /// marker is absent; the result lands for a later call.
    #[test]
    fn keystroke_never_blocks_tier_c() {
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("done");
        let src = format!(
            r#"(async () => {{ const o = await executeShellCommand("sleep 0.6; touch '{}'; echo hi"); return o.split("\n").filter(Boolean); }})()"#,
            marker.display()
        );
        let tokens = vec!["tool".to_string(), String::new()];
        let first = execute_custom_source_cached(&src, &tokens, None);
        assert!(
            !marker.exists(),
            "the call returned only after the closure finished — it blocked"
        );
        assert_eq!(
            first, None,
            "a cold slow closure serves nothing this keystroke"
        );
        let stop = Instant::now() + Duration::from_secs(10);
        let mut got = None;
        while got.is_none() && Instant::now() < stop {
            std::thread::sleep(Duration::from_millis(20));
            got = execute_custom_source_cached(&src, &tokens, None);
        }
        assert_eq!(
            got,
            Some(vec!["hi".to_string()]),
            "the result lands for a later keystroke"
        );
    }

    /// Poll [`execute_custom_source_cached`] until it answers, up to 10s.
    fn settle(src: &str, tokens: &[String], cwd: Option<&Path>) -> Option<Vec<String>> {
        let stop = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let got = execute_custom_source_cached(src, tokens, cwd);
            if got.is_some() || std::time::Instant::now() >= stop {
                return got;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Slice 02 (perf A, item 5): one more typed character is a new cache
    /// key, but the closure's answer for the shorter token is served at
    /// once while the exact key fills in the background. The fallback
    /// never crosses a path segment, a cwd or an earlier token.
    #[test]
    fn tier_c_partial_token_serves_shorter_result() {
        let tag = format!("/* partial-{} */", std::process::id());
        let src = format!(
            r#"{tag}(async () => {{ const t = globalThis.__nerv_tokens; const last = t[t.length - 1]; await executeShellCommand("sleep 0.3; echo '" + last + "'"); return [last + "x"]; }})()"#
        );
        let line = |last: &str| vec!["tool".to_string(), last.to_string()];
        assert_eq!(settle(&src, &line("bu"), None), Some(vec!["bux".into()]));
        // One more character: the "bu" answer, served without waiting.
        assert_eq!(
            execute_custom_source_cached(&src, &line("buc"), None),
            Some(vec!["bux".into()])
        );
        assert!(settle(&src, &line("buck"), None).is_some());
        // A new path segment, another cwd, another earlier token: no
        // neighbour, so a cold slow key serves nothing this keystroke.
        assert_eq!(
            execute_custom_source_cached(&src, &line("bu/k"), None),
            None
        );
        assert_eq!(
            execute_custom_source_cached(&src, &line("buz"), Some(Path::new("/tmp"))),
            None
        );
        let other = vec!["other".to_string(), "buz".to_string()];
        assert_eq!(execute_custom_source_cached(&src, &other, None), None);
    }

    /// Fast typing runs the closure one at a time per line, not once per
    /// typed character: three keystrokes while the first is still
    /// computing start one run. Each run appends a line to a log file.
    #[test]
    fn tier_c_one_populator_per_closure_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("runs");
        let done = dir.path().join("done");
        // Each run logs at its start, so every run the three keystrokes
        // started has logged by the time the first one touches `done`.
        let src = format!(
            r#"(async () => {{ const t = globalThis.__nerv_tokens; await executeShellCommand("echo run >> '{}'; sleep 0.4; touch '{}'; echo " + t[t.length - 1]); return ["x"]; }})()"#,
            log.display(),
            done.display()
        );
        for last in ["a", "ab", "abc"] {
            let line = vec!["tool".to_string(), last.to_string()];
            let _ = execute_custom_source_cached(&src, &line, None);
        }
        let stop = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done.exists() && std::time::Instant::now() < stop {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(done.exists(), "the closure never finished");
        let runs = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(
            runs.lines().count(),
            1,
            "one closure run per line at a time"
        );
    }

    /// Slice 02: the closure runs once per (closure, tokens, cwd) inside
    /// the TTL — a repeat is served from the cache, and a different cwd
    /// is a different key. `Math.random` makes a rerun visible.
    #[test]
    fn tier_c_memo_runs_once_per_key_and_cwd() {
        let tag = format!("/* memo-{} */", std::process::id());
        let src = format!("{tag}[String(Math.random())]");
        let tokens = vec!["tool".to_string()];
        let a = settle(&src, &tokens, Some(Path::new("/tmp/nerv-a")));
        assert!(a.is_some());
        assert_eq!(
            execute_custom_source_cached(&src, &tokens, Some(Path::new("/tmp/nerv-a"))),
            a
        );
        let b = settle(&src, &tokens, Some(Path::new("/tmp/nerv-b")));
        assert!(b.is_some());
        assert_ne!(a, b, "another cwd must run the closure again");
    }
}
