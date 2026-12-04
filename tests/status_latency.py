"""Measure Git badges and the working diff in completed TUI frames on a Unix PTY."""
import argparse
import fcntl
import os
from pathlib import Path
import pty
import re
import select
import signal
import statistics
import struct
import subprocess
import tempfile
import termios
import time
import unicodedata

from search_latency import FRAME_END, TOKENS

BASE = "starting value\n"
EDIT = "visible edit marker\n"
RULE = "*.scratch\n"
EXTRA = "/examined/local.tmp\n"
ENV = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")


def git(root, *args):
    subprocess.run(["git", "-c", "user.name=Bench", "-c", "user.email=bench@example.invalid", *args],
                   cwd=root, env=ENV, check=True, stdout=subprocess.DEVNULL)


def fixture(root, packs):
    git(root, "init", "-q")
    probe = root / "examined" / "edited.txt"
    probe.parent.mkdir()
    probe.write_text(BASE)
    for i in range(packs):
        directory = root / "projects" / f"part-{i:05d}"
        directory.mkdir(parents=True)
        for j in range(10):
            (directory / f"asset-{j}.txt").write_text(BASE)
    (root / ".gitignore").write_text(RULE)
    git(root, "add", ".")
    git(root, "commit", "-qm", "base")
    (root / "tip.txt").write_text("tip preview sentinel\n")
    git(root, "add", "tip.txt")
    git(root, "commit", "-qm", "latest small commit")
    (probe.parent / "initial.scratch").write_text("ignored\n")
    (probe.parent / "local.tmp").write_text("untracked\n")
    return [probe, root / "projects/part-00000/asset-2.txt",
            root / f"projects/part-{packs-1:05d}/asset-7.txt"]


class Terminal:
    """Ratatui sends cell updates, so check the screen after each frame ends."""
    def __init__(self, binary, root):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(root)
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 1200, 800))
            os.execve(binary, [binary], dict(ENV, TERM="xterm-256color", TERM_PROGRAM="noide-test",
                                            NOIDE_IMG="halfblocks"))
        self.rows = [[" "] * 120 for _ in range(40)]
        self.row = self.col = 0
        self.pending = b""
        self.received = 0

    def close(self):
        os.kill(self.pid, signal.SIGTERM)
        os.close(self.fd)
        os.waitpid(self.pid, 0)

    def wait(self, name, predicate, timeout=90):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if FRAME_END not in self.pending:
                if select.select([self.fd], [], [], 0.5)[0]:
                    chunk = os.read(self.fd, 65536)
                    self.received = time.perf_counter()
                    if not chunk:
                        raise RuntimeError(f"terminal closed waiting for {name}")
                    self.pending += chunk
                continue
            frame, self.pending = self.pending.split(FRAME_END, 1)
            for args, command, plain in TOKENS.findall(frame.decode("utf-8")):
                if command in ("H", "f"):
                    y, _, x = args.partition(";")
                    self.row, self.col = int(y or 1) - 1, int(x or 1) - 1
                elif command == "G":
                    self.col = int(args or 1) - 1
                elif command == "J" and args == "2":
                    self.rows = [[" "] * 120 for _ in range(40)]
                elif plain:
                    for ch in plain:
                        if ch.isprintable() and not unicodedata.combining(ch):
                            if 0 <= self.row < 40 and 0 <= self.col < 120:
                                self.rows[self.row][self.col] = ch
                            self.col += 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1
            if predicate(["".join(row) for row in self.rows]):
                return self.received
        raise TimeoutError(f"{name} missing\n" + "\n".join("".join(row) for row in self.rows))


def row_matches(pattern):
    pattern = re.compile(pattern)
    return lambda rows: any(pattern.search(line) for line in rows)


def measure(binary, root, paths, run):
    term = Terminal(binary, root)
    times = {}

    def elapsed(name, start, predicate):
        times[name] = 1000 * (term.wait(name, predicate) - start)

    try:
        term.wait("initial status", row_matches(r"!.*\.git/"))
        time.sleep(0.65 + run * 0.075)
        for path in paths:
            path.write_text(EDIT)
        start = time.perf_counter()
        def badged(rows):
            return row_matches(r"examined/.*\[1M")(rows) and (
                len(paths) == 1 or row_matches(r"projects/.*\[2M")(rows))
        elapsed("save to directory badges", start, badged)
        os.write(term.fd, b"\x1b[B")
        term.wait("selected directory", row_matches(r"▌.*examined/"))
        start = time.perf_counter()
        os.write(term.fd, b"\x1b[C")
        elapsed("expand to M and !", start, lambda rows: row_matches(r"M\s+-\s+edited\.txt")(rows)
                and row_matches(r"!\s+-\s+initial\.scratch")(rows))
        os.write(term.fd, b"G")
        term.wait("Git log", row_matches("latest small commit"))
        start = time.perf_counter()
        os.write(term.fd, b"\x1b[H")
        elapsed("select Unstaged to diff", start, row_matches(EDIT.strip()))
        live = "edit while viewing the working diff"
        paths[0].write_text(live + "\n")
        start = time.perf_counter()
        elapsed("save to open working diff", start, row_matches(live))
        os.write(term.fd, b"G")
        term.wait("back in browser", row_matches(r"\?\s+-\s+local\.tmp"))
        for rules, flag in [(RULE + EXTRA, "!"), (RULE, "?")]:
            time.sleep(0.65 + run * 0.075)
            (root / ".gitignore").write_text(rules)
            start = time.perf_counter()
            elapsed("rule edit to " + flag, start, row_matches(re.escape(flag) + r"\s+-\s+local\.tmp"))
        return times
    finally:
        term.close()
        for path in paths:
            path.write_text(BASE)
        (root / ".gitignore").write_text(RULE)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, nargs="+")
    parser.add_argument("--packs", type=int, default=10_000, help="directories with ten committed files each")
    parser.add_argument("--changed", type=int, choices=[1, 3], default=1)
    parser.add_argument("--samples", type=int, default=3)
    args = parser.parse_args()
    if min(args.packs, args.samples) < 1:
        parser.error("--packs and --samples must be positive")
    binaries = [p.resolve(strict=True) for p in args.binaries]
    with tempfile.TemporaryDirectory(prefix="noide-status-latency-") as tmp:
        root = Path(tmp).resolve()
        paths = fixture(root, args.packs)[:args.changed]
        print(f"{10 * args.packs + 3:,} committed files, editing {len(paths)}", flush=True)
        samples = {b: [] for b in binaries}
        for run in range(args.samples):
            for binary in (binaries if run % 2 == 0 else reversed(binaries)):
                samples[binary].append(measure(binary, root, paths, run))
        for binary, results in samples.items():
            print(f"{binary}, median of {len(results)} (ms)", flush=True)
            for name in results[0]:
                print(f"  {name:26} {statistics.median(r[name] for r in results):9.2f}")
