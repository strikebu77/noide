# noide

noide is a Git-first terminal file manager. Move through a directory tree to preview text and images. In a Git repository, select a changed file to see its diff and stage just the hunks you want.

## Install

The only release channel is [nightly](https://github.com/strikebu77/noide/releases/tag/nightly). The same prerelease is updated after a successful build from `main`. Run `noide --version` to identify your build when reporting a bug.

**macOS 11 or later (Apple Silicon and Intel).** Install or update the nightly build with one command.

```sh
curl -fsSL https://raw.githubusercontent.com/strikebu77/noide/main/install.sh | sh
```

The installer verifies the signed checksum, installs `noide` and its `ni` shortcut in `~/.local/bin`, and updates your zsh or Bash `PATH` if needed. Open a new terminal to use them.

**From the nightly source with stable Rust**

```sh
cargo install --locked --git https://github.com/strikebu77/noide.git --tag nightly
```

If you share `CARGO_TARGET_DIR` across checkouts, unset it for this command so Cargo builds the tagged revision in a fresh directory.

## Browse and review

Run `noide` in the directory you want to explore. The preview follows your selection. Text files get syntax highlighting, large files stream as you scroll, and images use terminal graphics when available.

Shortcuts use the same physical keys in QWERTY and standard Russian ЙЦУКЕН. For example, `П` opens the Git log, `н` copies the relative path, and `А` opens search. Inside search, `А` is query text.

| In the browser | Action |
| --- | --- |
| `↑` / `↓` | Select a file or directory |
| `→` | Expand or collapse a directory in place |
| `Enter` | Enter a directory as the new root, or expand or collapse it in the staged tree |
| `←` / `Backspace` | Collapse the parent or go up a directory |
| `Shift+↑` / `Shift+↓` | Scroll the preview |
| `e` | Open the selected file in your editor |
| `y` / `Shift+Y` | Copy the relative or absolute path of the selected file or directory and briefly show it in the footer. Relative paths start at the Git worktree root, or at the current browser directory outside Git |
| `G` | Browse the Git log |
| `b` | Switch branches |
| `q` | Quit |

Press `F` from any screen to search file names, directory names, and file contents under the current browser directory, as well as commit titles in the current Git history. Click a commit title or press `Enter` to open its diff in the Git log. The log and commit results show the short hash, title, relative time, and author on one line. For file results, `Enter` reveals the match in the browser and keeps the query and highlights. Press `Esc` to return to the previous view, `F` to reopen search, or `Ctrl+U` in search to clear the query.

In a changed file, use `n` and `N` to jump to the next or previous diff hunk. Press `s` to stage the hunk, `u` to unstage a staged hunk, or `Space` to stage or unstage the whole file. Press `d` to switch between the diff and the file.

You can also click folders to expand them, scroll either pane with the mouse wheel, and drag across file or diff text in the browser or Git log to select it for copying with `Ctrl+C`. Click a commit hash in the log, commit details or search to copy the full hash. The footer briefly shows `✓ Copied <short hash>`. See the [full key bindings](AGENTS.md#key-bindings).

Click a line number to copy `path:line` from a file preview or the worktree side of an unstaged diff. In a commit diff, either numbered side copies `SHA:path:line` for that version. Paths use the same base as `y`.

Inside tmux 3.2 or later, copy actions also save a tmux paste buffer when `tmux` is available on `PATH`. The system clipboard works when tmux detects OSC 52 support in the outer terminal.

## Quit to the current directory

To make `t` quit and change your shell to the directory you browsed to, add the matching line to your shell configuration. Start a new shell and launch the browser with `noide`.

| Shell configuration | Line to add |
| --- | --- |
| zsh (`~/.zshrc`) | `eval "$(noide init zsh)"` |
| Bash (`~/.bashrc`) | `eval "$(noide init bash)"` |
| fish (`~/.config/fish/config.fish`) | `noide init fish \| source` |

## License

[MIT](LICENSE)
