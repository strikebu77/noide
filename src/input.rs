use crossterm::event::{
    self, KeyCode, KeyEventKind, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Position;
use std::path::PathBuf;

use crate::action::{key_to_action, Action};
use crate::git::{self, GitFileStatus};
use crate::{App, CopyButton, CopyRequest, HunkButtonRect, PressedButton, Selection};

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
    if app.picker.open && !app.search.active {
        return process_picker_mouse(app, me);
    }
    let pos = Position::new(me.column, me.row);
    match me.kind {
        MouseEventKind::Down(MouseButton::Left) if let Some(button) = copy_button_at(app, pos).cloned() => {
            app.sel.clear_selection();
            app.search.pressed_commit = None;
            app.sel.pressed_button = Some(PressedButton::Copy(button));
            return true;
        }
        MouseEventKind::Up(MouseButton::Left)
            if let Some(PressedButton::Copy(button)) = &app.sel.pressed_button =>
        {
            app.sel.copy_requested = (copy_button_at(app, pos) == Some(button))
                .then(|| button.request.clone());
            app.sel.pressed_button = None;
            return true;
        }
        _ => {}
    }
    if app.search.active {
        return process_search_mouse(app, me);
    }
    let log = app.git_mode.active;
    let list = if log { app.git_mode.list_rect } else { app.list_rect };
    let preview = app.preview.rect.contains(pos);
    match me.kind {
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if preview => {
            app.apply(if me.kind == MouseEventKind::ScrollUp {
                Action::ScrollUp
            } else {
                Action::ScrollDown
            });
            true
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if list.contains(pos) => {
            let (state, max) = if log {
                app.git_mode.wheel_selection = app.git_mode.state.selected();
                let max = app.git_mode.max_scroll_offset();
                (&mut app.git_mode.state, max)
            } else {
                app.wheel_selection = app.state.selected();
                let max =
                    crate::ui::helpers::max_list_offset(app.total_list_len(), list.height as usize, |i| {
                        crate::ui::list::row_height(app, i)
                    });
                (&mut app.state, max)
            };
            let delta = if me.kind == MouseEventKind::ScrollUp { -1 } else { 1 };
            *state.offset_mut() = state.offset().saturating_add_signed(delta).min(max);
            true
        }
        MouseEventKind::Down(MouseButton::Left) => {
            let cleared = app.sel.selection.is_some() || app.sel.pressed_button.is_some();
            app.sel.clear_selection();
            app.sel.pressed_button = None;
            if let Some(button) = button_at(app, pos) {
                app.sel.pressed_button = Some(button);
            } else if list.contains(pos) {
                let line = (pos.y - list.y) as usize;
                if log {
                    if let Some(i) = app.git_mode.row_at_line(line) {
                        app.git_mode.select_row(i);
                        app.git_mode.toggle_selected();
                    }
                } else if let Some(i) = crate::ui::list::row_at_line(app, line)
                    && !app.is_chrome_row(i)
                {
                    let changed = app.state.selected() != Some(i);
                    app.wheel_selection = None;
                    app.state.select(Some(i));
                    if app.selected_entry().is_some_and(|e| e.is_dir) {
                        app.apply(Action::ToggleTree);
                    } else if changed {
                        app.update_preview_auto();
                    }
                }
            } else if preview && app.sel.text.starts_at(pos) {
                let cell = (pos.x, pos.y);
                app.sel.selection = Some(Selection { anchor: cell, end: cell });
                app.sel.dragging = true;
            } else {
                return cleared;
            }
            true
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let moved = app.sel.move_endpoint(pos);
            app.sel.dragging = false;
            let Some(pressed) = app.sel.pressed_button.take() else { return moved };
            if button_at(app, pos).as_ref() == Some(&pressed) {
                match pressed {
                    PressedButton::Sync => {
                        app.apply(Action::GitSync);
                    }
                    PressedButton::Branch => app.open_branch_picker(),
                    PressedButton::HeaderExpand => app.git_mode_toggle_message(),
                    PressedButton::Stage(i) => {
                        app.apply(Action::StageHunk(i));
                    }
                    PressedButton::Unstage(i) => {
                        app.apply(Action::UnstageHunk(i));
                    }
                    PressedButton::Discard(i) => request_hunk_discard(app, i),
                    PressedButton::PickerRow(_) | PressedButton::Copy(_) => {}
                }
            }
            true
        }
        MouseEventKind::Drag(MouseButton::Left) => app.sel.move_endpoint(pos),
        _ => false,
    }
}

fn copy_button_at(app: &App, pos: Position) -> Option<&CopyButton> {
    app.sel.copy_buttons.iter().find(|button| button.rect.contains(pos))
}

fn button_at(app: &App, pos: Position) -> Option<PressedButton> {
    if app.sync.rect.contains(pos) {
        Some(PressedButton::Sync)
    } else if app.switch.rect.contains(pos) {
        Some(PressedButton::Branch)
    } else if app.git_mode.active {
        app.git_mode.header_button_rect.filter(|r| r.contains(pos)).map(|_| PressedButton::HeaderExpand)
    } else if app.preview.rect.contains(pos) {
        hunk_button_at(&app.hunk_button_rects, pos, app.in_staged_section())
    } else {
        None
    }
}

fn shortcut_code(key: event::KeyEvent) -> KeyCode {
    let KeyCode::Char(ch @ ('а'..='я' | 'А'..='Я')) = key.code else {
        return key.code;
    };
    let lower = ch.to_lowercase().next().unwrap_or(ch);
    // Letter keys in physical row order on standard ЙЦУКЕН and US QWERTY.
    let Some(latin) = "йцукенгшщзфывапролдячсмить"
        .chars()
        .zip("qwertyuiopasdfghjklzxcvbnm".chars())
        .find_map(|(russian, latin)| (russian == lower).then_some(latin))
    else {
        return key.code;
    };
    let shifted = ch.is_uppercase() || key.modifiers == event::KeyModifiers::SHIFT;
    KeyCode::Char(if shifted { latin.to_ascii_uppercase() } else { latin })
}

fn process_dialog_key(app: &mut App, code: KeyCode) -> bool {
    // Handle error dialog — any key dismisses
    if app.dialog.error.take().is_some() {
        return true;
    }

    // Handle the "couldn't authenticate" dialog — Enter arms the interactive
    // (TUI-suspended) retry so git/ssh can prompt for credentials; anything
    // else cancels. The retry itself runs in `event::run`.
    if let Some((request, _)) = app.dialog.confirm_auth.take() {
        if code == KeyCode::Enter {
            app.exit.auth_retry = Some(request);
        }
        return true;
    }

    // Handle confirmation dialogs — y confirms, anything else cancels
    if let Some((repo, enable)) = app.dialog.confirm_auto_fetch.take() {
        if code == KeyCode::Char('y')
            && let Some(settings) = &app.sync.auto_fetch_settings
            && let Err(err) = repo.set_enabled(settings, enable)
        {
            app.dialog.error = Some(format!("Could not save auto-fetch setting: {err}"));
        }
        return true;
    }
    if let Some((rel_path, is_staged)) = app.dialog.confirm_discard.take() {
        if code == KeyCode::Char('y') {
            git::ops::discard_file(app, &rel_path, is_staged);
        }
        return true;
    }
    if let Some(discard) = app.dialog.confirm_discard_hunk.take() {
        if code == KeyCode::Char('y') {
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
        return true;
    }
    if let Some(target) = app.dialog.confirm_delete.take() {
        if code == KeyCode::Char('y') {
            git::ops::delete_entry(app, &target);
        }
        return true;
    }
    false
}

pub fn process_key(app: &mut App, key: event::KeyEvent) -> bool {
    if key.kind != KeyEventKind::Press {
        return false;
    }
    if matches!(app.sel.pressed_button, Some(PressedButton::Copy(_))) {
        app.sel.pressed_button = None;
    }

    let code = shortcut_code(key);
    // Let a dialog dismiss or cancel before opening search with the same key.
    let open_search = !app.search.active && code == KeyCode::Char('F');
    let handled_dialog = process_dialog_key(app, code);
    if open_search {
        app.sel.invalidate_text();
        app.sel.pressed_button = None;
        app.refresh_search_history();
        app.search.open(&app.cwd);
        return false;
    }
    if handled_dialog {
        return false;
    }

    // Ctrl+L forces a full-screen repaint (the universal "redraw" shortcut) —
    // a manual recovery valve if the terminal ever diverges from the
    // incremental cell-diff. Handled before mode routing so it works in the
    // file view, search overlay, and git mode alike.
    if key.modifiers.contains(event::KeyModifiers::CONTROL)
        && matches!(code, KeyCode::Char('l' | 'L'))
    {
        app.force_full_redraw = true;
        // Repaint can't restore a kitty image the terminal evicted (its
        // pixels are transmitted once per protocol) — rebuild those too.
        app.invalidate_image_protocols();
        return false;
    }

    if app.search.active {
        return process_search_key(app, key);
    }
    if app.picker.open {
        return process_picker_key(app, key);
    }

    let key = event::KeyEvent { code, ..key };
    if matches!(key.code, KeyCode::Char('c' | 'C'))
        && key.modifiers.contains(event::KeyModifiers::CONTROL)
    {
        app.sel.copy_requested = app.sel.selection.map(CopyRequest::Selection);
        return false;
    }
    let cleared = app.sel.selection.is_some();
    app.sel.clear_selection();
    if cleared && key.code == KeyCode::Esc {
        return false;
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

    // Hunk keys read diff state — rebuild a navigation-stale preview first
    // so diff_mode and the hunk list reflect the current selection.
    if matches!(key.code, KeyCode::Char('s') | KeyCode::Char('u') | KeyCode::Char('x')) {
        app.flush_nav_preview();
        if app.preview.diff_mode && let Some(i) = app.current_hunk_index() {
            match key.code {
                KeyCode::Char('u') if app.in_staged_section() => return app.apply(Action::UnstageHunk(i)),
                KeyCode::Char('s') if !app.in_staged_section() => return app.apply(Action::StageHunk(i)),
                KeyCode::Char('x') => request_hunk_discard(app, i),
                _ => {}
            }
        }
    }
    if key.code == KeyCode::Char(' ') {
        return app.apply(if app.in_staged_section() { Action::UnstageFile } else { Action::StageFile });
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

/// Edit a UTF-8 query at its byte cursor. Only text changes trigger a search or refilter.
pub(crate) fn edit_query(query: &mut String, cursor: &mut usize, key: event::KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(event::KeyModifiers::CONTROL);
    let code = if ctrl { shortcut_code(key) } else { key.code };
    let at = *cursor;
    match code {
        KeyCode::Home => *cursor = 0,
        KeyCode::End => *cursor = query.len(),
        KeyCode::Left => *cursor = query.floor_char_boundary(at.saturating_sub(1)),
        KeyCode::Right if at < query.len() => *cursor = query.ceil_char_boundary(at + 1),
        KeyCode::Backspace if at > 0 => {
            *cursor = query.floor_char_boundary(at - 1);
            query.replace_range(*cursor..at, "");
            return true;
        }
        KeyCode::Delete if at < query.len() => {
            query.remove(at);
            return true;
        }
        KeyCode::Char('u' | 'U') if ctrl => {
            query.clear();
            *cursor = 0;
            return true;
        }
        KeyCode::Char(ch) if !ctrl => {
            query.insert(at, ch);
            *cursor += ch.len_utf8();
            return true;
        }
        _ => {}
    }
    false
}

fn process_search_key(app: &mut App, key: event::KeyEvent) -> bool {
    let search = &mut app.search;
    let ctrl = key.modifiers.contains(event::KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc => search.close(),
        KeyCode::Enter => open_search_selection(app),
        KeyCode::Right if search.cursor == search.query.len() => open_search_selection(app),
        KeyCode::Up => search.move_selection(-1),
        KeyCode::Down => search.move_selection(1),
        KeyCode::PageUp => search.page(-1),
        KeyCode::PageDown => search.page(1),
        KeyCode::Tab => search.toggle_match_case(),
        KeyCode::Home if !ctrl => { search.selected = 0; search.scroll = 0; }
        KeyCode::End if !ctrl => {
            if let Some(last) = search.results().len().checked_sub(1) {
                search.selected = last;
                search.ensure_visible();
            }
        }
        _ => {
            if edit_query(&mut search.query, &mut search.cursor, key) { search.touch(); }
        }
    }
    false
}

fn process_picker_key(app: &mut App, key: event::KeyEvent) -> bool {
    match key.code {
        KeyCode::Esc => app.picker.close(),
        KeyCode::Enter => app.picker_accept(),
        KeyCode::Up => app.picker.move_selection(-1),
        KeyCode::Down => app.picker.move_selection(1),
        KeyCode::PageUp => app.picker.page(-1),
        KeyCode::PageDown => app.picker.page(1),
        _ => app.picker.edit_query(key),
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

fn process_git_mode_key(app: &mut App, key: event::KeyEvent) -> bool {
    match key.code {
        KeyCode::Esc | KeyCode::Char('q' | 'G') => app.exit_git_mode(),
        KeyCode::Char('m') => app.git_mode_toggle_message(),
        KeyCode::Char('b') => app.open_branch_picker(),
        KeyCode::Enter => {
            if !app.git_mode_enter_file() { app.git_mode.toggle_selected(); }
        }
        KeyCode::Right | KeyCode::Tab => app.git_mode.toggle_selected(),
        KeyCode::Left | KeyCode::Backspace => app.git_mode.collapse_to_parent(),
        KeyCode::Home => app.git_mode.select_row(0),
        KeyCode::End => app.git_mode.select_row(app.git_mode.rows.len().saturating_sub(1)),
        KeyCode::PageUp | KeyCode::PageDown if app.git_mode.current_row_is_commit_header() => {
            let page = app.git_mode.visible_row_count() as isize;
            app.git_mode.move_selection(if key.code == KeyCode::PageUp { -page } else { page });
        }
        _ => match key_to_action(key.code, key.modifiers) {
            Some(Action::Up) => app.git_mode.move_selection(-1),
            Some(Action::Down) => app.git_mode.move_selection(1),
            Some(action @ (Action::ScrollUp | Action::ScrollDown | Action::ScrollPageUp
                | Action::ScrollPageDown | Action::PrevHunk | Action::NextHunk)) => { app.apply(action); }
            _ => {}
        },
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
        MouseEventKind::Down(MouseButton::Left) => {
            app.search.pressed_commit = None;
            if !in_results { return false; }
            let slot = (me.row - app.search.results_rect().y) as usize;
            let Some(idx) = app.search.row_at_line(slot) else { return true; };
            app.search.selected = idx;
            if let Some(crate::search::SearchHit::Commit { oid, .. }) = app.search.results().get(idx) {
                app.search.pressed_commit = Some(*oid);
            }
            true
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let Some(pressed) = app.search.pressed_commit.take() else { return false };
            if in_results && copy_button_at(app, pos).is_none() {
                let slot = (me.row - app.search.results_rect().y) as usize;
                if let Some(idx) = app.search.row_at_line(slot)
                    && matches!(app.search.results().get(idx),
                        Some(crate::search::SearchHit::Commit { oid, .. }) if *oid == pressed)
                {
                    app.search.selected = idx;
                    open_search_selection(app);
                }
            }
            true
        }
        _ => false,
    }
}

/// Open the selected hit while keeping the result stream for the next search.
fn open_search_selection(app: &mut App) {
    let Some(hit) = app.search.results().get(app.search.selected).cloned() else {
        return;
    };
    app.search.pressed_commit = None;
    app.search.active = false;
    if !app.open_search_hit(&hit) {
        app.search.active = true;
        app.search.invalidate();
    } else if app.picker.open {
        app.picker.close();
    }
}
