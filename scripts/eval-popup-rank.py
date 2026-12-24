#!/usr/bin/env python3
"""eval-popup-rank.py — where does the word the user really typed sit in the popup?

Usage: python3 scripts/eval-popup-rank.py [--history FILE] [--bin DIR ...]
                                          [--split 0.8] [--limit 600] [--specs DIR]

Loads the oldest `split` of nerv's own history.tsv into an isolated daemon
(temp HOME), then walks the rest in order. For every word of each command it
asks for the popup after 0, 1 and 2 typed characters (the command word: 1 and
2) in the directory the command ran in, notes the row that word is on, and
then records the command, so later ones learn from it.

Prints aggregates only, never command text: the history is private. Words a
popup cannot know (absent rows) count as misses, so scores compare builds on
the same file, not nerv against perfection. Several --bin run on the same
queries. Derivation is off (it would run `--help` on the user's commands).
"""
import argparse, atexit, collections, os, shutil, socket, subprocess, sys, tempfile, time

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
US = "\x1f"
ap = argparse.ArgumentParser()
ap.add_argument("--history", default=os.path.expanduser("~/Library/Caches/nerv/history.tsv"))
ap.add_argument("--bin", action="append")
ap.add_argument("--split", type=float, default=0.8)
ap.add_argument("--limit", type=int, default=600, help="commands replayed after the split")
ap.add_argument("--specs")
ap.add_argument("--by-command", action="store_true", help="also print scores per first word (shows command names)")
a = ap.parse_args()


def esc(f):
    return f.replace("\\", "\\\\").replace("\n", "\\n").replace(US, "\\u")


def unesc(f):
    return f.replace("\\t", "\t").replace("\\n", "\n").replace("\\\\", "\\")


class Daemon:
    def __init__(self, bindir, rows):
        self.nerv = os.path.join(os.path.abspath(bindir), "nerv")
        self.home = tempfile.mkdtemp(prefix="nerv-pr-", dir="/tmp")
        atexit.register(self.close)  # a copy of the private history is in it
        cache = os.path.join(self.home, "Library/Caches/nerv")
        os.makedirs(cache)
        os.makedirs(os.path.join(self.home, ".config/nerv"))
        with open(os.path.join(self.home, ".config/nerv/nerv.toml"), "w") as f:
            f.write("[derived]\nenabled = false\n")
        with open(os.path.join(cache, "history.tsv"), "wb") as f:
            f.writelines(rows)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("NERV")}
        self.env["HOME"] = self.home
        if a.specs:
            self.env["NERV_SPECS_DIR"] = a.specs
        subprocess.run([self.nerv, "start"], env=self.env, capture_output=True)
        path = os.path.join(cache, "nervd.sock")
        for _ in range(100):
            if os.path.exists(path):
                break
            time.sleep(0.1)
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(path)
        self.seq = 0
        time.sleep(1.5)

    def send(self, *fields):
        self.sock.sendall((US.join(esc(f) for f in fields) + "\n").encode())

    def rows(self, line, cwd, prev):
        self.seq += 1
        self.send("complete", str(self.seq), line, str(len(line)), cwd, prev, line, "c")
        mark, buf = f"{US}end\t{self.seq}\t".encode(), b""
        while mark not in buf or not buf.endswith(b"\n"):
            buf += self.sock.recv(1 << 18)
        lines = buf.decode("utf-8", "replace").split("\n")
        names = [l.split("\t")[0] for l in lines if l and not l.startswith(US)]
        # The widget puts the row its grey text names first (__nerv_finish_rows).
        ghost = lines[0].split("\t", 1)[1] if lines[0].startswith(US + "ghost\t") else ""
        rest = ghost[len(line):] if ghost.startswith(line) else ""
        if rest and not rest[0].isspace():
            want = (line.split(" ")[-1] + rest).split()[0]
            if want in names:
                names.remove(want)
                names.insert(0, want)
        return names

    def close(self):
        subprocess.run([self.nerv, "stop"], env=self.env, capture_output=True)
        shutil.rmtree(self.home, ignore_errors=True)


with open(a.history, "rb") as f:
    raw = f.readlines()
cut = int(len(raw) * a.split)
daemons = [Daemon(b, raw[:cut]) for b in a.bin or [os.path.join(REPO, "target/release")]]
score = collections.defaultdict(lambda: [0, 0, 0, 0.0, 0])  # n, @1, @8, mrr, absent
asked = 0
try:
    for row in raw[cut:cut + a.limit]:
        f = row.decode("utf-8", "replace").rstrip("\n").split("\t")
        if len(f) != 6:
            continue
        _, code, cwd, prev, cmd, expanded = f[0], f[1], unesc(f[2]), unesc(f[3]), unesc(f[4]), unesc(f[5])
        # Quoting, pipes and multi-line commands are not word-by-word typing.
        if not any(c in cmd for c in "\n\"'|;&$`\\(){}<>") and len(cmd) < 200:
            words, at = cmd.split(" "), 0
            for i, w in enumerate(words):
                head = cmd[:at]
                at += len(w) + 1
                if not w:
                    continue
                for n in (1, 2) if i == 0 else (0, 1, 2):
                    if n >= len(w):
                        continue
                    asked += 1
                    for d in daemons:
                        rows = d.rows(head + w[:n], cwd, prev)
                        # A folder row is `src/`; the last path segment typed may lack the slash.
                        rank = next((k for k, r in enumerate(rows, 1) if r.rstrip("/") == w.rstrip("/")), 0)
                        keys = [("all", ""), ("cmd" if i == 0 else "arg", n)]
                        if a.by_command:
                            keys.append(("by", words[0]))
                        for key in keys:
                            s = score[(d.nerv, key)]
                            s[0] += 1
                            s[1] += rank == 1
                            s[2] += 1 <= rank <= 8
                            s[3] += 1 / rank if rank else 0
                            s[4] += rank == 0
        for d in daemons:
            d.send("record", cmd, expanded, cwd, code, prev)
finally:
    for d in daemons:
        d.close()

print(f"{asked} popups asked")
for d in daemons:
    print(f"== {d.nerv}")
    print(f"{'slot':<14}{'n':>6} {'row 1':>7} {'row<=8':>7} {'MRR':>6} {'absent':>7}")
    items = [(k[1], s) for k, s in score.items() if k[0] == d.nerv]
    items.sort(key=lambda x: (x[0][0] == "by", -x[1][0]) if x[0][0] == "by" else (False, 0))
    for (slot, n), s in items:
        print(f"{slot + ' ' + str(n):<14}{s[0]:>6} {s[1]/s[0]:>7.1%} {s[2]/s[0]:>7.1%} {s[3]/s[0]:>6.3f} {s[4]/s[0]:>7.1%}")
