"""Per-key latency of the real widget: key byte written → popup painted.

Usage: python3 scripts/bench-keystroke.py [--bin DIR] [--bin DIR2 ...]
                                          [--rounds N] [--history FILE] [--specs DIR]

Runs one interactive zsh on a pty per --bin directory (holding `nerv` and
`nervd`; default target/release), each with its own daemon and temp HOME,
and types the same lines into all of them in alternation, so machine load
hits every build alike. Two ways of typing:

  paced  one key, wait until its popup is painted, next key
  burst  the whole line in one write (fast typing, a paste without
         bracketed paste); time until the popup of the last key is painted

Prints p50/p95 per line and per build. The clock is shared: python's
time.time() before the write, zsh's EPOCHREALTIME after the paint.
"""

import argparse, atexit, fcntl, os, pty, select, shutil, signal, statistics, struct
import subprocess, tempfile, termios, time

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LINES = ["git checkout ", "git commit --am", "aws s3 ", "aws ec2 des", "docker run --",
         "brew install g", "npm run ", "cd ", "z ner", "gi"]

# Wraps the widget's entry points: each appends "<epoch> <name> <ms> <line>".
PROBE = r'''
zmodload zsh/datetime
typeset -g __BLOG=$HOME/bench.log
__b_wrap() {
  functions -c $1 __b_orig_$1 2>/dev/null || return 0
  eval "$1() {
    local -F __b_t=\$EPOCHREALTIME
    __b_orig_$1 \"\$@\"; local __b_rc=\$?
    print -r -- \"\$EPOCHREALTIME $1 \$(( (EPOCHREALTIME - __b_t) * 1000 )) \$LBUFFER|\" >> \$__BLOG
    return \$__b_rc
  }"
}
for f in __nerv_complete __nerv_sock_call __nerv_measure_items __nerv_show_popup __nerv_repaint __nerv_pre_redraw; do __b_wrap $f; done
'''


def pct(xs, p):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(len(xs) * p))] if xs else float("nan")


class Build:
    def __init__(self, bindir, specs, history):
        self.name = bindir
        self.home = tempfile.mkdtemp(prefix="nerv-bk-", dir="/tmp")
        atexit.register(shutil.rmtree, self.home, True)  # may hold a copy of the history
        self.nerv = os.path.join(bindir, "nerv")
        env = {k: v for k, v in os.environ.items() if not k.startswith(("NERV", "ZDOTDIR"))}
        env.update(HOME=self.home, ZDOTDIR=self.home, TERM="xterm-256color", NERV_AUTOSTART="0")
        if specs:
            env["NERV_SPECS_DIR"] = specs
        self.env = env
        cache = os.path.join(self.home, "Library/Caches/nerv")
        os.makedirs(cache)
        if history:
            shutil.copy(history, os.path.join(cache, "history.tsv"))
        for i in range(30):
            os.makedirs(os.path.join(self.home, f"folder-{i}"))
        with open(os.path.join(self.home, "package.json"), "w") as f:
            f.write('{"scripts":{"dev":"x","build":"x","test":"x"}}')
        subprocess.run([self.nerv, "init", "zsh"], env=env, capture_output=True)
        with open(os.path.join(self.home, ".zshrc"), "w") as f:
            f.write("PS1='> '\nunsetopt BEEP\n" + f'eval "$({self.nerv} init zsh)"\n' + PROBE)
        subprocess.run([self.nerv, "start"], env=env, capture_output=True)
        atexit.register(subprocess.run, [self.nerv, "stop"], env=env, capture_output=True)
        self.log = os.path.join(self.home, "bench.log")
        open(self.log, "w").close()
        self.pos = 0
        self.master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
        self.proc = subprocess.Popen(["/bin/zsh"], preexec_fn=os.setsid, cwd=self.home,
                                     stdin=slave, stdout=slave, stderr=slave, env=env, close_fds=True)
        os.close(slave)
        self.quiet(1.5, 15)
        self.events()

    def quiet(self, idle, limit=5.0):
        """Drain output until none came for `idle` seconds."""
        end, last = time.time() + limit, time.time()
        while time.time() < end and time.time() - last < idle:
            if select.select([self.master], [], [], 0.01)[0]:
                if not os.read(self.master, 65536):
                    return
                last = time.time()

    def events(self):
        with open(self.log, encoding="utf-8", errors="replace") as f:
            f.seek(self.pos)
            data = f.read()
            self.pos = f.tell()
        out = []
        for row in data.splitlines():
            t, name, ms, line = row.split(" ", 3)
            out.append((float(t), name, float(ms), line[:-1]))
        return out

    def send(self, data, line):
        """Write, wait for quiet, return (ms until painted, events)."""
        t0 = time.time()
        os.write(self.master, data.encode())
        self.quiet(0.12)
        ev = self.events()
        done = [t for t, n, _, l in ev if l == line and n in ("__nerv_complete", "__nerv_repaint")]
        return ((max(done) - t0) * 1000 if done else None), ev

    def clear(self):
        os.write(self.master, b"\x15")
        self.quiet(0.1)
        self.events()

    def close(self):
        os.close(self.master)
        self.proc.send_signal(signal.SIGKILL)
        self.proc.wait()
        subprocess.run([self.nerv, "stop"], env=self.env, capture_output=True)
        shutil.rmtree(self.home, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", action="append")
    ap.add_argument("--rounds", type=int, default=10)
    ap.add_argument("--specs")
    ap.add_argument("--history")
    ap.add_argument("--parts", action="store_true", help="also print time per widget function")
    a = ap.parse_args()
    builds = [Build(os.path.abspath(b), a.specs, a.history)
              for b in a.bin or [os.path.join(REPO, "target/release")]]
    res = {}
    try:
        for r in range(a.rounds + 1):  # round 0 warms spec and generator caches
            for line in LINES:
                for b in builds if r % 2 else builds[::-1]:
                    typed = ""
                    for ch in line:
                        typed += ch
                        ms, ev = b.send(ch, typed)
                        if r:
                            res.setdefault((b.name, line, "paced"), []).append(ms)
                            for _, n, d, _ in ev:
                                res.setdefault((b.name, "parts", n), []).append(d)
                    b.clear()
                    ms, ev = b.send(line, line)
                    if r:
                        res.setdefault((b.name, line, "burst"), []).append(ms)
                    b.clear()
    finally:
        for b in builds:
            b.close()
    for b in builds:
        print(f"== {b.name}")
        print(f"{'line':<18} {'paced p50':>10} {'p95':>8} {'min':>7}   {'burst p50':>10} {'p95':>8} {'min':>7}  miss")
        tot = {"paced": [], "burst": []}
        for line in LINES:
            cells, miss = [], 0
            for kind in ("paced", "burst"):
                raw = res[(b.name, line, kind)]
                xs = [x for x in raw if x is not None]
                miss += len(raw) - len(xs)
                tot[kind] += xs
                cells.append(f"{pct(xs, .5):>10.1f} {pct(xs, .95):>8.1f} {min(xs, default=float('nan')):>7.1f}")
            print(f"{line!r:<18} " + "   ".join(cells) + f"  {miss}")
        print(f"{'all':<18} " + "   ".join(
            f"{pct(tot[k], .5):>10.1f} {pct(tot[k], .95):>8.1f} {min(tot[k]):>7.1f}" for k in ("paced", "burst")))
        if a.parts:
            for (n, k, f), xs in res.items():
                if n == b.name and k == "parts":
                    print(f"   {f:<22} n={len(xs):<5} p50={statistics.median(xs):.2f} p95={pct(xs, .95):.2f} min={min(xs):.2f}")


if __name__ == "__main__":
    main()
