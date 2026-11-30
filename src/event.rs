use crossterm::{
    cursor,
    event::{
        self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, Event,
    },
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::{
    env,
    io::{self, stdout, BufWriter, Write},
    sync::mpsc,
    time::{Duration, Instant},
};

use crate::git::{load_commits, run_git_switch, SyncMode, SyncResult};
use crate::git_mode::GIT_MODE_COMMIT_LIMIT;
use crate::img::terminal::PickerProbe;
use crate::watcher::{FsRefresh, Watchers};
use crate::{advance_hl, draw, input, platform_opener, spawn_detached, App, EnableMouse};

/// DEC 2026 synchronized-update markers (Begin/End). Raw CSI, in the style
/// of `EnableMouse`: terminals without the mode ignore both words, so the
/// bracket is safe everywhere and atomic where supported (kitty, Ghostty,
/// iTerm2, WezTerm; tmux 3.7+ buffers the pane output between them).
const SYNC_BEGIN: &str = "\x1b[?2026h";
const SYNC_END: &str = "\x1b[?2026l";

/// Minimum spacing between two input-driven mouse frames. A fast drag
/// reports one event per pointer sample — far beyond useful frame rates —
/// so the flood coalesces into at most ~100 real frames per second instead
/// of one full frame build per raw event.
const MOUSE_FRAME_MIN: Duration = Duration::from_millis(10);

/// Trailing-edge resize debounce: after the last resize of a burst, wait
/// this long for a bigger one before paying the full repaint. Terminal.app
/// and tmux deliver a Resize event per size step of a drag; each repaint is
/// a full re-emit, so a 10-step drag is 10 repaints without this.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(80);

/// Trailing-edge resize debounce state. Every Resize event (and every
/// slow-path size-poll change) re-arms `observed`; the repaint fires once
/// `RESIZE_DEBOUNCE` has passed with no further resize.
struct ResizeDebounce {
    at: Option<Instant>,
}

impl ResizeDebounce {
    fn new() -> Self {
        Self { at: None }
    }

    fn observed(&mut self) {
        self.observed_at(Instant::now());
    }

    /// Injectable-time variant used by the state-transition tests.
    fn observed_at(&mut self, at: Instant) {
        self.at = Some(at);
    }

    /// A resize landed and the quiet window has not elapsed yet.
    fn pending(&self) -> bool {
        self.at.is_some()
    }

    /// A resize landed and the quiet window has now elapsed.
    fn settled(&self, now: Instant) -> bool {
        self.at.is_some_and(|t| now.duration_since(t) >= RESIZE_DEBOUNCE)
    }

    fn clear(&mut self) {
        self.at = None;
    }

    /// How long the event poll may sleep before the quiet window lapses
    /// (None when no resize is pending; clamped to >= 1ms).
    fn poll_budget(&self, now: Instant) -> Option<Duration> {
        self.at.map(|t| {
            RESIZE_DEBOUNCE
                .saturating_sub(now.duration_since(t))
                .max(Duration::from_millis(1))
        })
    }
}

/// Pacing decision for an input-driven mouse redraw: `None` = draw now
/// (the previous frame is older than `MOUSE_FRAME_MIN`), `Some(deadline)` =
/// defer the frame to that instant so queued events merge into it.
fn mouse_frame_deadline(last_frame: Instant, now: Instant) -> Option<Instant> {
    if now.duration_since(last_frame) >= MOUSE_FRAME_MIN {
        None
    } else {
        Some(last_frame + MOUSE_FRAME_MIN)
    }
}

pub(crate) fn run(
    term: &mut Terminal<CrosstermBackend<BufWriter<io::Stdout>>>,
    app: &mut App,
) -> io::Result<()> {
    let size = term.get_frame().area();
    let mut last_size = (size.width, size.height);
    let mut watches: Option<Watchers> = None;
    let mut graphics = PickerProbe::default();
    let mut first_frame = true;
    let (sync_done_tx, sync_done_rx) = mpsc::channel::<(crate::SyncRequest, SyncResult)>();
    let (switch_done_tx, switch_done_rx) = mpsc::channel::<Result<(), String>>();
    // Anchor for input-driven frame pacing (see MOUSE_FRAME_MIN). Both are
    // (re)assigned by the draw at the top of every loop iteration before any
    // read in the inner loop, so they need no seed value.
    let mut last_frame;
    // Set when a mouse redraw was deferred into the future by the pacer;
    // the inner loop wakes at that deadline to flush exactly one frame.
    let mut mouse_redraw_due: Option<Instant>;
    // Trailing-edge resize debounce (see RESIZE_DEBOUNCE).
    let mut resize_debounce = ResizeDebounce::new();

    loop {
        if app.search.pending {
            let watched = watches.as_mut().is_some_and(|w| {
                w.drain_events();
                w.can_index_search(&app.cwd)
            });
            app.search.spawn(app.cwd.clone(), watched);
        }
        // Coalesced git-mode preview rebuild: navigation marks the preview
        // dirty and it is rebuilt once here, just before drawing — a burst
        // of queued key repeats costs one diff, not one per key.
        if app.git_mode.active && app.git_mode.preview_dirty {
            app.git_mode_refresh_preview();
        }

        // Normal frames use ratatui's incremental cell-diff — only the cells
        // that changed are emitted, which is what keeps redraws cheap on tmux
        // (every escape byte is parsed there). A full repaint — the two
        // `swap_buffers` calls blank both internal buffers, so the diff
        // re-emits every styled cell — is forced only when the screen may have
        // diverged from ratatui's model: first frame, resize, focus-gain,
        // editor-return, Ctrl+L. The swaps stay inline here, never behind a
        // helper (AGENTS.md "Rendering").
        // A resize landed since the last paint — whether it settled through
        // the debounce or a key/spinner/worker forced this draw early: the
        // on-screen state can have diverged from ratatui's buffer model just
        // the same, so make this the one full repaint of the burst.
        if resize_debounce.pending() {
            app.force_full_redraw = true;
            resize_debounce.clear();
        }
        if std::mem::take(&mut app.force_full_redraw) {
            term.swap_buffers();
            term.swap_buffers();
        }
        // DEC 2026 synchronized-update bracket: the terminal keeps showing
        // the last complete frame until End lands, so a frame can never be
        // seen half-applied (tearing on fast GPU terminals; under tmux 3.7+
        // the pane output is buffered the same way). Markers ride the same
        // BufWriter as the frame bytes — ordering guaranteed by
        // construction, one flush total — and End is written even if the
        // draw fails, because a stuck ?2026h freezes repaints for the
        // terminal's own ~1s timeout. The editor/auth-retry handoffs below
        // run outside this bracket: raw mode is suspended there and the
        // bracket must never span it.
        write!(term.backend_mut().writer_mut(), "{SYNC_BEGIN}")?;
        // `.map(|_| ())` drops the CompletedFrame (which borrows `term`)
        // immediately so the End marker can go through the same writer.
        let draw_result = term.draw(|f| draw(f, app)).map(|_| ());
        write!(term.backend_mut().writer_mut(), "{SYNC_END}")?;
        term.backend_mut().flush()?;
        draw_result?;
        last_frame = Instant::now();
        mouse_redraw_due = None;

        if std::mem::take(&mut first_frame) {
            // Let the file list reach the terminal before opening the
            // selected file or discovering the repository.
            app.preview.nav_dirty = app.selected_entry().is_some_and(|entry| !entry.is_dir);
            app.load_repo_context();
        }
        let watchers = watches.get_or_insert_with(|| Watchers::start(&app.cwd));

        // Image blocks in a single-file diff are sized to the pane, and the
        // draw above is what establishes the real geometry (first frame,
        // resize, git-mode inner-header change) — rebuild the diff once when
        // it differs from what the blocks were built for. Settles
        // immediately: the rebuilt diff records the geometry it was sized
        // for, so the next pass is a no-op.
        if app.relayout_images_if_needed() {
            continue; // redraw with right-sized blocks
        }

        // Spawn sync background thread (after draw showed spinner)
        if !app.sync.running && !app.switch.running && let Some(request) = app.sync.pending.take() {
            app.sync.running = true;
            app.sync.spinner_frame = 0;
            let tx = sync_done_tx.clone();
            std::thread::spawn(move || {
                let result = request.run(SyncMode::Background);
                let _ = tx.send((request, result));
            });
            continue; // redraw to show spinner immediately
        }

        // Spawn branch-switch thread (after draw showed the header spinner).
        // Checkout rewrites the worktree — O(changed files), seconds on a big
        // switch — so it runs off-thread like sync; it's purely local (no
        // credentials), so no interactive fallback is needed.
        if !app.switch.running && !app.sync.running && let Some((root, branch)) = app.switch.pending.take() {
            app.switch.running = true;
            app.switch.spinner_frame = 0;
            let tx = switch_done_tx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(run_git_switch(&root, &branch));
            });
            continue; // redraw to show spinner immediately
        }

        // Git mode: spawn commit loader after the first draw has shown the spinner.
        if app.git_mode.pending_spawn {
            if let Some(root) = app.git.repo_root.clone() {
                let tx = app.git_mode.begin_load();
                std::thread::spawn(move || {
                    let commits = load_commits(&root, GIT_MODE_COMMIT_LIMIT);
                    let _ = tx.send(commits);
                });
                continue; // redraw to show spinner
            } else {
                app.git_mode.pending_spawn = false;
            }
        }

        // Git mode: spawn one commit file-list loader after the expansion's
        // loading state has drawn. The worker owns its libgit2 handle; queued
        // expansions start on later outer iterations.
        if let Some((oid, tx)) = app.git_mode.begin_file_load() {
            if let Some(root) = app.git.repo_root.clone() {
                std::thread::spawn(move || {
                    let files = git2::Repository::open(&root)
                        .ok()
                        .map(|repo| crate::git::load_commit_files(&repo, oid))
                        .unwrap_or_default();
                    let _ = tx.send((oid, files));
                });
                continue;
            }
            app.git_mode.cancel_file_load(oid);
        }
        // Git mode: spawn the mutable combined working diff only after the
        // loading placeholder has reached the terminal.
        if app.spawn_git_mode_working_preview() {
            continue;
        }


        // Background git-status scan: spawn after a draw, like the other workers.
        if app.git_status_spawn && !app.git_status_loading {
            app.spawn_git_status();
            if !app.preview.nav_dirty {
                continue; // redraw (the header shows the scan spinner)
            }
        }

        let mut quit = false;
        // Set when a key was processed this frame: keys draw as soon as the
        // queue drains, never paced (mouse redraws defer via the pacer).
        let mut immediate_redraw = false;
        let mut coalesced_keys = 0usize;
        loop {
            // Syntax highlighting runs in idle slices, but its syntect state
            // stays `Some` until end-of-file — so `highlighting_pending()` alone
            // would pin us to the 1ms poll (and a full redraw every tick) on any
            // file or diff taller than the pane. Gate the fast path on whether
            // the *visible* window still owes highlighting; once it's done we fall
            // back to the idle timeout and only resume when the user scrolls.
            let hl_target = app.preview.scroll + app.preview.page_height();
            let needs_highlight = !app.search.active && app.preview.highlight_pending_for(hl_target);
            // Same window gating for undecoded images (pane image or visible
            // diff image blocks) — they ride the identical idle fast path.
            let needs_image = !app.search.active && app.preview.image_pending_for(hl_target);
            let needs_file_page = app.preview.stream.as_ref().is_some_and(|stream| stream.pending());

            let mut poll_timeout = if app.spinner_active() {
                Duration::from_millis(100)
            } else if needs_highlight || needs_image {
                Duration::from_millis(1)
            } else {
                watchers
                    .pending_debounce_timeout()
                    .unwrap_or_else(|| Duration::from_millis(250))
            };
            if needs_file_page {
                poll_timeout = poll_timeout.min(Duration::from_millis(8));
            }
            if app.preview.nav_dirty && !app.git_mode.active {
                poll_timeout = Duration::ZERO;
            }
            // Wake in time for a pending paced mouse frame or the resize
            // debounce's quiet-window lapse; only the earliest deadline
            // matters, and a due deadline still sleeps >= 1ms.
            let now = Instant::now();
            if let Some(d) = mouse_redraw_due {
                poll_timeout = poll_timeout
                    .min(d.saturating_duration_since(now).max(Duration::from_millis(1)));
            }
            if let Some(b) = resize_debounce.poll_budget(now) {
                poll_timeout = poll_timeout.min(b);
            }

            watchers.drain_events();

            match watchers.take_fs_refresh() {
                FsRefresh::None => {}
                FsRefresh::Full => {
                    // While the commit browser is open, the background status scan
                    // requested inside reload_dir_bg also carries the refreshed
                    // "uncommitted changes" nodes (include_working), so no
                    // index/workdir walk runs on the UI thread here.
                    app.reload_dir_bg();
                    break;
                }
                scoped @ FsRefresh::Scoped { .. } => {
                    // The watcher's change scope is usable: re-read only the
                    // changed directories; untouched expanded subtrees survive.
                    app.reload_dir_bg_scoped(scoped);
                    break;
                }
            }
            if watchers.take_git_debounced() {
                app.request_git_status();
                app.refresh_diff_if_changed();
                // External commit / ref change while the commit browser is
                // open: reload its list in the background (state survives —
                // see GitModeState::remap_after_reload). The uncommitted
                // nodes refresh via the status scan's include_working payload.
                if app.git_mode.active {
                    app.git_mode.request_refresh();
                }
                break;
            }

            // Auto-fetch: completion check + kick-off.
            if watchers.take_fetch_completed() {
                app.request_git_status();
                break; // redraw with updated ahead/behind
            }
            if !app.git_mutation_busy() && watchers.take_fetch_due()
                && let (Some(root), Some(settings)) = (&app.git.repo_root, &app.sync.auto_fetch_settings)
                && let Some(repo) = crate::git::autofetch::AutoFetchRepo::approved(root, settings)
            {
                let tx = watchers.start_fetch();
                std::thread::spawn(move || {
                    let ok = crate::git::sync::run_git_fetch(&repo);
                    let _ = tx.send(ok);
                });
            }

            // Check sync completion
            if app.sync.running {
                if let Ok((request, result)) = sync_done_rx.try_recv() {
                    app.sync.running = false;
                    // A credentials failure becomes an actionable "unlock & sync"
                    // dialog (Enter → interactive retry); anything else is a
                    // plain error. See the auth_retry handoff below.
                    if result.auth_failed && app.git.repo_root.as_ref() == Some(&request.root)
                        && app.git.branch.as_ref() == Some(&request.branch)
                    {
                        app.dialog.confirm_auth =
                            Some((request, result.error.unwrap_or_else(|| "Authentication failed".to_string())));
                    } else {
                        app.dialog.error = result.error;
                    }
                    // Both paths refresh git mode's uncommitted nodes too:
                    // reload_dir's synchronous scan and the background scan
                    // each carry them while the commit browser is open.
                    if result.pulled {
                        app.reload_dir();
                    } else {
                        app.request_git_status();
                    }
                    break;
                }
            }

            // Check branch-switch completion.
            if app.switch.running {
                if let Ok(result) = switch_done_rx.try_recv() {
                    app.switch.running = false;
                    if let Err(msg) = result {
                        // A refused checkout (dirty-tree conflict, in-progress
                        // merge) surfaces its first stderr line.
                        app.dialog.error = Some(msg);
                    }
                    // HEAD and the worktree changed (or a failed switch may
                    // have partially touched neither) — reload immediately
                    // rather than waiting for the .git watch debounce.
                    app.reload_dir();
                    if app.git_mode.active {
                        app.git_mode.request_refresh();
                    }
                    break;
                }
            }

            // Git mode commit load completion (sets preview_dirty; the
            // rebuild happens at the top of the outer loop).
            if app.git_mode.try_finish_load() {
                break;
            }
            // Mutable working-header preview completion is gated by generation
            // and current selection before App can apply it.
            if app.try_finish_git_mode_working_preview() {
                break;
            }
            // Background git-status scan completion.
            if app.git_status_loading && app.try_finish_git_status() {
                break;
            }
            if app.preview.stream.as_mut().is_some_and(|stream| stream.poll()) {
                break;
            }
            // Let arriving results wake the frame directly. Check queued keys
            // first and bound the wait so input stays responsive on slow disks.
            if app.search.running && !graphics.poll(Duration::ZERO, &mut app.img.picker)? {
                if app.search.drain(poll_timeout.min(Duration::from_millis(8))) {
                    break;
                }
                poll_timeout = Duration::ZERO;
            }
            if graphics.poll(poll_timeout, &mut app.img.picker)? {
                match graphics.read()? {
                    Event::Key(key) => {
                        quit |= input::process_key(app, key);
                        // Navigation repeats and queued search edits coalesce. Flush other actions
                        // now so pending checkout/editor work starts before any
                        // subsequent input can change its target context.
                        let navigation = key.modifiers.is_empty()
                            && matches!(key.code, event::KeyCode::Up | event::KeyCode::Down);
                        if !navigation && !app.search.pending { break; }
                        immediate_redraw = true;
                        coalesced_keys += 1;
                        if coalesced_keys >= 256 { break; }
                    }
                    Event::Mouse(me) => {
                        if input::process_mouse(app, me) {
                            match mouse_frame_deadline(last_frame, Instant::now()) {
                                None => break, // draw now: the pacer window is open
                                Some(deadline) => {
                                    // Defer into the pacer window: keep
                                    // draining queued events; the deadline
                                    // (anchored to the last real frame, not
                                    // to this event) flushes one frame later.
                                    mouse_redraw_due = Some(deadline);
                                }
                            }
                        }
                    }
                    // Record the newest size and keep draining; the repaint
                    // fires once the burst has been quiet for
                    // RESIZE_DEBOUNCE (or an earlier break draws anyway —
                    // the outer loop then arms the full repaint).
                    Event::Resize(w, h) => {
                        last_size = (w, h);
                        resize_debounce.observed();
                    }
                    // Refresh-on-focus: safety net for anything the watcher
                    // missed while another program had the terminal (lazygit /
                    // yazi pattern). reload_dir_bg() refreshes status off-thread.
                    Event::FocusGained => {
                        app.force_full_redraw = true;
                        // While unfocused (background tab), the terminal may
                        // have evicted transmitted kitty image data; a
                        // repaint alone re-emits placeholders pointing at
                        // nothing. Rebuild the protocols → fresh transmit.
                        app.invalidate_image_protocols();
                        app.reload_dir_bg();
                        if app.git_mode.active {
                            app.git_mode.request_refresh();
                        }
                        break;
                    }
                    _ => {}
                }
                if quit { break; }
                if graphics.poll(Duration::ZERO, &mut app.img.picker)? {
                    // More events queued: drain them into this frame before
                    // drawing (burst coalescing, unchanged for keys).
                    continue;
                }
                if immediate_redraw { break; }
                // Queue drained. A pending resize debounce or a deferred
                // mouse frame owns the next wakeup; anything else draws now.
                let now = Instant::now();
                if resize_debounce.pending() {
                    if resize_debounce.settled(now) {
                        resize_debounce.clear();
                        break;
                    }
                    continue;
                }
                match mouse_redraw_due {
                    None => break, // plain input-driven draw
                    Some(d) if now >= d => break, // paced frame is due
                    Some(_) => {}
                }
            } else {
                if app.preview.nav_dirty && !app.git_mode.active {
                    break; // build the preview on the next draw
                }
                // Manual size check only on the slow poll paths: crossterm
                // delivers Resize events (SIGWINCH) on the fast paths, so
                // re-probing the tty geometry at up to 1 kHz during
                // highlight/image settling is pure syscall churn. A detected
                // change enters the same trailing-edge debounce as the
                // Resize event — no repaint per probed step.
                if poll_timeout >= Duration::from_millis(50) {
                    let size = terminal::size()?;
                    if size != last_size {
                        last_size = size;
                        resize_debounce.observed();
                    }
                }
                // A debounced resize that has gone quiet, or a paced mouse
                // frame whose deadline has come, flushes to a redraw here.
                let now = Instant::now();
                if resize_debounce.settled(now) {
                    resize_debounce.clear();
                    break;
                }
                if mouse_redraw_due.is_some_and(|d| now >= d) {
                    break;
                }
                // Advance the single image worker before highlight work: this
                // only starts or drains a background decode/resize/encode.
                if needs_image {
                    if app.img.picker.is_none() {
                        app.img.picker = graphics.start();
                    }
                    if app.img.picker.is_some() && app.advance_pending_images() {
                        break; // redraw changed loading/ready state
                    }
                }
                if needs_highlight {
                    let target = hl_target;
                    let deadline = Instant::now() + Duration::from_millis(8);

                    // Diff: per-file incremental highlight of the visible window.
                    // No-op for a file preview (no segments). Each visible file
                    // sets up its highlighter on first touch, only its on-screen
                    // lines are highlighted, and `keep_going` bails the moment an
                    // input event lands so a big multi-file commit diff never
                    // delays a keystroke.
                    let scroll = app.preview.scroll;
                    app.preview.diff.advance_visible_highlights(
                        scroll,
                        target,
                        deadline,
                        || !graphics.poll(Duration::ZERO, &mut app.img.picker).unwrap_or(false),
                    );

                    // Normal preview highlighting (shares the 8ms deadline).
                    while crate::preview::highlight_pending(&app.preview.hl_state, target) && Instant::now() < deadline {
                        if !advance_hl(&app.preview.content, &mut app.preview.hl_state, &mut app.preview.highlights) {
                            break;
                        }
                        if graphics.poll(Duration::ZERO, &mut app.img.picker)? {
                            break;
                        }
                    }
                    break;
                }
                // Poll the same views that filesystem and Git events would refresh.
                if watchers.fallback_poll_due() {
                    app.reload_dir_bg();
                    if app.git_mode.active { app.git_mode.request_refresh(); }
                    break;
                }
                if app.spinner_active() && (!app.search.running || last_frame.elapsed() >= Duration::from_millis(100)) {
                    break;
                }
            }
        }
        // Re-watch if directory changed
        if watchers.watched_dir_differs(&app.cwd) {
            watchers.on_dir_changed(&app.cwd);
        }
        if let Some((path, is_dir)) = app.exit.open_path.take() {
            let editor = ["VISUAL", "EDITOR"].iter()
                .filter_map(env::var_os)
                .find(|value| !value.is_empty());
            if !is_dir {
                terminal::disable_raw_mode()?;
                execute!(
                    stdout(),
                    cursor::Show,
                    DisableMouseCapture,
                    DisableFocusChange,
                    LeaveAlternateScreen
                )?;
                let outcome = match editor {
                    Some(editor) => crate::util::editor_command(&editor, &path).and_then(|mut cmd| cmd.status()),
                    None => crate::util::default_editor_command(&path).status(),
                };
                terminal::enable_raw_mode()?;
                execute!(
                    stdout(),
                    EnterAlternateScreen,
                    EnableMouse,
                    EnableFocusChange,
                    cursor::Hide
                )?;
                match outcome {
                    Ok(status) if status.success() => {}
                    Ok(status) => app.dialog.error = Some(format!("Editor exited with {status}")),
                    Err(err) => app.dialog.error = Some(format!("Could not open editor: {err}")),
                }
                app.update_preview();
                // The alt-screen was just re-entered blank, but ratatui's
                // previous buffer still holds the pre-editor frame; force a full
                // repaint or the incremental diff would leave a blank screen.
                app.force_full_redraw = true;
            } else if let Err(err) = spawn_detached(platform_opener(), &path) {
                app.dialog.error = Some(format!("Could not launch {}: {err}", platform_opener()));
            }
        }
        // Auth-required retry: the user pressed Enter on the "couldn't
        // authenticate" dialog. Suspend the TUI and hand the real terminal to
        // git/ssh (same handoff as `$EDITOR` above) so they can prompt for the
        // key passphrase / password natively, then restore and report.
        if let Some(request) = app.exit.auth_retry.take() {
            terminal::disable_raw_mode()?;
            execute!(
                stdout(),
                cursor::Show,
                DisableMouseCapture,
                DisableFocusChange,
                LeaveAlternateScreen
            )?;
            println!(
                "Syncing {} — enter your SSH key passphrase or password if prompted…\n", request.branch
            );
            let res = request.run(SyncMode::Interactive);
            terminal::enable_raw_mode()?;
            execute!(
                stdout(),
                EnterAlternateScreen,
                EnableMouse,
                EnableFocusChange,
                cursor::Hide
            )?;
            // Re-entered a blank alt-screen; force a full repaint (see the
            // editor handoff above).
            app.force_full_redraw = true;
            if let Some(err) = res.error {
                app.dialog.error = Some(err);
            }
            if res.pulled {
                app.reload_dir();
            } else {
                app.request_git_status();
            }
        }
        if quit {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_debounce_transitions() {
        let mut d = ResizeDebounce::new();
        let t0 = Instant::now();
        assert!(!d.pending(), "fresh debounce is idle");
        assert!(d.poll_budget(t0).is_none(), "no budget while idle");
        assert!(!d.settled(t0), "nothing to settle while idle");

        // First resize: pending, quiet window restarts.
        d.observed_at(t0);
        assert!(d.pending());
        assert!(!d.settled(t0), "quiet window has not elapsed");
        assert!(!d.settled(t0 + RESIZE_DEBOUNCE - Duration::from_millis(1)));
        assert!(d.settled(t0 + RESIZE_DEBOUNCE), "window elapsed exactly");

        // Poll budget: full window at once, shrinking as time passes,
        // clamped to >= 1ms once the window has elapsed.
        assert_eq!(d.poll_budget(t0), Some(RESIZE_DEBOUNCE));
        assert_eq!(
            d.poll_budget(t0 + Duration::from_millis(30)),
            Some(Duration::from_millis(50))
        );
        assert_eq!(
            d.poll_budget(t0 + RESIZE_DEBOUNCE),
            Some(Duration::from_millis(1))
        );

        // A further resize restarts the window (trailing edge).
        let t1 = t0 + Duration::from_millis(40);
        d.observed_at(t1);
        assert!(!d.settled(t1 + RESIZE_DEBOUNCE - Duration::from_millis(1)));
        assert!(d.settled(t1 + RESIZE_DEBOUNCE));
        assert_eq!(
            d.poll_budget(t1),
            Some(RESIZE_DEBOUNCE),
            "budget restarts with the newer resize"
        );

        // Clear (e.g. a draw satisfied the repaint): back to idle.
        d.clear();
        assert!(!d.pending());
        assert!(d.poll_budget(t1).is_none());
    }

    #[test]
    fn mouse_frame_deadline_paces_then_opens() {
        let last = Instant::now();
        // Within the window: defer to last + MOUSE_FRAME_MIN.
        assert_eq!(
            mouse_frame_deadline(last, last),
            Some(last + MOUSE_FRAME_MIN)
        );
        assert_eq!(
            mouse_frame_deadline(last, last + MOUSE_FRAME_MIN - Duration::from_millis(1)),
            Some(last + MOUSE_FRAME_MIN)
        );
        // Window elapsed: draw immediately.
        assert_eq!(mouse_frame_deadline(last, last + MOUSE_FRAME_MIN), None);
        assert_eq!(mouse_frame_deadline(last, last + Duration::from_secs(5)), None);
    }
}
