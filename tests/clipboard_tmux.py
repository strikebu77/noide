"""Check clipboard forwarding with tmux 3.3+ in an isolated Unix PTY."""

import base64
from contextlib import contextmanager
import fcntl
import os
from pathlib import Path
import pty
import select
import shlex
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import time


@contextmanager
def terminal(command, root, env):
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(root)
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
        os.execve(command[0], command, env)
    try:
        yield fd
    finally:
        os.close(fd)
        os.waitpid(pid, 0)


def read_until(fd, expected, description):
    output = bytearray()
    deadline = time.monotonic() + 5
    while (remaining := deadline - time.monotonic()) > 0:
        if not select.select([fd], [], [], remaining)[0]:
            break
        data = os.read(fd, 65536)
        if not data:
            break
        output.extend(data)
        if expected in output:
            return
    raise AssertionError(f"{description}: expected {expected!r}, got {bytes(output[-600:])!r}")


def main(binary):
    tmux = shutil.which("tmux")
    if not tmux:
        sys.exit("tmux 3.3 or later is required")
    env = dict(os.environ, TERM="xterm-256color", TERM_PROGRAM="noide-test", NOIDE_IMG="halfblocks")
    for key in ("TMUX", "TMUX_PANE"):
        env.pop(key, None)

    with tempfile.TemporaryDirectory(prefix="noide-copy-") as temp:
        root = Path(temp, "files")
        root.mkdir()
        filename = "тест [1].txt"
        marker = b"noide-clipboard-preview-marker"
        (root / filename).write_bytes(marker + b"\n")
        encoded = base64.b64encode(filename.encode())
        with terminal([binary], root, env) as fd:
            read_until(fd, marker, "plain preview")
            os.write(fd, b"y")
            read_until(fd, b"\x1b]52;c;" + encoded + b"\x07", "direct clipboard")

        server = [tmux, "-S", str(Path(temp, "tmux.sock")), "-f", os.devnull]

        def control(*args):
            return subprocess.check_output([*server, *args], env=env, timeout=5)

        try:
            control("new-session", "-d", "-s", "clipboard", "-c", str(root), shlex.quote(binary))
            with terminal([*server, "attach-session", "-t", "clipboard"], root, env) as fd:
                read_until(fd, marker, "tmux preview")
                pane = "clipboard:0.0"
                assert control("show-options", "-Apv", "-t", pane, "allow-passthrough") == b"off\n"
                assert control("show-options", "-sv", "set-clipboard") == b"external\n"
                os.write(fd, b"y")
                read_until(fd, b"\x1b]52;;" + encoded + b"\x07", "tmux clipboard")
                assert control("save-buffer", "-") == filename.encode()
                assert control("show-options", "-Apv", "-t", pane, "allow-passthrough") == b"off\n"
        finally:
            subprocess.run([*server, "kill-server"], env=env, capture_output=True, timeout=5)
    print("Direct OSC 52 and tmux clipboard forwarding passed")


if __name__ == "__main__":
    main(str(Path(sys.argv[1]).resolve()))
