"""Measure G to the latest commit with its diff, and to the full history page."""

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


def module_files(count, value_type):
    body = "".join(f"pub const SETTING_{j:03}: {value_type} = {j};\n" for j in range(256))
    for i in range(count):
        directory = "staged" if i < count // 3 else "unstaged"
        yield f"{directory}/module_{i:04}.rs", f"// module {i}\n{body}"


def make_history(root, count, changed_files):
    subprocess.run(["git", "init", "-qb", "setup"], cwd=root, check=True)
    with subprocess.Popen(["git", "fast-import", "--quiet"], cwd=root, stdin=subprocess.PIPE) as git:
        def commit(branch, index, subject, filename, content, parents=""):
            record = (
                f"commit refs/heads/{branch}\nmark :{index}\n"
                f"committer Fixture <f@example.org> {1_600_000_000 + index} +0000\n"
                f"data {len(subject) + 1}\n{subject}\n{parents}"
                f"M 100644 inline {filename}\ndata {len(content) + 1}\n{content}\n"
            )
            git.stdin.write(record.encode("ascii"))
            if index == 1 and changed_files:
                for path, source in module_files(changed_files, "usize"):
                    git.stdin.write(f"M 100644 inline {path}\ndata {len(source)}\n{source}".encode("ascii"))
            git.stdin.write(b"\n")

        for i in range(1, count + 1):
            commit("linear", i, f"History entry {i}", "setting.txt", f"value = {i % 64}")
        commit("side", count + 1, "Side change", "feature.txt", "enabled", f"from :{max(1, count - 8)}\n")
        commit("merged", count + 2, "Merge side change", "feature.txt", "enabled",
               f"from :{count}\nmerge :{count + 1}\n")
        git.stdin.close()
        if git.wait():
            raise RuntimeError("git fast-import failed")


def wait_for_frames(master, markers):
    deadline = time.monotonic() + 30
    pending = b""
    seen = {}
    while time.monotonic() < deadline:
        if select.select([master], [], [], 0.5)[0]:
            chunk = os.read(master, 65536)
            received = time.perf_counter_ns()
            if not chunk:
                raise RuntimeError("terminal closed before the history frame")
            pending += chunk
            while FRAME_END in pending:
                frame, pending = pending.split(FRAME_END, 1)
                for marker in markers:
                    if marker in frame:
                        seen.setdefault(marker, received)
                if len(seen) == len(markers):
                    return seen
    raise TimeoutError(f"missing frame markers: {set(markers) - seen.keys()!r}")


def measure(binary, root, subject, preview_path, history_size, changed_files):
    launched = time.perf_counter_ns()
    pid, master = pty.fork()
    if pid == 0:
        os.chdir(root)
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 1200, 800))
        env = dict(os.environ, TERM="xterm-256color", TERM_PROGRAM="noide-test", NOIDE_IMG="halfblocks")
        os.execve(binary, [binary], env)
    try:
        staged = changed_files // 3
        ready = f"[{changed_files - staged}M]".encode() if changed_files else b""
        browser_ms = (wait_for_frames(master, [ready])[ready] - launched) / 1e6
        time.sleep(0.5)  # Let startup status and watch registration settle.
        markers = [subject.encode(), preview_path.encode()]
        if changed_files:
            for n in (staged, changed_files - staged):
                markers.append(f"{n} file{'s' if n != 1 else ''}".encode())
        full_page = f"{min(500, history_size)} commits".encode()
        start = time.perf_counter_ns()
        os.write(master, b"G")
        seen = wait_for_frames(master, [*markers, full_page])
        first = max(seen[m] for m in markers)
        return (first - start) / 1e6, (max(first, seen[full_page]) - start) / 1e6, browser_ms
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
    parser.add_argument("--changed-files", type=int, default=0,
                        help="modify this many tracked files, staging the first third")
    args = parser.parse_args()
    if min(args.commits, args.samples) < 1:
        parser.error("--commits and --samples must be positive")
    if args.changed_files != 0 and args.changed_files < 3:
        parser.error("--changed-files must be zero or at least three")
    binaries = [path.resolve(strict=True) for path in args.binaries]
    with tempfile.TemporaryDirectory(prefix="noide-history-latency-") as directory:
        root = Path(directory)
        make_history(root, args.commits, args.changed_files)
        for branch, count, subject, preview_path in [
            ("linear", args.commits, f"History entry {args.commits}", "setting.txt"),
            ("merged", args.commits + 2, "Merge side change", "feature.txt"),
        ]:
            subprocess.run(["git", "switch", "-q", branch], cwd=root, check=True)
            if args.changed_files:
                for path, source in module_files(args.changed_files, "u64"):
                    (root / path).write_text(source)
                subprocess.run(["git", "add", "--", "staged"], cwd=root, check=True)
            times = {binary: [] for binary in binaries}
            for i in range(args.samples):
                for binary in (binaries if i % 2 == 0 else reversed(binaries)):
                    times[binary].append(measure(binary, root, subject, preview_path, count, args.changed_files))
            for binary, samples in times.items():
                first, full, browser = map(statistics.median, zip(*samples))
                counts = f" and counts for {args.changed_files:,} changed files" if args.changed_files else ""
                ready = "browser status" if args.changed_files else "first browser frame"
                print(f"{binary}  {branch}, {count:,} commits, median of {len(samples)}: "
                      f"latest commit with diff{counts} {first:.3f} ms, full page {full:.3f} ms, "
                      f"{ready} from launch {browser:.3f} ms", flush=True)
