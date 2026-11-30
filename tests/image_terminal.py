"""Unix PTY integration checks. Run after cargo build --release.

Emulates terminal replies, verifies graphics transport / fallback and confirms
that capability timeouts preserve input and late Kitty replies stay out of it.
Uses only the Python standard library; no real terminal or tmux server is needed.
"""

import os, pty, termios, fcntl, struct, select, time, tempfile, zlib, re, signal, json
from pathlib import Path

TARGET = Path(os.environ.get('CARGO_TARGET_DIR', Path(__file__).resolve().parents[1] / 'target'))
BINARY = str((TARGET / 'release' / 'noide').resolve())

def png(width, height):
    def chunk(kind, data):
        return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))
    row = bytes([200, 50, 30]) * width
    pixels = (b'\0' + row) * height
    return b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', width, height, 8, 2, 0, 0, 0)) + chunk(b'IDAT', zlib.compress(pixels)) + chunk(b'IEND', b'')

SCENARIOS = [
    ('text-startup', {}, None, b'plain-preview-marker'),
    ('kitty', {}, b'\x1b_Gi=31;OK\x1b\\\x1b[6;20;10t\x1b[0n', b'a=T,U=1,f=32'),
    ('kitty-missing-font', {}, b'\x1b_Gi=31;OK\x1b\\\x1b[0n', b'a=T,U=1,f=32'),
    ('iterm2', {'TERM_PROGRAM':'iTerm.app'}, b'\x1b[6;20;10t\x1b[0n', b']1337;File=inline=1;'),
    ('sixel', {}, b'\x1b[?1;2;4c\x1b[6;20;10t\x1b[0n', b'\x1bP'),
    ('unsupported', {}, b'\x1b[0n', b'text preview'),
    ('no-replies', {}, None, b'text preview'),
    ('forced-iterm-no-replies', {'NOIDE_IMG':'iterm2'}, None, b']1337;File=inline=1;'),
    ('zellij-text', {'ZELLIJ':'1'}, None, b'text preview'),
    ('zellij-explicit-sixel', {'ZELLIJ':'1', 'NOIDE_IMG':'sixel'}, b'\x1b[?1;2;4c\x1b[6;20;10t\x1b[0n', b'\x1bP'),
    ('tmux-kitty', {'TERM':'tmux-256color', 'TERM_PROGRAM':'tmux', 'TMUX':'/private/tmp/noide-absent-tmux,0,0'}, b'\x1b_Gi=31;OK\x1b\\\x1b[6;20;10t\x1b[0n', b'a=T,U=1,f=32'),
    ('input-during-probe', {}, b'\x1b[B', b'next-file-preview-marker'),
    ('late-kitty', {}, None, b'next-file-preview-marker'),
    ('split-kitty-at-timeout', {}, b'\x1b_Gi=31;ENOTSUP:', b'next-file-preview-marker'),
]

LATE_REPLIES = {
    'late-kitty': b'\x1b_Gi=31;OK\x1b\\',
    'split-kitty-at-timeout': b'G\x1b\\',
}

with tempfile.TemporaryDirectory(prefix='noide-image-pty-') as directory:
    images = Path(directory, 'images')
    images.mkdir()
    (images / 'a.png').write_bytes(png(32, 16))
    (images / 'b.txt').write_text('next-file-preview-marker\n')
    text = Path(directory, 'text')
    text.mkdir()
    (text / 'a.txt').write_text('plain-preview-marker\n')
    for name, overrides, reply, expected in SCENARIOS:
        env = os.environ.copy()
        for key in ('NOIDE_IMG','TMUX','ZELLIJ','ZELLIJ_SESSION_NAME','ITERM_SESSION_ID','LC_TERMINAL','WEZTERM_EXECUTABLE','KONSOLE_VERSION','KITTY_WINDOW_ID'):
            env.pop(key, None)
        env.update(TERM='xterm-256color', TERM_PROGRAM='noide-test')
        env.update(overrides)
        start = time.monotonic()
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(text if name == 'text-startup' else images)
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack('HHHH', 24, 80, 800, 480))
            os.execve(BINARY, [BINARY], env)
        output = b''
        query_at = None
        quit_at = None
        ready_at = None
        late_sent = False
        status = None
        try:
            while time.monotonic() - start < 4:
                if select.select([fd], [], [], 0.01)[0]:
                    try:
                        data = os.read(fd, 65536)
                    except OSError:
                        data = b''
                    output += data
                if query_at is None and (query := output.find(b'[5n')) >= 0:
                    query_at = time.monotonic()
                    assert b'\x1b[?2026l' in output[:query], (name, 'query before first frame')
                    if reply is not None:
                        os.write(fd, reply)
                if name in LATE_REPLIES and not late_sent and b'text preview' in output:
                    os.write(fd, LATE_REPLIES[name] + b'\x1b[B')
                    late_sent = True
                if expected in output and quit_at is None:
                    ready_at = time.monotonic() - start
                    quit_at = time.monotonic()
                    os.write(fd, b'q')
                done, status = os.waitpid(pid, os.WNOHANG)
                if done:
                    break
            else:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
                raise AssertionError(f'{name}: query_at={query_at} output head={output[:1000]!r} tail={output[-400:]!r}')
            assert status == 0, (name, status, output[-400:])
            assert expected in output, (name, expected, output[-600:])
            if name == 'text-startup':
                assert query_at is None, (name, 'text preview queried graphics capabilities')
            if name == 'input-during-probe':
                assert query_at is not None and start + ready_at - query_at < 0.4, (name, 'navigation delayed')
            if name in LATE_REPLIES:
                assert late_sent and b'Not inside a git repository' not in output, (name, 'reply treated as input')
            latency_ms = round((time.monotonic() - quit_at) * 1000, 1)
            assert latency_ms < 700, (name, 'quit delayed', latency_ms)
            if expected != b'text preview' and name not in LATE_REPLIES:
                assert b'text preview' not in output, (name, 'unexpected fallback')
            if 'iterm' in name:
                assert b'width=40px;height=20px;' in output, (name, 'small source was enlarged')
            print(json.dumps({'scenario':name,'ready_ms':round(ready_at * 1000, 1),'quit_ms':latency_ms,'output_bytes':len(output)}), flush=True)
        finally:
            os.close(fd)
