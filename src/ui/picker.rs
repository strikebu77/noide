use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    Frame,
};

use crate::ui::helpers::{list_scroll_offset, put_str, render_modal_frame, truncate_name};
use crate::{
    App, PressedButton, C_ACCENT, C_ACCENT_DARK, C_FG, C_FG_DIM, C_FG_MUTED, C_GIT_ADD,
    C_MODAL_BG, C_ON_ACCENT,
};

/// Maximum visible list rows before the picker scrolls.
const PICKER_MAX_ROWS: u16 = 10;

/// Render the modal picker (branch switcher). Called from `draw()` right
/// before the dialogs (which must stay last) whenever `app.picker.open`;
/// input routing guarantees nothing behind the modal reacts while it's up.
/// Writes `picker.rect` / `picker.list_rect` for mouse hit-testing and
/// advances `picker.scroll` around the selection like the main file list.
pub(crate) fn draw_picker(f: &mut Frame, area: Rect, app: &mut App) {
    if !app.picker.open {
        return;
    }
    let p = &mut app.picker;

    // ── Geometry ───────────────────────────────────────────────
    // Rows: border + input + separator + list + hints + border.
    let rows = p.filtered.len().max(1) as u16;
    let list_h = rows
        .min(PICKER_MAX_ROWS)
        .min(area.height.saturating_sub(6).max(1));
    let box_h = list_h + 5;

    let max_w = area.width.saturating_sub(4).min(70);
    let longest = p.max_item_width.min(usize::from(max_w)) as u16;
    let box_w = (longest + 12).clamp(44.min(max_w), max_w.max(10));

    let Some(modal) = render_modal_frame(f, area, box_w, box_h, C_ACCENT_DARK, C_MODAL_BG)
    else {
        p.rect = Rect::default();
        p.list_rect = Rect::default();
        return;
    };
    p.rect = modal;
    let right = modal.right() - 1; // inside the right border
    let x0 = modal.x + 1; // inside the left border

    let base = Style::default().fg(C_FG).bg(C_MODAL_BG);
    let dim = Style::default().fg(C_FG_DIM).bg(C_MODAL_BG);
    let muted = Style::default().fg(C_FG_MUTED).bg(C_MODAL_BG);

    // ── Input row ──────────────────────────────────────────────
    let input_y = modal.y + 1;
    let mut x = put_str(
        f, x0, input_y, right, " \u{276f} ",
        Style::default().fg(C_ACCENT).bg(C_MODAL_BG).add_modifier(Modifier::BOLD),
    );
    let input_x0 = x;
    if p.query.is_empty() {
        put_str(f, x, input_y, right, p.placeholder, muted);
    } else {
        x = put_str(f, x, input_y, right, &p.query, base);
    }
    // Cursor cell (same visual as the search overlay's query cursor).
    let cursor_x = input_x0
        + p.query[..p.cursor.min(p.query.len())].chars().count() as u16;
    if cursor_x < right {
        let cell = &mut f.buffer_mut()[(cursor_x, input_y)];
        let sym = cell.symbol().to_owned();
        let show = if sym.trim().is_empty() { " ".to_string() } else { sym };
        cell.set_symbol(&super::helpers::safe_text(&show)).set_style(
            Style::default().fg(C_ON_ACCENT).bg(C_ACCENT).add_modifier(Modifier::BOLD),
        );
    }
    // Match count, right-aligned.
    let count = format!("{}/{} ", p.filtered.len(), p.items.len());
    let cw = count.chars().count() as u16;
    if right.saturating_sub(cw) > x {
        put_str(f, right - cw, input_y, right, &count, dim);
    }

    // ── Separator ──────────────────────────────────────────────
    let sep_y = modal.y + 2;
    let border_s = Style::default().fg(C_ACCENT_DARK).bg(C_MODAL_BG);
    f.buffer_mut()[(modal.x, sep_y)].set_symbol("├").set_style(border_s);
    for bx in x0..right {
        f.buffer_mut()[(bx, sep_y)].set_symbol("─").set_style(border_s);
    }
    f.buffer_mut()[(right, sep_y)].set_symbol("┤").set_style(border_s);

    // ── List ───────────────────────────────────────────────────
    let list_y = modal.y + 3;
    p.scroll = list_scroll_offset(p.scroll, p.selected, p.filtered.len(), list_h as usize, 1);
    p.list_rect = Rect::new(x0, list_y, modal.width - 2, list_h);

    if p.filtered.is_empty() {
        put_str(f, x0 + 3, list_y, right, "no matching branches", muted);
    }
    let end = (p.scroll + list_h as usize).min(p.filtered.len());
    for (slot, fi) in (p.scroll..end).enumerate() {
        let y = list_y + slot as u16;
        let item = &p.items[p.filtered[fi]];
        let is_selected = fi == p.selected;
        let pressed = app.sel.pressed_button == Some(PressedButton::PickerRow(fi));
        let bold = if is_selected { Modifier::BOLD } else { Modifier::empty() };
        // Press effect: invert the row like every other clickable element.
        let press = if pressed { Modifier::REVERSED } else { Modifier::empty() };

        let bar = if is_selected { "\u{258c}" } else { " " };
        let mut rx = put_str(
            f, x0, y, right, bar,
            Style::default().fg(C_ACCENT).bg(C_MODAL_BG).add_modifier(press),
        );
        // ✓ marks the currently checked-out branch.
        let mark_s = Style::default().fg(C_GIT_ADD).bg(C_MODAL_BG).add_modifier(press);
        rx = put_str(f, rx, y, right, if item.marked { " \u{2713} " } else { "   " }, mark_s);

        let meta_w = item.meta.chars().count() as u16;
        let meta_x = right.saturating_sub(meta_w + 1);
        let avail = meta_x.saturating_sub(rx + 1) as usize;
        let label = truncate_name(&item.label, avail.max(4));
        put_str(
            f, rx, y, right, &label,
            Style::default().fg(C_FG).bg(C_MODAL_BG).add_modifier(bold | press),
        );
        if meta_x > x0 {
            put_str(f, meta_x, y, right, &item.meta, dim.add_modifier(press));
        }
    }

    // ── Hints ──────────────────────────────────────────────────
    let hints_y = list_y + list_h;
    let key_s = Style::default().fg(C_FG).bg(C_MODAL_BG).add_modifier(Modifier::BOLD);
    let mut hx = x0 + 1;
    for (key, desc) in [("\u{23ce}", " switch  "), ("esc", " cancel")] {
        hx = put_str(f, hx, hints_y, right, key, key_s);
        hx = put_str(f, hx, hints_y, right, desc, dim);
    }
}
