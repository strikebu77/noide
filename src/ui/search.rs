use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

use crate::search::{shift_basename_range, SearchHit};
use crate::ui::helpers::{fill_bg, put_str, render_centered, render_hline};
use crate::{
    App, C_ACCENT, C_DIR, C_FG, C_FG_DIM, C_FG_MUTED, C_ON_ACCENT, C_SEARCH_HL_BG, SPINNER,
};

/// Full-screen search overlay. Called from `draw()` when `app.search.active`
/// and replaces the normal header/list/preview for the duration of the mode.
/// Dialogs still render on top (invariant from AGENTS.md).
pub(crate) fn draw_search(f: &mut Frame, area: Rect, app: &mut App) {
    let base = Style::default().fg(C_FG);
    fill_bg(f, area, base);

    // header(2) + content(min) + footer(2) mirrors the main layout.
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(0),
            Constraint::Length(2),
        ])
        .split(area);
    let header = rows[0];
    let content = rows[1];
    let footer = rows[2];

    draw_header(f, header, app);
    draw_results(f, content, app);
    draw_footer(f, footer, app);
}

fn draw_header(f: &mut Frame, header: Rect, app: &mut App) {
    let y = header.y;
    let right = header.right();
    render_hline(f, Rect { y: header.y + 1, height: 1, ..header });

    let icon = "  \u{1f50d} "; // " 🔍 "
    let label_style = Style::default().fg(C_ACCENT).add_modifier(Modifier::BOLD);
    let input_style = Style::default().fg(C_FG);
    let placeholder_style = Style::default().fg(C_FG_MUTED);

    let mut x = put_str(f, header.x, y, right, icon, label_style);

    let input_x0 = x;

    if app.search.query.is_empty() {
        x = put_str(
            f,
            x,
            y,
            right,
            "Search files and text\u{2026}",
            placeholder_style,
        );
    } else {
        x = put_str(f, x, y, right, &app.search.query, input_style);
    }

    let cursor_x = input_x0 + app.search.query[..app.search.cursor.min(app.search.query.len())]
        .chars()
        .count() as u16;
    if cursor_x < right && cursor_x < header.x + header.width {
        let cell = &mut f.buffer_mut()[(cursor_x, y)];
        let sym = cell.symbol().to_owned();
        let show = if sym.trim().is_empty() { " ".to_string() } else { sym };
        cell.set_symbol(&super::helpers::safe_text(&show)).set_style(
            Style::default()
                .fg(C_ON_ACCENT)
                .bg(C_ACCENT)
                .add_modifier(Modifier::BOLD),
        );
    }

    app.search.input_rect = Rect::new(input_x0, y, x.saturating_sub(input_x0).max(1), 1);

    let status = if app.search.running {
        let ch = SPINNER[app.search.spinner_frame % SPINNER.len()];
        app.search.spinner_frame = app.search.spinner_frame.wrapping_add(1);
        format!("{} searching ", ch)
    } else if app.search.query.is_empty() {
        String::new()
    } else if app.search.results().is_empty() {
        " no results ".to_string()
    } else if app.search.truncated {
        format!(" {}+ results ", app.search.results().len())
    } else {
        let n = app.search.results().len();
        if n == 1 {
            " 1 result ".to_string()
        } else {
            format!(" {n} results ")
        }
    };
    let x_min = x + 1;
    let mut rx = right;
    rx = put_right(f, &status, y, rx, x_min, Style::default().fg(C_FG_DIM));
    // Dim "Aa" hints the toggle exists; accent-filled when forced on.
    let aa_style = if app.search.match_case {
        Style::default().fg(C_ON_ACCENT).bg(C_ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(C_FG_MUTED)
    };
    let _ = put_right(f, " Aa ", y, rx, x_min, aa_style);
}

/// Right-align `text` ending at `right`, bounded by `x_min`. Returns the new
/// right edge (text's start column, or the unchanged `right` if it didn't fit
/// or the text was empty).
fn put_right(f: &mut Frame, text: &str, y: u16, right: u16, x_min: u16, style: Style) -> u16 {
    if text.is_empty() {
        return right;
    }
    let w = text.chars().count() as u16;
    let sx = right.saturating_sub(w).max(x_min);
    if sx + w <= right {
        put_str(f, sx, y, right, text, style);
        sx
    } else {
        right
    }
}

fn draw_footer(f: &mut Frame, footer: Rect, _app: &App) {
    render_hline(f, Rect { height: 1, ..footer });
    let y = footer.y + 1;
    let right = footer.right();

    let key_s = Style::default().fg(C_FG);
    let desc_s = Style::default().fg(C_FG_DIM);

    let hints: &[(&str, &str)] = &[
        ("\u{2191}\u{2193}", " navigate"),
        ("\u{23ce}", " open"),
        ("\u{2192}", " open+keep"),
        ("PgUp/PgDn", " page"),
        ("Tab", " match case"),
        ("Esc", " close"),
    ];

    let mut x = footer.x + 1;
    for (i, (k, d)) in hints.iter().enumerate() {
        if i > 0 {
            x += 2;
        }
        x = put_str(f, x, y, right, k, key_s);
        x = put_str(f, x, y, right, d, desc_s);
    }
}

fn draw_results(f: &mut Frame, area: Rect, app: &mut App) {
    let resized = app.search.set_results_rect(area);

    if app.search.query.is_empty() {
        render_centered(
            f,
            area,
            "Type to search file names, folders, and file contents",
        );
        return;
    }
    if app.search.results().is_empty() {
        if app.search.running {
            render_centered(f, area, "searching\u{2026}");
        } else {
            render_centered(f, area, "No matches.");
        }
        return;
    }

    // Clamp scroll to the valid range for the current result count. Do NOT
    // drag it toward the selection here — mouse-wheel scroll decouples
    // viewport from focus, and keyboard nav calls `ensure_visible()` itself.
    if resized { app.search.ensure_visible(); }
    let h = area.height as usize;
    app.search.scroll = app.search.scroll.min(app.search.max_scroll());
    let mut used = 0;
    for idx in app.search.scroll..app.search.results().len() {
        if used >= h { break; }
        let hit = &app.search.results()[idx];
        let selected = idx == app.search.selected;
        let lines = result_path(hit, area.width as usize, selected);
        let row_h = lines.len();
        let row_area = Rect::new(area.x, area.y + used as u16, area.width, row_h.min(h - used) as u16);
        draw_result_row(f, hit, lines, row_area, selected);
        used += row_h;
    }
}

fn result_path(hit: &SearchHit, width: usize, selected: bool) -> Vec<Line<'_>> {
    let bold = if selected { Modifier::BOLD } else { Modifier::empty() };
    let (path, range, folder) = match hit {
        SearchHit::Folder { rel_path, match_range, .. } =>
            (rel_path, Some(shift_basename_range(rel_path, *match_range)), true),
        SearchHit::File { rel_path, match_range, .. } =>
            (rel_path, Some(shift_basename_range(rel_path, *match_range)), false),
        SearchHit::Line { rel_path, .. } => (rel_path, None, false),
    };
    let style = Style::default().fg(if folder { C_DIR } else if matches!(hit, SearchHit::Line { .. }) { C_FG_DIM } else { C_FG }).add_modifier(bold);
    let prefix = match (selected, folder) {
        (true, true) => "▌ ▸ ",
        (true, false) => "▌ - ",
        (false, true) => "  ▸ ",
        (false, false) => "  - ",
    };
    let mut spans = vec![Span::styled(
        prefix,
        Style::default().fg(if selected { C_ACCENT } else { C_FG_DIM }),
    )];
    if let Some((start, end)) = range.filter(|&(start, end)| start <= end && path.is_char_boundary(start) && path.is_char_boundary(end)) {
        spans.push(Span::styled(super::helpers::safe_text(&path[..start]), style));
        spans.push(Span::styled(super::helpers::safe_text(&path[start..end]), style.bg(C_SEARCH_HL_BG).add_modifier(Modifier::BOLD)));
        spans.push(Span::styled(super::helpers::safe_text(&path[end..]), style));
    } else {
        spans.push(Span::styled(super::helpers::safe_text(path), style));
    }
    if folder { spans.push(Span::styled("/", style)); }
    if let SearchHit::Line { line_no, .. } = hit {
        spans.push(Span::styled(format!(":{line_no}  "), Style::default().fg(C_ACCENT)));
    }
    let mut lines = super::helpers::wrap_file_spans(spans, 1, width);
    // Leave a usable content snippet after long paths in content-search hits.
    if matches!(hit, SearchHit::Line { .. }) && lines.last().is_some_and(|l| l.width() + 8 > width) {
        lines.push(Line::from(" ".repeat(4.min(width.saturating_sub(2)))));
    }
    lines
}

pub(crate) fn result_height(hit: &SearchHit, width: usize) -> usize {
    result_path(hit, width, false).len()
}

fn draw_result_row(f: &mut Frame, hit: &SearchHit, lines: Vec<Line<'_>>, area: Rect, is_selected: bool) {
    if area.is_empty() { return; }
    let count = lines.len();
    let mut x = area.x + lines.last().map_or(0, Line::width) as u16;
    f.render_widget(Paragraph::new(lines), area);
    if count > area.height as usize { return; }
    let y = area.y + count as u16 - 1;
    let right = area.right();
    let fg = Style::default().fg(C_FG);
    let fg_dim = Style::default().fg(C_FG_DIM);
    let bold = if is_selected { Modifier::BOLD } else { Modifier::empty() };
    if let SearchHit::Line { text, text_offset, match_ranges, .. } = hit {
        let match_ranges: Vec<_> = match_ranges.iter().filter_map(|&(s, e)| {
            let start = s.saturating_sub(*text_offset);
            let end = e.saturating_sub(*text_offset).min(text.len());
            (start < end).then_some((start, end))
        }).collect();
        if *text_offset > 0 { x = put_str(f, x, y, right, "…", fg_dim); }
        // Trim leading whitespace up to (but not into) the first match,
        // so a match starting inside the indent isn't silently swallowed.
        let first_match_start = match_ranges
            .first()
            .map_or(text.len(), |&(s, _)| s);
        let leading_ws = text
            .bytes()
            .take_while(|b| b.is_ascii_whitespace())
            .count();
        let trim_off = leading_ws.min(first_match_start);

        // If the match would fall off the right edge, scroll the text so
        // it lands a few columns from the left — otherwise the user sees
        // a long prefix and no highlight. Cumulative offset (trim + scroll)
        // is applied to ranges in one pass.
        let visible = &text[trim_off..];
        let available = right.saturating_sub(x) as usize;
        let mut cut_off = 0usize;
        if visible.chars().count() > available {
            let first_match_in_visible = match_ranges
                .first()
                .map_or(0, |&(s, _)| s - trim_off);
            let match_start_col = visible[..first_match_in_visible].chars().count();
            let needle_len_cols = match_ranges.first().map_or(0, |&(s, e)| {
                let vs = s - trim_off;
                let ve = (e - trim_off).min(visible.len());
                if ve > vs { visible[vs..ve].chars().count() } else { 0 }
            });
            let pad = 4;
            if match_start_col + needle_len_cols + pad > available {
                let shift_cols = match_start_col.saturating_sub(pad);
                cut_off = visible
                    .char_indices()
                    .nth(shift_cols)
                    .map(|(i, _)| i)
                    .unwrap_or(visible.len());
                x = put_str(f, x, y, right, "\u{2026}", fg_dim);
            }
        }

        let total_off = trim_off + cut_off;
        let slice_text = &text[total_off..];
        let ranges: Vec<(usize, usize)> = match_ranges
            .iter()
            .filter_map(|&(s, e)| (e > total_off).then(|| (s.saturating_sub(total_off), e - total_off)))
            .collect();

        put_highlighted_text(
            f, x, y, right, slice_text,
            &ranges,
            fg.add_modifier(bold),
        );
    }
}

/// Write `text` into (x, y..max_x). Cells with byte offset inside any of
/// `ranges` [s, e) get `base_style` overlaid with the shared search-highlight
/// bg + bold. Ranges are expected to be sorted by start offset and
/// non-overlapping (as produced by `find_all_matches`).
fn put_highlighted_text(
    f: &mut Frame,
    mut x: u16,
    y: u16,
    right: u16,
    text: &str,
    ranges: &[(usize, usize)],
    base_style: Style,
) -> u16 {
    let mut buf = [0u8; 4];
    let mut rng_iter = ranges.iter().copied();
    let mut cur = rng_iter.next();
    for (byte_idx, ch) in text.char_indices() {
        if x >= right {
            break;
        }
        // Advance past any ranges we've already walked off.
        while let Some((_, e)) = cur {
            if byte_idx < e {
                break;
            }
            cur = rng_iter.next();
        }
        let in_match = matches!(cur, Some((s, e)) if byte_idx >= s && byte_idx < e);
        let style = if in_match {
            base_style.bg(C_SEARCH_HL_BG).add_modifier(Modifier::BOLD)
        } else {
            base_style
        };
        let sym = super::helpers::safe_char(ch).encode_utf8(&mut buf);
        f.buffer_mut()[(x, y)].set_symbol(sym).set_style(style);
        x += 1;
    }
    x
}
