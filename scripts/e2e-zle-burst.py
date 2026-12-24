"""E2E: typing faster than the popup, and lists longer than one reply.

The widget skips completion while more keys are waiting and catches up at
the last one, or at the key that acts on the popup. So a line written in
one burst must leave the same screen as the same keys typed slowly, also
when the burst ends in Tab. Enter is the exception: at the end of a burst it
runs the line as typed, since no popup was there to pick from.

Over the socket a long list arrives as its first rows only; the rest is
fetched when the selection moves past them. The box must count all of
them, and the row picked far down must be the one inserted.

Run from repo root:  uv run -q --with pyte python3 scripts/e2e-zle-burst.py
Requires: cargo-built debug binaries, zsh.
"""
import json, os, shutil, subprocess, sys, tempfile, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from zle_harness import PROMPT, Shell  # noqa: E402

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
NERV = os.path.join(REPO, "target", "debug", "nerv")
TAB, ENTER, DOWN, UP, LEFT, BS = "\t", "\r", "\x1b[B", "\x1b[A", "\x1b[D", "\x7f"
ROWS = 100  # more than wire::HEAD_ROWS
fails = []


def check(name, ok, detail=""):
    print(f"[e2e-burst] {'ok  ' if ok else 'FAIL'} {name}" + ("" if ok else f"\n{detail}"), flush=True)
    if not ok:
        fails.append(name)


def screen(sh):
    return "\n".join(l.rstrip() for l in sh.screen.display).rstrip()


def typed(env, home, keys, burst):
    """The settled screen after `keys`, in one write or one by one."""
    sh = Shell(env, home)
    # Keys sent before zle is up are echoed by the terminal.
    sh.settle(lambda: sh.cursor_line().startswith(PROMPT.rstrip()), seconds=20)
    try:
        if burst:
            os.write(sh.master, "".join(keys).encode())
        else:
            for k in keys:
                sh.key(k)
                sh.pump(0.15)
        sh.settle(seconds=1.5)
        return screen(sh)
    finally:
        sh.close()


def main():
    home = tempfile.mkdtemp(prefix="nerv-burst-", dir="/tmp")
    specs = os.path.join(home, "specs")
    shutil.copytree(os.path.join(REPO, "crates/nerv-engine/tests/fixtures/specs"), specs)
    with open(os.path.join(specs, "big.json"), "w") as f:
        json.dump({"name": "big", "subcommands": [
            {"name": f"sub-{i:03}", "description": f"row {i}"} for i in range(1, ROWS + 1)]}, f)
    with open(os.path.join(specs, "slow.json"), "w") as f:
        json.dump({"name": "slow", "args": [{"name": "x", "generators": [
            {"type": "template", "script": ["sh", "-c", "sleep 0.3; echo alpha; echo beta"]}]}]}, f)
    env = {k: v for k, v in os.environ.items() if not k.startswith("NERV")}
    env.update(HOME=home, ZDOTDIR=home, TERM="xterm-256color", NERV_AUTOSTART="0", NERV_SPECS_DIR=specs,
               NERV_FRECENCY_FILE="-", NERV_MISSES_FILE="-", NERV_HISTORY_FILE=os.path.join(home, "history.tsv"), NERV_PATH_SCAN="0")
    # A reply is only cut next to a ranked ghost, which takes a history.
    with open(env["NERV_HISTORY_FILE"], "w") as f:
        f.write(f"{int(time.time())}\t0\t/elsewhere\t\tunrelated command\t\n")
    with open(os.path.join(home, ".zshrc"), "w") as f:
        f.write(f"PS1='{PROMPT}'\nunsetopt BEEP\nautoload -Uz compinit; compinit -u -D\nprint -s 'git c'\nbig() {{ print -r -- \"ran:$*\" }}\n"
                f'eval "$({NERV} init zsh)"\n')
    # Once ahead, so no shell prints the "installed" notice.
    subprocess.run([NERV, "init", "zsh"], env=env, capture_output=True)
    subprocess.run([NERV, "start"], env=env, capture_output=True)
    try:
        for name, keys in {
            "partial word": [*"git ch"],
            "word finished": [*"git checkout "],
            "backspaces": [*"git checkout", BS, BS, BS, BS],
            "burst ends in Tab": [*"git che", TAB],
            "burst ends in arrows": [*"git c", DOWN, DOWN],
            "burst ends in an unwrapped key": [*"git che x", "\x01"],
            "cursor moved back": [*"git che", LEFT, LEFT],
            "command run": [*"print -r hello", ENTER],
            "a recalled line edited, then Tab": [UP, "h", TAB],
            "Tab over a key still to come": [*"git che", TAB, "x"],
        }.items():
            slow, fast = typed(env, home, keys, False), typed(env, home, keys, True)
            check(name, slow == fast, f"--- slow\n{slow}\n--- burst\n{fast}")

        for line, want in {
            "big sub-00": "ran:sub-00",  # rows match, none was seen
            "print -r -- a:${+functions[big]}:$HOME": f"a:1:{home}",  # zsh offers the word itself
        }.items():
            shown = typed(env, home, [*line, ENTER], True).splitlines()
            check(f"Enter runs the burst as typed: {line}",
                  want in shown and PROMPT + line in shown, "\n".join(shown))
        # Text, a pause, Enter: the popup is up by then, and the typed word
        # is not a pick.
        sh = Shell(env, home)
        try:
            os.write(sh.master, b"print -r -- a:$HOME")
            sh.settle(seconds=2.0)
            sh.key(ENTER)
            sh.settle(lambda: f"a:{home}" in screen(sh).splitlines())
            check("Enter after a pause runs a complete word", f"a:{home}" in screen(sh).splitlines(), screen(sh))
        finally:
            sh.close()

        # Keys that arrive while the daemon is still busy with the last one:
        # the widget drops that wait, and must not take the late reply for
        # the next one's.
        sh = Shell(env, home)
        try:
            sh.type("slow al", gap=0.015)
            sh.settle(lambda: "alpha" in screen(sh), seconds=6)
            sh.type("\x7f\x7fbe", gap=0.015)
            sh.settle(lambda: "beta" in "\n".join(sh.box()), seconds=6)
            box = "\n".join(sh.box())
            check("keys typed over a slow reply", "beta" in box and "alpha" not in box, screen(sh))
        finally:
            sh.close()

        sh = Shell(env, home)
        try:
            sh.type("big ")
            sh.settle(lambda: any("[" in l for l in sh.box()))
            check("a cut list counts every row", f"[{ROWS}]" in screen(sh), screen(sh))
            sh.key(UP)
            sh.settle(lambda: f"[{ROWS}/{ROWS}]" in screen(sh))
            check("up from the top lands on the last row",
                  f"[{ROWS}/{ROWS}]" in screen(sh) and f"sub-{ROWS}" in screen(sh), screen(sh))
            sh.key(DOWN)
            for _ in range(45):
                sh.key(DOWN)
            sh.settle(lambda: f"[45/{ROWS}]" in screen(sh))
            check("down walks past the first reply",
                  f"[45/{ROWS}]" in screen(sh) and "sub-045" in screen(sh), screen(sh))
            sh.key(ENTER)
            sh.settle(lambda: "sub-045" in sh.cursor_line())
            check("the row picked is the row inserted",
                  sh.cursor_line().startswith(PROMPT + "big sub-045"), screen(sh))
        finally:
            sh.close()
    finally:
        subprocess.run([NERV, "stop"], env=env, capture_output=True)
        shutil.rmtree(home, ignore_errors=True)
    print(f"[e2e-burst] {'PASS' if not fails else 'FAIL: ' + ', '.join(fails)}")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
