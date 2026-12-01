"""Measure G to the first complete frame showing the latest commit, in milliseconds."""

import argparse
import fcntl
import os
from pathlib import Path
import pty
import select
import signal
import statistics
import struct
import subprocess
import tempfile
import termios
import time


FRAME_END = b"\x1b[?2026l"


def make_history(root, count):
    subprocess.run(["git", "init", "-qb", "setup"], cwd=root, check=True)
    with subprocess.Popen(["git", "fast-import", "--quiet"], cwd=root, stdin=subprocess.PIPE) as git:
        def commit(branch, index, subject, filename, content, parents=""):
            record = (
                f"commit refs/heads/{branch}\nmark :{index}\n"
                f"committer Fixture <f@example.org> {1_600_000_000 + index} +0000\n"
                f"data {len(subject) + 1}\n{subject}\n{parents}"
                f"M 100644 inline {filename}\ndata {len(content) + 1}\n{content}\n\n"
            )
            git.stdin.write(record.encode("ascii"))

        for i in range(1, count + 1):
            commit("linear", i, f"History entry {i}", "setting.txt", f"value = {i % 64}")
        commit("side", count + 1, "Side change", "feature.txt", "enabled", f"from :{max(1, count - 8)}\n")
        commit("merged", count + 2, "Merge side change", "feature.txt", "enabled",
               f"from :{count}\nmerge :{count + 1}\n")
        git.stdin.close()
        if git.wait():
            raise RuntimeError("git fast-import failed")


def wait_for_frame(master, marker):
    deadline = time.monotonic() + 30
    pending = b""
    while time.monotonic() < deadline:
        if select.select([master], [], [], 0.5)[0]:
            chunk = os.read(master, 65536)
            received = time.perf_counter_ns()
            if not chunk:
                raise RuntimeError("terminal closed before the history frame")
            pending += chunk
            while FRAME_END in pending:
                frame, pending = pending.split(FRAME_END, 1)
                if marker in frame:
                    return received
    raise TimeoutError(f"no complete frame containing {marker!r}")


def measure(binary, root, subject):
    pid, master = pty.fork()
    if pid == 0:
        os.chdir(root)
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 1200, 800))
        env = dict(os.environ, TERM="xterm-256color", TERM_PROGRAM="noide-test", NOIDE_IMG="halfblocks")
        os.execve(binary, [binary], env)
    try:
        wait_for_frame(master, b"")
        time.sleep(0.5)  # Let startup status and watch registration settle.
        start = time.perf_counter_ns()
        os.write(master, b"G")
        return (wait_for_frame(master, subject.encode()) - start) / 1e6
    finally:
        os.close(master)
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        os.waitpid(pid, 0)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", nargs="+", type=Path)
    parser.add_argument("--commits", type=int, default=150_000)
    parser.add_argument("--samples", type=int, default=5)
    args = parser.parse_args()
    if min(args.commits, args.samples) < 1:
        parser.error("--commits and --samples must be positive")
    binaries = [path.resolve(strict=True) for path in args.binaries]
    with tempfile.TemporaryDirectory(prefix="noide-history-latency-") as directory:
        root = Path(directory)
        make_history(root, args.commits)
        for branch, count, subject in [
            ("linear", args.commits, f"History entry {args.commits}"),
            ("merged", args.commits + 2, "Merge side change"),
        ]:
            subprocess.run(["git", "switch", "-q", branch], cwd=root, check=True)
            times = {binary: [] for binary in binaries}
            for i in range(args.samples):
                for binary in (binaries if i % 2 == 0 else reversed(binaries)):
                    times[binary].append(measure(binary, root, subject))
            for binary, samples in times.items():
                print(f"{binary}  {branch}, {count:,} commits, median of {len(samples)}: "
                      f"{statistics.median(samples):.3f} ms", flush=True)
