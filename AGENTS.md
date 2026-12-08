# noide contributor guide

`noide` is a Git-first terminal file manager distributed as a single Rust binary. It uses crossterm for terminal I/O and ratatui for rendering. When changing a feature, shortcut, or UI behavior, update **What it does** and **Key bindings** below to match the code.

## Build and test

- `cargo run` starts the app. `cargo build --release` builds `target/release/noide`. `cargo test` runs the Rust tests.
- `make install` and `make uninstall` manage the local Cargo installation. `make build` builds the Docker dev image. Use `make run`, `make dev`, or `make shell` to work in it.
- To measure preview selection and copy performance, use `cargo test --release selection_measurement -- --ignored --nocapture`.
- To measure diff performance, use `cargo test --release diff_refresh_measurement -- --ignored --nocapture` for refreshes or substitute `diff_navigation_measurement` for navigation. `python3 tests/search_latency.py target/release/noide` measures search latency.
- `python3 tests/history_latency.py target/release/noide` measures time to the latest commit's diff and the full log page on linear and merged histories. Add `--changed-files 3000` to include staged and unstaged file counts. Pass two release binaries to compare them on the same repository.
- `python3 tests/status_latency.py target/release/noide --changed 3` measures saves, directory expansion, working diffs and ignore rule edits in completed terminal frames. It creates 100,003 committed files by default. Pass two release binaries for a comparison on the same worktree.
- `python3 tests/git_refresh.py target/release/noide` checks live Git refreshes in a Unix pseudo-terminal, including linked worktrees and files with both staged and unstaged changes.
- After a release build, `python3 tests/image_terminal.py` checks graphics negotiation and keyboard input in a Unix pseudo-terminal.
- `python3 tests/clipboard_tmux.py target/release/noide` checks clipboard forwarding with tmux 3.3 or later and direct OSC 52 in a Unix pseudo-terminal.
- Pull requests to `main` run `cargo test --locked` and the installer tests on macOS. A passing build from `main` in the upstream repository can update the rolling `nightly` prerelease. The release archive includes the project license and third-party notices.

## What it does

- **Browse and preview.** Expand a directory in place or enter it as the new root. The live preview shows syntax-highlighted text or inline images. Large text files stream on demand. The file title stays at the top of the preview in both content and diff view. It starts with one space before the Git badge and file name. Available change counts sit on the right, with a rule between them and the name. The side-by-side file list is 29 terminal columns wide. Below 90 columns, the list sits above the preview. Filesystem refreshes preserve selection and reading position. Copy the selected file or directory path even while the preview loads. The footer confirms the copy for two seconds and shortens long paths in the middle for display. Relative paths start at the Git worktree root, or at the current browser directory outside Git.
- **Copy to the clipboard.** Clipboard actions use OSC 52. Inside tmux 3.2 or later, they use `tmux load-buffer -w -` to save a paste buffer and let tmux forward it to a terminal with OSC 52 support. Older tmux versions and sessions without `tmux` on `PATH` use OSC 52 passthrough.
- **Review and edit changes.** Saving a tracked file updates its Git badge, line counts and ancestor summaries. Expanding a folder shows its known badges immediately, including ignored files inside untracked folders. Visible ignore badges follow edits to `.gitignore` while the rest of the tree refreshes. The browser lists staged changes separately and shows tracked deletions in their parent’s sorted file list. Changed files open in a full-file diff with word highlights and hunk navigation. In all diff views, the next hunk header scrolls up alongside the pinned header before taking its place. Comparisons ignore whitespace-only changes. Stage, unstage, or discard a file or hunk. The browser diff treats the addition or deletion of an empty file as one hunk. File deletion moves the selected item to the system Trash.
- **Explore history.** The Git log opens at the latest commit. You can browse the first rows while the rest of the 500-commit page loads in topological order. Each commit fits on one line with its hash and title on the left and its relative time and author on the right. Staged and unstaged rows refresh across the whole worktree, including when you open the log from a subdirectory. External commits refresh both working rows and browser badges, with a periodic HEAD check for missed notifications. Combined diffs use the latest complete file list. Both combined and single-file diffs pin the file title above the hunk header using the browser preview layout. In combined diffs, the next file title scrolls up to meet the pinned title before taking its place. An open unstaged file or small combined diff follows saves during a status scan. Expand a row to browse its files. Select a commit for a combined hunk view or a file for its full read-only diff. In the combined commit view, `Hunk 3/3 (6/11)` shows the hunk's position in its file and across the view.
- **Switch and sync.** The header shows the branch, repository operation, stashes, and upstream counts when applicable. It updates when you initialize Git in the open directory or when shared refs change in a linked worktree. Click the branch to switch or the sync button to pull then push. Auto-fetch requires opt-in per worktree.
- **Search.** Open search with `F` from any screen, including the Git log, its diffs, and the branch picker. Search uses the current browser root for file and directory names and file contents. It also streams matching commit titles as history loads and reuses the loaded titles when the query changes. Commit matches are highlighted in the same one-line layout as the log. Click a commit title to open its diff in the Git log, including commits older than the first page. Press `Esc` to return to the previous view. Opening a file, folder or line result reveals it in the browser and keeps the query and its highlights within the search root. Reopen search to resume at the same result while the result list is current. Changing the browser root keeps the query and searches the new directory on reopening.
- **Use keyboard shortcuts.** Standard Russian ЙЦУКЕН uses the same physical shortcut keys as QWERTY, including dialog confirmations. Search and branch filtering accept Cyrillic text.
- **Use the mouse.** Click a folder or the body of a commit row to expand it. Click a commit hash in the log, commit details or search to copy the full hash. Click a line number in a text preview or on the worktree side of an unstaged diff to copy `path:line`. Either numbered side of a commit diff copies `SHA:path:line` with the full SHA of the side shown. Numbers refer to source lines, including in wrapped previews. The footer confirms these copies for two seconds. The wheel moves the browser or log selection over the list and scrolls the preview over the pane. Drag across file previews or diffs in the browser or Git log. Copy with `Ctrl+C`. Copy joins soft-wrapped rows, preserves blank lines and spaces, and copies tabs as displayed spaces.

## Key bindings

Uppercase letters mean Shift plus the letter. Shortcuts depend on the active view. On standard Russian ЙЦУКЕН, use the same physical keys, for example `G` → `П`, `y` → `н`, and `Ctrl+U` → `Ctrl+Г`. The terminal must forward the control shortcut for noide to receive it.

| View | Keys | Action |
| --- | --- | --- |
| Browser | `↑` / `↓`, `Right`, `Enter` | Move selection, expand or collapse a directory with its Git badges, or enter it as the root. In the staged tree, either key toggles a directory |
| Browser | `Left` / `Backspace` | Collapse the parent of a nested entry, including a tracked deletion, or go up a directory from a top-level filesystem entry |
| Browser | `e`, `o`, `t` | Edit the selected file, open the current directory in the system file manager, or quit and cd here with shell integration |
| Browser | `y` / `Y` | Copy the relative or absolute path of the selected file or directory, including staged entries, and briefly show it in the footer |
| Browser | `q` / `Esc` | Quit. `Esc` clears an active text selection first |
| Browser or log preview | Left drag, `Ctrl+C`, `Esc` | Select file or diff text, copy to the clipboard, or clear the selection |
| Browser or log preview | Click line number | Copy `path:line` for a worktree line or `SHA:path:line` for the clicked side of a commit diff |
| Git log or search | Click commit hash | Copy the full commit hash and briefly show a confirmation in the footer |
| Browser, log, search or branch picker | `Ctrl+L` | Force a redraw and reread the terminal size in rows and columns |
| Any screen | `F` / `А` on ЙЦУКЕН | Dismiss any open dialog and open search, including from the branch picker. In search, type the corresponding uppercase letter in the query |
| Browser | `G` | Open the live Git log for the worktree and browse it as it loads, starting at the latest commit |
| Browser or log | `b`, `f` | Open the branch picker or confirm toggling auto-fetch for this worktree |
| Browser or log | `Shift+↑` / `Shift+↓`, `n` / `N` | Scroll the preview by line so each incoming diff header meets the pinned one, or jump directly to the next / previous hunk, including across files in a combined diff |
| Browser or log | `PgUp` / `PgDn` | Page the preview. On a log header, page the list |
| Browser | `d`, `Space` | Toggle between the diff and the file view, both with a pinned file title, or stage/unstage the whole file |
| Browser diff | `s`, `u`, `x` | Stage an unstaged hunk, unstage a staged hunk, or discard the current hunk after confirmation. These shortcuts and the diff buttons also work on empty-file additions and deletions |
| Browser | `X`, `D` | Discard all changes to the file on the selected side, or trash a filesystem entry. Press `y` to confirm |
| Git log | `↑` / `↓`, `Home` / `End` | Move by row or jump to the first / last row |
| Git log | `Enter`, `Right` / `Tab`, `Left` / `Backspace` | `Enter` reveals a selected file in the browser or toggles a tree row. `Right` / `Tab` toggle a row. `Left` / `Backspace` collapse toward its parent |
| Git log | `m`, `G` / `q` / `Esc` | Expand/collapse the commit message, or return to the browser |
| Search or branch picker | Type, `↑` / `↓`, `PgUp` / `PgDn`, `Esc` | Edit the query, move by row or page, or close the overlay |
| Search | `Tab`, `Enter` / `Right`, `Ctrl+U` | Toggle case sensitivity, open the hit and keep the query, or clear the query. `Right` opens the hit when the cursor is at the end. Clicking a commit title also opens its diff in the Git log |
| Branch picker | `Enter` | Switch to the selected branch. Clicking a row also accepts it. Clicking outside cancels |

## Where to make changes

| Area | Source |
| --- | --- |
| Application state and event loop | `src/main.rs` owns `App` and coordinates drawing. `src/event.rs` schedules input, redraws, and workers. `src/action.rs` and `src/input.rs` route keys and mouse events. |
| Files and previews | `src/tree.rs`, `src/watcher.rs`, `src/preview/`, and `src/img.rs` handle tree rows, filesystem refreshes, text, and images. Terminal graphics negotiation lives in `src/img/terminal.rs`. |
| Git | `src/git/` owns status, diffs, caching, mutations, branches, and sync. `src/git_mode.rs` manages log navigation and asynchronous loads. |
| Search and UI | `src/search.rs` and `src/search/index.rs` handle queries and indexing. `src/picker.rs` handles picker state. `src/ui/` renders each view and contains the shared layout, button, and modal helpers. |

Keep `App` in `main.rs` with concrete state structs, direct methods, and `mpsc` channels for worker results. Keep the single-crate layout. Reuse the `C_*` palette in `main.rs` and the limits defined in each owning module.

## Behavior to preserve

### Paths and Git operations

- Canonicalize the root in `load_dir` so filesystem events and Git paths agree. Use `Entry::path` for identity and actions. Sanitize control characters for display and keep original bytes for comparisons and patches. Treat Git path arguments literally, including wildcard characters.
- Skip special files before reading previews or diffs. Read a symlink's target path for Git comparisons. Preserve file modes, CRLF, missing final newlines, and the difference between an empty file and an absent path when building patches.
- Confirm destructive actions, revalidate the selected hunk before discard, and check both index and worktree before discarding staged changes. Surface command failures in a dismissible dialog.
- Sync and checkout exclude each other and block file mutations while pending or running. Keep background fetch and sync noninteractive through `harden_noninteractive`. A confirmed authentication retry hands the terminal to Git and restores the TUI afterward.

### Refresh and background work

- Draw the list first, then load the preview and register watches. Coalesce navigation before rebuilding the preview. Flush pending navigation before applying an action that reads it.
- Route background status scans through the persistent `StatusWorker`. Scope browser scans to the current directory and collect both working groups across the worktree when the log is open. Retain existing badges during a refresh and retry scans when HEAD or the index changes mid-scan. Drop results for a previous root. Represent each wholly untracked directory once and derive badges for visible descendants.
- On macOS, use one recursive filesystem watch and filter pruned paths. On platforms using per-directory watches, prune during traversal and update watches on create, remove, and rename. Keep explicit Git watches, bounded event draining, and scoped refreshes with a full-reload fallback.
- Track commits by OID across reloads. Keep a worker's slot until it finishes, even after cancellation. Check identity or generation before applying results. Restore previews at the latest source line and wrapped position, including scrolls made during a load.
- Stream search results within count and byte limits. Share `SKIP_DIRS` with the watcher. Reuse a search index only with valid watch coverage, invalidate it on filesystem changes, and verify candidate files against the actual query.

### Preview and rendering

- Enforce byte and line caps before constructing diff rows. Share a deadline across line and word comparisons. Combined diffs also have total time, memory, and row limits. Truncate between files with one notice so a reader can open a file for full detail.
- Reuse working diffs only when the path, side, blob IDs, modes, and worktree bytes match. Keep image decoding bounded and asynchronous. Reject stale results after navigation.
- Build visible list rows only. Limit syntax highlighting, search spans, and image work to the visible window and stop fast polling once it settles. Use `split_list_preview` and the rectangles from drawing for scrolling and hit-testing.
- Keep buffered, incremental drawing inside synchronized-update brackets. Close the bracket even on draw failure and before handing off the terminal. Use explicit cell fills and force a full repaint on startup, resize, focus gain, editor return, and `Ctrl+L`. Pace mouse drags and debounce resizes while keeping keys responsive. Use `EnableMouse` on startup and resume so capture requests clicks and drags without all-motion reporting.
- Buttons show a pressed state on mouse-down and activate on release over the same button. Use `render_modal_frame` for modal pickers and dialogs. Route input to the topmost dialog or picker before the underlying view and draw dialogs last. Register new spinner tasks with `App::spinner_active()`.
