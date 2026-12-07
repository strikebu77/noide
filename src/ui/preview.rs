use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;

use ratatui::{
    buffer::Cell,
    layout::Rect,
    style::{Color, Modifier, Style},
    Frame,
};


use crate::git::DiffLineKind;
use crate::git::diff::{DiffLineSources, DiffViewLine};
use crate::git_mode::{GitRow, RowIdentity};
use crate::ui::helpers::{
    abbreviate_path, button_style, copy_button_style, diff_stat_spans, fill_bg, put_str,
    render_centered, render_line_wrapped, render_stream_row,
};
use crate::{
    App, CopyRequest, GitFileStatus, HunkButtonRect, PressedButton, SelectionState,
    C_ACCENT, C_ACCENT_DARK, C_BTN_DISCARD_BG, C_BTN_DISCARD_FG,
    C_BTN_STAGE_BG, C_BTN_STAGE_FG, C_DIFF_ADD_BG, C_DIFF_ADD_EMPH_BG,
    C_DIFF_DEL_BG, C_DIFF_DEL_EMPH_BG, C_FG, C_FG_MUTED, C_GIT_ADD, C_GIT_DEL,
    C_HEADER_DIM, C_HEADER_FG, C_SEARCH_HL_BG,
};

/// Search-hit ranges for the rows actually on screen, borrowed straight out
/// of `app.search`. The old per-frame `line_hit_map` built a
/// `HashMap<usize, Vec<(usize, usize)>>` and cloned every hit's range Vec on
/// every frame; the diff/file renderers only ever look up linenos that are
/// visible, so instead the path's hits are walked exactly once per frame and
/// filtered to `linenos` — the visible 1-based line numbers, any order and
/// any dupes (deduplicated internally). Result is sorted by line number;
/// look up a row's ranges with [`hit_ranges`].
fn visible_hit_map<'a>(
    search: &'a crate::search::SearchState,
    rel: &'a str,
    linenos: &[usize],
) -> Vec<(usize, &'a [(usize, usize)])> {
    let mut wanted = linenos.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    search
        .line_hits(rel)
        .filter(|(n, _)| wanted.binary_search(n).is_ok())
        .collect()
}

/// Ranges for 1-based `line_no` from [`visible_hit_map`] output — empty when
/// the line has no hits or wasn't in the visible window.
fn hit_ranges<'a>(
    map: &'a [(usize, &'a [(usize, usize)])],
    line_no: usize,
) -> &'a [(usize, usize)] {
    map.iter()
        .find(|(n, _)| *n == line_no)
        .map_or(&[], |(_, r)| *r)
}

/// Wrap a `(char, Style)` iterator so bytes inside any of `hit_ranges` get
/// the shared search-highlight bg overlaid on the existing style. Ranges are
/// expected to be sorted by start offset and non-overlapping.
fn overlay_search_hit<'a, I: Iterator<Item = (char, Style)> + 'a>(
    chars: I,
    hit_ranges: &'a [(usize, usize)],
    start_byte: usize,
) -> impl Iterator<Item = (char, Style)> + 'a {
    let mut b = start_byte;
    let mut i = 0usize;
    chars.map(move |(ch, style)| {
        // Advance past ranges that end before this byte.
        while i < hit_ranges.len() && b >= hit_ranges[i].1 {
            i += 1;
        }
        let in_match = i < hit_ranges.len()
            && b >= hit_ranges[i].0
            && b < hit_ranges[i].1;
        b += ch.len_utf8();
        let style = if in_match {
            style.bg(C_SEARCH_HL_BG).add_modifier(Modifier::BOLD)
        } else {
            style
        };
        (ch, style)
    })
}

/// A tab-free ASCII prefix occupies one cell per byte. Jump straight to the
/// first visible character so deep scrolls don't style the offscreen prefix.
fn wrapped_ascii_start(
    text: &str,
    width: u16,
    skip: usize,
    ascii_without_tabs: bool,
) -> (usize, usize) {
    let offset = skip.saturating_mul(usize::from(width));
    let bytes = text.as_bytes();
    if offset == 0 || offset >= bytes.len() {
        return (0, skip);
    }
    if ascii_without_tabs {
        return (offset, 0);
    }
    // A tab just past the prefix still takes its width from the last
    // column of the preceding row, so let the normal wrapper handle it.
    let prefix = &bytes[..offset];
    if bytes[offset] != b'\t' && prefix.is_ascii() && memchr::memchr(b'\t', prefix).is_none() {
        return (offset, 0);
    }
    (0, skip)
}

/// Resolves a char index into the syntax style at that index by walking the
/// line's highlight spans in order — the lazy stand-in for the per-row
/// `Vec<(char, Style)>` the diff renderer used to materialize on every frame
/// (~36 bytes per char, ~180KB of transient churn across a full pane of diff
/// rows). `get` takes non-decreasing indices (callers enumerate chars left to
/// right), making the whole walk O(line length) with zero allocation.
struct SpanStyleCursor<'a> {
    spans: &'a [(String, Style)],
    /// Char count of every fully-consumed span before `span_idx`.
    pos: usize,
    /// Index into `spans` of the span containing char `pos`.
    span_idx: usize,
    end: usize,
}

impl<'a> SpanStyleCursor<'a> {
    fn new(spans: &'a [(String, Style)]) -> Self {
        Self { spans, pos: 0, span_idx: 0, end: spans.first().map_or(0, |(s, _)| s.chars().count()) }
    }

    /// Style of the char at `i`, or `None` once `i` runs past the spans.
    fn get(&mut self, i: usize) -> Option<Style> {
        if i < self.pos {
            // Went backwards (never happens with the enumerate callers);
            // restart the walk rather than answer with a stale style.
            self.pos = 0;
            self.span_idx = 0;
            self.end = self.spans.first().map_or(0, |(s, _)| s.chars().count());
        }
        loop {
            let Some((_, style)) = self.spans.get(self.span_idx) else {
                return None;
            };
            if i < self.end {
                return Some(*style);
            }
            self.pos = self.end;
            self.span_idx += 1;
            self.end = self.pos + self.spans.get(self.span_idx).map_or(0, |(s, _)| s.chars().count());
        }
    }
}

/// Render the preview pane and record the screen bounds of source text rows.
pub(crate) fn draw_preview(f: &mut Frame, preview_area: Rect, app: &mut App) {
    app.hunk_button_rects.clear();
    let preview_area = preview_area.intersection(f.area());
    if app.sel.text.area != preview_area {
        app.sel.clear_selection();
    }
    app.sel.text.reset(preview_area);
    app.preview.rect = preview_area;
    if preview_area.is_empty() {
        app.preview.height = 0;
        app.preview.content_w = 0;
        return;
    }
    fill_bg(f, preview_area, Style::default().fg(C_FG));
    let is_diff = !app.preview.diff.view.is_empty();
    let file = if app.git_mode.active {
        match app.git_mode.current_row() {
            Some(GitRow::File { entry, .. } | GitRow::WorkingFile { entry, .. }) => Some(entry),
            _ => None,
        }
    } else {
        app.selected_entry()
    };
    let preview_area = if app.preview.diff.file_headers.is_empty()
        && let Some(entry) = file.filter(|entry| !entry.is_dir)
    {
        let name = if app.git_mode.active { &entry.rel_path } else { &entry.name };
        let (added, removed) = entry.diff_stat.unwrap_or_default();
        draw_file_header(f, preview_area, preview_area.y, name, entry.git_status,
            (added as usize, removed as usize));
        Rect { y: preview_area.y + 1, height: preview_area.height - 1, ..preview_area }
    } else {
        preview_area
    };
    app.preview.height = usize::from(preview_area.height);
    if preview_area.is_empty() {
        app.preview.content_w = 0;
        return;
    }

    let has_preview = is_diff || !app.preview.content.is_empty();
    let path = if !is_diff && (has_preview || app.preview.stream.is_some()) {
        app.preview.main_source.as_deref().map(|path| Arc::from(app.relative_path(path)))
    } else {
        None
    };
    let source = path.as_ref().map(|path| LineSource { path, commit: None });

    if let Some(placeholder) = app.preview.placeholder {
        render_centered(f, preview_area, placeholder);
    } else if !is_diff && !app.git_mode.active && app.preview.image.is_some() {
        draw_pane_image(f, preview_area, app);
    } else if !is_diff && app.preview.stream.is_some() {
        draw_stream_preview(f, preview_area, &mut app.preview, &mut app.sel, source);
    } else if !has_preview && app.selected_entry().is_some() {
        render_centered(f, preview_area, "(no preview)");
    } else if has_preview {
        let inner = Rect {
            x: preview_area.x + 1,
            width: preview_area.width.saturating_sub(1),
            ..preview_area
        };
        if is_diff {
            draw_diff(f, inner, preview_area, app);
        } else {
            draw_file_preview(f, inner, app, source);
        }
    }

    if let Some(selection) = app.sel.selection {
        app.sel.text.highlight(f.buffer_mut(), selection);
    }
}

#[derive(Clone, Copy)]
struct LineSource<'a> {
    path: &'a Arc<Path>,
    commit: Option<git2::Oid>,
}

fn draw_line_number(
    f: &mut Frame, area: Rect, number: usize, source: Option<LineSource<'_>>,
    selection: &mut SelectionState, style: Style,
) {
    let text = number.to_string();
    let width = (text.len() as u16).min(area.width);
    let rect = Rect { x: area.right() - width, width, ..area };
    let style = if let Some(source) = source {
        let request = CopyRequest::Line { path: Arc::clone(source.path), number, commit: source.commit };
        copy_button_style(selection, rect, request, style)
    } else {
        style
    };
    put_str(f, rect.x, rect.y, rect.right(), &text, style);
}

// ── Pane image (file view) ─────────────────────────────────────

/// Render the selected image file into the preview pane: fit, centered.
/// Only paints a prepared protocol. Decode, quality resize and encoding are
/// background work scheduled by `advance_pending_images`, including resize.
fn draw_pane_image(f: &mut Frame, area: Rect, app: &mut App) {
    let Some(st) = &app.preview.image else { return };
    match st {
        crate::img::PaneImg::Pending { .. } | crate::img::PaneImg::Loading { .. } => {
            render_centered(f, area, "(loading image\u{2026})");
        }
        crate::img::PaneImg::Failed(msg) => render_centered(f, area, msg),
        crate::img::PaneImg::Ready { dims, proto, .. } => {
            let size = crate::img::pane_image_size(app.preview.rect);
            let img_box = Rect::new(area.x + 1, area.y, size.width, size.height);
            if img_box.width > 0 && img_box.height > 0 {
                match proto {
                    Some((p, _, _)) if p.size().width <= img_box.width
                        && p.size().height <= img_box.height => {
                        let psize = p.size();
                        let dst = Rect::new(
                            img_box.x + img_box.width.saturating_sub(psize.width) / 2,
                            img_box.y + img_box.height.saturating_sub(psize.height) / 2,
                            psize.width.min(img_box.width),
                            psize.height.min(img_box.height),
                        );
                        f.render_widget(ratatui_image::Image::new(p), dst);

                        let caption = app.img.caption(*dims);
                        let cap_y = area.bottom().saturating_sub(1);
                        let cap_x = area.x
                            + (area.width.saturating_sub(caption.chars().count() as u16)) / 2;
                        put_str(
                            f, cap_x, cap_y, area.right(), &caption,
                            Style::default().fg(C_FG_MUTED),
                        );
                    }
                    _ => render_centered(f, area, "(loading image\u{2026})"),
                }
            }
        }
    }
}

// ── Diff rendering ─────────────────────────────────────────────

fn draw_rule(f: &mut Frame, x: u16, y: u16, right: u16, style: Style) {
    if x == right {
        return;
    }
    let mut rule = Cell::new("─");
    rule.set_style(style);
    let buffer = f.buffer_mut();
    let start = buffer.index_of(x, y);
    buffer.content[start..start + usize::from(right - x)].fill(rule);
}

fn draw_hunk_header(
    f: &mut Frame, area: Rect, y: u16, row: &DiffViewLine,
    commit_hunk: Option<(usize, usize)>, label: &mut String,
) {
    let number = row.old_lineno.unwrap_or(0) + 1;
    let total = row.new_lineno.unwrap_or(0);
    label.clear();
    write!(label, " Hunk {number}/{total}").unwrap();
    if let Some((index, count)) = commit_hunk {
        write!(label, " ({}/{count})", index + 1).unwrap();
    }
    label.push(' ');
    let style = Style::default().fg(C_ACCENT);
    let x = area.x + area.width.saturating_sub(label.len() as u16) / 2;
    let end = put_str(f, x, y, area.right(), label, style);
    draw_rule(f, area.x, y, x, style);
    draw_rule(f, end, y, area.right(), style);
}

fn draw_file_header(
    f: &mut Frame, area: Rect, y: u16, name: &str, status: GitFileStatus, stats: (usize, usize),
) {
    let right = area.right();
    let rule = Style::default().fg(C_ACCENT).add_modifier(Modifier::BOLD);
    let mut x = area.x.saturating_add(1).min(right);
    if right - x >= 3 && let Some(color) = status.color() {
        x = put_str(
            f, x, y, right, &format!("{} ", status.char()),
            Style::default().fg(color).add_modifier(status.modifier() | Modifier::BOLD),
        );
    }

    let stats = diff_stat_spans(stats, Modifier::BOLD);
    let stats_width = stats.iter().flatten().map(|span| span.width() as u16).sum::<u16>();
    // Keep room for the name and a space on each side of the rule.
    let show_stats = stats_width != 0 && right - x >= stats_width + 4;
    let stats_x = if show_stats { right - stats_width } else { right };
    let name_width = stats_x - x - if show_stats { 3 } else { 0 };
    let name = abbreviate_path(Path::new(name), name_width);
    let (end, _) = f.buffer_mut().set_stringn(x, y, name, usize::from(name_width), rule);
    let rule_end = stats_x - u16::from(show_stats);
    draw_rule(f, end.saturating_add(1).min(rule_end), y, rule_end, rule);
    if show_stats {
        x = stats_x;
        for span in stats.iter().flatten() {
            x = put_str(f, x, y, right, span.content.as_ref(), span.style);
        }
    }
}

fn draw_diff(f: &mut Frame, inner: Rect, preview_area: Rect, app: &mut App) {
    let line_num_style = Style::default().fg(C_FG_MUTED);
    let preview_style = Style::default().fg(C_FG);
    // Update the wrap width before resolving which logical row is at the top.
    let old_w = app.preview.diff.max_old_lineno.max(1).ilog10() as u16 + 1;
    let new_w = app.preview.diff.max_new_lineno.max(1).ilog10() as u16 + 1;
    let gutter_w = old_w + 1 + new_w + 1;
    let content_x = inner.x + gutter_w.min(inner.width);
    let content_w = inner.width.saturating_sub(gutter_w);
    app.sel.text.content_x = content_x;
    app.preview.content_w = usize::from(content_w);
    if inner.is_empty() { return; }
    app.preview.clamp_scroll(app.preview.scroll, app.preview.voffset);

    let height = usize::from(inner.height);
    let headers = app.preview.diff_headers(height);
    let show_footer = app.preview.show_diff_footer(height);
    let is_commit_diff = app.git_mode.active
        && matches!(app.git_mode.preview_identity, Some(RowIdentity::Commit(_)));
    // Commit diffs have hunk_starts (for n/N nav) but no applicable patches,
    // so the footer turns into a read-only summary instead of stage/discard.
    let has_actionable_hunks = !app.preview.diff.hunks.is_empty();
    let inner = if show_footer {
        Rect { height: inner.height - 1, ..inner }
    } else {
        inner
    };

    let diff = &app.preview.diff;
    let mut hunk_label = String::new();
    let mut draw_header = |f: &mut Frame, i: usize, y| {
        let row = &diff.view[i];
        if row.kind == DiffLineKind::FileHeader {
            // File header fields store line counts in place of source line numbers.
            draw_file_header(f, preview_area, y, &row.text(), row.file_status.unwrap_or_default(),
                (row.new_lineno.unwrap_or(0), row.old_lineno.unwrap_or(0)));
        } else {
            let commit_hunk = if is_commit_diff {
                diff.hunk_starts.binary_search(&i).ok()
                    .map(|index| (index, diff.hunk_starts.len()))
            } else {
                None
            };
            draw_hunk_header(f, inner, y, row, commit_hunk, &mut hunk_label);
        }
    };
    let mut y = inner.y;
    for i in headers.into_iter().flatten() {
        draw_header(f, i, y);
        y += 1;
    }
    let body = Rect { y, height: inner.bottom() - y, ..inner };
    if content_w == 0 || body.is_empty() { return; }
    // The pinned rows cover the content at their natural screen positions.
    // Upcoming headers keep moving up one visual row at a time underneath.
    let (scroll, voffset) = app.preview.position_after_rows(usize::from(y - inner.y));

    // Search highlights: gather the visible window's 1-based NEW-side
    // linenos (diff rows use new_lineno only — removed rows carry none and
    // are never highlighted), then walk the selected file's hits once and
    // keep only those lines, borrowing the ranges from `app.search`. The
    // selected file's rel_path is cloned: `selected_entry` borrows all of
    // `*app`, while `hit_map` may only hold a borrow of the `app.search`
    // field (the render loop below mutates other `app` fields).
    let persistent = !app.git_mode.active && app.search.has_persistent_results(&app.cwd);
    let (rel, linenos) = if persistent {
        let view = &app.preview.diff.view;
        let start = scroll;
        let end = (app.preview.scroll + usize::from(inner.height)).min(view.len());
        let mut linenos: Vec<usize> = view[start..end]
            .iter()
            .filter_map(|dl| dl.new_lineno)
            .collect();
        linenos.sort_unstable();
        linenos.dedup();
        (
            app.selected_entry().map(|e| e.rel_path.clone()).unwrap_or_default(),
            linenos,
        )
    } else {
        (String::new(), Vec::new())
    };
    let hit_map: Vec<(usize, &[(usize, usize)])> = if persistent {
        visible_hit_map(&app.search, &rel, &linenos)
    } else {
        Vec::new()
    };
    let added_bg = C_DIFF_ADD_BG;
    let removed_bg = C_DIFF_DEL_BG;
    let added_emph_bg = C_DIFF_ADD_EMPH_BG;
    let removed_emph_bg = C_DIFF_DEL_EMPH_BG;

    let right = content_x + content_w;
    // (slot index, row-within-block, screen y) for every visible image row —
    // the blocks render after the text pass, from these anchors.
    let mut image_hits: Vec<(usize, usize, u16)> = Vec::new();
    let mut segments = diff.segs[diff.first_segment_after(scroll)..].iter().peekable();
    for (di, dl) in diff.view.iter().enumerate().skip(scroll) {
        if y >= inner.bottom() {
            break;
        }

        let skip = if di == scroll { voffset } else { 0 };

        match dl.kind {
            DiffLineKind::HunkSpacer => {
                y += 1;
                continue;
            }
            DiffLineKind::HunkHeader | DiffLineKind::FileHeader => {
                if !headers.contains(&Some(di)) {
                    draw_header(f, di, y);
                    y += 1;
                }
                continue;
            }
            DiffLineKind::HunkButtons => {
                if skip == 0 && y < inner.bottom() {
                    let hunk_idx = dl.old_lineno.unwrap_or(0);
                    let is_staged_ctx = app.in_staged_section();
                    let stage_text = if is_staged_ctx { " Unstage " } else { " Stage " };
                    let discard_text = " Discard ";
                    let gap = "  ";
                    let total_btn_w = stage_text.len() + gap.len() + discard_text.len();
                    let start_x =
                        content_x + (content_w).saturating_sub(total_btn_w as u16) / 2;

                    let stage_pressed = if is_staged_ctx {
                        app.sel.pressed_button == Some(PressedButton::Unstage(hunk_idx))
                    } else {
                        app.sel.pressed_button == Some(PressedButton::Stage(hunk_idx))
                    };
                    let discard_pressed =
                        app.sel.pressed_button == Some(PressedButton::Discard(hunk_idx));
                    let btn_stage =
                        button_style(C_BTN_STAGE_FG, C_BTN_STAGE_BG, stage_pressed);
                    let btn_discard =
                        button_style(C_BTN_DISCARD_FG, C_BTN_DISCARD_BG, discard_pressed);

                    let sx = put_str(f, start_x, y, right, stage_text, btn_stage);
                    let gx = put_str(f, sx, y, right, gap, Style::default().fg(C_FG));
                    let dx = put_str(f, gx, y, right, discard_text, btn_discard);

                    app.hunk_button_rects.push(HunkButtonRect {
                        hunk_idx,
                        stage_rect: Rect::new(start_x, y, sx.saturating_sub(start_x), 1),
                        discard_rect: Rect::new(gx, y, dx.saturating_sub(gx), 1),
                    });
                }
                y += 1;
                continue;
            }
            DiffLineKind::HunkFooter => {
                if skip == 0 {
                    draw_rule(f, inner.x, y, inner.right(), Style::default().fg(C_ACCENT));
                }
                y += 1;
                continue;
            }
            DiffLineKind::Image => {
                // Reserved image-block row: no gutter, no text (the pixels
                // land after the text pass), but the full row — gutter
                // included — is filled with the side's diff background, so
                // the whole block reads as one added/removed region even
                // where the fitted image doesn't cover it. `Image` rows are
                // always height 1, so like HunkHeader they can't carry a
                // voffset skip.
                if let (Some(slot), Some(row_within)) = (dl.old_lineno, dl.new_lineno) {
                    let old = app
                        .preview
                        .diff
                        .images
                        .get(slot)
                        .is_some_and(|s| s.spec.old_side);
                    let bg = if old { removed_bg } else { added_bg };
                    let bg_style = Style::default().fg(C_FG).bg(bg);
                    fill_bg(f, Rect::new(inner.x, y, inner.width, 1), bg_style);
                    image_hits.push((slot, row_within, y));
                }
                y += 1;
                continue;
            }
            _ => {}
        }

        // The file segment owning this row carries its per-line syntax spans.
        // A combined commit diff interleaves many files, each highlighted in its
        // own language; `None` on a row outside any segment (e.g. a binary
        // placeholder line). Added/Unchanged read the new side, Removed the old.
        while segments.next_if(|seg| seg.view_end <= di).is_some() {}
        let seg = segments.peek().copied().filter(|seg| seg.view_start <= di);
        let (gutter_style, line_bg, emph_bg, base_fallback, syntax_hl) = match dl.kind {
            DiffLineKind::Added => (
                line_num_style.bg(added_bg),
                Some(added_bg),
                added_emph_bg,
                Style::default().fg(C_GIT_ADD).bg(added_bg),
                seg.and_then(|s| dl.new_lineno.and_then(|n| s.new.spans.get(n - 1))),
            ),
            DiffLineKind::Removed => (
                line_num_style.bg(removed_bg),
                Some(removed_bg),
                removed_emph_bg,
                Style::default().fg(C_GIT_DEL).bg(removed_bg),
                seg.and_then(|s| dl.old_lineno.and_then(|n| s.old.spans.get(n - 1))),
            ),
            _ => (
                line_num_style,
                None,
                Color::Reset,
                preview_style,
                seg.and_then(|s| dl.new_lineno.and_then(|n| s.new.spans.get(n - 1))),
            ),
        };
        if skip == 0 {
            let (old_source, new_source) = seg.map_or((None, None), |seg| {
                let path = &seg.path;
                match seg.line_sources {
                    DiffLineSources::None => (None, None),
                    DiffLineSources::Worktree => (None, Some(LineSource { path, commit: None })),
                    DiffLineSources::Commit { parent, commit } => (
                        parent.map(|oid| LineSource { path, commit: Some(oid) }),
                        Some(LineSource { path, commit: Some(commit) }),
                    ),
                }
            });
            fill_bg(f, Rect::new(inner.x, y, gutter_w, 1), gutter_style);
            if let Some(number) = dl.old_lineno {
                draw_line_number(f, Rect::new(inner.x, y, old_w as u16, 1), number,
                    old_source, &mut app.sel, gutter_style);
            }
            if let Some(number) = dl.new_lineno {
                draw_line_number(f, Rect::new(inner.x + old_w as u16 + 1, y, new_w as u16, 1),
                    number, new_source, &mut app.sel, gutter_style);
            }
        }

        // Syntax styles resolved lazily, span by span (SpanStyleCursor) —
        // no per-row Vec<(char, Style)> materialization per frame.
        let mut syntax_colors = syntax_hl.map(|spans| SpanStyleCursor::new(spans));

        // Fill the line background for changed lines
        if skip == 0 {
            if let Some(bg) = line_bg {
                let bg_style = Style::default().fg(C_FG).bg(bg);
                fill_bg(f, Rect::new(content_x, y, content_w, 1), bg_style);
            }
        }

        let hits: &[(usize, usize)] = dl
            .new_lineno
            .map_or(&[], |n| hit_ranges(&hit_map, n));
        let (start, skip) = match dl.spans.as_slice() {
            [span] => wrapped_ascii_start(span.text(), content_w, skip, span.is_ascii_without_tabs()),
            _ => (0, skip),
        };
        let styled_chars = dl
            .spans
            .iter()
            .enumerate()
            .flat_map(|(span_index, span)| {
                let first_byte = if span_index == 0 { start } else { 0 };
                span.text()[first_byte..].chars().map(move |ch| (ch, span.emphasized))
            })
            .enumerate()
            .map(|(index, (ch, emph))| {
                let i = start + index; // The skipped prefix is ASCII.
                let style = if emph {
                    syntax_colors
                        .as_mut()
                        .and_then(|c| c.get(i))
                        .map_or_else(|| base_fallback.bg(emph_bg), |s| s.bg(emph_bg))
                } else {
                    match syntax_colors.as_mut().and_then(|c| c.get(i)) {
                        Some(mut syn_style) => {
                            if let Some(bg) = line_bg {
                                syn_style = syn_style.bg(bg);
                            }
                            syn_style
                        }
                        None => base_fallback,
                    }
                };
                (ch, style)
            });
        let overlaid = overlay_search_hit(styled_chars, hits, start);
        let text = dl.text();
        render_line_wrapped(
            f, &text[start..], overlaid, &mut app.sel.text, &mut y, skip,
            start != 0, dl.old_lineno.is_some() || dl.new_lineno.is_some(), inner.bottom(),
        );
    }

    // ── Inline image blocks ────────────────────────────────────
    // Each visible block renders as a sliced image anchored so that a block
    // whose top rows are scrolled off still shows its remaining rows
    // (SignedPosition handles the negative offset per protocol). The fitted
    // image is centered inside its reserved rows — a single-file diff block
    // spans the whole pane, so this mirrors the file view's fit-and-center
    // presentation, just on the tinted field. Undecoded blocks show a
    // one-line note until the background decoder result lands.
    if !image_hits.is_empty() {
        let img_area = Rect::new(content_x, body.y, content_w, body.height);
        for (si, slot) in app.preview.diff.images.iter().enumerate() {
            let Some(&(_, row_within, first_y)) =
                image_hits.iter().find(|&&(s, _, _)| s == si)
            else {
                continue;
            };
            // Screen row the block's first (possibly off-screen) row maps to.
            let top = first_y as i32 - row_within as i32;
            match &slot.proto {
                Some(proto) => {
                    let size = proto.size();
                    let x_off = content_w.saturating_sub(size.width) / 2;
                    let y_off = slot.spec.rows.saturating_sub(size.height) / 2;
                    let img_top = top + y_off as i32;
                    let pos = ratatui_image::sliced::SignedPosition {
                        x: x_off as i16,
                        y: (img_top - body.y as i32).clamp(i16::MIN as i32, i16::MAX as i32)
                            as i16,
                    };
                    f.render_widget(
                        ratatui_image::sliced::SlicedImage::new(proto, pos),
                        img_area,
                    );
                }
                None => {
                    let msg = slot.failed.unwrap_or("(decoding image\u{2026})");
                    put_str(
                        f, content_x, first_y, right, msg,
                        Style::default().fg(C_FG_MUTED),
                    );
                }
            }
        }
    }

    // ── Fixed diff footer ─────────────────────────────────────
    if show_footer {
        let footer_y = inner.bottom();
        let footer_area = Rect::new(preview_area.x, footer_y, preview_area.width, 1);
        let bg = C_ACCENT_DARK;
        let base = Style::default().fg(C_HEADER_FG).bg(bg);
        let dim = Style::default().fg(C_HEADER_DIM).bg(bg);
        let bold = Style::default()
            .fg(C_HEADER_FG)
            .bg(bg)
            .add_modifier(Modifier::BOLD);

        for fx in footer_area.left()..footer_area.right() {
            f.buffer_mut()[(fx, footer_y)]
                .set_symbol(" ")
                .set_style(base);
        }

        let hunk_idx = app.current_hunk_index();
        let total = app.preview.diff.hunk_starts.len();
        let label = if let Some(idx) = hunk_idx {
            format!(" Hunk {}/{total}", idx + 1)
        } else {
            format!(" {total} hunks")
        };

        let mut x = footer_area.x;
        let r = footer_area.right();
        x = put_str(f, x, footer_y, r, &label, bold);
        x = put_str(f, x, footer_y, r, "  ", base);

        if has_actionable_hunks {
            let is_staged_ctx = app.in_staged_section();
            if is_staged_ctx {
                x = put_str(f, x, footer_y, r, "u", bold);
                x = put_str(f, x, footer_y, r, " unstage  ", dim);
            } else {
                x = put_str(f, x, footer_y, r, "s", bold);
                x = put_str(f, x, footer_y, r, " stage  ", dim);
            }
            x = put_str(f, x, footer_y, r, "x", bold);
            x = put_str(f, x, footer_y, r, " discard  ", dim);
        }

        x = put_str(f, x, footer_y, r, "n", bold);
        x = put_str(f, x, footer_y, r, "/", dim);
        x = put_str(f, x, footer_y, r, "N", bold);
        x = put_str(f, x, footer_y, r, " next/prev  ", dim);

        if has_actionable_hunks {
            x = put_str(f, x, footer_y, r, "Space", bold);
            let is_staged_ctx = app.in_staged_section();
            if is_staged_ctx {
                x = put_str(f, x, footer_y, r, " unstage file  ", dim);
            } else {
                x = put_str(f, x, footer_y, r, " stage file  ", dim);
            }
            if app
                .selected_entry()
                .map_or(false, |e| e.can_discard())
            {
                x = put_str(f, x, footer_y, r, "X", bold);
                let _ = put_str(f, x, footer_y, r, " discard file", dim);
            }
        }
        let _ = x;
    }
}

// ── Normal file preview ────────────────────────────────────────

fn draw_stream_preview(
    f: &mut Frame, area: Rect, preview: &mut crate::preview::PreviewState,
    selection: &mut SelectionState, source: Option<LineSource<'_>>,
) {
    let stream = preview.stream.as_mut().unwrap();
    let gutter = stream.gutter();
    let gutter = if gutter <= area.width.saturating_sub(2) as usize { gutter } else { 0 };
    let content_x = (area.x + 1 + gutter as u16).min(area.right());
    let width = area.right() - content_x;
    selection.text.content_x = content_x;
    preview.content_w = width as usize;
    stream.request_page(width as usize, area.height as usize);

    if let Some(error) = stream.error {
        render_centered(f, area, error);
    } else if stream.rows.is_empty() {
        let message = if stream.pending() { "(loading file…)" } else { "(no preview)" };
        render_centered(f, area, message);
    } else {
        let number_style = Style::default().fg(C_FG_MUTED);
        let text_style = Style::default().fg(C_FG);
        for (i, row) in stream.rows.iter().take(area.height as usize).enumerate() {
            let y = area.y + i as u16;
            if gutter > 0 && let Some(number) = row.line_number {
                draw_line_number(f, Rect::new(area.x + 1, y, (gutter - 1) as u16, 1),
                    number, source, selection, number_style);
            }
            let (end, ascii) = render_stream_row(f, &row.text, content_x, area.right(), y, text_style);
            if width > 0 {
                let plain = ascii.then(|| &row.text[..usize::from(end - content_x)]);
                selection.text.push(y, end, row.line_number.is_none(), plain);
            }
        }
    }
}

fn draw_file_preview(f: &mut Frame, inner: Rect, app: &mut App, source: Option<LineSource<'_>>) {
    let line_num_style = Style::default().fg(C_FG_MUTED);
    let preview_style = Style::default().fg(C_FG);

    // Lines [0, highlights.len()) carry syntax styling; everything after is
    // rendered plain straight out of `content` via the line-span index, so
    // only the visible window is touched — never the whole file.
    let show_line_nums = app.selected_entry().is_some_and(|e| !e.is_dir);
    let total_lines = app.preview.line_spans.len();
    let gutter_w = if show_line_nums {
        (total_lines.max(1).ilog10() as u16 + 1) + 1
    } else {
        0
    };

    let content_x = inner.x + gutter_w.min(inner.width);
    let content_w = inner.width.saturating_sub(gutter_w);
    app.sel.text.content_x = content_x;
    app.preview.content_w = content_w as usize;
    if content_w == 0 || inner.is_empty() { return; }
    app.preview.clamp_scroll(app.preview.scroll, app.preview.voffset);

    // Search highlights for the visible file lines only (1-based, contiguous
    // by construction here): one walk of the selected file's hits per frame,
    // ranges borrowed from `app.search` — no per-hit Vec clones. Git-mode
    // never draws through this path, but keep the same gate as the diff
    // renderer for parity.
    let persistent = !app.git_mode.active && app.search.has_persistent_results(&app.cwd);
    let rel = if persistent {
        app.selected_entry().map(|e| e.rel_path.clone()).unwrap_or_default()
    } else {
        String::new()
    };
    let hit_map: Vec<(usize, &[(usize, usize)])> = if persistent {
        let first = app.preview.scroll + 1;
        let last = total_lines.min(app.preview.scroll + app.preview.page_height());
        let linenos: Vec<usize> = (first..=last).collect();
        visible_hit_map(&app.search, &rel, &linenos)
    } else {
        Vec::new()
    };

    let mut y = inner.y;
    for line_idx in app.preview.scroll..total_lines {
        if y >= inner.bottom() {
            break;
        }

        let skip = if line_idx == app.preview.scroll {
            app.preview.voffset
        } else {
            0
        };

        if skip == 0 && show_line_nums && gutter_w > 0 {
            draw_line_number(f, Rect::new(inner.x, y, gutter_w - 1, 1),
                line_idx + 1, source, &mut app.sel, line_num_style);
        }

        let hits: &[(usize, usize)] = hit_ranges(&hit_map, line_idx + 1);
        let (s, e) = app.preview.line_spans[line_idx];
        let text = &app.preview.content[s..e];
        if let Some(hl_spans) = app.preview.highlights.get(line_idx) {
            let styled_chars = hl_spans
                .iter()
                .flat_map(|(text, style)| text.chars().map(move |ch| (ch, *style)));
            let overlaid = overlay_search_hit(styled_chars, hits, 0);
            render_line_wrapped(f, text, overlaid, &mut app.sel.text, &mut y, skip, false, true, inner.bottom());
        } else {
            let (start, skip) = wrapped_ascii_start(text, content_w, skip, false);
            let styled_chars = text[start..].chars().map(|ch| (ch, preview_style));
            let overlaid = overlay_search_hit(styled_chars, hits, start);
            render_line_wrapped(
                f, &text[start..], overlaid, &mut app.sel.text, &mut y, skip, start != 0, true, inner.bottom(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::SearchHit;

    #[test]
    fn file_header_reserves_the_rule_and_right_counts_for_wide_names() {
        let area = Rect::new(0, 0, 18, 1);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(area.width, 1)).unwrap();
        let frame = term.draw(|f| {
            draw_file_header(f, area, 0, "資料/長いファイル名.txt", GitFileStatus::Modified, (12, 9));
        }).unwrap();
        let cell = |x| frame.buffer[(x, 0)].symbol();
        assert_eq!(cell(0), " ");
        assert_eq!(cell(1), "M");
        assert!((3..10).any(|x| cell(x) == "…"));
        assert_eq!(cell(10), "─");
        let counts: String = (12..area.right()).map(cell).collect();
        assert_eq!(counts, "+12 -9");
    }

    fn spans(pieces: &[(&str, u8)]) -> Vec<(String, Style)> {
        pieces
            .iter()
            .map(|(text, c)| (text.to_string(), Style::default().fg(Color::Indexed(*c))))
            .collect()
    }

    #[test]
    fn wrapped_ascii_seek_preserves_tabs_and_unicode_boundaries() {
        assert_eq!(wrapped_ascii_start("abéx", 2, 1, false), (2, 0));
        assert_eq!(wrapped_ascii_start("aéx", 2, 1, false), (0, 1));
        assert_eq!(wrapped_ascii_start("a\tx", 2, 1, false), (0, 1));
        assert_eq!(wrapped_ascii_start("abc\tx", 3, 1, false), (0, 1));
    }

    #[test]
    fn long_style_span_walk_has_linear_cost() {
        let spans = vec![("é".repeat(131_072), Style::default())];
        let mut cursor = SpanStyleCursor::new(&spans);
        let start = std::time::Instant::now();
        for i in 0..131_072 { assert_eq!(cursor.get(i), Some(Style::default())); }
        assert_eq!(cursor.get(131_072), None);
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn span_style_cursor_resolves_per_char() {
        // "ab" (style 1) + "cde" (style 2)
        let sp = spans(&[("ab", 1), ("cde", 2)]);
        let mut cur = SpanStyleCursor::new(&sp);
        assert_eq!(cur.get(0), Some(Style::default().fg(Color::Indexed(1))));
        assert_eq!(cur.get(1), Some(Style::default().fg(Color::Indexed(1))));
        assert_eq!(cur.get(2), Some(Style::default().fg(Color::Indexed(2))));
        assert_eq!(cur.get(3), Some(Style::default().fg(Color::Indexed(2))));
        assert_eq!(cur.get(4), Some(Style::default().fg(Color::Indexed(2))));
        assert_eq!(cur.get(5), None, "past the end");
    }

    #[test]
    fn span_style_cursor_multi_byte_chars_are_single_indices() {
        // Chars, not bytes: each of these is one index.
        let sp = spans(&[("меню", 7)]);
        let mut cur = SpanStyleCursor::new(&sp);
        for i in 0..4 {
            assert_eq!(cur.get(i), Some(Style::default().fg(Color::Indexed(7))));
        }
        assert_eq!(cur.get(4), None);
    }

    #[test]
    fn span_style_cursor_empty_spans_are_skipped() {
        let sp = spans(&[("", 1), ("x", 2)]);
        let mut cur = SpanStyleCursor::new(&sp);
        assert_eq!(cur.get(0), Some(Style::default().fg(Color::Indexed(2))));
        assert_eq!(cur.get(1), None);
    }

    #[test]
    fn span_style_cursor_backwards_restart_is_correct() {
        let sp = spans(&[("abc", 1), ("de", 2)]);
        let mut cur = SpanStyleCursor::new(&sp);
        assert_eq!(cur.get(4), Some(Style::default().fg(Color::Indexed(2))));
        // Backwards: must not answer with a stale style.
        assert_eq!(cur.get(0), Some(Style::default().fg(Color::Indexed(1))));
        assert_eq!(cur.get(3), Some(Style::default().fg(Color::Indexed(2))));
    }

    fn line_hit(path: &str, line_no: usize, ranges: &[(usize, usize)]) -> SearchHit {
        SearchHit::Line {
            text_offset: 0,
            rel_path: path.into(),
            line_no,
            text: String::new(),
            match_ranges: ranges.to_vec(),
        }
    }

    #[test]
    fn visible_hit_map_keeps_only_visible_lines_and_borrows() {
        let mut s = crate::search::SearchState::default();
        s.set_results(vec![
            line_hit("a.rs", 1, &[(0, 1)]),
            line_hit("other.rs", 2, &[(0, 2)]), // different path: dropped
            line_hit("a.rs", 5, &[(2, 4), (6, 8)]),
            line_hit("a.rs", 300, &[(0, 3)]), // off-screen: dropped
        ]);
        let map = visible_hit_map(&s, "a.rs", &[5, 1, 5]); // dupes + any order
        assert_eq!(map.len(), 2);
        assert_eq!(hit_ranges(&map, 1), &[(0, 1)]);
        assert_eq!(hit_ranges(&map, 5), &[(2, 4), (6, 8)]);
        assert!(hit_ranges(&map, 300).is_empty(), "filtered line");
        assert!(hit_ranges(&map, 2).is_empty(), "absent line");
    }

    #[test]
    fn visible_hit_map_empty_window_or_path_is_empty() {
        let mut s = crate::search::SearchState::default();
        s.set_results(vec![line_hit("a.rs", 1, &[(0, 1)])]);
        assert!(visible_hit_map(&s, "a.rs", &[]).is_empty());
        assert!(visible_hit_map(&s, "b.rs", &[1]).is_empty());
    }
}
