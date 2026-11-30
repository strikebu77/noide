use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::ListItem,
    Frame,
};

use crate::git_mode::{GitRow, WorkingNode};
use crate::ui::helpers::{
    button_style, fill_bg, format_breadcrumbs, put_str, render_centered, render_hline,
};
use crate::{
    App, PressedButton, C_ACCENT, C_ACCENT_DARK, C_DIR, C_FG, C_FG_DIM, C_FG_MUTED, C_GIT_ADD,
    C_GIT_DEL, C_GIT_MOD, C_HEADER_DIM, C_HEADER_FG, GitFileStatus, SPINNER,
};

/// Wrapped message rows shown in the collapsed state. Anything longer gets
/// hidden behind the [ Show more ] toggle so the diff stays legible.
const COLLAPSED_MSG_ROWS: usize = 3;

/// Full-screen git mode: commit list on top, diff preview below at every width.
/// Replaces the normal header/list/preview the way the search overlay does.
pub(crate) fn draw_git_mode(f: &mut Frame, area: Rect, app: &mut App) {
    fill_bg(f, area, Style::default().fg(C_FG));

    // Match main screen layout: header(2) + content(min) + footer(2).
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

    let panes = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length((content.height / 2).min(8)),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(content);
    let list_area = panes[0];
    let preview_full = panes[2];

    // Reserve the top of the preview pane for the inner header when a
    // commit is in focus. The reservation shrinks the rect passed to
    // `draw_preview` so scroll math stays correct — `app.preview.height`
    // reflects just the diff area. Height depends on how many rows the
    // wrapped commit message needs; long messages collapse behind a
    // clickable toggle so the diff is never crushed.
    app.git_mode.header_button_rect = None;
    let reserved = match current_commit(app) {
        Some(c) => {
            let ci = app.git_mode.header_commit_index().unwrap();
            let expanded = app.git_mode.is_header_expanded(ci);
            commit_header_height(c, preview_full.width, expanded)
                .min(preview_full.height)
        }
        None => 0,
    };
    let header_area = Rect { height: reserved, ..preview_full };
    let preview_rect = Rect {
        y: preview_full.y + reserved,
        height: preview_full.height.saturating_sub(reserved),
        ..preview_full
    };

    app.preview.rect = preview_rect;
    app.git_mode.list_rect = list_area;
    app.preview.height = preview_rect.height as usize;

    draw_commit_list(f, list_area, app);
    render_hline(f, panes[1]);
    if reserved > 0 {
        draw_commit_inner_header(f, header_area, app);
    }
    crate::ui::preview::draw_preview(f, preview_rect, app);

    draw_footer(f, footer, app);
}

/// Resolve the commit whose details the inner header should show — the
/// selected row when it's a commit, or the parent commit when it's a file.
fn current_commit(app: &App) -> Option<&crate::git::Commit> {
    let row = app.git_mode.current_row()?;
    let ci = match row {
        GitRow::Commit { ci } | GitRow::File { ci, .. } => *ci,
        // Working nodes have no commit identity, so they get no inner header
        // (the list row already carries the summary); the diff fills the pane.
        GitRow::Working { .. } | GitRow::WorkingFile { .. } => return None,
    };
    app.git_mode.commits.get(ci)
}

/// How many rows the inner header needs for this commit at the given pane
/// width — one identity row + wrapped message rows, plus one button row
/// when the message is long enough to collapse.
///
/// When the wrapped message is at most `COLLAPSED_MSG_ROWS` rows long the
/// header is static: identity + all rows. Otherwise a [ Show more / less ]
/// button row is added, and the message block is clamped to
/// `COLLAPSED_MSG_ROWS` unless `expanded` is true.
fn commit_header_height(c: &crate::git::Commit, pane_width: u16, expanded: bool) -> u16 {
    let wrap_w = wrap_width(pane_width);
    if wrap_w == 0 {
        return 1;
    }
    let msg = commit_header_message(c);
    let msg_rows = wrap_text(&msg, wrap_w).len().max(1);
    if msg_rows <= COLLAPSED_MSG_ROWS {
        return 1 + msg_rows as u16;
    }
    let visible = if expanded { msg_rows } else { COLLAPSED_MSG_ROWS };
    1 + visible as u16 + 1 // identity + visible rows + button row
}

fn wrap_width(pane_width: u16) -> usize {
    // 1-col left pad + 1-col right pad mirrors the footer's breathing room.
    (pane_width as usize).saturating_sub(2)
}

fn commit_header_message(c: &crate::git::Commit) -> String {
    let subject = c.subject.trim_end().to_owned();
    let body = c.body.trim_end();
    if body.is_empty() {
        subject
    } else {
        // Git convention: subject, blank line, then body.
        format!("{subject}\n\n{body}")
    }
}

/// Render the inner header strip: identity row + wrapped commit message,
/// plus a clickable expand/collapse button when the message is too long to
/// fit in the collapsed window. Mirrors the diff footer's visual
/// vocabulary: white + dim on `C_ACCENT_DARK`. Writes
/// `app.git_mode.header_button_rect` when the button renders so mouse
/// clicks can hit-test.
fn draw_commit_inner_header(f: &mut Frame, area: Rect, app: &mut App) {
    if area.height == 0 {
        return;
    }
    let Some(ci) = app.git_mode.header_commit_index() else {
        return;
    };
    let c = match app.git_mode.commits.get(ci) {
        Some(c) => c.clone(),
        None => return,
    };

    let bg = C_ACCENT_DARK;
    let base = Style::default().fg(C_HEADER_FG).bg(bg);
    let dim = Style::default().fg(C_HEADER_DIM).bg(bg);
    let bold = Style::default()
        .fg(C_HEADER_FG)
        .bg(bg)
        .add_modifier(Modifier::BOLD);

    fill_bg(f, area, base);

    // Row 0: hash · relative · author <email>
    let y0 = area.y;
    let r = area.right();
    let mut x = area.x + 1;
    x = put_str(f, x, y0, r, &c.short, bold);
    x = put_str(f, x, y0, r, " \u{00b7} ", dim);
    x = put_str(f, x, y0, r, &c.relative, dim);
    x = put_str(f, x, y0, r, " \u{00b7} ", dim);
    x = put_str(f, x, y0, r, &c.author, base);
    if !c.email.is_empty() {
        x = put_str(f, x, y0, r, " <", dim);
        x = put_str(f, x, y0, r, &c.email.replace('\n', " "), dim);
        let _ = put_str(f, x, y0, r, ">", dim);
    }

    // Rows 1..: wrapped commit message. When long, collapsed to
    // COLLAPSED_MSG_ROWS with a [ Show more ] toggle; expanded state shows
    // everything followed by [ Show less ].
    let wrap_w = wrap_width(area.width);
    if area.height < 2 || wrap_w == 0 {
        return;
    }
    let msg_lines = wrap_text(&commit_header_message(&c), wrap_w);
    let total = msg_lines.len();
    let collapsible = total > COLLAPSED_MSG_ROWS;
    let expanded = app.git_mode.is_header_expanded(ci);
    let visible = if !collapsible || expanded {
        total
    } else {
        COLLAPSED_MSG_ROWS
    };

    for (i, line) in msg_lines.iter().take(visible).enumerate() {
        let y = area.y + 1 + i as u16;
        if y >= area.y + area.height {
            break;
        }
        let _ = put_str(f, area.x + 1, y, r, line, bold);
    }

    if !collapsible {
        return;
    }
    let button_y = area.y + 1 + visible as u16;
    if button_y >= area.y + area.height {
        return;
    }
    let label = if expanded {
        " \u{25b4} Show less ".to_string()
    } else {
        let hidden = total - COLLAPSED_MSG_ROWS;
        format!(" \u{25be} Show {hidden} more lines ")
    };
    let pressed = app.sel.pressed_button == Some(PressedButton::HeaderExpand);
    // Button sits against the lighter `C_ACCENT_DARK` header background so
    // pressed-state inversion makes it pop the same way hunk buttons do.
    let btn = button_style(C_ACCENT, C_ACCENT_DARK, pressed);
    let bx = area.x + 1;
    let end_x = put_str(f, bx, button_y, area.right(), &label, btn);
    let bw = end_x.saturating_sub(bx);
    if bw > 0 {
        app.git_mode.header_button_rect = Some(Rect::new(bx, button_y, bw, 1));
    }
}

/// Word-wrap `text` into lines of at most `width` columns. Honours explicit
/// `\n` breaks. A single word longer than `width` is char-wrapped so it
/// still fits.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut col = 0usize;
        for word in paragraph.split_whitespace() {
            let wl = word.chars().count();
            if wl > width {
                if !current.is_empty() {
                    lines.push(std::mem::take(&mut current));
                    col = 0;
                }
                for ch in word.chars() {
                    if col >= width {
                        lines.push(std::mem::take(&mut current));
                        col = 0;
                    }
                    current.push(ch);
                    col += 1;
                }
                continue;
            }
            let sep = if col == 0 { 0 } else { 1 };
            if col + sep + wl > width {
                lines.push(std::mem::take(&mut current));
                col = 0;
            }
            if col > 0 {
                current.push(' ');
                col += 1;
            }
            current.push_str(word);
            col += wl;
        }
        if !current.is_empty() {
            lines.push(current);
        }
    }
    lines
}


fn draw_header(f: &mut Frame, header: Rect, app: &mut App) {
    let y = header.y;
    let right = header.right();
    render_hline(f, Rect { y: header.y + 1, height: 1, ..header });

    let label = "  \u{2638} Git log";
    let label_style = Style::default().fg(C_ACCENT).add_modifier(Modifier::BOLD);
    let mut x = put_str(f, header.x, y, right, label, label_style);
    x = put_str(f, x, y, right, "  ", Style::default().fg(C_FG));

    let git_left = crate::ui::header::draw_git_right(f, header, app);
    let status = if app.git_mode.loading {
        let ch = SPINNER[app.sync.spinner_frame % SPINNER.len()];
        format!(" {ch} loading log ")
    } else if app.git_mode.commits.is_empty() {
        String::new()
    } else {
        format!(" {} commits ", app.git_mode.commits.len())
    };
    let status_left = if !status.is_empty() {
        let w = status.chars().count() as u16;
        let sx = git_left.saturating_sub(w);
        put_str(f, sx, y, git_left, &status, Style::default().fg(C_FG_DIM));
        sx
    } else {
        git_left
    };

    let breadcrumb_max = status_left.saturating_sub(x + 1) as usize;
    let (bc_prefix, bc_active) = format_breadcrumbs(&app.cwd, breadcrumb_max);
    let bc_x = put_str(f, x, y, status_left, &bc_prefix, Style::default().fg(C_FG_DIM));
    put_str(
        f, bc_x, y, status_left, &bc_active,
        Style::default().fg(C_FG).add_modifier(Modifier::BOLD),
    );
}

fn draw_footer(f: &mut Frame, footer: Rect, app: &App) {
    render_hline(f, Rect { height: 1, ..footer });
    let y = footer.y + 1;
    let right = footer.right();

    let key_s = Style::default().fg(C_FG);
    let desc_s = Style::default().fg(C_FG_DIM);

    let mut hints: Vec<(&str, &str)> = Vec::new();
    if !app.git_mode.rows.is_empty() {
        hints.push(("\u{2191}\u{2193}", " navigate"));
    }
    match app.git_mode.current_row() {
        Some(GitRow::Working { staged }) => {
            let expanded = app.git_mode.working_node(*staged).map_or(false, |w| w.expanded);
            hints.push(("\u{2192}", if expanded { " collapse" } else { " expand" }));
        }
        Some(GitRow::Commit { ci }) => {
            let expanded = app.git_mode.expanded.get(*ci).copied().unwrap_or(false);
            hints.push(("\u{2192}", if expanded { " collapse" } else { " expand" }));
        }
        Some(GitRow::WorkingFile { entry, .. }) | Some(GitRow::File { entry, .. }) => {
            if entry.is_dir {
                hints.push(("\u{2192}", if entry.expanded { " collapse" } else { " expand" }));
            } else {
                hints.push(("Shift+\u{2191}\u{2193}", " scroll"));
                if !app.preview.diff.hunk_starts.is_empty() {
                    hints.push(("n/N", " next/prev hunk"));
                }
            }
            hints.push(("\u{2190}", " parent"));
        }
        None => {}
    }
    // Offer the message toggle only when the current commit's message is
    // long enough to collapse — otherwise `m` is a dead key and the hint
    // just adds noise.
    if let Some(ci) = app.git_mode.header_commit_index() {
        if let Some(c) = app.git_mode.commits.get(ci) {
            let wrap_w = wrap_width(app.preview.rect.width);
            if wrap_w > 0 {
                let rows = wrap_text(&commit_header_message(c), wrap_w).len();
                if rows > COLLAPSED_MSG_ROWS {
                    let expanded = app.git_mode.is_header_expanded(ci);
                    hints.push(("m", if expanded { " collapse msg" } else { " show full msg" }));
                }
            }
        }
    }
    hints.push(("b", " branch"));
    hints.push(("f", " auto-fetch"));
    hints.push(("Shift+G", " exit"));
    hints.push(("q", " quit"));

    let mut x = footer.x + 1;
    for (i, (k, d)) in hints.iter().enumerate() {
        if i > 0 {
            x += 2;
        }
        x = put_str(f, x, y, right, k, key_s);
        x = put_str(f, x, y, right, d, desc_s);
    }
}

fn draw_commit_list(f: &mut Frame, area: Rect, app: &mut App) {
    fill_bg(f, area, Style::default().fg(C_FG));

    // Render rows as long as there are any — the working node can populate the
    // list before the commit log finishes streaming in.
    if app.git_mode.rows.is_empty() {
        let msg = if app.git_mode.loading {
            "Loading commit log\u{2026}"
        } else {
            "(no commits)"
        };
        render_centered(f, area, msg);
        return;
    }

    let list_w = area.width as usize;
    let height = area.height as usize;
    let selected_idx = app.git_mode.state.selected();

    // Build only the rows that fit on screen — a 500-commit log is ~500
    // two-line items, each several allocations, and rebuilding them all on
    // every frame (spinner ticks, highlight slices) was pure waste. The offset
    // is computed here (variable row heights, clamped scroll padding) and written back
    // into `state` so the mouse handlers' `row_at_line`/`state.offset()`
    // mapping still lines up — same pattern as the main file list.
    if app.git_mode.wheel_selection != selected_idx {
        app.git_mode.wheel_selection = None;
    }
    let offset = app.git_mode.list_scroll_offset(height);
    *app.git_mode.state.offset_mut() = offset;

    let mut items: Vec<ListItem> = Vec::new();
    let mut used = 0usize;
    for i in offset..app.git_mode.rows.len() {
        if used >= height {
            break;
        }
        used += app.git_mode.row_height(i) as usize;
        let is_sel = Some(i) == selected_idx;
        let item = match &app.git_mode.rows[i] {
            GitRow::Working { staged } => {
                render_working_row(app.git_mode.working_node(*staged), *staged, is_sel)
            }
            GitRow::WorkingFile { entry, .. } => render_file_row(entry, is_sel, list_w),
            GitRow::Commit { ci } => {
                let c = &app.git_mode.commits[*ci];
                let expanded = app.git_mode.expanded.get(*ci).copied().unwrap_or(false);
                render_commit_row(c, expanded, is_sel)
            }
            GitRow::File { entry, .. } => {
                render_file_row(entry, is_sel, list_w)
            }
        };
        items.push(item);
    }

    // Items are pre-windowed; render from the top of `area` (the trailing item
    // may only partially fit — ratatui truncates it at the bottom edge).
    super::helpers::render_clipped_list(f, area, items);
}

/// A staged/unstaged pseudo-commit header — same two-line block shape as a
/// commit row, but marked with a coloured ● (green = staged, yellow =
/// unstaged) and a `N files · +X −Y` summary instead of hash/author, so it
/// reads as the current working state rather than recorded history.
fn render_working_row(node: Option<&WorkingNode>, staged: bool, is_sel: bool) -> ListItem<'static> {
    let bold = if is_sel { Modifier::BOLD } else { Modifier::empty() };
    let bar_style = Style::default().fg(if is_sel { C_ACCENT } else { C_FG });
    let bar_char = if is_sel { "\u{258c}" } else { " " };
    let expanded = node.map_or(false, |w| w.expanded);
    let tri = if expanded { "\u{25be} " } else { "\u{25b8} " };
    let (dot_color, label) = if staged {
        (C_GIT_ADD, "Staged changes")
    } else {
        (C_GIT_MOD, "Unstaged changes")
    };

    // Line 1: the coloured marker + label, distinct from a commit's subject.
    let line1 = Line::from(vec![
        Span::styled(bar_char.to_string(), bar_style),
        Span::styled(tri.to_string(), Style::default().fg(C_FG_DIM)),
        Span::styled(
            "\u{25cf} ".to_string(),
            Style::default().fg(dot_color).add_modifier(bold),
        ),
        Span::styled(
            label.to_string(),
            Style::default().fg(C_FG).add_modifier(bold),
        ),
    ]);

    // Line 2: file count + total +added / −removed, aligned under the label.
    let sep = Style::default().fg(C_FG_DIM);
    let meta = Style::default().fg(C_FG_MUTED);
    let n = node.map_or(0, |w| w.files.len());
    let added = node.map_or(0, |w| w.added);
    let removed = node.map_or(0, |w| w.removed);
    let mut spans2 = vec![
        Span::styled(bar_char.to_string(), bar_style),
        Span::styled("  ".to_string(), Style::default().fg(C_FG)),
        Span::styled(
            format!("{n} file{}", if n == 1 { "" } else { "s" }),
            meta,
        ),
    ];
    if added > 0 {
        spans2.push(Span::styled(" \u{00b7} ".to_string(), sep));
        spans2.push(Span::styled(format!("+{added}"), Style::default().fg(C_GIT_ADD)));
    }
    if removed > 0 {
        spans2.push(Span::styled(
            if added > 0 { " " } else { " \u{00b7} " }.to_string(),
            sep,
        ));
        spans2.push(Span::styled(format!("\u{2212}{removed}"), Style::default().fg(C_GIT_DEL)));
    }

    ListItem::new(vec![line1, Line::from(spans2)])
}

fn render_commit_row(
    c: &crate::git::Commit,
    expanded: bool,
    is_sel: bool,
) -> ListItem<'static> {
    let bold = if is_sel { Modifier::BOLD } else { Modifier::empty() };

    let bar_style = Style::default().fg(if is_sel { C_ACCENT } else { C_FG });
    let bar_char = if is_sel { "\u{258c}" } else { " " };
    let tri = if expanded { "\u{25be} " } else { "\u{25b8} " };

    // Two-line layout, split by meaning so each commit reads as a block:
    //   line 1 — the subject (what changed), prominent
    //   line 2 — hash · relative · author (which/when/who), muted
    // Author/email and the full message still live in the preview-pane
    // inner header; the list keeps just enough to scan and identify.
    let line1 = Line::from(vec![
        Span::styled(bar_char.to_string(), bar_style),
        Span::styled(tri.to_string(), Style::default().fg(C_FG_DIM)),
        Span::styled(
            super::helpers::safe_text(&c.subject).into_owned(),
            Style::default().fg(C_FG).add_modifier(bold),
        ),
    ]);

    // Indent past the bar + triangle so the metadata aligns under the subject.
    // The bar repeats so the selected commit's two lines stay visually joined.
    let sep = Style::default().fg(C_FG_DIM);
    let meta = Style::default().fg(C_FG_MUTED);
    let mut spans2 = vec![
        Span::styled(bar_char.to_string(), bar_style),
        Span::styled("  ".to_string(), Style::default().fg(C_FG)),
        Span::styled(c.short.clone(), Style::default().fg(C_ACCENT)),
        Span::styled(" \u{00b7} ".to_string(), sep),
        Span::styled(c.relative.clone(), meta),
    ];
    if !c.author.is_empty() {
        spans2.push(Span::styled(" \u{00b7} ".to_string(), sep));
        spans2.push(Span::styled(super::helpers::safe_text(&c.author).into_owned(), meta));
    }

    ListItem::new(vec![line1, Line::from(spans2)])
}

pub(crate) fn render_file_row(
    e: &crate::tree::Entry,
    is_sel: bool,
    list_w: usize,
) -> ListItem<'static> {
    let bold = if is_sel { Modifier::BOLD } else { Modifier::empty() };
    let suffix = if e.is_dir { "/" } else { "" };

    let name_color = match e.git_status {
        GitFileStatus::Deleted => C_GIT_DEL,
        _ if e.is_dir => C_DIR,
        _ => C_FG,
    };
    let strike = if e.git_status == GitFileStatus::Deleted {
        Modifier::CROSSED_OUT
    } else {
        Modifier::empty()
    };
    let name_style = Style::default().fg(name_color).add_modifier(bold | strike);

    let mut spans: Vec<Span<'static>> = Vec::new();

    if is_sel {
        spans.push(Span::styled("\u{258c}", Style::default().fg(C_ACCENT)));
    } else {
        spans.push(Span::styled(" ", Style::default().fg(C_FG)));
    }

    // Git status char
    let sc = e.git_status.char();
    if let Some(color) = e.git_status.color() {
        spans.push(Span::styled(
            format!("{sc} "),
            Style::default().fg(color).add_modifier(e.git_status.modifier()),
        ));
    } else {
        spans.push(Span::styled("  ", Style::default().fg(C_FG)));
    }

    // Indent + tree glyph. depth starts at 1 under a commit — render as if
    // it were an ordinary subtree entry at that depth.
    let indent = "  ".repeat(e.depth);
    let tri = if e.is_dir {
        if e.expanded { "\u{25be} " } else { "\u{25b8} " }
    } else {
        "- "
    };
    spans.push(Span::styled(
        format!("{indent}{tri}"),
        Style::default().fg(C_FG_DIM),
    ));

    let name_str = format!("{}{suffix}", e.name);
    spans.push(Span::styled(super::helpers::safe_text(&name_str).into_owned(), name_style));

    // Right-aligned diff stats
    let right_info = if let Some((added, removed)) = e.diff_stat {
        let mut parts = Vec::new();
        if added > 0 {
            parts.push(format!("+{added}"));
        }
        if removed > 0 {
            parts.push(format!("-{removed}"));
        }
        parts.join(" ")
    } else {
        String::new()
    };
    let name_end = spans.len();
    let mut atomic_start = usize::MAX;
    if !right_info.is_empty() {
        let used = spans.iter().map(Span::width).sum::<usize>() + 1 + right_info.len();
        let pad = if list_w > used { list_w - used } else { 1 };
        spans.push(Span::styled(" ".repeat(pad), Style::default().fg(C_FG)));
        atomic_start = spans.len();
        let parts: Vec<&str> = right_info.split(' ').collect();
        for (i, p) in parts.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" ", Style::default().fg(C_FG)));
            }
            let color = if p.starts_with('+') { C_GIT_ADD } else { C_GIT_DEL };
            spans.push(Span::styled(
                p.to_string(),
                Style::default().fg(color).add_modifier(bold),
            ));
        }
    }
    ListItem::new(super::helpers::wrap_file_spans_with_right_info(spans, 3, list_w, name_end, atomic_start))
}
