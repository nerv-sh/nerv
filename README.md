<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/icon-dark-1024.png">
    <img src="docs/assets/icon-light-1024.png" width="132" alt="Nerv — a purple leaf with its veins (in German, Nerv also names a leaf's veins)">
  </picture>
</p>

<h1 align="center">Nerv</h1>

<p align="center">
  <strong>IDE-grade autocomplete for your terminal.</strong><br>
  Fig-style popup completions for zsh on macOS.<br>
  No login. No AI. No telemetry. No Electron. Just one small binary and your zsh.
</p>

<p align="center">
  <a href="https://github.com/nerv-sh/nerv/actions/workflows/ci.yml"><img src="https://github.com/nerv-sh/nerv/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/nerv-sh/nerv/releases"><img src="https://img.shields.io/github/v/release/nerv-sh/nerv?include_prereleases" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="License"></a>
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#using-the-popup">Keys</a> ·
  <a href="#configuration">Configuration</a> ·
  <a href="#troubleshooting">Troubleshooting</a> ·
  <a href="#how-it-works">How it works</a> ·
  <a href="#how-nerv-compares-to-fig-amazon-q-inshellisense-and-others">Comparison</a> ·
  <a href="#faq">FAQ</a>
</p>

**Nerv** (`nerv-sh/nerv`) is an open-source, IDE-style inline autocomplete
for the macOS terminal. A Rust daemon and a zsh widget show the next token as
you type: subcommands, flags, git branches, npm scripts, kubectl resources,
each with a description, inside the terminal you already use. It runs the Fig
completion engine that AWS open-sourced and the 715 community specs from
[`withfig/autocomplete`](https://github.com/withfig/autocomplete), without
Fig's cloud, login, AI, or Electron app.

```sh
brew install nerv-sh/tap/nerv
eval "$(nerv init zsh)"
```

<p align="center">
  <img src="docs/assets/demo.gif" width="740" alt="nerv in action: typing git ch shows dim ghost text and a popup with descriptions and argument hints, Right-arrow accepts it, git checkout lists the repository's live branches, selecting one and pressing Enter switches branch, npm run lists the scripts from package.json, and cd lists folders labelled with how many items each holds">
</p>

Fig gave the terminal IDE-grade autocomplete: type `git ch` and the next token
is just *there*. Then Fig was acquired, folded into Amazon Q, and the
experience got buried under a mandatory Builder ID login, AI chat, and a
multi-hundred-megabyte bundle. Nerv digs it back out. What shipped as a
desktop app with a cloud attached is now a local daemon and a zsh widget.

| | |
|---|---|
| **Category** | Terminal / shell autocomplete (Fig replacement) |
| **Platform** | macOS on Apple Silicon; zsh ≥ 5.8 by default, bash and fish through an opt-in PTY mode |
| **Language** | Rust (`nerv` CLI 2.9 MB, `nervd` daemon 4.0 MB) and one zsh script |
| **Specs** | 715 commands, 15 MB gzipped, shipped in the package |
| **Latency** | Key press to painted popup: 4 ms median, 14 ms p95 ([how it was measured](#performance)) |
| **Accounts / telemetry / AI** | None, by design |
| **License** | Apache-2.0 (engine), MIT (spec corpus) |

## Highlights

- **715 CLI specs.** `git`, `docker`, `kubectl`, `aws`, `npm`, `cargo`, `gh`,
  `brew`, `terraform` and the rest of the Fig corpus, converted to static JSON
  at build time.
- **Live values, not just flags.** Git branches, npm scripts, kubectl
  namespaces and resources, AWS profiles and resource IDs, SSH hosts, make
  targets, man pages, zoxide directories.
- **Inline ghost text.** The history command you most likely mean, ranked by
  how often and how recently you ran it, in which folder, and what you ran just
  before (`git add .` → `git commit …`). On an empty prompt it predicts the
  command you usually run next. The ranking follows
  [deja](https://github.com/Giammarco-Ferranti/deja).
- **Learns what you pick.** Rows you choose, or type by hand, move up the
  list, more so in the folder where you use them.
- **Understands your shell.** Completes through `alias g=git`, behind `sudo` /
  `env` / `watch`, on the last segment of `git pull && git ch`, and in the
  middle of a line. Your own functions and aliases complete at the first word.
  Flags you already typed aren't offered twice.
- **Stays out of your way.** The widget talks to the daemon over a socket, with
  no process per keystroke. A slow lookup (a `brew` or `docker` shell-out) runs
  in the background and lands on a later keystroke. When you type faster than
  the popup, the popups in between are skipped.
- **Commands without a spec still complete.** Nerv asks the zsh completion
  function the tool installed for itself (`_uv`, `_rg`, …), and otherwise builds
  a spec from the command's `--help` output. A typo in the command word
  (`zpeh` → `zeph`) gets a one-line *did you mean*.
- **Clean uninstall.** `nerv uninstall` takes out the shell hook, the daemon and
  every directory Nerv writes to. That is a release-blocking requirement.

## Install

Requires **macOS on Apple Silicon** and **zsh ≥ 5.8**.

```sh
brew install nerv-sh/tap/nerv
eval "$(nerv init zsh)"
```

That's the whole install. The `eval` line writes a marked block into your
`~/.zshrc` (running it again is harmless) and turns completion on in the current
session. The daemon starts itself, and the specs ship inside the package. Type
`git` and a space, and the popup should appear. If it doesn't, run
`nerv doctor`.

For bash and fish, see [Shells and terminals](#shells-and-terminals).

> Homebrew installs don't trip Gatekeeper: `brew` doesn't quarantine its
> downloads, and the ad-hoc signature from the Rust toolchain is sufficient on
> Apple Silicon. If you download a release tarball in a browser instead, clear
> the flag once with `xattr -dr com.apple.quarantine <path>`.

### Upgrade

```sh
brew upgrade nerv
nerv stop && nerv start     # switch to the new daemon
```

Open a new shell to load the new widget. `nerv doctor` warns when the running
daemon and the installed `nerv` are different versions.

### Uninstall

```sh
nerv uninstall              # first: hook, daemon, caches, logs, config
brew uninstall nerv         # then: the binaries and bundled specs
```

Keep that order. `brew uninstall` alone removes the binaries but leaves the
block in your `~/.zshrc` and Nerv's files behind. `--keep-config` preserves
`~/.config/nerv/`. The one thing `nerv uninstall` leaves on purpose is a backup
of the rc file it edited (`~/.zshrc.nerv-backup-<timestamp>`), for you to
delete. The full list of paths is in
[`docs/uninstall-spec.md`](docs/uninstall-spec.md).

## Using the popup

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/popup-light.png">
    <img src="docs/assets/popup-dark.png" width="620" alt="The Nerv popup under the prompt after typing git c: git subcommands checkout, cherry-pick, clean, clone, commit and config with the typed c marked in purple and dimmed argument hints like [pathspec...], the checkout row highlighted as a purple bar, and a footer showing its description, Switch branches or restore working tree files">
  </picture>
</p>

The popup opens as you type. When you have typed part of a word, the best match
is highlighted. After a space, or once the word is complete, a first row named
**Immediately execute** is highlighted instead, so Enter still runs what you
typed. That row always says what Enter will do: `Enter: run` or `Enter: insert`.

| Key | What it does |
|---|---|
| <kbd>↓</kbd> / <kbd>↑</kbd> | Move the highlight; it wraps at either end |
| <kbd>PageDown</kbd> / <kbd>PageUp</kbd> | Move a page at a time |
| <kbd>Tab</kbd> | Insert the highlighted item and open the next level (a subcommand's flags, a flag's values). On *Immediately execute* it moves to the first item |
| <kbd>Shift</kbd>+<kbd>Tab</kbd> | Move the highlight up |
| <kbd>Enter</kbd> | On *Immediately execute*, run the line as typed. On an item, insert it and stay on the line; a second Enter runs it |
| <kbd>→</kbd> | Accept the grey ghost text |
| <kbd>Esc</kbd> / <kbd>Ctrl</kbd>+<kbd>G</kbd> | Close the popup and its ghost text |

**Enter under `cd`, `pushd` and `z`** inserts the item and runs the line, because
the folder is the whole command. Use Tab to go a folder deeper instead. This
applies only when the item is the command's one argument and, for `cd` and
`pushd`, continues what you typed.

## Configuration

Nerv works without any configuration. One optional file,
`~/.config/nerv/nerv.toml`, holds two settings. Edits apply without restarting
the daemon.

```toml
[matching]
mode = "fuzzy"     # default: "prefix"

[derived]
enabled = false    # default: true
```

**`[matching]`** Prefix matching is the default: `git co` matches `commit`, not
`checkout` (which starts with c-h-e). Fuzzy matching starts at 3 typed
characters and lets at most 4 characters fall between two typed letters, so
`chk` finds `checkout` but not letters scattered across a long name.

**`[derived]`** When a command has no spec, Nerv runs `<command> --help` in the
background (no shell, 1 s timeout, output capped), builds a spec from the output
and caches it under `~/Library/Caches/nerv/derived/`. With `enabled = false` Nerv
never runs `--help`.

### Environment variables

Set these in `~/.zshrc` above the Nerv block. They apply to the zsh widget;
`NERV_AUTOSTART` also applies to the PTY mode.

| Variable | Effect |
|---|---|
| `NERV_POPUP_THEME=native` | Draw the popup only in your theme's 16 colors. By default the highlight bar and matched letters are a fixed purple |
| `NERV_PREDICT=0` | Don't predict the next command on an empty prompt |
| `NERV_COMPSYS=0` | Don't ask zsh completion functions for commands without a spec |
| `NERV_AUTOSUGGEST=0` | With zsh-autosuggestions loaded, let the plugin use its own suggestions instead of Nerv's ranking |
| `NERV_AUTOSTART=0` | Don't start the daemon from the shell; run `nerv start` yourself |

### Add your own specs

Drop a spec JSON into `~/.config/nerv/specs/`, one file per command. A file with
the same name as a bundled spec replaces it completely (no merge), so this is
also how you patch one.
[`examples/specs/claude.json`](examples/specs/claude.json) is a complete example
(the `claude` CLI, which upstream never covered). From a clone of this
repository:

```sh
mkdir -p ~/.config/nerv/specs
cp examples/specs/claude.json ~/.config/nerv/specs/
nerv stop && nerv start     # once, after creating the directory
nerv doctor                 # → "user specs   1 in ~/.config/nerv/specs"
nerv spec list | grep '\*'  # your specs are marked *
```

Later edits are picked up on the next keystroke. A broken file disables only
that one command and shows up red in `nerv doctor`. The format is plain JSON
(`name` / `description` / `subcommands` / `options[].names` / `args`); there are
more examples in
[`crates/nerv-engine/tests/fixtures/specs/`](crates/nerv-engine/tests/fixtures/specs).

## Shells and terminals

| | Status |
|---|---|
| zsh ≥ 5.8 | **Default**, through a native ZLE widget |
| bash, fish | Opt-in PTY mode (below) |
| iTerm2, Terminal.app (incl. tmux inside them) | **Guaranteed**: regressions block a release |
| WezTerm, Alacritty, kitty | Best effort |
| Linux, Windows | Not yet, see the [roadmap](#roadmap) |

The exact terminal contract is in
[`docs/terminal-compat.md`](docs/terminal-compat.md).

### bash and fish

Neither shell has an equivalent of zsh's widgets, so Nerv wraps the shell in a
small PTY program, `nerv-pty`. It only runs when `NERV_PTY=1` is set, so set that
first and then install the block:

```sh
# bash
echo 'export NERV_PTY=1' >> ~/.bashrc
export NERV_PTY=1
eval "$(nerv init bash)"
```

```fish
# fish
echo 'set -gx NERV_PTY 1' >> ~/.config/fish/config.fish
set -gx NERV_PTY 1
nerv init fish | source
```

macOS terminals open bash as a login shell, which reads `~/.bash_profile`; make
sure yours sources `~/.bashrc`.

Two keys differ in this mode: Tab only moves to the next item, and Enter always
runs the line as typed. Accept with <kbd>→</kbd>.

## Troubleshooting

Start with `nerv doctor`. It checks the zsh version, the shell hook, the daemon,
the specs and the history files, and suggests a fix for what it finds.

| Symptom | What to do |
|---|---|
| No popup at all | Open a new shell, then run `nerv doctor` |
| `[nerv] daemon not running` | `nerv start` |
| Odd behavior right after an upgrade | `nerv stop && nerv start`, then open a new shell |
| One command never completes | Look for it under `spec misses` in `nerv doctor`, then [add a spec](#add-your-own-specs) |
| Something else | Check `~/Library/Logs/nerv/nervd.log` and [open an issue](https://github.com/nerv-sh/nerv/issues) |

## How it works

```text
 zsh ───────────────────────────┐          ┌─ nervd (daemon) ────────────────┐
 │ ZLE widget (_nerv.zsh)       │   Unix   │ specs: 715 gzipped JSON files,  │
 │   sends the line, the cursor │  socket  │   loaded on demand, bounded     │
 │   and the current folder     ├─────────►│ live values: git branch,        │
 │                              │          │   npm scripts, … (cached)       │
 │   paints ghost text + popup  │◄─────────┤ ranking: your history and picks │
 └──────────────────────────────┘   rows   └─────────────────────────────────┘
```

- **Specs are compiled, not interpreted.** At build time a converter runs the
  TypeScript specs and emits plain JSON. The daemon reads them off disk when a
  command is first used and drops the least recently used ones, so memory stays
  bounded.
- **Slow lookups leave the keystroke path.** A subprocess
  (`git branch --list`, `cargo metadata`, …) runs on a background thread with a
  hard 800 ms cap. The popup waits at most 50 ms for it; a later result shows on
  the next keystroke. Results are cached for 5 seconds, or 60 for slow lookups.
- **Common sources are read natively.** `package.json`, SSH config and AWS
  profile files are parsed in Rust without starting a process. A sandboxed QuickJS
  interpreter (about 1 MB) runs the JavaScript generators that remain in the
  specs.
- **The widget is plain ZLE.** No alternate screen, no 24-bit color, no PTY in
  between. It uses cursor save/restore, line clearing and indexed colors, so it
  works in ordinary terminals.

### Performance

Measured on Apple Silicon with release builds:

| What | Result |
|---|---|
| Key press to painted popup, one key at a time | 4.0 ms p50, 14.1 ms p95 |
| A whole line sent in one burst, to its last popup | 8.8 ms p50, 14.2 ms p95 |
| Widget ↔ daemon round trip (`git ch`) | under 0.2 ms p50 |
| First use of the largest spec (`aws`, 117 MB as JSON), cold | under 10 ms |

The first two rows are v0.1.61 on an idle M3 Max, across ten lines from `gi` to
`aws ec2 des`; the goal is 25 ms p95. `aws` loads quickly because it is split at
build time into a small root and 343 parts read on demand. To run them yourself:
`scripts/bench-keystroke.py`, `scripts/bench-socket.zsh` and
`crates/nerv-engine/tests/bench_spec_load.rs`.

## Privacy, and what Nerv will never do

Scope is a feature. Nerv has **no** AI, **no** account or login, **no**
telemetry or analytics, **no** auto-updater, and **no** webview. The CLI is
frozen at `init`, `start`, `stop`, `doctor`, `spec list` and `uninstall`; there
is deliberately no `nerv config`. These are documented non-goals, not a backlog.

**Network.** Nerv itself makes no network calls. Live values come from running
the tools you already have, so completing an AWS resource ID runs `aws`, and
`aws` contacts AWS with your credentials as it always does.

**What it records.** Each command you run, with its folder, exit status and the
command before it, goes into `~/Library/Caches/nerv/history.tsv`, readable only
by you, to rank suggestions. Nerv skips commands that start with a space or
match `HISTORY_IGNORE`. To clear it: `nerv stop`, delete the file, `nerv start`.
Details are in [`docs/history-suggestions.md`](docs/history-suggestions.md).

**Where it writes.** `~/.config/nerv/`, `~/Library/Caches/nerv/`,
`~/Library/Logs/nerv/` and the marked block in your shell's rc file. The PTY mode
also uses `~/Library/Application Support/nerv/` and a socket directory under
`$TMPDIR`.

## How Nerv compares to Fig, Amazon Q, inshellisense and others

Nerv occupies a specific spot: Fig's completion UX and spec corpus, with no
runtime beyond a native binary.

| Project | What it is | How Nerv differs |
|---|---|---|
| **Fig** (discontinued 2024) | Electron desktop app with IDE-style autocomplete; the origin of the spec format | Runs Fig's own engine and specs as a local daemon and a zsh widget; no desktop app, no account |
| **Amazon Q Developer CLI**, now **Kiro CLI** | Fig's successor: autocomplete plus agentic AI chat, with a login. The open-source repository gets only critical security fixes; Kiro CLI is closed source | Keeps only the autocomplete half: no login, no AI, no telemetry, a few MB of binaries |
| **inshellisense** (`microsoft/inshellisense`) | Node.js/TypeScript tool that also consumes Fig specs; cross-platform, runs the shell inside a PTY | Rust with no Node at runtime, and in zsh a plain ZLE widget instead of a PTY wrapper |
| **carapace** (`carapace-sh/carapace-bin`) | Go multi-shell completion binary with its own spec format, hooked into each shell's native completion system | An inline popup with descriptions and live values on every keystroke, not a Tab-triggered completer |
| **zsh-autosuggestions** | History-based grey ghost text | Ranks its history ghost by folder and previous command, and adds the spec popup. The two work together: the plugin draws Nerv's ranked ghost first |
| **fzf-tab** | Fuzzy picker over zsh's native `compsys` completions on Tab | Completes as you type from the Fig specs, and falls back to `compsys` only for commands no spec covers |

Nerv is a good fit if you want Fig back on macOS and zsh with zero cloud. It is
not the right tool if you need Linux or Windows today.

## FAQ

**Is Nerv a Fig replacement?**
Yes, for autocomplete on macOS with zsh. It runs the Fig completion engine
(preserved and open-sourced by AWS) and the `withfig/autocomplete` specs. It
does not reproduce Fig's dashboard, dotfile sync, or team features.

**Does Nerv send any data anywhere, or use AI?**
No to both. Suggestions come from static specs, your local history, and the
output of commands on your machine. See
[Privacy](#privacy-and-what-nerv-will-never-do).

**Which commands does Nerv complete?**
715 from the `withfig/autocomplete` corpus, including git, docker, kubectl, helm,
aws, gcloud, npm, yarn, pnpm, cargo, gh, brew, terraform, make and ssh.
`nerv spec list` prints the installed set. Other commands fall back to their own
zsh completion function or a spec derived from `--help`.

**Does Nerv work on Linux or Windows?**
Not yet. v1.0 is macOS on Apple Silicon only; Linux is planned for v1.x,
Windows later.

**Does it work with oh-my-zsh, powerlevel10k, tmux, and zsh-autosuggestions?**
Yes. The widget rebinds its keys after other frameworks load, aligns the
popup under a full-width powerlevel10k prompt, and is tested inside tmux.
With zsh-autosuggestions loaded, the plugin keeps drawing the ghost text but
takes it from Nerv's ranking first
([details](docs/history-suggestions.md#7-with-zsh-autosuggestions)).

**Does it slow down opening a shell?**
Barely. The `.zshrc` block sources a cached copy of the widget and does not start
`nerv`. After an upgrade the cache is rewritten once. If your block is old enough
to contain only an `eval`, run `nerv init zsh` once to refresh it.

**Does Nerv need Node.js, Python, or a JavaScript runtime?**
No. Specs are converted to JSON at build time, and the small QuickJS interpreter
is inside the binary.

## Roadmap

- **v1.0**: macOS and zsh, currently in internal dogfooding. The blockers are
  written acceptance criteria: latency budget, terminal matrix, error messages,
  complete uninstall.
- **v1.x**: Linux, and Windows later. More of the remaining JavaScript
  generators.

## Contributing

Completion bugs are the most valuable reports right now. A one-liner in
[an issue](https://github.com/nerv-sh/nerv/issues) with the exact input and what
you expected is enough.

To build from source you need Rust (the toolchain is pinned in
`rust-toolchain.toml`) and `protoc`:

```sh
brew install protobuf
cargo build --release -p nerv-cli -p nerv-daemon \
  --features nerv-cli/quickjs,nerv-daemon/quickjs

# before opening a PR
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Commits require a DCO sign-off (`git commit -s`). A behavior change updates the
matching document in the same PR. Most of these documents are in Korean:

| Document | Covers |
|---|---|
| [`docs/history-suggestions.md`](docs/history-suggestions.md) | Ghost text, prediction, what is recorded (English) |
| [`docs/terminal-compat.md`](docs/terminal-compat.md) | Terminal matrix, escape sequences, key behavior per mode |
| [`docs/spec-conversion-policy.md`](docs/spec-conversion-policy.md) | Spec conversion, layers, `--help` derivation |
| [`docs/error-states.md`](docs/error-states.md) | Error messages and `nerv doctor` |
| [`docs/uninstall-spec.md`](docs/uninstall-spec.md) | Every path Nerv writes and how it is removed |
| [`tools/ts-to-json/README.md`](tools/ts-to-json/README.md) | The TypeScript to JSON spec converter (English) |

## License

Apache-2.0, see [`LICENSE`](LICENSE).

Nerv stands on two upstream projects, gratefully:
[`withfig/autocomplete`](https://github.com/withfig/autocomplete) (the spec
corpus, MIT) and
[`aws/amazon-q-developer-cli-autocomplete`](https://github.com/aws/amazon-q-developer-cli-autocomplete)
(the preserved Fig engine, Apache-2.0 + MIT). See [`NOTICE`](NOTICE).
