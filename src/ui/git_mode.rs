use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::ListItem,
    Frame,
};

use crate::git_mode::{GitRow, WorkingNode};
use crate::ui::helpers::{
    button_style, commit_hash_style, fill_bg, format_breadcrumbs, put_str, render_centered,
    render_hline, CommitRow,
};
use crate::{
    App, PressedButton, C_ACCENT, C_ACCENT_DARK, C_FG, C_FG_DIM, C_FG_MUTED, C_GIT_ADD,
    C_GIT_DEL, C_GIT_MOD, C_HEADER_DIM, C_HEADER_FG, SPINNER,
};

/// Wrapped message rows shown in the collapsed state. Anything longer gets
/// hidden behind the [ Show more ] toggle so the diff stays legible.
const COLLAPSED_MSG_ROWS: usize = 3;

pub(crate) struct CommitMessageLayout {
    oid: git2::Oid,
    width: u16,
    height: u16,
    total_rows: usize,
    lines: Vec<String>,
}

impl CommitMessageLayout {
    fn new(commit: &crate::git::Commit, pane: Rect) -> Self {
        let subject = commit.subject.trim_end().split('\n');
        let body = commit.body.trim_end();
        let body = (!body.is_empty()).then(|| std::iter::once("").chain(body.split('\n')));
        let (total_rows, lines) = wrap_message(
            subject.chain(body.into_iter().flatten()),
            pane.width.saturating_sub(2) as usize,
            pane.height.saturating_sub(1) as usize,
        );
        Self { oid: commit.oid, width: pane.width, height: pane.height, total_rows, lines }
    }

    fn collapsible(&self) -> bool {
        self.total_rows > COLLAPSED_MSG_ROWS
    }

    fn message_rows(&self, expanded: bool) -> usize {
        if expanded { self.total_rows } else { self.total_rows.min(COLLAPSED_MSG_ROWS) }
    }
}

/// Full-screen git mode: commit list on top, diff preview below at every width.
/// Replaces the normal header/list/preview the way the search overlay does.
pub(crate) fn draw_git_mode(f: &mut Frame, area: Rect, app: &mut App) {
    fill_bg(f, area, Style::default().fg(C_FG));

    let [header, content, footer] = super::screen_rows(area);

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
    let (reserved, message_toggle) = if let Some(ci) = app.git_mode.header_commit_index()
        && let Some(commit) = app.git_mode.commits.get(ci)
    {
        let expanded = app.git_mode.is_header_expanded(ci);
        let cache = &mut app.git_mode.message_layout;
        if cache.as_ref().is_some_and(|layout| {
            layout.oid != commit.oid || layout.width != preview_full.width
                || layout.height != preview_full.height
        }) {
            *cache = None;
        }
        let layout = cache.get_or_insert_with(|| CommitMessageLayout::new(commit, preview_full));
        let collapsible = layout.collapsible();
        let rows = 1 + layout.message_rows(expanded) + usize::from(collapsible);
        (rows.min(preview_full.height as usize) as u16, collapsible.then_some(expanded))
    } else {
        (0, None)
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

    draw_footer(f, footer, app, message_toggle);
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
    let (Some(c), Some(layout)) = (app.git_mode.commits.get(ci), &app.git_mode.message_layout) else {
        return;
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
    let hash_area = Rect::new(x, y0, r.saturating_sub(x), 1);
    let hash_style = commit_hash_style(&mut app.sel, hash_area, c.oid, &c.short, bold);
    x = put_str(f, x, y0, r, &c.short, hash_style);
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
    let expanded = app.git_mode.is_header_expanded(ci);
    let visible = layout.message_rows(expanded);
    for (i, line) in layout.lines.iter().take(visible).enumerate() {
        let y = area.y + 1 + i as u16;
        let _ = put_str(f, area.x + 1, y, r, line, bold);
    }

    if !layout.collapsible() || visible >= area.height.saturating_sub(1) as usize {
        return;
    }
    let button_y = area.y + 1 + visible as u16;
    let label = if expanded {
        " \u{25b4} Show less ".to_string()
    } else {
        let hidden = layout.total_rows - COLLAPSED_MSG_ROWS;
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

/// Count the wrapped lines for the expand button, saving only the lines that can fit.
fn wrap_message<'a>(
    paragraphs: impl IntoIterator<Item = &'a str>, width: usize, max_rows: usize,
) -> (usize, Vec<String>) {
    if width == 0 {
        return (0, Vec::new());
    }
    let mut total_rows = 0;
    let mut lines = Vec::new();
    let mut push = |line: &mut String| {
        total_rows += 1;
        if lines.len() < max_rows {
            lines.push(std::mem::take(line));
        } else {
            line.clear();
        }
    };
    let mut current = String::new();
    for paragraph in paragraphs {
        if paragraph.is_empty() {
            push(&mut current);
            continue;
        }
        let mut col = 0usize;
        for word in paragraph.split_whitespace() {
            let wl = word.chars().count();
            if wl > width {
                if !current.is_empty() {
                    push(&mut current);
                    col = 0;
                }
                for ch in word.chars() {
                    if col >= width {
                        push(&mut current);
                        col = 0;
                    }
                    current.push(ch);
                    col += 1;
                }
                continue;
            }
            let sep = if col == 0 { 0 } else { 1 };
            if col + sep + wl > width {
                push(&mut current);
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
            push(&mut current);
        }
    }
    (total_rows, lines)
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
    let status = if app.git_mode.loading() {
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

fn draw_footer(f: &mut Frame, footer: Rect, app: &App, message_toggle: Option<bool>) {
    let mut hints: Vec<(&str, &str)> = Vec::new();
    if !app.git_mode.rows.is_empty() {
        hints.push(("\u{2191}\u{2193}", "navigate"));
    }
    hints.push(("F", "search"));
    match app.git_mode.current_row() {
        Some(GitRow::Working { staged }) => {
            let expanded = app.git_mode.working_node(*staged).map_or(false, |w| w.expanded);
            hints.push(("\u{2192}", if expanded { "collapse" } else { "expand" }));
        }
        Some(GitRow::Commit { ci }) => {
            let expanded = app.git_mode.commit_view(*ci).is_some_and(|v| v.expanded);
            hints.push(("\u{2192}", if expanded { "collapse" } else { "expand" }));
        }
        Some(GitRow::WorkingFile { entry, .. }) | Some(GitRow::File { entry, .. }) => {
            if entry.is_dir {
                hints.push(("\u{2192}", if entry.expanded { "collapse" } else { "expand" }));
            } else {
                hints.push(("Shift+\u{2191}\u{2193}", "scroll"));
                if !app.preview.diff.hunk_starts.is_empty() {
                    hints.push(("n/N", "next/prev hunk"));
                }
            }
            hints.push(("\u{2190}", "parent"));
        }
        None => {}
    }
    // Offer the message toggle only when the current commit's message is
    // long enough to collapse — otherwise `m` is a dead key and the hint
    // just adds noise.
    if let Some(expanded) = message_toggle {
        hints.push(("m", if expanded { "collapse msg" } else { "show full msg" }));
    }
    if app.sel.selection.is_some() {
        hints.push(("Ctrl+C", "copy"));
    }
    hints.push(("b", "branch"));
    hints.push(("f", "auto-fetch"));
    hints.push(("Shift+G", "exit"));
    hints.push(("q", "quit"));

    super::helpers::render_footer(f, footer, hints, app.footer_notice.as_ref());
}

fn draw_commit_list(f: &mut Frame, area: Rect, app: &mut App) {
    fill_bg(f, area, Style::default().fg(C_FG));

    // Render rows as long as there are any — the working node can populate the
    // list before the commit log finishes streaming in.
    if app.git_mode.rows.is_empty() {
        let msg = if app.git_mode.loading() {
            "Loading commit log\u{2026}"
        } else if app.git_status_loading || app.git_status_spawn {
            "Loading working changes\u{2026}"
        } else {
            "(no commits)"
        };
        render_centered(f, area, msg);
        return;
    }

    let list_w = area.width as usize;
    let height = area.height as usize;
    let selected_idx = app.git_mode.state.selected();

    // Build only the rows that fit on screen — a 500-commit log takes
    // several allocations per row, and rebuilding them all on
    // every frame (spinner ticks, highlight slices) was pure waste. The offset
    // is computed here (variable row heights, clamped scroll padding) and written back
    // into `state` so the mouse handlers' `row_at_line`/`state.offset()`
    // mapping still lines up — same pattern as the main file list.
    if app.git_mode.wheel_selection != selected_idx {
        app.git_mode.wheel_selection = None;
    }
    let offset = app.git_mode.list_scroll_offset();
    *app.git_mode.state.offset_mut() = offset;

    let mut items: Vec<ListItem> = Vec::new();
    let mut used = 0usize;
    for i in offset..app.git_mode.rows.len() {
        if used >= height {
            break;
        }
        let is_sel = Some(i) == selected_idx;
        let item = match &app.git_mode.rows[i] {
            GitRow::Working { staged } => {
                render_working_row(app.git_mode.working_node(*staged), *staged, is_sel)
            }
            GitRow::Commit { ci } => {
                let c = &app.git_mode.commits[*ci];
                let expanded = app.git_mode.commit_view(*ci).is_some_and(|v| v.expanded);
                let row = CommitRow {
                    oid: c.oid,
                    short: c.short.clone(),
                    subject: &c.subject,
                    relative: &c.relative,
                    author: &c.author,
                };
                let row_area = Rect::new(area.x, area.y + used as u16, area.width, 1);
                ListItem::new(row.line(
                    if expanded { "▾ " } else { "▸ " }, is_sel, row_area, None, &mut app.sel,
                ))
            }
            GitRow::WorkingFile { entry, .. } | GitRow::File { entry, .. } => {
                super::helpers::render_entry_item(entry, is_sel, list_w, super::helpers::EntryView::GitLog)
            }
        };
        used += item.height();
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
