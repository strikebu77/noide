use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::ListItem,
    Frame,
};

use crate::ui::helpers::{fill_bg, wrapped_scroll_offset, render_centered, render_entry_item, render_clipped_list};
use crate::{App, C_ACCENT, C_FG};

/// Render the two-section file list: staged entries (with header/footer border)
/// followed by unstaged entries. Reads `app.staged_entries`, `app.entries`,
/// `app.staged_files`.
///
/// Only the on-screen rows are built into `ListItem`s — a deeply expanded tree
/// can hold thousands of entries, and constructing every one (each several
/// allocations) on every frame was pure waste since the list shows a single
/// pane's worth. The scroll offset is computed here and written back into
/// `app.state` so mouse hit-testing (which maps a click row through
/// `state.offset()` and wrapped entry heights) still lines up.
pub(crate) fn draw_list(f: &mut Frame, area: Rect, app: &mut App) {
    fill_bg(f, area, Style::default().fg(C_FG));

    let total_len = app.total_list_len();
    if total_len == 0 {
        render_centered(f, area, "(empty directory)");
        return;
    }

    let list_w = area.width as usize;
    let height = area.height as usize;
    let selected_idx = app.state.selected();
    let sv = app.staged_visual_len();
    let staged_len = app.staged_entries.len();
    let staged_file_count = app.staged_files.len();
    let persistent = app.search.has_persistent_results(&app.cwd);

    // Follow selection except while the wheel independently scrolls the viewport.
    // Persist the offset so mouse clicks map to the rendered rows.
    let offset = if app.wheel_selection.is_some() && app.wheel_selection == selected_idx {
        app.state.offset().min(super::helpers::max_list_offset(total_len, height, |i| row_height(app, i)))
    } else {
        app.wheel_selection = None;
        wrapped_scroll_offset(app.state.offset(), selected_idx.unwrap_or(0), total_len, height, |i| row_height(app, i))
    };
    *app.state.offset_mut() = offset;
    let mut end = offset;
    let mut used = 0;
    // Probe only visible directories before measuring their final height:
    // an "empty" tag can itself wrap onto a continuation line.
    while end < total_len && used < height {
        if let Some(e) = end.checked_sub(sv).and_then(|i| app.entries.get_mut(i)) {
            if e.is_dir && e.item_count.is_none() {
                e.item_count = Some(match std::fs::read_dir(app.cwd.join(&e.path)) {
                    Ok(mut rd) => u8::from(rd.next().is_some()),
                    Err(_) => 1,
                });
            }
        }
        used += row_height(app, end);
        end += 1;
    }

    let mut items: Vec<ListItem> = Vec::with_capacity(end - offset);
    for idx in offset..end {
        let is_sel = Some(idx) == selected_idx;
        let item = if sv > 0 && idx == 0 {
            // ── Staged section header ──────────────────────────
            let label = format!(" Staged ({staged_file_count}) ");
            let label_len = 1 + label.chars().count(); // 1 for leading ─
            let pad = list_w.saturating_sub(label_len);
            let header_line = format!("\u{2500}{}{}", label, "\u{2500}".repeat(pad));
            ListItem::new(Line::from(Span::styled(
                header_line,
                Style::default().fg(C_ACCENT),
            )))
        } else if sv > 0 && idx >= 1 && idx <= staged_len {
            let e = &app.staged_entries[idx - 1];
            let hl = if persistent && e.path.to_str().is_some() { app.search.name_hit(&e.rel_path, e.is_dir) } else { None };
            render_entry_item(e, is_sel, list_w, hl)
        } else if sv > 0 && idx == sv - 1 {
            // ── Staged section bottom border ───────────────────
            ListItem::new(Line::from(Span::styled(
                "\u{2500}".repeat(list_w),
                Style::default().fg(C_ACCENT),
            )))
        } else {
            // ── File entry ─────────────────────────────────────
            let e = &app.entries[idx - sv];
            let hl = if persistent && e.path.to_str().is_some() { app.search.name_hit(&e.rel_path, e.is_dir) } else { None };
            render_entry_item(e, is_sel, list_w, hl)
        };
        items.push(item);
    }

    // Items are pre-windowed, so render them from the top of `area`.
    render_clipped_list(f, area, items);
}

/// Heights and hit-testing share exactly the same layout as rendering.
pub(crate) fn row_height(app: &App, idx: usize) -> usize {
    let sv = app.staged_visual_len();
    let entry = if sv > 0 && idx > 0 && idx <= app.staged_entries.len() {
        app.staged_entries.get(idx - 1)
    } else {
        idx.checked_sub(sv).and_then(|i| app.entries.get(i))
    };
    entry.map_or(1, |e| render_entry_item(e, false, app.list_rect.width as usize, None).height())
}

pub(crate) fn row_at_line(app: &App, line: usize) -> Option<usize> {
    let mut used = 0;
    for i in app.state.offset()..app.total_list_len() {
        used += row_height(app, i);
        if line < used { return Some(i); }
    }
    None
}
