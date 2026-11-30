"""Measure global search from PTY input to the frame with the final hit count.

Run with one or more release binaries to compare them on the same project.
"""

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
import tempfile
import termios
import time
import unicodedata


STEPS = [
    (b"parse_request", "parse_request", 24),
    (b"_", "parse_request_", 24),
    (b"i", "parse_request_i", 8),
    (b"d", "parse_request_id", 8),
    (b"\x7f\x7f", "parse_request_", 24),
    (b"\x15load_config", "load_config", 13),
]
WIDTH = 110
FRAME_END = b"\x1b[?2026l"
TOKENS = re.compile(r"\x1b\[([?\d;]*)([a-zA-Z~])|([^\x1b]+)|\x1b.")


def make_project(root):
    for module in range(64):
        directory = root / f"module_{module:02}"
        directory.mkdir()
        for i in range(64):
            source = "".join(f"pub fn setting_{i:02}_{j:02}() -> usize {{ {i*j+module} }}\n" for j in range(48))
            if i == 8 and module < 24:
                source += "fn parse_request" + ("_id" if module < 8 else "_body") + "() {}\n"
            if i == 30 and module < 13:
                source += "fn load_config() {}\n"
            (directory / f"settings_{i:02}.rs").write_text(source)


def measure(binary, root):
    pid, master = pty.fork()
    if pid == 0:
        os.chdir(root)
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 34, WIDTH, 1100, 680))
        env = dict(os.environ, TERM="xterm-256color", TERM_PROGRAM="noide-test", NOIDE_IMG="halfblocks")
        os.execve(binary, [binary], env)

    # Ratatui emits incremental cell updates. Reconstruct the header so a
    # spinner frame or a partial stream of hits cannot count as completion.
    header = [" "] * WIDTH
    row, col = 1, 0
    pending = b""
    received = 0

    def wait_for(matches):
        nonlocal row, col, pending, received
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if FRAME_END not in pending:
                if select.select([master], [], [], 0.5)[0]:
                    chunk = os.read(master, 65536)
                    if not chunk:
                        raise RuntimeError("terminal closed before the result frame")
                    received = time.perf_counter_ns()
                    pending += chunk
                continue
            frame, pending = pending.split(FRAME_END, 1)
            for args, command, plain in TOKENS.findall(frame.decode("utf-8")):
                if command in ("H", "f"):
                    y, _, x = args.partition(";")
                    row, col = int(y or 1), int(x or 1) - 1
                elif command == "G":
                    col = int(args or 1) - 1
                elif row == 1:
                    for char in plain:
                        if col < WIDTH:
                            header[col] = char
                        col += 2 if unicodedata.east_asian_width(char) in ("W", "F") else 1
            if matches("".join(header)):
                return received
        raise TimeoutError("search did not finish: " + "".join(header))

    try:
        wait_for(lambda header: True)
        # Let startup watch registration and its initial refresh settle.
        # The first measured query still builds the search index.
        time.sleep(0.5)
        os.write(master, b"F")
        wait_for(lambda header: "Search files" in header)
        timings = []
        for keys, query, count in STEPS:
            start = time.perf_counter_ns()
            os.write(master, keys)
            end = wait_for(lambda header: query + " " in header and header.rstrip().endswith(f" {count} results"))
            timings.append((end - start) / 1e6)
        return timings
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
    parser.add_argument("--samples", type=int, default=9)
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("--samples must be positive")
    binaries = [path.resolve(strict=True) for path in args.binaries]
    samples = {binary: [] for binary in binaries}
    with tempfile.TemporaryDirectory(prefix="noide-search-latency-") as directory:
        root = Path(directory)
        make_project(root)
        for i in range(args.samples):
            for binary in (binaries if i % 2 == 0 else reversed(binaries)):
                samples[binary].append(measure(binary, root))
    for binary, runs in samples.items():
        print(binary, f"({len(runs)} runs, median milliseconds)")
        for (keys, query, _), times in zip(STEPS, zip(*runs)):
            print(f"  {keys!r:20} {query:18} {statistics.median(times):8.3f}")
