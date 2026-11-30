use crossterm::event::{
    self, KeyCode, KeyEventKind, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Position;
use std::path::PathBuf;

use crate::action::{key_to_action, Action};
use crate::git::{self, GitFileStatus};
use crate::{App, HunkButtonRect, PressedButton, Selection};

pub(crate) struct HunkDiscard {
    pub(crate) path: PathBuf,
    pub(crate) index: usize,
    staged: bool,
    patch: Vec<u8>,
}

fn request_hunk_discard(app: &mut App, index: usize) {
    if app.git_mutation_busy() {
        return;
    }
    if let (Some((path, false)), Some(hunk)) =
        (app.selected_path(), app.preview.diff.hunks.get(index))
    {
        app.dialog.confirm_discard_hunk = Some(HunkDiscard {
            path,
            index,
            staged: app.in_staged_section(),
            patch: hunk.reverse_patch.clone(),
        });
    }
}

/// Find which hunk button (if any) is under `click`.
fn hunk_button_at(rects: &[HunkButtonRect], click: Position, is_staged: bool) -> Option<PressedButton> {
    rects.iter().find_map(|btn| {
        if btn.stage_rect.contains(click) {
            Some(if is_staged { PressedButton::Unstage(btn.hunk_idx) } else { PressedButton::Stage(btn.hunk_idx) })
        } else if btn.discard_rect.contains(click) {
            Some(PressedButton::Discard(btn.hunk_idx))
        } else {
            None
        }
    })
}

/// Dispatch a mouse event. Returns `true` if the caller should break the event-drain
/// loop and redraw (matches the original `break; // redraw` semantics in `event::run`).
pub fn process_mouse(app: &mut App, me: MouseEvent) -> bool {
    if app.dialog.confirm_discard.is_some()
        || app.dialog.confirm_discard_hunk.is_some()
        || app.dialog.confirm_delete.is_some()
        || app.dialog.error.is_some()
        || app.dialog.confirm_auth.is_some()
        || app.dialog.confirm_auto_fetch.is_some()
    {
        return false;
    }
    // Modal picker captures the mouse while open (nothing behind it reacts).
    if app.picker.open {
        return process_picker_mouse(app, me);
    }
    if app.search.active {
        return process_search_mouse(app, me);
    }
    if app.git_mode.active {
        return process_git_mode_mouse(app, me);
    }
    let pos = Position { x: me.column, y: me.row };
    let in_preview = app.preview.rect.contains(pos);
    let in_list = app.list_rect.contains(pos);
    match me.kind {
        MouseEventKind::ScrollUp if in_preview => {
            app.sel.selection = None;
            app.apply(Action::ScrollUp);
            false
        }
        MouseEventKind::ScrollDown if in_preview => {
            app.sel.selection = None;
            app.apply(Action::ScrollDown);
            false
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if in_list => {
            app.wheel_selection = app.state.selected();
            let max = crate::ui::helpers::max_list_offset(app.total_list_len(), app.list_rect.height as usize,
                |i| crate::ui::list::row_height(app, i));
            let offset = app.state.offset();
            *app.state.offset_mut() = if me.kind == MouseEventKind::ScrollUp {
                offset.saturating_sub(1)
            } else {
                offset.saturating_add(1)
            }.min(max);
            true
        }
        MouseEventKind::Down(MouseButton::Left) if in_preview => {
            let click = Position { x: me.column, y: me.row };
            if let Some(pb) = hunk_button_at(&app.hunk_button_rects, click, app.in_staged_section()) {
                app.sel.pressed_button = Some(pb);
            } else {
                app.sel.selection = Some(Selection {
                    anchor: (me.column, me.row),
                    end: (me.column, me.row),
                });
            }
            true
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if let Some(pb) = app.sel.pressed_button.take() {
                let click = Position { x: me.column, y: me.row };
                match pb {
                    PressedButton::Sync => {
                        if app.sync.rect.contains(click) {
                            app.apply(Action::GitSync);
                        }
                    }
                    PressedButton::Branch => {
                        if app.switch.rect.contains(click) {
                            app.open_branch_picker();
                        }
                    }
                    _ => {
                        let hit = hunk_button_at(&app.hunk_button_rects, click, app.in_staged_section());
                        if hit == Some(pb) {
                            match pb {
                                PressedButton::Stage(idx) => { app.apply(Action::StageHunk(idx)); }
                                PressedButton::Unstage(idx) => { app.apply(Action::UnstageHunk(idx)); }
                                PressedButton::Discard(idx) => request_hunk_discard(app, idx),
                                _ => {}
                            }
                        }
                    }
                }
                true
            } else {
                false
            }
        }
        MouseEventKind::Down(MouseButton::Left) if in_list => {
            app.sel.selection = None;
            let total = app.total_list_len();
            if total > 0 {
                let Some(clicked) = crate::ui::list::row_at_line(app, (me.row - app.list_rect.y) as usize) else { return true; };
                if clicked < total && !app.is_chrome_row(clicked) {
                    let selection_changed = app.state.selected() != Some(clicked);
                    app.wheel_selection = None;
                    app.state.select(Some(clicked));
                    if app.selected_entry().is_some_and(|e| e.is_dir) {
                        app.apply(Action::ToggleTree);
                    } else if selection_changed {
                        app.update_preview_auto();
                    }
                }
            }
            true
        }
        MouseEventKind::Drag(MouseButton::Left) if app.sel.selection.is_some() => {
            let sel = app.sel.selection.as_mut().unwrap();
            let pr = app.preview.rect;
            sel.end = (
                me.column.clamp(pr.x, pr.x + pr.width.saturating_sub(1)),
                me.row.clamp(pr.y, pr.y + pr.height.saturating_sub(1)),
            );
            true
        }
        MouseEventKind::Down(MouseButton::Left) => {
            app.sel.selection = None;
            let click = Position { x: me.column, y: me.row };
            if app.sync.rect.contains(click) {
                app.sel.pressed_button = Some(PressedButton::Sync);
                return true;
            }
            if app.switch.rect.contains(click) {
                app.sel.pressed_button = Some(PressedButton::Branch);
                return true;
            }
            false
        }
        _ => false,
    }
}

pub fn process_key(app: &mut App, key: event::KeyEvent) -> bool {
    if key.kind != KeyEventKind::Press {
        return false;
    }

    // Handle error dialog — any key dismisses
    if app.dialog.error.take().is_some() {
        return false;
    }

    // Handle the "couldn't authenticate" dialog — Enter arms the interactive
    // (TUI-suspended) retry so git/ssh can prompt for credentials; anything
    // else cancels. The retry itself runs in `event::run`.
    if let Some((request, _)) = app.dialog.confirm_auth.take() {
        if key.code == KeyCode::Enter {
            app.exit.auth_retry = Some(request);
        }
        return false;
    }

    // Handle confirmation dialogs — y confirms, anything else cancels
    if let Some((repo, enable)) = app.dialog.confirm_auto_fetch.take() {
        if key.code == KeyCode::Char('y')
            && let Some(settings) = &app.sync.auto_fetch_settings
            && let Err(err) = repo.set_enabled(settings, enable)
        {
            app.dialog.error = Some(format!("Could not save auto-fetch setting: {err}"));
        }
        return false;
    }
    if let Some((rel_path, is_staged)) = app.dialog.confirm_discard.take() {
        if key.code == KeyCode::Char('y') {
            git::ops::discard_file(app, &rel_path, is_staged);
        }
        return false;
    }
    if let Some(discard) = app.dialog.confirm_discard_hunk.take() {
        if key.code == KeyCode::Char('y') {
            app.refresh_diff_if_changed();
            if app.selected_path().is_some_and(|(path, is_dir)| !is_dir && path == discard.path)
                && app.in_staged_section() == discard.staged
                && app.preview.diff.hunks.get(discard.index)
                    .is_some_and(|hunk| hunk.reverse_patch == discard.patch)
            {
                app.apply(Action::DiscardHunk(discard.index));
            } else {
                app.dialog.error = Some("The selected hunk changed. Review it before discarding.".into());
            }
        }
        return false;
    }
    if let Some(target) = app.dialog.confirm_delete.take() {
        if key.code == KeyCode::Char('y') {
            git::ops::delete_entry(app, &target);
        }
        return false;
    }

    // Ctrl+L forces a full-screen repaint (the universal "redraw" shortcut) —
    // a manual recovery valve if the terminal ever diverges from the
    // incremental cell-diff. Handled before mode routing so it works in the
    // file view, search overlay, and git mode alike.
    if key.modifiers.contains(event::KeyModifiers::CONTROL)
        && key.code == KeyCode::Char('l')
    {
        app.force_full_redraw = true;
        // Repaint can't restore a kitty image the terminal evicted (its
        // pixels are transmitted once per protocol) — rebuild those too.
        app.invalidate_image_protocols();
        return false;
    }

    // Modal picker: all keys are routed to it while open (typing filters, so
    // this must run before any global single-letter bindings like q).
    if app.picker.open {
        return process_picker_key(app, key);
    }

    // Global search mode: all keys are routed to the search overlay.
    if app.search.active {
        return process_search_key(app, key);
    }

    if key.code == KeyCode::Char('f') && key.modifiers.is_empty() {
        if let Some(root) = &app.git.repo_root {
            match (crate::git::autofetch::AutoFetchRepo::open(root), &app.sync.auto_fetch_settings) {
                (Ok(repo), Some(settings)) => {
                    let enable = !repo.enabled(settings);
                    app.dialog.confirm_auto_fetch = Some((repo, enable));
                }
                (Err(err), _) => app.dialog.error = Some(format!("Could not open repository: {err}")),
                (_, None) => app.dialog.error = Some("User configuration directory unavailable".into()),
            }
        }
        return false;
    }

    // Git mode: all keys are routed to the log overlay.
    if app.git_mode.active {
        return process_git_mode_key(app, key);
    }

    // Shift+F opens the search overlay.
    if key.code == KeyCode::Char('F') {
        app.search.open();
        return false;
    }

    // Shift+G enters git mode.
    if key.code == KeyCode::Char('G') {
        app.enter_git_mode();
        return false;
    }

    // b opens the branch switcher.
    if key.code == KeyCode::Char('b') {
        app.open_branch_picker();
        return false;
    }

    // Copy selection with Ctrl+C (Cmd+C on macOS terminals)
    if app.sel.selection.is_some() {
        let ctrl = key.modifiers.contains(event::KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            app.copy_selection_to_clipboard();
            return false;
        }
        // Esc clears selection without quitting
        if key.code == KeyCode::Esc {
            app.sel.selection = None;
            return false;
        }
    }

    // Any other key clears selection
    app.sel.selection = None;

    // Hunk keys read diff state — rebuild a navigation-stale preview first
    // so diff_mode and the hunk list reflect the current selection.
    if matches!(key.code, KeyCode::Char('s') | KeyCode::Char('u') | KeyCode::Char('x')) {
        app.flush_nav_preview();
    }

    // Stage/unstage/discard current hunk in diff mode
    if app.preview.diff_mode {
        if app.in_staged_section() {
            // Staged context: u = unstage hunk
            if key.code == KeyCode::Char('u') {
                if let Some(idx) = app.current_hunk_index() {
                    return app.apply(Action::UnstageHunk(idx));
                }
                return false;
            }
        } else {
            // Unstaged context: s = stage hunk
            if key.code == KeyCode::Char('s') {
                if let Some(idx) = app.current_hunk_index() {
                    return app.apply(Action::StageHunk(idx));
                }
                return false;
            }
        }
        if key.code == KeyCode::Char('x') {
            if let Some(idx) = app.current_hunk_index() {
                request_hunk_discard(app, idx);
            }
            return false;
        }
    }

    // Space: stage or unstage entire file depending on section
    if key.code == KeyCode::Char(' ') {
        if app.in_staged_section() {
            return app.apply(Action::UnstageFile);
        } else {
            return app.apply(Action::StageFile);
        }
    }

    // X (Shift+X): discard all changes to file (with confirmation)
    if key.code == KeyCode::Char('X') {
        if let Some(entry) = app.selected_entry() {
            if entry.can_discard() {
                let rel_path = entry.path.clone();
                let is_staged = app.in_staged_section();
                app.dialog.confirm_discard = Some((rel_path, is_staged));
            }
        }
        return false;
    }

    // D (Shift+D): delete file or directory (with confirmation)
    if key.code == KeyCode::Char('D') {
        if !app.in_staged_section() {
            if let Some(entry) = app.selected_entry() {
                if entry.git_status != GitFileStatus::Deleted {
                    match crate::trash_target::TrashTarget::capture(&app.cwd, &entry.path) {
                        Ok(target) => app.dialog.confirm_delete = Some(target),
                        Err(_) => app.dialog.error = Some("Cannot identify the selected item for Trash.".into()),
                    }
                }
            }
        }
        return false;
    }

    if let Some(action) = key_to_action(key.code, key.modifiers) {
        return app.apply(action);
    }
    false
}

fn process_search_key(app: &mut App, key: event::KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(event::KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => {
            app.search.close();
        }
        KeyCode::Enter => {
            // Navigate AND drop the query so persistent highlights disappear.
            open_search_selection(app, true);
        }
        KeyCode::Right => {
            // Right moves the text cursor forward while it's inside the query;
            // once the cursor is already at the end, it navigates to the hit
            // and keeps the query so persistent highlights stay.
            let c = app.search.cursor;
            if c < app.search.query.len() {
                let ch_len = app.search.query[c..].chars().next().map_or(1, |ch| ch.len_utf8());
                app.search.cursor = (c + ch_len).min(app.search.query.len());
            } else {
                open_search_selection(app, false);
            }
        }
        KeyCode::Up => app.search.move_selection(-1),
        KeyCode::Down => app.search.move_selection(1),
        KeyCode::PageUp => app.search.page(-1),
        KeyCode::PageDown => app.search.page(1),
        KeyCode::Tab => app.search.toggle_match_case(),
        KeyCode::Home => {
            if ctrl {
                app.search.cursor = 0;
            } else {
                app.search.selected = 0;
                app.search.scroll = 0;
            }
        }
        KeyCode::End => {
            if ctrl {
                app.search.cursor = app.search.query.len();
            } else if !app.search.results().is_empty() {
                app.search.selected = app.search.results().len() - 1;
                app.search.ensure_visible();
            }
        }
        KeyCode::Left => {
            // Move byte-cursor to the previous char boundary.
            let c = app.search.cursor;
            if c > 0 {
                let new = app.search.query[..c]
                    .char_indices()
                    .last()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                app.search.cursor = new;
            }
        }
        KeyCode::Backspace => {
            let c = app.search.cursor;
            if c > 0 {
                let prev = app.search.query[..c]
                    .char_indices()
                    .last()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                app.search.query.replace_range(prev..c, "");
                app.search.cursor = prev;
                app.search.touch();
            }
        }
        KeyCode::Delete => {
            let c = app.search.cursor;
            if c < app.search.query.len() {
                let ch_len = app.search.query[c..].chars().next().map_or(1, |ch| ch.len_utf8());
                app.search.query.replace_range(c..c + ch_len, "");
                app.search.touch();
            }
        }
        KeyCode::Char(ch) => {
            // Ctrl+U clears the query (common readline shortcut).
            if ctrl && ch == 'u' {
                app.search.query.clear();
                app.search.cursor = 0;
                app.search.touch();
            } else if !ctrl {
                let c = app.search.cursor;
                app.search.query.insert(c, ch);
                app.search.cursor = c + ch.len_utf8();
                app.search.touch();
            }
        }
        _ => {}
    }
    false
}

/// Keyboard handling while the modal picker is open — the same query-editing
/// vocabulary as the search overlay (byte cursor, Ctrl+U, Delete), plus
/// list navigation and Enter-to-accept.
fn process_picker_key(app: &mut App, key: event::KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(event::KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => app.picker.close(),
        KeyCode::Enter => app.picker_accept(),
        KeyCode::Up => app.picker.move_selection(-1),
        KeyCode::Down => app.picker.move_selection(1),
        KeyCode::PageUp => app.picker.page(-1),
        KeyCode::PageDown => app.picker.page(1),
        KeyCode::Left => app.picker.cursor_left(),
        KeyCode::Right => app.picker.cursor_right(),
        KeyCode::Home => app.picker.cursor = 0,
        KeyCode::End => app.picker.cursor = app.picker.query.len(),
        KeyCode::Backspace => app.picker.backspace(),
        KeyCode::Delete => app.picker.delete(),
        KeyCode::Char(ch) => {
            // Ctrl+U clears the query (same readline shortcut as search).
            if ctrl && ch == 'u' {
                app.picker.clear_query();
            } else if !ctrl {
                app.picker.insert_char(ch);
            }
        }
        _ => {}
    }
    false
}

/// Mouse handling while the modal picker is open. Wheel moves the selection
/// (the list is windowed around it, same rationale as the file list); rows
/// follow the press-effect pattern; a click outside the modal cancels.
fn process_picker_mouse(app: &mut App, me: MouseEvent) -> bool {
    let pos = Position { x: me.column, y: me.row };
    match me.kind {
        MouseEventKind::ScrollUp => {
            app.picker.move_selection(-1);
            true
        }
        MouseEventKind::ScrollDown => {
            app.picker.move_selection(1);
            true
        }
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some(row) = app.picker.row_at(pos) {
                app.sel.pressed_button = Some(PressedButton::PickerRow(row));
            } else if !app.picker.rect.contains(pos) {
                // Standard modal UX: clicking outside dismisses it.
                app.picker.close();
            }
            true
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if let Some(pb) = app.sel.pressed_button.take() {
                if let PressedButton::PickerRow(row) = pb {
                    // Fire only when released on the same row (press-effect).
                    if app.picker.row_at(pos) == Some(row) {
                        app.picker.selected = row;
                        app.picker_accept();
                    }
                }
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

fn process_git_mode_mouse(app: &mut App, me: MouseEvent) -> bool {
    let pos = Position { x: me.column, y: me.row };
    let in_preview = app.preview.rect.contains(pos);
    let in_list = app.git_mode.list_rect.contains(pos);
    let on_header_btn = app
        .git_mode
        .header_button_rect
        .map_or(false, |r| r.contains(pos));
    let on_sync_btn = app.sync.rect.contains(pos);
    let on_branch_btn = app.switch.rect.contains(pos);

    match me.kind {
        MouseEventKind::ScrollUp if in_preview => {
            app.preview.scroll_up(1);
            app.preview.diff.hunk_index = None;
            true
        }
        MouseEventKind::ScrollDown if in_preview => {
            app.preview.scroll_down(1);
            app.preview.diff.hunk_index = None;
            true
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if in_list => {
            app.git_mode.wheel_selection = app.git_mode.state.selected();
            let offset = app.git_mode.state.offset();
            *app.git_mode.state.offset_mut() = if me.kind == MouseEventKind::ScrollUp {
                offset.saturating_sub(1)
            } else {
                offset.saturating_add(1)
            }.min(app.git_mode.max_scroll_offset());
            true
        }
        MouseEventKind::Down(MouseButton::Left) if on_sync_btn => {
            app.sel.pressed_button = Some(PressedButton::Sync);
            true
        }
        MouseEventKind::Down(MouseButton::Left) if on_branch_btn => {
            app.sel.pressed_button = Some(PressedButton::Branch);
            true
        }
        MouseEventKind::Down(MouseButton::Left) if on_header_btn => {
            app.sel.pressed_button = Some(PressedButton::HeaderExpand);
            true
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if let Some(pb) = app.sel.pressed_button.take() {
                match pb {
                    PressedButton::Sync if on_sync_btn => {
                        app.apply(Action::GitSync);
                    }
                    PressedButton::Branch if on_branch_btn => {
                        app.open_branch_picker();
                    }
                    PressedButton::HeaderExpand if on_header_btn => {
                        app.git_mode_toggle_message();
                    }
                    _ => {}
                }
                true
            } else {
                false
            }
        }
        MouseEventKind::Down(MouseButton::Left) if in_list => {
            // Two-line commit rows mean a click's y must be resolved against
            // cumulative row heights, not a flat one-line-per-row offset.
            let line = (me.row - app.git_mode.list_rect.y) as usize;
            if let Some(row_idx) = app.git_mode.row_at_line(line) {
                let expandable = app.git_mode.rows[row_idx].is_expandable();
                let selection_changed = app.git_mode.state.selected() != Some(row_idx);
                app.git_mode.wheel_selection = None;
                app.git_mode.state.select(Some(row_idx));
                app.git_mode.cancel_working_preview_if_selection_stale();
                if selection_changed {
                    app.git_mode.preview_dirty = true;
                }
                if expandable {
                    app.git_mode_toggle();
                }
            }
            true
        }
        _ => false,
    }
}

fn process_git_mode_key(app: &mut App, key: event::KeyEvent) -> bool {
    let shift = key.modifiers.contains(event::KeyModifiers::SHIFT);
    match (key.code, shift) {
        (KeyCode::Esc, _) | (KeyCode::Char('q'), _) | (KeyCode::Char('G'), _) => {
            app.exit_git_mode();
            return false;
        }
        (KeyCode::Char('m'), _) => {
            app.git_mode_toggle_message();
        }
        (KeyCode::Char('b'), _) => {
            app.open_branch_picker();
        }
        (KeyCode::Up, true) => {
            app.preview.scroll_up(1);
            app.preview.diff.hunk_index = None;
        }
        (KeyCode::Down, true) => {
            app.preview.scroll_down(1);
            app.preview.diff.hunk_index = None;
        }
        (KeyCode::Up, false) => {
            app.git_mode_move(-1);
        }
        (KeyCode::Down, false) => {
            app.git_mode_move(1);
        }
        (KeyCode::PageUp, _) => {
            let h = app.preview.page_height() as isize;
            if app.git_mode.current_row_is_commit_header() {
                app.git_mode_move(-(app.git_mode.visible_row_count() as isize));
            } else {
                app.preview.scroll_up(h as usize);
                app.preview.diff.hunk_index = None;
            }
        }
        (KeyCode::PageDown, _) => {
            let h = app.preview.page_height() as isize;
            if app.git_mode.current_row_is_commit_header() {
                app.git_mode_move(app.git_mode.visible_row_count() as isize);
            } else {
                app.preview.scroll_down(h as usize);
                app.preview.diff.hunk_index = None;
            }
        }
        (KeyCode::Home, _) => {
            app.git_mode.wheel_selection = None;
            if !app.git_mode.rows.is_empty() && app.git_mode.state.selected() != Some(0) {
                app.git_mode.state.select(Some(0));
                app.git_mode.cancel_working_preview_if_selection_stale();
                app.git_mode.preview_dirty = true;
            }
        }
        (KeyCode::End, _) => {
            app.git_mode.wheel_selection = None;
            if !app.git_mode.rows.is_empty() {
                let last = app.git_mode.rows.len() - 1;
                if app.git_mode.state.selected() != Some(last) {
                    app.git_mode.state.select(Some(last));
                    app.git_mode.cancel_working_preview_if_selection_stale();
                    app.git_mode.preview_dirty = true;
                }
            }
        }
        (KeyCode::Enter, _) => {
            if !app.git_mode_enter_file() {
                app.git_mode_toggle();
            }
        }
        (KeyCode::Right, _) | (KeyCode::Tab, _) => {
            app.git_mode_toggle();
        }
        (KeyCode::Left, _) | (KeyCode::Backspace, _) => {
            app.git_mode_collapse();
        }
        (KeyCode::Char('n'), true) | (KeyCode::Char('N'), _) => {
            app.apply(Action::PrevHunk);
        }
        (KeyCode::Char('n'), false) => {
            app.apply(Action::NextHunk);
        }
        _ => {}
    }
    false
}

fn process_search_mouse(app: &mut App, me: MouseEvent) -> bool {
    let pos = Position { x: me.column, y: me.row };
    let in_results = app.search.results_rect().contains(pos);
    match me.kind {
        // Wheel scrolls the viewport only — selection stays where it is.
        MouseEventKind::ScrollUp if in_results => {
            app.search.scroll_by(-3);
            true
        }
        MouseEventKind::ScrollDown if in_results => {
            app.search.scroll_by(3);
            true
        }
        MouseEventKind::Down(MouseButton::Left) if in_results => {
            let slot = (me.row - app.search.results_rect().y) as usize;
            let Some(idx) = app.search.row_at_line(slot) else { return true; };
            if idx < app.search.results().len() {
                app.search.selected = idx;
            }
            true
        }
        _ => false,
    }
}

/// Close the overlay and reveal the selected hit in noide's own view. When
/// `clear` is true, also drops the query so persistent highlights disappear.
fn open_search_selection(app: &mut App, clear: bool) {
    let Some(hit) = app.search.results().get(app.search.selected).cloned() else {
        return;
    };
    app.open_search_hit(&hit);
    app.search.close();
    if clear {
        app.search.clear_query();
    }
}
