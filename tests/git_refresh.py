"""Verify that external Git and file changes reach completed terminal frames."""
import argparse
from contextlib import contextmanager
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time

from status_latency import ENV, Terminal, git, row_matches


@contextmanager
def opened(binary, root):
    term = Terminal(binary, root)
    try:
        yield term
    finally:
        term.close()


def frame(term, name, pattern, action=None):
    start = time.perf_counter()
    if action:
        action()
    received = term.wait(name, row_matches(pattern), timeout=5)
    print(f"{name}: {max(0, 1000 * (received - start)):.1f} ms", flush=True)


def keys(term, data):
    os.write(term.fd, data)


def working_sides(rows):
    return (any("Staged changes" in row for row in rows),
            any("Unstaged changes" in row for row in rows))


def test_repository_layout(binary, root):
    probe = root / "probe.txt"
    probe.write_text("before git init\n")
    with opened(binary, root) as term:
        frame(term, "plain directory", r"probe.txt")
        frame(term, "repository initialized while open", r" freshly-initialized\s*$",
              lambda: git(root, "init", "-qb", "freshly-initialized"))
        frame(term, "untracked after init", r"\?\s+-\s+probe.txt")
        frame(term, "staged after external git add", r"Staged \(1\)",
              lambda: git(root, "add", "probe.txt"))
        frame(term, "new commit in the log", r"initial layout commit",
              lambda: (git(root, "commit", "-qm", "initial layout commit"), keys(term, b"G")))
        frame(term, "back to browser", r"-\s+probe.txt", lambda: keys(term, b"G"))
        start = time.perf_counter()
        (root / ".git").rename(root / "old-metadata")
        received = term.wait("repository removed while open",
                             lambda rows: "freshly-initialized" not in rows[0]
                             and any("old-metadata/" in row for row in rows), timeout=5)
        print(f"repository removed while open: {1000 * (received - start):.1f} ms", flush=True)


def test_worktrees(binary, root):
    git(root, "init", "-qb", "main")
    subdir = root / "subdir"
    subdir.mkdir()
    (subdir / "inside.txt").write_text("inside baseline\n")
    probe = root / "outside.txt"
    probe.write_text("outside baseline\n")
    git(root, "add", ".")
    git(root, "commit", "-qm", "worktree baseline commit")
    git(root, "worktree", "add", "-qb", "linked-branch", str(root.parent / "linked"))

    with opened(binary, subdir) as term:
        frame(term, "branch from subdirectory", r" main\s*$")
        frame(term, "log opened from subdirectory", r"worktree baseline commit", lambda: keys(term, b"G"))
        frame(term, "save outside browser root reaches log", r"Unstaged changes",
              lambda: probe.write_text("outside live sentinel\n"))
        frame(term, "outside file in combined diff", r"outside live sentinel", lambda: keys(term, b"\x1b[H"))
        frame(term, "open outside diff follows saves", r"second live sentinel",
              lambda: probe.write_text("second live sentinel\n"))
        frame(term, "external staging outside browser root", r"\bStaged changes",
              lambda: git(root, "add", "outside.txt"))
        frame(term, "external commit appears in open log", r"outside external commit",
              lambda: git(root, "commit", "-qm", "outside external commit"))

    with opened(binary, root.parent / "linked") as term:
        frame(term, "linked worktree branch", r" linked-branch\s*$")
        frame(term, "linked worktree log", r"worktree baseline commit", lambda: keys(term, b"G"))
        frame(term, "shared upstream ref advances", r"1↓",
              lambda: git(root, "update-ref", "refs/remotes/origin/linked-branch", "main"))
        probe.write_text("stash from the main worktree\n")
        frame(term, "shared stash reaches linked worktree", r"\*1",
              lambda: git(root, "stash", "push", "-qm", "shared stash"))


def test_working_sides(binary, root):
    git(root, "init", "-qb", "main")
    probe = root / "probe.txt"
    probe.write_text("base\n")
    git(root, "add", ".")
    git(root, "commit", "-qm", "working sides baseline")
    probe.write_text("staged sentinel\n")
    git(root, "add", "probe.txt")
    probe.write_text("unstaged sentinel\n")

    with opened(binary, root) as term:
        frame(term, "partial staging visible in browser", r"Staged \(1\)")
        keys(term, b"G")
        term.wait("partially staged file in both log groups",
                  lambda rows: working_sides(rows) == (True, True), timeout=5)
        frame(term, "staged content in its own diff", r"staged sentinel", lambda: keys(term, b"\x1b[H"))
        frame(term, "unstaged content in its own diff", r"unstaged sentinel", lambda: keys(term, b"\x1b[B"))

        def verify(rows, expected):
            current = working_sides(rows)
            assert any(current), "both working groups disappeared while probe.txt was still changed"
            return current == expected

        for _ in range(5):
            git(root, "reset", "-q", "HEAD", "--", "probe.txt")
            term.wait("only unstaged after reset", lambda rows: verify(rows, (False, True)), timeout=5)
            git(root, "add", "probe.txt")
            term.wait("only staged after add", lambda rows: verify(rows, (True, False)), timeout=5)
        print("partially staged file and repeated add/reset transitions passed", flush=True)


def test_external_commit(binary, root):
    git(root, "init", "-qb", "main")
    probe = root / "probe.txt"
    pending = root / "pending.txt"
    for path in (probe, pending):
        path.write_text("base\n")
    git(root, "add", ".")
    git(root, "commit", "-qm", "external commit baseline")
    for path in (probe, pending):
        path.write_text("staged edit\n")
    git(root, "add", ".")
    probe.write_text("unstaged edit\n")

    with opened(binary, root) as term:
        probe_changed = re.compile(r"^.{0,2}M\s+-\s+probe\.txt")
        term.wait("probe marked changed in both browser sections before commit",
                  lambda rows: row_matches(r"Staged \(2\)")(rows) and
                  sum(bool(probe_changed.match(row)) for row in rows) == 2, timeout=5)
        keys(term, b"G")
        term.wait("probe in both working groups", lambda rows: working_sides(rows) == (True, True), timeout=5)
        start = time.perf_counter()
        git(root, "commit", "-qm", "commit probe only", "--only", "probe.txt")
        received = term.wait("commit clears only the committed changes",
                             lambda rows: working_sides(rows) == (True, False)
                             and row_matches("commit probe only")(rows), timeout=5)
        print(f"partial commit refreshes the log: {1000 * (received - start):.1f} ms", flush=True)

        keys(term, b"G")
        term.wait("browser clears the committed file badge and retains the other staged file",
                  lambda rows: row_matches(r"Staged \(1\)")(rows) and
                  row_matches(r"^.{0,3} +- probe\.txt")(rows) and
                  not any(probe_changed.match(row) for row in rows), timeout=5)
        start = time.perf_counter()
        git(root, "commit", "-qm", "commit remaining staged file")
        received = term.wait("browser staged section closes when the last change is committed",
                             lambda rows: not row_matches(r"Staged \(")(rows), timeout=5)
        print(f"last commit clears the browser staged section: {1000 * (received - start):.1f} ms", flush=True)


def test_merge_conflict(binary, root):
    git(root, "init", "-qb", "main")
    probe = root / "probe.txt"
    probe.write_text("base\n")
    git(root, "add", ".")
    git(root, "commit", "-qm", "merge baseline")
    git(root, "switch", "-qc", "other")
    probe.write_text("other side\n")
    git(root, "commit", "-qam", "other branch")
    git(root, "switch", "-q", "main")
    probe.write_text("main side\n")
    git(root, "commit", "-qam", "main branch")

    with opened(binary, root) as term:
        frame(term, "main branch ready", r" main\s*$")
        frame(term, "log before merge", r"merge baseline", lambda: keys(term, b"G"))
        start = time.perf_counter()
        merge = subprocess.run(["git", "merge", "other"], cwd=root, env=ENV, capture_output=True)
        assert merge.returncode == 1 and b"CONFLICT" in merge.stdout, merge
        received = term.wait("merge operation and unstaged conflict",
                             lambda rows: "MERGING" in rows[0]
                             and any("Unstaged changes" in row for row in rows)
                             and not any("Staged changes" in row for row in rows), timeout=5)
        print(f"merge operation and unstaged conflict: {1000 * (received - start):.1f} ms", flush=True)
        probe.write_text("resolved merge\n")
        git(root, "add", "probe.txt")
        term.wait("resolved conflict only in the staged group",
                  lambda rows: any("Staged changes" in row for row in rows)
                  and not any("Unstaged changes" in row for row in rows), timeout=5)
        print("merge conflict and resolution passed", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="noide-git-refresh-") as directory:
        directory = Path(directory).resolve()
        for name, test in [("plain", test_repository_layout), ("main", test_worktrees),
                           ("sides", test_working_sides), ("commit", test_external_commit),
                           ("merge", test_merge_conflict)]:
            root = directory / name
            root.mkdir()
            test(binary, root)
