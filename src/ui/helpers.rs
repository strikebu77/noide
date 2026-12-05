use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListItem, Widget};

use crate::tree::Entry;
use crate::{
    App, CopyButton, CopyRequest, FooterMessage, FooterNotice, GitFileStatus, PressedButton,
    SelectionState,
    C_ACCENT, C_BTN_DISCARD_BG, C_BTN_DISCARD_FG, C_DIR, C_FG, C_FG_DIM,
    C_FG_MUTED, C_GIT_ADD, C_GIT_DEL, C_ON_ACCENT, C_SEARCH_HL_BG, MAX_TREE_DEPTH, TAB_WIDTH,
};

/// `HOME` is constant for the process lifetime; the render path used to
/// re-read the env var on every frame via `format_breadcrumbs`.
static HOME: LazyLock<Option<PathBuf>> =
    LazyLock::new(|| std::env::var("HOME").ok().map(PathBuf::from));

/// Memo for [`format_breadcrumbs`], which the header redraws every frame but
/// whose output only changes with the cwd, the available width, or HOME.
/// Keyed by (cwd, max_width): a cwd or width change simply misses and
/// replaces — that is the invalidation.
static BREADCRUMB_MEMO: Mutex<Option<(PathBuf, usize, (String, String))>> = Mutex::new(None);

/// Tree-indent prefixes for depths 0..=MAX_TREE_DEPTH. The list renderer
/// used to `"  ".repeat(depth)` per visible row per frame.
static INDENT_PREFIXES: LazyLock<Vec<String>> =
    LazyLock::new(|| (0..=MAX_TREE_DEPTH).map(|d| "  ".repeat(d)).collect());

/// Run of spaces for right-aligned stat padding, sliced instead of
/// `" ".repeat(pad)` per padded row per frame. Wider pads are emitted as
/// consecutive chunks of this run (adjacent same-style spans render
/// identically to one span).
static PAD_SPACES: LazyLock<String> = LazyLock::new(|| " ".repeat(256));

/// Highlight the query character under a byte cursor, or a space at the end.
pub(crate) fn draw_query_cursor(f: &mut ratatui::Frame, input: Rect, query: &str, cursor: usize) {
    let col = query[..cursor.min(query.len())].chars().count();
    if col < input.width as usize {
        let cell = &mut f.buffer_mut()[(input.x + col as u16, input.y)];
        if cell.symbol().trim().is_empty() {
            cell.set_symbol(" ");
        }
        cell.set_style(Style::default().fg(C_ON_ACCENT).bg(C_ACCENT).add_modifier(Modifier::BOLD));
    }
}

/// Shared header, content, and footer for the browser, log, and search.
pub(crate) fn screen_rows(area: Rect) -> [Rect; 3] {
    Layout::vertical([Constraint::Length(2), Constraint::Min(0), Constraint::Length(2)]).areas(area)
}

pub(crate) struct PaneLayout {
    pub list: Rect,
    pub separator: Rect,
    pub preview: Rect,
    pub stacked: bool,
}

/// Round 320 pixels to the nearest whole terminal cell.
pub(crate) fn file_list_columns(window: crossterm::terminal::WindowSize) -> Option<u16> {
    if window.columns == 0 || window.width < window.columns {
        return None;
    }
    let pixels = u32::from(window.width);
    let columns = (320 * u32::from(window.columns) + pixels / 2) / pixels;
    Some(columns.max(1) as u16)
}

/// Below 90 columns, or when the fixed-width list leaves no room for a
/// separator and preview, show up to eight list rows above the preview.
pub(crate) fn split_list_preview(content: Rect, list_columns: Option<u16>) -> PaneLayout {
    let list_columns = list_columns.unwrap_or(36);
    let stacked = content.width < 90 || content.width.saturating_sub(list_columns) < 2;
    let (direction, list_constraint) = if stacked {
        (Direction::Vertical, Constraint::Length((content.height / 2).min(8)))
    } else {
        (Direction::Horizontal, Constraint::Length(list_columns))
    };
    let parts = Layout::default()
        .direction(direction)
        .constraints([list_constraint, Constraint::Length(1), Constraint::Min(0)])
        .split(content);
    PaneLayout {
        list: parts[0],
        separator: parts[1],
        preview: parts[2],
        stacked,
    }
}

/// Push `pad` spaces as spans of `style`, slicing [`PAD_SPACES`].
fn push_padding(spans: &mut Vec<Span<'_>>, pad: usize, style: Style) {
    let mut remaining = pad;
    while remaining > 0 {
        let take = remaining.min(PAD_SPACES.len());
        spans.push(Span::styled(&PAD_SPACES[..take], style));
        remaining -= take;
    }
}

/// Scroll offset for a uniform-height (1 row per item) list so `selected` stays
/// visible with `pad` rows of breathing room above and below, preferring to keep
/// the previous `offset` for stable scrolling. Mirrors ratatui's `scroll_padding`
/// semantics for single-line items — letting `draw_list` build only the on-screen
/// `ListItem`s instead of all `total` of them on every frame.
pub(crate) fn list_scroll_offset(
    prev: usize,
    selected: usize,
    total: usize,
    height: usize,
    pad: usize,
) -> usize {
    if total == 0 || height == 0 {
        return 0;
    }
    let height = height.min(total);
    // Padding can't exceed the room around the cursor in the window.
    let pad = pad.min(height.saturating_sub(1) / 2);
    let max_offset = total - height;
    let mut offset = prev.min(max_offset);
    // Pull the window up if the cursor is at/above the top padding band.
    if selected < offset + pad {
        offset = selected.saturating_sub(pad);
    }
    // Push the window down if the cursor is at/past the bottom padding band.
    if selected + pad >= offset + height {
        offset = (selected + pad + 1).saturating_sub(height);
    }
    offset.min(max_offset)
}

/// Find the item under a terminal line, starting at the first displayed item.
pub(crate) fn list_row_at_line(
    rows: std::ops::Range<usize>,
    line: usize,
    mut row_height: impl FnMut(usize) -> usize,
) -> Option<usize> {
    let mut bottom = 0;
    for i in rows {
        bottom += row_height(i);
        if line < bottom {
            return Some(i);
        }
    }
    None
}

/// Last viewport start that fills the available height.
pub(crate) fn max_list_offset(total: usize, height: usize, row_height: impl Fn(usize) -> usize) -> usize {
    if height == 0 { return 0; }
    let mut used = 0;
    for i in (0..total).rev() {
        used += row_height(i);
        if used >= height { return i; }
    }
    0
}

/// Scroll a list of variable-height entries, keeping the selected item visible.
pub(crate) fn wrapped_scroll_offset(
    prev: usize, selected: usize, total: usize, height: usize,
    row_height: impl Fn(usize) -> usize,
) -> usize {
    if total == 0 || height == 0 {
        return 0;
    }
    let selected = selected.min(total - 1);
    // Keep up to three items of padding on either side when they fit.
    let mut pad = 3;
    while pad > 0 {
        let around_selection = selected.saturating_sub(pad)..=(selected + pad).min(total - 1);
        if around_selection.map(&row_height).sum::<usize>() <= height {
            break;
        }
        pad -= 1;
    }

    let max_offset = max_list_offset(total, height, &row_height);
    let offset = prev.min(max_offset).min(selected.saturating_sub(pad));
    let target = (selected + pad).min(total - 1);
    let mut fit_from = target;
    let mut used = 0;
    for i in (0..=target).rev() {
        used += row_height(i);
        if used > height {
            break;
        }
        fit_from = i;
    }
    // A partially fitting row at the bottom can require scrolling beyond max_offset.
    offset.max(fit_from)
}

/// Wrap styled graphemes without losing spaces, Unicode clusters or highlights.
/// Continuations align with the name; deep indentation yields room to the name.
pub(crate) fn wrap_file_spans<'a>(
    spans: Vec<Span<'a>>, prefix_spans: usize, width: usize,
) -> Vec<Line<'a>> {
    wrap_file_spans_with_atomic_tail(spans, prefix_spans, width, usize::MAX)
}

/// Keep the metadata tail together (e.g. +123 -431), preserving span colors.
/// Reduce continuation indentation to fit the group. Only when the group is
/// wider than the entire pane, fall back to keeping individual values intact.
pub(crate) fn wrap_file_spans_with_atomic_tail<'a>(
    spans: Vec<Span<'a>>, prefix_spans: usize, width: usize, atomic_start: usize,
) -> Vec<Line<'a>> {
    if width == 0 { return vec![Line::default()]; }
    if spans.iter().map(Span::width).sum::<usize>() <= width {
        return vec![Line::from(spans)];
    }
    let prefix_width: usize = spans[..prefix_spans].iter().map(Span::width).sum();
    let indent = prefix_width.min(width.saturating_sub(2));
    let mut lines = Vec::new();
    let mut line = Vec::new();
    let mut col = 0;
    for span in &spans[..prefix_spans] {
        for g in span.styled_graphemes(Style::default()) {
            let w = Span::raw(g.symbol).width();
            if col + w > indent { break; }
            line.push(Span::styled(g.symbol.to_owned(), g.style));
            col += w;
        }
    }
    for (index, span) in spans.iter().enumerate().skip(prefix_spans) {
        if index == atomic_start {
            let tail = &spans[atomic_start..];
            let group_width = tail.iter().map(Span::width).sum::<usize>();
            if group_width <= width {
                if col + group_width > width {
                    lines.push(Line::from(std::mem::take(&mut line)));
                    let continuation_indent = indent.min(width - group_width);
                    line.push(Span::raw(" ".repeat(continuation_indent)));
                }
                line.extend_from_slice(tail);
                break;
            }
        }
        if index >= atomic_start {
            if span.content.trim().is_empty() && col >= width { continue; }
            if !span.content.trim().is_empty() {
                let w = span.width();
                if col + w > width {
                    lines.push(Line::from(std::mem::take(&mut line)));
                    col = indent.min(width.saturating_sub(w));
                    line.push(Span::raw(" ".repeat(col)));
                }
                line.push(span.clone());
                col += w;
                continue;
            }
        }
        for g in span.styled_graphemes(Style::default()) {
            let w = Span::raw(g.symbol).width();
            if col + w > width && col > indent {
                lines.push(Line::from(std::mem::take(&mut line)));
                line.push(Span::raw(" ".repeat(indent)));
                col = indent;
            }
            line.push(Span::styled(g.symbol.to_owned(), g.style));
            col += w;
        }
    }
    lines.push(Line::from(line));
    lines
}

/// Reserve the right edge of the first row for diff statistics. Subsequent
/// name rows use the full width, with their usual tree indentation.
pub(crate) fn wrap_file_spans_with_right_info<'a>(
    spans: Vec<Span<'a>>, prefix_spans: usize, width: usize,
    name_end: usize, right_start: usize,
) -> Vec<Line<'a>> {
    let Some(info) = spans.get(right_start..) else {
        return wrap_file_spans(spans, prefix_spans, width);
    };
    let info_width = info.iter().map(Span::width).sum::<usize>();
    if width == 0 || info_width > width {
        return wrap_file_spans_with_atomic_tail(spans, prefix_spans, width, right_start);
    }
    let first_width = width.saturating_sub(info_width + 1);
    let prefix_width = spans[..prefix_spans].iter().map(Span::width).sum::<usize>();
    let indent = prefix_width.min(width.saturating_sub(2));
    let mut line = Vec::new();
    let mut col = 0;
    for span in &spans[..prefix_spans] {
        for g in span.styled_graphemes(Style::default()) {
            let w = Span::raw(g.symbol).width();
            if col + w > indent.min(first_width) { break; }
            line.push(Span::styled(g.symbol.to_owned(), g.style));
            col += w;
        }
    }
    let mut lines = Vec::new();
    let mut limit = first_width;
    for span in &spans[prefix_spans..name_end] {
        for g in span.styled_graphemes(Style::default()) {
            let w = Span::raw(g.symbol).width();
            if col + w > limit && (lines.is_empty() || col > indent) {
                lines.push(Line::from(std::mem::take(&mut line)));
                line.push(Span::raw(" ".repeat(indent)));
                col = indent;
                limit = width;
            }
            line.push(Span::styled(g.symbol.to_owned(), g.style));
            col += w;
        }
    }
    lines.push(Line::from(line));
    let first = &mut lines[0];
    let padding = width - info_width - first.width();
    first.spans.push(Span::raw(" ".repeat(padding)));
    first.spans.extend_from_slice(info);
    lines
}

/// List normally omits a partially visible last item. Render into a tall buffer
/// first so wrapped names can continue down to the viewport's bottom edge.
pub(crate) fn render_clipped_list(f: &mut ratatui::Frame, area: Rect, items: Vec<ListItem<'_>>) {
    if area.is_empty() { return; }
    let height = items.iter().map(ListItem::height).sum::<usize>().max(area.height as usize);
    let full = Rect::new(0, 0, area.width, height.min(u16::MAX as usize) as u16);
    let mut buffer = Buffer::empty(full);
    buffer.set_style(full, Style::default().fg(C_FG));
    ratatui::widgets::List::new(items).render(full, &mut buffer);
    for y in 0..area.height {
        for x in 0..area.width {
            f.buffer_mut()[(area.x + x, area.y + y)] = buffer[(x, y)].clone();
        }
    }
}

pub(crate) fn button_style(fg: Color, bg: Color, pressed: bool) -> Style {
    if pressed {
        Style::default().fg(bg).bg(fg)
    } else {
        Style::default().fg(fg).bg(bg)
    }
}

/// Returns (prefix, last) where prefix includes separators and
/// last is the active directory name to be highlighted.
///
/// Memoized by (cwd, max_width) — see [`BREADCRUMB_MEMO`]. The output is a
/// pure function of those two plus the (constant) HOME, so a hit returns an
/// identical pair without the env read, component walk, and per-frame
/// `join`/`format!` allocations.
pub(crate) fn format_breadcrumbs(cwd: &std::path::Path, max_width: usize) -> (String, String) {
    if let Ok(memo) = BREADCRUMB_MEMO.lock() {
        if let Some((memo_cwd, memo_w, out)) = &*memo {
            if *memo_w == max_width && memo_cwd.as_path() == cwd {
                return out.clone();
            }
        }
    }
    let computed = format_breadcrumbs_uncached(cwd, max_width);
    if let Ok(mut memo) = BREADCRUMB_MEMO.lock() {
        *memo = Some((cwd.to_path_buf(), max_width, computed.clone()));
    }
    computed
}

/// The original per-frame breadcrumb computation, now only run on a memo
/// miss (cd, first frame, width change).
fn format_breadcrumbs_uncached(cwd: &std::path::Path, max_width: usize) -> (String, String) {
    let (home_prefix, rel): (&str, &std::path::Path) = if let Some(h) = HOME.as_deref() {
        if let Ok(stripped) = cwd.strip_prefix(h) {
            ("~", stripped)
        } else {
            ("", cwd.as_ref())
        }
    } else {
        ("", cwd.as_ref())
    };

    let mut parts: Vec<&str> = Vec::new();
    if !home_prefix.is_empty() {
        parts.push(home_prefix);
    }
    for comp in rel.components() {
        if let std::path::Component::Normal(s) = comp {
            if let Some(s) = s.to_str() {
                parts.push(s);
            }
        }
    }

    if parts.is_empty() {
        return (String::new(), "/".to_string());
    }

    let sep = " \u{203a} ";
    let last = parts.pop().unwrap_or("").to_string();

    let prefix = if parts.is_empty() {
        String::new()
    } else {
        format!("{}{}", parts.join(sep), sep)
    };
    if prefix.chars().count() + last.chars().count() <= max_width {
        return (prefix, last);
    }

    // Truncate from the left
    let ellipsis = "\u{2026}";
    for start in 1..parts.len() {
        let truncated_prefix = format!("{}{}{}", ellipsis, sep, parts[start..].join(sep));
        let full_prefix = format!("{}{}", truncated_prefix, sep);
        if full_prefix.chars().count() + last.chars().count() <= max_width {
            return (full_prefix, last);
        }
    }
    (String::new(), last)
}

pub(crate) fn render_footer<'a>(
    frame: &mut ratatui::Frame,
    area: Rect,
    hints: impl IntoIterator<Item = (&'a str, &'a str)>,
    notice: Option<&FooterNotice>,
) {
    render_hline(frame, Rect { height: 1, ..area });
    let y = area.y + 1;
    let mut x = area.x + 1;
    if let Some(notice) = notice {
        let style = Style::default().fg(C_GIT_ADD).add_modifier(Modifier::BOLD);
        x = put_str(frame, x, y, area.right(), "✓ ", style);
        match &notice.message {
            FooterMessage::Text(message) => {
                put_str(frame, x, y, area.right(), message, style);
            }
            FooterMessage::CopiedPath(path) => {
                x = put_str(frame, x, y, area.right(), "Copied ", style);
                let path_area = Rect::new(x, y, area.right().saturating_sub(x), 1)
                    .intersection(frame.area());
                if !path_area.is_empty() {
                    let text = abbreviate_path(path, path_area.width);
                    frame.buffer_mut().set_stringn(
                        path_area.x, path_area.y, text, usize::from(path_area.width), style,
                    );
                }
            }
        }
        return;
    }
    for (key, description) in hints {
        x = put_str(frame, x, y, area.right(), key, Style::default().fg(C_FG));
        x = put_str(frame, x.saturating_add(1), y, area.right(), description, Style::default().fg(C_FG_DIM));
        x = x.saturating_add(2);
    }
}

/// Keep the filename when it fits alongside the first glyph and ellipsis.
fn abbreviate_path(path: &Path, width: u16) -> String {
    use unicode_segmentation::UnicodeSegmentation;

    if width == 0 {
        return String::new();
    }
    let path_text = path.to_string_lossy();
    let text = safe_text(&path_text);
    let columns = |s: &str| s.graphemes(true).map(CellWidth::cell_width).fold(0, u16::saturating_add);
    if columns(&text) <= width {
        return text.into_owned();
    }

    let first_width = text.graphemes(true).next().map_or(0, CellWidth::cell_width);
    let filename_width = path.file_name().map_or(0, |name| columns(&safe_text(&name.to_string_lossy())));
    let budget = width - 1; // Reserve a cell for the ellipsis.
    let suffix_budget = (budget / 2).max(filename_width).min(budget.saturating_sub(first_width));
    let mut remaining = suffix_budget;
    let mut suffix = text.len();
    for (index, glyph) in text.grapheme_indices(true).rev() {
        let Some(rest) = remaining.checked_sub(glyph.cell_width()) else { break };
        remaining = rest;
        suffix = index;
    }

    let mut remaining = budget - (suffix_budget - remaining);
    let mut prefix = 0;
    for (index, glyph) in text[..suffix].grapheme_indices(true) {
        let Some(rest) = remaining.checked_sub(glyph.cell_width()) else { break };
        remaining = rest;
        prefix = index + glyph.len();
    }
    format!("{}…{}", &text[..prefix], &text[suffix..])
}

pub(crate) fn render_copy_feedback(
    frame: &mut ratatui::Frame, pressed: Option<Rect>, notice: &FooterNotice,
) {
    if let Some(rect) = pressed.map(|r| r.intersection(frame.area())).filter(|r| !r.is_empty()) {
        for x in rect.left()..rect.right() {
            frame.buffer_mut()[(x, rect.y)].modifier.remove(Modifier::REVERSED);
        }
    }
    let [_, _, footer] = screen_rows(frame.area());
    fill_bg(frame, footer, Style::default().fg(C_FG));
    render_footer(frame, footer, [], Some(notice));
}

pub(crate) fn footer_hints(app: &App) -> Vec<(&'static str, &'static str)> {
    let selected = app.selected_entry();
    let in_staged = app.in_staged_section();
    let mut hints = Vec::new();

    if app.total_list_len() > 0 {
        hints.push(("\u{2191}\u{2193}", "navigate"));
    }
    hints.push(("F", "search"));
    if let Some(entry) = selected {
        if entry.is_dir {
            if !in_staged {
                hints.push(("\u{23ce}", "open"));
            }
            hints.push(("\u{2192}", if entry.expanded { "collapse" } else { "expand" }));
        }
        if entry.depth > 0 {
            hints.push(("\u{2190}", "parent"));
        } else if !in_staged {
            hints.push(("\u{2190}", "back"));
        }
        if !entry.is_dir {
            hints.push(("Shift+\u{2191}\u{2193}", "scroll"));
        }
        if entry.can_diff() {
            if app.preview.diff_mode {
                hints.push(("d", "show file"));
                if !app.preview.diff.hunk_starts.is_empty() {
                    hints.push(("n/N", "next/prev hunk"));
                }
            } else {
                hints.push(("d", "show diff"));
            }
        }
    } else if !in_staged {
        hints.push(("\u{2190}", "back"));
    }
    if !in_staged {
        if let Some(entry) = selected {
            if entry.git_status != GitFileStatus::Deleted {
                hints.push(("D", "delete"));
            }
        }
    }
    if app.sel.selection.is_some() {
        hints.push(("Ctrl+C", "copy"));
    }
    if selected.is_some() {
        hints.push(("y/Y", "copy path"));
    }
    if app.git.branch.is_some() {
        hints.push(("b", "branch"));
    }
    if app.git.repo_root.is_some() {
        hints.push(("f", "auto-fetch"));
    }
    hints.push(("q", "quit"));
    hints
}

/// Display untrusted text as inert cells. Terminal protocols are emitted only
/// by the dedicated image and clipboard paths, never by text renderers.
pub(crate) fn safe_char(ch: char) -> char {
    if ch.is_control() { '�' } else { ch }
}

pub(crate) fn safe_text(text: &str) -> std::borrow::Cow<'_, str> {
    if text.chars().any(char::is_control) {
        std::borrow::Cow::Owned(text.chars().map(safe_char).collect())
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

pub(super) struct CommitRow<'a> {
    pub(super) oid: git2::Oid,
    pub(super) short: String,
    pub(super) subject: &'a str,
    pub(super) relative: &'a str,
    pub(super) author: &'a str,
}

pub(super) fn commit_hash_style(
    selection: &mut SelectionState, area: Rect, oid: git2::Oid, short: &str, style: Style,
) -> Style {
    let rect = Rect { width: area.width.min(short.len() as u16), ..area };
    copy_button_style(selection, rect, CopyRequest::CommitHash(oid), style)
}

pub(super) fn copy_button_style(
    selection: &mut SelectionState, rect: Rect, request: CopyRequest, style: Style,
) -> Style {
    if rect.is_empty() {
        return style;
    }
    let button = CopyButton { rect, request };
    let pressed = matches!(selection.pressed_button.as_ref(),
        Some(PressedButton::Copy(active)) if active == &button);
    selection.copy_buttons.push(button);
    let style = style.add_modifier(Modifier::UNDERLINED);
    if pressed {
        style.add_modifier(Modifier::REVERSED)
    } else {
        style
    }
}

impl<'a> CommitRow<'a> {
    pub(super) fn line(
        self, marker: &'static str, selected: bool, area: Rect, match_range: Option<(usize, usize)>,
        selection: &mut SelectionState,
    ) -> Line<'a> {
        use unicode_segmentation::UnicodeSegmentation;

        const SEPARATOR: &str = " · ";
        const METADATA_GAP: usize = 3;
        const MIN_SUBJECT_WIDTH: usize = 12;

        let dim = Style::default().fg(C_FG_DIM);
        let muted = Style::default().fg(C_FG_MUTED);
        let accent = Style::default().fg(C_ACCENT);
        let mut subject_style = Style::default().fg(C_FG);
        if selected {
            subject_style = subject_style.add_modifier(Modifier::BOLD);
        }
        let mut spans = vec![
            Span::styled(if selected { "▌" } else { " " }, accent),
            Span::styled(marker, dim),
        ];
        let width = area.width as usize;
        let hash_x = area.x.saturating_add(spans.iter().map(Span::width).sum::<usize>() as u16);
        let hash_area = Rect { x: hash_x, width: area.right().saturating_sub(hash_x), ..area };
        let hash_style = commit_hash_style(selection, hash_area, self.oid, &self.short, accent);
        spans.push(Span::styled(self.short, hash_style));
        let prefix_width: usize = spans.iter().map(Span::width).sum();
        let subject = self.subject;
        let subject_width = commit_text_width(subject);
        let separator_width = if subject_width == 0 { 0 } else { 3 };
        let available = width.saturating_sub(prefix_width + separator_width);
        if available == 0 {
            return Line::from(spans);
        }

        // Include complete graphemes when a match intersects a combining sequence.
        let range = match_range.map(|(start, end)| {
            let start = subject.grapheme_indices(true)
                .take_while(|&(i, _)| i <= start).last().map_or(0, |(i, _)| i);
            let end = subject.grapheme_indices(true)
                .find(|&(i, _)| i >= end).map_or(subject.len(), |(i, _)| i);
            (start, end)
        });
        let match_width = range.map_or(0, |(s, e)| commit_text_width(&subject[s..e]));
        let minimum = subject_width.min(MIN_SUBJECT_WIDTH.max(match_width + 2));
        let author = safe_text(self.author.trim());
        let time = Span::styled(format!("{} ago", self.relative), muted);
        let author_width = if author.is_empty() { 0 } else { 3 + Span::raw(author.as_ref()).width() };
        let time_width = time.width();
        let show_time = available >= minimum + METADATA_GAP + time_width;
        let show_author = show_time && available >= minimum + METADATA_GAP + time_width + author_width
            && author_width > 0;
        let metadata_width = if show_time { time_width + if show_author { author_width } else { 0 } } else { 0 };
        let title_width = if show_time { available - METADATA_GAP - metadata_width } else { available };

        if separator_width > 0 {
            spans.push(Span::styled(SEPARATOR, dim));
            let start = range.filter(|&(_, end)| {
                commit_text_width(&subject[..end]) + usize::from(end < subject.len()) > title_width
            }).map_or(0, |(start, _)| {
                let context = title_width.saturating_sub(match_width + 2).min(title_width / 3);
                let mut from = start;
                let mut used = 0;
                for (i, glyph) in subject[..start].grapheme_indices(true).rev() {
                    used += commit_text_width(glyph);
                    if used > context { break; }
                    from = i;
                }
                from
            });
            let remaining = title_width - usize::from(start > 0);
            if start > 0 { spans.push(Span::styled("…", dim)); }
            let tail = &subject[start..];
            let end = if commit_text_width(tail) <= remaining {
                subject.len()
            } else {
                let limit = remaining.saturating_sub(1);
                let mut used = 0;
                start + tail.grapheme_indices(true).find_map(|(i, glyph)| {
                    used += commit_text_width(glyph);
                    (used > limit).then_some(i)
                }).unwrap_or(tail.len())
            };
            if let Some((s, e)) = range.filter(|&(s, e)| s < end && e > start) {
                let s = s.max(start);
                let e = e.min(end);
                spans.push(Span::styled(safe_text(&subject[start..s]), subject_style));
                spans.push(Span::styled(safe_text(&subject[s..e]),
                    subject_style.bg(crate::C_SEARCH_HL_BG).add_modifier(Modifier::BOLD)));
                spans.push(Span::styled(safe_text(&subject[e..end]), subject_style));
            } else {
                spans.push(Span::styled(safe_text(&subject[start..end]), subject_style));
            }
            if end < subject.len() && remaining > 0 {
                spans.push(Span::styled("…", dim));
            }
        }

        if show_time {
            let used: usize = spans.iter().map(Span::width).sum();
            push_padding(&mut spans, width.saturating_sub(used + metadata_width), dim);
            spans.push(time);
            if show_author {
                spans.push(Span::styled(SEPARATOR, dim));
                spans.push(Span::styled(author, muted));
            }
        }
        Line::from(spans)
    }
}

fn commit_text_width(text: &str) -> usize {
    Span::raw(safe_text(text)).width()
}

/// Write `text` into the buffer at (x, y), returning the new x position.
pub(crate) fn put_str(
    f: &mut ratatui::Frame,
    mut x: u16,
    y: u16,
    max_x: u16,
    text: &str,
    style: Style,
) -> u16 {
    let area = f.area();
    if y < area.top() || y >= area.bottom() {
        return x;
    }
    let max_x = max_x.min(area.right());
    x = x.max(area.left());
    let mut char_buf = [0u8; 4];
    for ch in text.chars() {
        if x >= max_x { break; }
        let s = safe_char(ch).encode_utf8(&mut char_buf);
        f.buffer_mut()[(x, y)].set_symbol(s).set_style(style);
        x += 1;
    }
    x
}

pub(crate) fn render_hline(f: &mut ratatui::Frame, area: Rect) {
    let area = area.intersection(f.area());
    if area.is_empty() { return; }
    let style = Style::default().fg(C_FG_MUTED);
    for x in area.left()..area.right() {
        f.buffer_mut()[(x, area.y)].set_symbol("\u{2500}").set_style(style);
    }
}

pub(crate) struct VLine(pub(crate) Style);

impl Widget for VLine {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(buf.area);
        if area.is_empty() { return; }
        for y in area.top()..area.bottom() {
            buf[(area.x, y)].set_symbol("│").set_style(self.0);
        }
    }
}

/// Fill every cell in `area` with spaces and the given style.
/// Cells must have an explicit non-reset style so ratatui's diff
/// always sees them as changed — otherwise the terminal retains
/// stale content from older frames.
pub(crate) fn fill_bg(f: &mut ratatui::Frame, area: Rect, style: Style) {
    let area = area.intersection(f.area());
    if area.is_empty() { return; }
    let buf = f.buffer_mut();
    for y in area.top()..area.bottom() {
        let start = buf.index_of(area.x, y);
        for cell in &mut buf.content[start..start + usize::from(area.width)] {
            // Most fills start on ratatui's blank frame. Overlays can also
            // cover text, which still needs to be erased.
            if cell.symbol() != " " { cell.set_symbol(" "); }
            cell.set_style(style);
            cell.diff_option = ratatui::buffer::CellDiffOption::None;
        }
    }
}

/// Paint one glyph and mark any remaining cells it covers for hit-testing.
fn put_preview_glyph(
    buffer: &mut Buffer, x: u16, y: u16, glyph: &str, width: u16, style: Style,
) {
    buffer[(x, y)].set_symbol(glyph).set_style(style);
    for cover in x + 1..x + width {
        buffer[(cover, y)].set_diff_option(ratatui::buffer::CellDiffOption::Skip);
    }
}

/// Render a logical preview line, skipping the visual rows above the pane.
/// Styles follow the original characters even when a glyph spans style runs.
pub(crate) fn render_line_wrapped(
    f: &mut ratatui::Frame,
    mut text: &str,
    mut styles: impl Iterator<Item = (char, Style)>,
    rows: &mut crate::clipboard::SelectableText,
    y: &mut u16,
    skip: usize,
    continued: bool,
    selectable: bool,
    bottom: u16,
) {
    let (left, right) = (rows.content_x, rows.area.right());
    let width = usize::from(right - left);
    let mut x = left;
    let mut vrow = 0;
    let buffer = f.buffer_mut();
    let mut finish_row = |y: &mut u16, x, vrow, ascii| {
        if vrow >= skip {
            if selectable {
                rows.push(*y, x, continued || vrow > 0, ascii);
            }
            *y += 1;
        }
        *y >= bottom
    };
    let mut row_text = text;
    let mut ascii = true;
    while !text.is_empty() {
        let rest = text;
        let glyph = crate::util::preview_glyph(text);
        text = &text[glyph.len()..];
        let style = styles.next().map_or_else(Style::default, |(_, style)| style);
        if glyph.len() > 1 {
            let rest = glyph.chars().count() - 1;
            if rest > 0 {
                styles.nth(rest - 1);
            }
        }
        if glyph == "\t" {
            ascii = false;
            let count = TAB_WIDTH - (x - left) % TAB_WIDTH;
            for _ in 0..count {
                if x == right {
                    if finish_row(y, x, vrow, None) { return; }
                    x = left;
                    vrow += 1;
                }
                if vrow >= skip {
                    buffer[(x, *y)].set_style(style);
                }
                x += 1;
            }
        } else {
            let (symbol, cells) = crate::util::preview_symbol(glyph, width);
            let cells = cells as u16;
            if cells > right - x {
                let prefix = ascii.then(|| &row_text[..row_text.len() - rest.len()]);
                if finish_row(y, x, vrow, prefix) { return; }
                x = left;
                vrow += 1;
                row_text = rest;
                ascii = true;
            }
            ascii &= symbol.len() == 1;
            if vrow >= skip {
                put_preview_glyph(buffer, x, *y, symbol, cells, style);
            }
            x += cells;
        }
    }
    finish_row(y, x, vrow, ascii.then_some(row_text));
}

/// Streamed rows are already wrapped by the worker. Clip a cached row when
/// a resized pane is waiting for its replacement page.
pub(crate) fn render_stream_row(
    f: &mut ratatui::Frame, mut text: &str, x: u16, right: u16, y: u16, style: Style,
) -> (u16, bool) {
    let mut col = x;
    let mut ascii = true;
    let width = usize::from(right - x);
    let buffer = f.buffer_mut();
    while !text.is_empty() && col < right {
        let glyph = crate::util::preview_glyph(text);
        let (symbol, cells) = crate::util::preview_symbol(glyph, width);
        let cells = cells as u16;
        if cells > right - col { break; }
        ascii &= symbol.len() == 1;
        put_preview_glyph(buffer, col, y, symbol, cells, style);
        col += cells;
        text = &text[glyph.len()..];
    }
    (col, ascii)
}

pub(crate) fn render_centered(f: &mut ratatui::Frame, area: Rect, text: &str) {
    let y = area.y + area.height / 2;
    if y < area.bottom() {
        let x = area.x + area.width.saturating_sub(text.len() as u16) / 2;
        put_str(f, x, y, area.right(), text, Style::default().fg(C_FG_MUTED));
    }
}

pub(crate) enum EntryView {
    Browser(Option<(usize, usize)>),
    GitLog,
}

pub(crate) fn render_entry_item(
    entry: &Entry,
    selected: bool,
    width: usize,
    view: EntryView,
) -> ListItem<'_> {
    let bold = if selected { Modifier::BOLD } else { Modifier::empty() };
    let style = |color| Style::default().fg(color);
    let status = entry.git_status;
    let browser = matches!(view, EntryView::Browser(_));
    let name_color = match status {
        GitFileStatus::Deleted => C_GIT_DEL,
        GitFileStatus::Ignored if browser => C_FG_DIM,
        _ if entry.is_dir => C_DIR,
        _ => C_FG,
    };
    let mut name_style = style(name_color).add_modifier(bold);
    if status == GitFileStatus::Deleted {
        name_style = name_style.add_modifier(Modifier::CROSSED_OUT);
    }

    let indent = match INDENT_PREFIXES.get(entry.depth) {
        Some(prefix) => std::borrow::Cow::Borrowed(prefix.as_str()),
        None if browser => std::borrow::Cow::Borrowed(INDENT_PREFIXES[MAX_TREE_DEPTH].as_str()),
        None => std::borrow::Cow::Owned("  ".repeat(entry.depth)),
    };
    let indicator = match (entry.is_dir, entry.expanded) {
        (false, _) => "- ",
        (true, false) => "▸ ",
        (true, true) => "▾ ",
    };
    let mut spans = vec![
        if selected { Span::styled("▌", style(C_ACCENT)) } else { Span::styled(" ", style(C_FG)) },
        match status.color() {
            Some(color) => {
                Span::styled(format!("{} ", status.char()), style(color).add_modifier(status.modifier()))
            }
            None => Span::styled("  ", style(C_FG)),
        },
        Span::styled(indent, style(C_FG_DIM)),
        Span::styled(indicator, style(C_FG_DIM)),
    ];
    let prefix = spans.len();
    match view {
        EntryView::Browser(Some((start, end))) if start < end && end <= entry.name.len() => {
            let highlight = name_style.bg(C_SEARCH_HL_BG).add_modifier(Modifier::BOLD);
            spans.push(Span::styled(safe_text(&entry.name[..start]), name_style));
            spans.push(Span::styled(safe_text(&entry.name[start..end]), highlight));
            spans.push(Span::styled(safe_text(&entry.name[end..]), name_style));
        }
        _ => spans.push(Span::styled(safe_text(&entry.name), name_style)),
    }
    if entry.is_dir {
        spans.push(Span::styled("/", name_style));
    }
    if browser && let Some(summary) = &entry.git_dir_summary {
        let dim = style(C_FG_DIM).add_modifier(bold);
        spans.push(Span::styled(" ", dim));
        spans.push(Span::styled(safe_text(summary), dim));
    }

    let (added, removed) = entry.diff_stat.unwrap_or_default();
    let empty = browser && entry.diff_stat.is_none() && entry.is_dir && entry.item_count == Some(0);
    if added == 0 && removed == 0 && !empty {
        return ListItem::new(wrap_file_spans(spans, prefix, width));
    }
    let right = [
        (added > 0).then(|| Span::styled(format!("+{added}"), style(C_GIT_ADD).add_modifier(bold))),
        (added > 0 && removed > 0).then(|| Span::styled(" ", style(C_FG))),
        (removed > 0).then(|| Span::styled(format!("-{removed}"), style(C_GIT_DEL).add_modifier(bold))),
        empty.then(|| Span::styled("empty", style(C_FG_DIM).add_modifier(bold))),
    ];
    let name_end = spans.len();
    let used = spans.iter().chain(right.iter().flatten()).map(Span::width).sum::<usize>();
    push_padding(&mut spans, width.saturating_sub(used + 1).max(1), style(C_FG));
    let right_start = spans.len();
    spans.extend(right.into_iter().flatten());
    ListItem::new(if empty {
        wrap_file_spans_with_atomic_tail(spans, prefix, width, right_start)
    } else {
        wrap_file_spans_with_right_info(spans, prefix, width, name_end, right_start)
    })
}

/// Standardized modal frame — the one primitive every modal overlay
/// (confirmation/error dialogs, the branch picker, future pickers) builds on,
/// so centering, background fill, and the rounded border live in one place.
/// Centers a `box_w`×`box_h` box in `area`, fills it with `bg` (explicit
/// non-reset style — rendering invariant #2), draws the border in `border_fg`,
/// and returns the modal's Rect. Returns None when the terminal is too small
/// to show the full box (callers skip their content, same as dialogs always
/// did).
pub(crate) fn render_modal_frame(
    f: &mut ratatui::Frame,
    area: Rect,
    box_w: u16,
    box_h: u16,
    border_fg: Color,
    bg: Color,
) -> Option<Rect> {
    let x = area.x + area.width.saturating_sub(box_w) / 2;
    let y = area.y + area.height.saturating_sub(box_h) / 2;
    let modal = Rect::new(x, y, box_w.min(area.width), box_h.min(area.height));
    let mr = modal.right();
    let mb = modal.bottom();
    if modal.width < 10 || modal.height < box_h {
        return None;
    }

    let border_s = Style::default().fg(border_fg).bg(bg);
    fill_bg(f, modal, border_s);

    // Top border
    f.buffer_mut()[(modal.x, modal.y)].set_symbol("╭").set_style(border_s);
    for bx in modal.x + 1..mr - 1 {
        f.buffer_mut()[(bx, modal.y)].set_symbol("─").set_style(border_s);
    }
    f.buffer_mut()[(mr - 1, modal.y)].set_symbol("╮").set_style(border_s);

    // Bottom border
    f.buffer_mut()[(modal.x, mb - 1)].set_symbol("╰").set_style(border_s);
    for bx in modal.x + 1..mr - 1 {
        f.buffer_mut()[(bx, mb - 1)].set_symbol("─").set_style(border_s);
    }
    f.buffer_mut()[(mr - 1, mb - 1)].set_symbol("╯").set_style(border_s);

    // Side borders
    for by in modal.y + 1..mb - 1 {
        f.buffer_mut()[(modal.x, by)].set_symbol("│").set_style(border_s);
        f.buffer_mut()[(mr - 1, by)].set_symbol("│").set_style(border_s);
    }

    Some(modal)
}

/// Reusable centered confirmation dialog, built on `render_modal_frame`.
/// `title`: main question line, `subtitle`: warning/detail line,
/// `hints`: key/description pairs for the bottom row,
/// `border_fg`/`bg`: dialog colors.
pub(crate) fn render_confirm_dialog(
    f: &mut ratatui::Frame,
    area: Rect,
    title: &str,
    subtitle: &str,
    hints: &[(&str, &str)],
    border_fg: Color,
    bg: Color,
) {
    let inner_w = title.chars().count().max(subtitle.chars().count()).max(30);
    let box_w = (inner_w as u16) + 4;
    let box_h: u16 = 6;

    let Some(dialog) = render_modal_frame(f, area, box_w, box_h, border_fg, bg) else {
        return;
    };

    let text_s = Style::default().fg(C_FG).bg(bg);
    let warn_s = Style::default().fg(C_GIT_DEL).bg(bg);
    let key_s = Style::default().fg(C_FG).bg(bg).add_modifier(Modifier::BOLD);
    let dim_s = Style::default().fg(C_FG_DIM).bg(bg);

    // Content
    let cx = dialog.x + 2;
    let cw = dialog.right() - 1;
    put_str(f, cx, dialog.y + 1, cw, title, text_s);
    put_str(f, cx, dialog.y + 2, cw, subtitle, warn_s);

    let mut hx = cx;
    for (key, desc) in hints {
        hx = put_str(f, hx, dialog.y + 4, cw, key, key_s);
        hx = put_str(f, hx, dialog.y + 4, cw, desc, dim_s);
    }
}

pub(crate) fn truncate_name(name: &str, max_len: usize) -> String {
    let char_count = name.chars().count();
    if char_count > max_len {
        let skip = char_count - max_len + 3;
        let truncated: String = name.chars().skip(skip).collect();
        format!("...{truncated}")
    } else {
        name.to_string()
    }
}

pub(crate) fn render_confirm_discard(f: &mut ratatui::Frame, area: Rect, filename: &str) {
    let display_name = truncate_name(filename, 40);
    let title = format!("Discard all changes to {}?", display_name);
    render_confirm_dialog(
        f, area, &title, "This cannot be undone.",
        &[("y", " confirm  "), ("Esc", " cancel")],
        C_BTN_DISCARD_FG, C_BTN_DISCARD_BG,
    );
}

pub(crate) fn render_confirm_delete(f: &mut ratatui::Frame, area: Rect, name: &str, is_dir: bool) {
    let display_name = truncate_name(name, 40);
    let title = if is_dir {
        format!("Move directory {} to Trash?", display_name)
    } else {
        format!("Move {} to Trash?", display_name)
    };
    render_confirm_dialog(
        f, area, &title, "Can be restored from Trash.",
        &[("y", " confirm  "), ("Esc", " cancel")],
        C_BTN_DISCARD_FG, C_BTN_DISCARD_BG,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GitFileStatus;

    #[test]
    fn copied_path_keeps_the_filename_when_it_fits() {
        let path = Path::new("/projects/repository/src/日本語.rs");
        assert_eq!(abbreviate_path(path, 80), path.to_string_lossy());
        assert_eq!(abbreviate_path(path, 15), "/proj…日本語.rs");
        for width in 0..15 {
            assert!(abbreviate_path(path, width).cell_width() <= width);
        }
    }

    #[test]
    fn copy_feedback_restores_the_button_style_and_replaces_the_footer() {
        let backend = ratatui::backend::TestBackend::new(40, 8);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        let mut prior = term.draw(|frame| {
            put_str(frame, 0, 0, 40, "preview", Style::default());
            put_str(frame, 1, 2, 40, "12", Style::default()
                .add_modifier(Modifier::UNDERLINED | Modifier::REVERSED));
            put_str(frame, 30, 7, 40, "old hint", Style::default());
        }).unwrap().buffer.clone();
        let notice = FooterNotice {
            message: FooterMessage::Text("Copied a.rs:12".into()),
            expires_at: std::time::Instant::now(),
        };
        let frame = term.draw(|frame| {
            std::mem::swap(frame.buffer_mut(), &mut prior);
            render_copy_feedback(frame, Some(Rect::new(1, 2, 2, 1)), &notice);
        }).unwrap();
        let cells = frame.buffer;
        assert_eq!(cells[(0, 0)].symbol(), "p");
        assert_eq!(cells[(1, 2)].symbol(), "1");
        assert_eq!(cells[(1, 2)].modifier, Modifier::UNDERLINED);
        assert_eq!(cells[(1, 7)].symbol(), "✓");
        assert_eq!(cells[(30, 7)].symbol(), " ");
    }

    #[test]
    fn browser_list_uses_pixel_width_or_fixed_column_fallback() {
        use crossterm::terminal::WindowSize;

        for (columns, width, expected) in
            [(120, 1200, 32), (200, 2000, 32), (120, 1140, 34), (120, 0, 36)]
        {
            let window = WindowSize { rows: 30, columns, width, height: 600 };
            let panes = split_list_preview(Rect::new(0, 2, columns, 26), file_list_columns(window));

            assert!(!panes.stacked);
            assert_eq!(panes.list.width, expected);
            assert_eq!(panes.preview.x, expected + 1);
            assert_eq!(panes.preview.width, columns - expected - 1);
        }
    }

    #[test]
    fn browser_list_stacks_when_horizontal_space_runs_out() {
        for (width, list_columns) in [(89, 32), (90, 89)] {
            let panes = split_list_preview(Rect::new(0, 2, width, 26), Some(list_columns));

            assert!(panes.stacked);
            assert_eq!(panes.list, Rect::new(0, 2, width, 8));
            assert_eq!(panes.preview, Rect::new(0, 11, width, 17));
        }
    }

    fn entry(name: &str, is_dir: bool, depth: usize) -> Entry {
        Entry {
            path: name.into(),
            name: name.to_string(),
            rel_path: name.to_string(),
            is_dir,
            depth,
            expanded: false,
            item_count: None,
            diff_stat: None,
            git_status: GitFileStatus::Clean,
            git_dir_summary: None,
        }
    }

    /// Renders one list row through the real Widget path into a 1-row buffer
    /// and returns the row's symbols — the byte-identity check works on what
    /// the terminal would actually receive, not on internal spans.
    fn rendered_row(item: &ListItem<'_>, width: u16) -> String {
        let area = ratatui::layout::Rect::new(0, 0, width, 1);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        // Same path draw_list uses: List::new(items) rendered by Widget.
        ratatui::widgets::List::new(vec![item.clone()]).render(area, &mut buf);
        (0..width).map(|x| buf[(x, 0)].symbol()).collect()
    }

    #[test]
    fn wrapped_unicode_names_preserve_graphemes_and_highlights() {
        let name = "目录e\u{301}оченьдлинноеимя.txt";
        let style = Style::default().fg(C_DIR).bg(C_SEARCH_HL_BG);
        let lines = wrap_file_spans(vec![Span::raw("     "), Span::styled(name, style)], 1, 12);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|line| line.width() <= 12));
        let restored: String = lines.iter().flat_map(|line| &line.spans)
            .filter(|span| span.style == style).map(|span| span.content.as_ref()).collect();
        assert_eq!(restored, name);
        assert!(lines.iter().flat_map(|line| &line.spans).any(|span| span.content == "e\u{301}"));
        let deep = wrap_file_spans(vec![Span::raw("                    "), Span::raw("abc.txt/")], 1, 6);
        assert_eq!(deep.iter().map(|line| line.to_string()[4..].to_owned()).collect::<String>(), "abc.txt/");
    }

    #[test]
    fn diff_counts_stay_on_first_row_in_both_file_lists() {
        for width in 4..25 {
            for depth in [0, 4] {
                for stats in [(123, 431), (123, 0), (0, 431)] {
                    let mut e = entry("long_filename.txt", false, depth);
                    e.diff_stat = Some(stats);
                    for item in [
                        render_entry_item(&e, true, width, EntryView::Browser(None)),
                        render_entry_item(&e, true, width, EntryView::GitLog),
                    ] {
                        let area = Rect::new(0, 0, width as u16, item.height() as u16);
                        let mut buffer = Buffer::empty(area);
                        ratatui::widgets::List::new(vec![item]).render(area, &mut buffer);
                        let rows: Vec<String> = (0..area.height).map(|y| {
                            (0..area.width).map(|x| buffer[(x, y)].symbol()).collect()
                        }).collect();
                        let info = match stats {
                            (123, 431) => "+123 -431",
                            (123, 0) => "+123",
                            _ => "-431",
                        };
                        if width >= info.len() {
                            assert!(rows[0].ends_with(info),
                                "diff counts must be at the right of row one: width={width}, depth={depth}, rows={rows:?}");
                            let name: String = rows.iter().enumerate().map(|(i, row)| {
                                let text = if i == 0 { &row[..row.len() - info.len()] } else { row };
                                let text = text.trim_start_matches('▌').trim();
                                if i == 0 { text.strip_prefix('-').unwrap_or(text).trim_start().to_owned() } else { text.to_owned() }
                            }).collect();
                            assert_eq!(name, e.name, "wrapped filename must remain intact");
                        }
                        for token in ["+123", "-431"] {
                            let expected = if token.starts_with('+') { stats.0 > 0 } else { stats.1 > 0 };
                            assert_eq!(rows.iter().filter(|row| row.contains(token)).count(), usize::from(expected),
                                "width={width}, depth={depth}, token={token}, rows={rows:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn entry_item_span_layout_is_pinned() {
        // A changed, expanded directory row with summary + stats, selected.
        // Pinned end-to-end: any span refactor must reproduce this text.
        let mut e = entry("src", true, 1);
        e.expanded = true;
        e.git_status = GitFileStatus::Modified;
        e.git_dir_summary = Some("[2M]".to_string());
        e.diff_stat = Some((3, 1));
        let item = render_entry_item(&e, false, 40, EntryView::Browser(None));
        let text = rendered_row(&item, 40);
        // The List widget fills the remainder of the 40-cell row with
        // default cells, so compare the spans' extent via trim_end.
        assert_eq!(
            text.trim_end(),
            " M   \u{25be} src/ [2M]                   +3 -1",
            "span texts must reproduce the row layout exactly"
        );
        assert_eq!(text.chars().count(), 40, "row fills all 40 cells");
    }


    #[test]
    fn entry_item_selected_and_highlight_branch() {
        let e = entry("abc.rs", false, 0);
        // Selected → accent bar; name highlight [0,2) → hit styled span.
        let item = render_entry_item(&e, true, 30, EntryView::Browser(Some((0, 2))));
        let text = rendered_row(&item, 30);
        assert!(text.starts_with("\u{258c}  - abc.rs"), "bar + plain status + indent + name");
        // Empty before-range produces no leading span artifacts.
        let item2 = render_entry_item(&e, false, 30, EntryView::Browser(Some((1, 3))));
        let text2 = rendered_row(&item2, 30);
        assert!(text2.starts_with("   - abc.rs"), "hit falls inside the intact name");
    }

    #[test]
    fn entry_item_empty_dir_tag_and_unprobed() {
        let mut e = entry("void", true, 0);
        e.item_count = Some(0);
        let item = render_entry_item(&e, false, 20, EntryView::Browser(None));
        let text = rendered_row(&item, 20);
        assert!(text.trim_end().ends_with("empty"), "empty tag rendered right-aligned");
        assert_eq!(text.chars().count(), 20);

        e.item_count = None;
        let text = rendered_row(&render_entry_item(&e, false, 20, EntryView::Browser(None)), 20);
        assert_eq!(text.trim_end(), "   \u{25b8} void/", "unprobed dir has no tag");
    }

    #[test]
    fn entry_item_borrowed_summary_span() {
        let mut e = entry("f.rs", false, 0);
        e.git_dir_summary = Some("[1A]".to_string());
        let text = rendered_row(&render_entry_item(&e, false, 40, EntryView::Browser(None)), 40);
        assert!(text.contains(" [1A]"), "summary prefixed by one space");
    }

    #[test]
    fn breadcrumb_memo_tracks_cwd_and_width() {
        let base = std::env::temp_dir().join("noide-bc-memo");
        let a = base.join("a");
        let b = a.join("sub");

        let first = format_breadcrumbs(&b, 80);
        assert_eq!(format_breadcrumbs(&b, 80), first, "memo hit is identical");

        // cwd change replaces the memo, then re-misses and recomputes.
        let a_pair = format_breadcrumbs(&a, 80);
        assert_ne!(a_pair.1, first.1, "different leaves render differently");
        assert_eq!(format_breadcrumbs(&b, 80), first, "recomputed after cwd change");

        // Width change also invalidates; returning to the old width recomputes.
        let narrow = format_breadcrumbs(&b, 6);
        assert_ne!(narrow, first, "narrow width truncates the prefix");
        assert_eq!(format_breadcrumbs(&b, 80), first);
    }

    #[test]
    fn commit_line_truncates_title_before_dropping_metadata() {
        let row = |width, author| CommitRow {
            oid: git2::Oid::ZERO_SHA1,
            short: "aba7d5b".into(),
            subject: "Preserve search state when opening results",
            relative: "1d",
            author,
        }.line("▸ ", true, Rect::new(0, 0, width, 1), None, &mut SelectionState::default());
        let text = |line: Line<'_>| line.to_string();
        let wide = row(62, "strikebu77");
        assert_eq!(wide.width(), 62);
        assert!(text(wide).contains("aba7d5b · Preserve search"));
        let clipped = text(row(54, "strikebu77"));
        assert!(clipped.contains('…') && clipped.ends_with("1d ago · strikebu77"));
        let compact = text(row(34, "strikebu77"));
        assert!(compact.contains('…') && compact.ends_with("1d ago"));
        let narrow = text(row(25, "strikebu77"));
        assert!(narrow.ends_with('…') && !narrow.contains("ago"));
        assert!(text(row(72, "")).ends_with("1d ago"));
    }
}
