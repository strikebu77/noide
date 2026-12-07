use ratatui::layout::Rect;
use ratatui::style::Style;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::git::DiffLineKind;
use crate::img::PaneImg;
use crate::{DiffState, HlState, visual_row_count};

mod stream;
pub(crate) use stream::TextStream;

/// All preview-pane state: file content (or diff), scroll and highlighting.
#[derive(Default)]
pub(crate) struct PreviewState {
    pub(crate) content: String,
    pub(crate) stream: Option<TextStream>,
    pub(crate) placeholder: Option<&'static str>,
    pub(crate) scroll: usize,
    /// Visual row offset within the first visible logical line (sub-line scroll).
    pub(crate) voffset: usize,
    /// Text content width (for visual row calculations).
    pub(crate) content_w: usize,
    /// Visible height of the scrollable preview, below a file title if present.
    pub(crate) height: usize,
    /// Full preview pane, including the title for mouse hit-testing.
    pub(crate) rect: Rect,
    /// Byte range of every logical line in `content` (mirrors `str::lines()`
    /// semantics — ranges exclude the trailing `\n`/`\r\n`). Rebuilt whenever
    /// `content` changes so scrolling and drawing index lines in O(1) instead
    /// of re-scanning the whole string.
    pub(crate) line_spans: Vec<(usize, usize)>,
    pub(crate) highlights: Vec<Vec<(String, Style)>>,
    pub(crate) hl_state: Option<HlState>,
    pub(crate) diff: DiffState,
    pub(crate) diff_mode: bool,
    /// File view explicitly chosen with `d` or by opening a search line hit.
    pub(crate) manual_mode: bool,
    pub(crate) main_source: Option<PathBuf>,
    pub(crate) text_diff_input: Option<Arc<crate::git::diff::TextDiffInput>>,
    pub(crate) image_key: Option<u64>,
    /// Inline image preview of the selected file (file view only — image
    /// *diffs* live in `diff.images`). Bytes are stashed here; an idle slice
    /// starts the single background decoder and later drains its result.
    pub(crate) image: Option<PaneImg>,
    /// Up/Down navigation only marks the preview stale; it is rebuilt once
    /// per frame (in `draw`) so a burst of key repeats costs one rebuild,
    /// not one per key — same coalescing pattern as git mode's
    /// `preview_dirty`. Cleared by `App::update_preview`.
    pub(crate) nav_dirty: bool,
}

impl PreviewState {
    pub(crate) fn new() -> Self {
        Self { height: 20, diff_mode: true, ..Default::default() }
    }

    /// Whether a highlight pass still owes an on-screen row for the window
    /// `[.., target)` (line indices for a file, view indices for a diff).
    /// Drives the event loop's fast highlight poll: it goes false once the
    /// visible rows are done, even though `highlighting_pending` stays true
    /// until the whole file/diff is highlighted — which is exactly what keeps
    /// a file taller than the pane from pinning the loop at a 1ms redraw spin.
    pub(crate) fn highlight_pending_for(&self, target: usize) -> bool {
        let file_pending = highlight_pending(&self.hl_state, target);
        file_pending || self.diff.highlight_pending_for(self.scroll, target)
    }

    /// Whether an image still owes decoding/encoding for the visible window
    /// `[scroll, target)` — the image analogue of `highlight_pending_for`,
    /// gating the event loop's fast idle poll while the worker runs. A diff image
    /// block counts when it overlaps the window and has no protocol yet (or
    /// one built for a stale pane width). Pane images also owe a render after
    /// decoding, resizing, or terminal image eviction.
    pub(crate) fn image_pending_for(&self, target: usize) -> bool {
        if matches!(
            self.image,
            Some(PaneImg::Pending { .. } | PaneImg::Loading { .. })
        ) {
            return true;
        }
        if let Some(PaneImg::Ready { proto, render_job, .. }) = &self.image {
            let size = crate::img::pane_image_size(self.rect);
            if size.width > 0 && size.height > 0
                && (render_job.is_some() || proto.as_ref().is_none_or(|(_, w, h)| {
                    (*w, *h) != (size.width, size.height)
                }))
            {
                return true;
            }
        }
        // w == 0 means the diff hasn't been drawn yet (or the pane is
        // zero-width) — a protocol can't be built for it, so reporting
        // pending would spin the fast poll against a no-op advance.
        let w = self.content_w as u16;
        w > 0
            && self.diff.images.iter().any(|s| {
                s.failed.is_none()
                    && (s.proto.is_none() || s.built_w != w)
                    && s.spec.view_start < target
                    && s.spec.view_start + s.spec.rows as usize > self.scroll
            })
    }

    pub(crate) fn page_height(&self) -> usize {
        self.height.max(1)
    }

    pub(crate) fn diff_headers(&self, height: usize) -> [Option<usize>; 2] {
        let diff = &self.diff;
        let file = diff.file_headers[..diff.file_headers.partition_point(|&i| i <= self.scroll)]
            .last().copied();
        // The second screen row can reach a different header only if it
        // already follows the current logical row.
        let next_is_header = diff.view.get(self.scroll + 1).is_some_and(|row| {
            matches!(row.kind, DiffLineKind::FileHeader | DiffLineKind::HunkHeader)
        });
        let row = if file.is_some() && height > 2 && next_is_header {
            self.position_after_rows(1).0
        } else {
            self.scroll
        };
        // An incoming file takes the row under the current file title and
        // pushes its hunk out of the way before the file titles meet.
        if row != self.scroll && diff.view[row].kind == DiffLineKind::FileHeader {
            return [file, None];
        }
        let hunk = diff.hunk_at_view(row).map(|i| diff.hunk_header(i))
            .filter(|&hunk| file.is_none_or(|file| file < hunk));
        // Give the hunk the top slot when there is room for only one header.
        let file = if height <= 2 && hunk.is_some() { None } else { file };
        [file, hunk]
    }

    pub(crate) fn show_diff_footer(&self, height: usize) -> bool {
        height > 2 + usize::from(!self.diff.file_headers.is_empty())
            && !self.diff.hunk_starts.is_empty()
    }

    pub(crate) fn page_scroll_height(&self) -> usize {
        let footer = usize::from(self.show_diff_footer(self.height));
        // Allow enough overlap for headers that may become pinned on the new page.
        let pinned = usize::from(!self.diff.file_headers.is_empty())
            + usize::from(!self.diff.hunk_starts.is_empty());
        self.page_height().saturating_sub(footer + pinned).max(1)
    }

    /// Rebuild `line_spans` from `content`. Call after every content change.
    pub(crate) fn rebuild_line_spans(&mut self) {
        self.line_spans.clear();
        let mut start = 0;
        for seg in self.content.split_inclusive('\n') {
            let mut line = seg;
            if let Some(s) = line.strip_suffix('\n') {
                line = s.strip_suffix('\r').unwrap_or(s);
            }
            self.line_spans.push((start, start + line.len()));
            start += seg.len();
        }
    }

    pub(crate) fn line_count(&self) -> usize {
        if !self.diff.view.is_empty() {
            self.diff.view.len()
        } else {
            self.line_spans.len()
        }
    }

    /// Visual height of the logical line at `idx` (accounting for wrapping).
    pub(crate) fn line_visual_height(&self, idx: usize) -> usize {
        let w = self.content_w;
        if w == 0 {
            return 1;
        }
        if !self.diff.view.is_empty() {
            self.diff
                .view
                .get(idx)
                .map(|dl| match dl.kind {
                    DiffLineKind::HunkSpacer
                    | DiffLineKind::HunkHeader
                    | DiffLineKind::HunkButtons
                    | DiffLineKind::HunkFooter
                    | DiffLineKind::FileHeader
                    | DiffLineKind::Image => 1,
                    _ => match dl.spans.as_slice() {
                        [span] if span.is_ascii_without_tabs() => {
                            span.text().len().div_ceil(w).max(1)
                        }
                        _ => visual_row_count(&dl.text(), w),
                    },
                })
                .unwrap_or(1)
        } else {
            self.line_spans
                .get(idx)
                .map(|&(s, e)| visual_row_count(&self.content[s..e], w))
                .unwrap_or(1)
        }
    }

    pub(crate) fn scroll_down(&mut self, rows: usize) {
        if let Some(stream) = &mut self.stream {
            stream.scroll(rows.min(isize::MAX as usize) as isize);
            return;
        }
        (self.scroll, self.voffset) = self.position_after_rows(rows);
    }

    /// Resolve a visual offset from the viewport top, stopping at the last content row.
    pub(crate) fn position_after_rows(&self, mut remaining: usize) -> (usize, usize) {
        let (mut row, mut offset) = (self.scroll, self.voffset);
        let last = self.line_count().saturating_sub(1);
        while remaining > 0 {
            let height = self.line_visual_height(row);
            let available = height.saturating_sub(offset);
            if row >= last {
                return (row, offset + remaining.min(available.saturating_sub(1)));
            }
            if remaining < available {
                return (row, offset + remaining);
            }
            remaining -= available;
            row += 1;
            offset = 0;
        }
        (row, offset)
    }

    pub(crate) fn scroll_up(&mut self, mut remaining: usize) {
        if let Some(stream) = &mut self.stream {
            stream.scroll(-(remaining.min(isize::MAX as usize) as isize));
            return;
        }
        if remaining == 0 {
            return;
        }
        // First consume voffset within current line
        if remaining <= self.voffset {
            self.voffset -= remaining;
            return;
        }
        remaining -= self.voffset;
        self.voffset = 0;
        // Then go to previous lines
        while remaining > 0 && self.scroll > 0 {
            self.scroll -= 1;
            let h = self.line_visual_height(self.scroll);
            if remaining <= h {
                self.voffset = h - remaining;
                return;
            }
            remaining -= h;
        }
        self.voffset = 0;
    }

    pub(crate) fn navigate_hunk(&mut self, forward: bool) {
        let starts = &self.diff.hunk_starts;
        // Editable starts are already one row after the header. Combined
        // diffs have a file title or spacer immediately before each hunk.
        let offset = usize::from(!self.diff.hunks.is_empty())
            + usize::from(self.height > 2 && !self.diff.file_headers.is_empty());
        let jump_row = |start: usize| start.saturating_sub(offset);
        let index = if forward {
            Some(starts.partition_point(|&start| jump_row(start) <= self.scroll))
        } else {
            let position = (self.scroll, self.voffset);
            starts.partition_point(|&start| (jump_row(start), 0) < position)
                .checked_sub(1)
        };
        if let Some(index) = index && let Some(&start) = starts.get(index) {
            self.scroll = jump_row(start);
            self.voffset = 0;
        }
    }

    /// Clamp scroll position to the content length after a content change.
    pub(crate) fn clamp_scroll(&mut self, prev_scroll: usize, prev_voffset: usize) {
        let max_scroll = self.line_count().saturating_sub(1);
        self.scroll = prev_scroll.min(max_scroll);
        self.voffset = if self.scroll < prev_scroll || prev_voffset == 0 {
            0
        } else {
            prev_voffset.min(self.line_visual_height(self.scroll).saturating_sub(1))
        };
    }

    /// Build a replacement without losing geometry or the user's view choice.
    /// The old content can remain on screen while asynchronous work runs.
    pub(crate) fn take_for_refresh(&mut self) -> Self {
        let empty = Self {
            content_w: self.content_w,
            height: self.height,
            rect: self.rect,
            diff_mode: self.diff_mode,
            manual_mode: self.manual_mode,
            ..Self::new()
        };
        std::mem::replace(self, empty)
    }

    /// Install new content for the same target, anchored to the source text
    /// being read. Reuse colors and image protocols before the next frame.
    pub(crate) fn restore_after_refresh(&mut self, mut old: Self) -> bool {
        if let Some(new) = &mut self.stream {
            if let Some(previous) = old.stream.take() {
                if new.same_file_version(&previous) {
                    *new = previous;
                    return false;
                }
                new.restore(previous);
            } else {
                let line = old.source_row(old.scroll)
                    .map_or(old.scroll, |(_, line, _)| line - 1);
                new.seek(stream::Anchor::line(line));
            }
            return true;
        }
        if let Some(previous) = old.stream.take() {
            let line = previous.anchor().line;
            let scroll = if self.diff.view.is_empty() {
                line
            } else {
                self.diff.view.iter().position(|row| row.new_lineno == Some(line + 1))
                    .unwrap_or(self.scroll)
            };
            self.clamp_scroll(scroll, 0);
            return true;
        }
        let same_diff = (Arc::ptr_eq(&self.diff.view, &old.diff.view) || self.diff.view == old.diff.view)
            && (Arc::ptr_eq(&self.diff.hunks, &old.diff.hunks) || self.diff.hunks == old.diff.hunks)
            && self.diff.img_sizing == old.diff.img_sizing
            && self.diff.segs.len() == old.diff.segs.len()
            && self
                .diff
                .segs
                .iter()
                .zip(&old.diff.segs)
                .all(|(a, b)| a.path == b.path && a.line_sources == b.line_sources
                    && a.source_keys == b.source_keys)
            && self.diff.images.len() == old.diff.images.len()
            && self
                .diff
                .images
                .iter()
                .zip(&old.diff.images)
                .all(|(a, b)| a.spec.bytes == b.spec.bytes);
        let changed = self.content != old.content
            || !same_diff
            || self.placeholder != old.placeholder
            || self.image_key != old.image_key;
        let scroll = if changed {
            self.map_scroll(&old)
        } else {
            old.scroll
        };
        self.clamp_scroll(scroll, old.voffset);

        if !self.content.is_empty() {
            let target = self.scroll + self.page_height();
            reuse_highlights(
                &self.content,
                &old.content,
                &mut self.hl_state,
                &mut self.highlights,
                old.hl_state.take(),
                std::mem::take(&mut old.highlights),
                target,
            );
        }
        if self.image_key.is_some() && self.image_key == old.image_key {
            self.image = old.image.take();
        }
        if same_diff {
            self.diff = old.diff;
        } else {
            let mut old_segs: HashMap<_, _> = old
                .diff
                .segs
                .into_iter()
                .map(|s| (Arc::clone(&s.path), s))
                .collect();
            let target = self.scroll + self.page_height();
            for i in 0..self.diff.segs.len() {
                let Some(prev) = old_segs.remove(&self.diff.segs[i].path) else {
                    continue;
                };
                if !prev.hl_inited {
                    continue;
                }
                self.diff.segs[i].init_highlighters();
                let (max_old, max_new) = self.diff.visible_max_lines(
                    &self.diff.segs[i],
                    self.scroll,
                    target.min(self.diff.view.len()),
                );
                let seg = &mut self.diff.segs[i];
                for (side, previous, unchanged, target) in [
                    (&mut seg.old, prev.old, seg.source_keys.0 == prev.source_keys.0, max_old),
                    (&mut seg.new, prev.new, seg.source_keys.1 == prev.source_keys.1, max_new),
                ] {
                    if unchanged {
                        side.spans = previous.spans;
                        side.state = previous.state;
                    } else {
                        reuse_highlights(&side.content, &previous.content, &mut side.state,
                            &mut side.spans, previous.state, previous.spans, target);
                    }
                }
                seg.release_finished_text();
            }
            // A different file/side changing must not make unchanged images
            // decode or transmit again. Labels include decoded dimensions.
            for slot in &mut self.diff.images {
                if let Some(i) = old.diff.images.iter().position(|p| {
                    p.spec.old_side == slot.spec.old_side
                        && p.spec.rows == slot.spec.rows
                        && p.spec.bytes == slot.spec.bytes
                }) {
                    let prev = old.diff.images.swap_remove(i);
                    if let (Some(row), Some(label)) = (
                        Arc::make_mut(&mut self.diff.view).get_mut(slot.spec.label_row),
                        old.diff.view.get(prev.spec.label_row),
                    ) {
                        row.spans = label.spans.clone();
                    }
                    slot.proto = prev.proto;
                    slot.built_w = prev.built_w;
                    slot.decode_job = prev.decode_job;
                    slot.render_job = prev.render_job;
                    slot.failed = prev.failed;
                }
            }
        }
        changed
    }

    fn source_row(&self, i: usize) -> Option<(Option<&Path>, usize, bool)> {
        if self.diff.view.is_empty() {
            self.line_spans.get(i)?;
            return Some((None, i + 1, false));
        }
        let row = self.diff.view.get(i)?;
        if !matches!(
            row.kind,
            DiffLineKind::Unchanged | DiffLineKind::Added | DiffLineKind::Removed
        ) {
            return None;
        }
        let removed = row.new_lineno.is_none();
        let line = row.new_lineno.or(row.old_lineno)?;
        let path = self.diff.seg_for_view(i).map(|s| s.path.as_ref());
        Some((path, line, removed))
    }

    fn source_text(&self, i: usize) -> String {
        if self.diff.view.is_empty() {
            let (s, e) = self.line_spans[i];
            self.content[s..e].to_owned()
        } else {
            self.diff.view[i]
                .spans
                .iter()
                .map(|s| s.text())
                .collect()
        }
    }

    fn source_text_matches(&self, i: usize, text: &str) -> bool {
        if self.diff.view.is_empty() {
            let (s, e) = self.line_spans[i];
            self.content[s..e] == *text
        } else {
            self.diff.view[i]
                .spans
                .iter()
                .flat_map(|s| s.text().bytes())
                .eq(text.bytes())
        }
    }

    fn adjacent_source_row(&self, mut i: usize, backwards: bool) -> Option<usize> {
        // Skip hunk chrome, but never borrow context from another file.
        for _ in 0..8 {
            i = if backwards {
                i.checked_sub(1)?
            } else {
                i.checked_add(1)?
            };
            if i >= self.line_count()
                || self
                    .diff
                    .view
                    .get(i)
                    .is_some_and(|r| r.kind == DiffLineKind::FileHeader)
            {
                return None;
            }
            if self.source_row(i).is_some() {
                return Some(i);
            }
        }
        None
    }

    fn same_row_content(&self, i: usize, old: &Self, j: usize) -> bool {
        if self.diff.view.is_empty() && old.diff.view.is_empty() {
            let (s, e) = self.line_spans[i];
            let (os, oe) = old.line_spans[j];
            self.content[s..e] == old.content[os..oe]
        } else if let (Some(a), Some(b)) = (self.diff.view.get(i), old.diff.view.get(j)) {
            // Source line numbers shift on insertion; row content does not.
            a.kind == b.kind && a.spans == b.spans && a.file_status == b.file_status
        } else {
            false
        }
    }

    fn map_scroll(&self, old: &Self) -> usize {
        if old.scroll == 0 {
            return 0;
        }
        // Map intact prefixes/tails exactly before searching for an anchor.
        // This also handles repeated blank/brace lines without ambiguity when
        // all edits lie above or below the viewport.
        let old_len = old.line_count();
        let new_len = self.line_count();
        let shared = old_len.min(new_len);
        let prefix = (0..shared)
            .take_while(|&i| self.same_row_content(i, old, i))
            .count();
        if old.scroll < prefix {
            return old.scroll;
        }
        let suffix = (0..shared.saturating_sub(prefix))
            .take_while(|&i| self.same_row_content(new_len - 1 - i, old, old_len - 1 - i))
            .count();
        if old.scroll < old_len && old.scroll >= old_len - suffix {
            return new_len - (old_len - old.scroll);
        }
        // Chrome rows have no source line. Anchor the next source row and
        // retain its distance from the top (hunk headers/buttons may vanish).
        let anchor =
            (old.scroll..old.line_count().min(old.scroll.saturating_add(8))).find_map(|i| {
                old.source_row(i)
                    .filter(|(_, _, removed)| !self.diff.view.is_empty() || !removed)
                    .map(|row| (i, row))
            });
        let Some((at, (name, line, removed))) = anchor else {
            return old.scroll;
        };
        let text = old.source_text(at);
        let context = [true, false].map(|backwards| {
            old.adjacent_source_row(at, backwards)
                .map(|i| old.source_text(i))
        });
        let mut exact = None;
        let mut nearest = None;
        let mut exact_context = 0;
        let mut exact_distance = usize::MAX;
        let mut nearest_distance = usize::MAX;
        for i in 0..self.line_count() {
            let Some((candidate_name, candidate_line, candidate_removed)) = self.source_row(i)
            else {
                continue;
            };
            // Combined diffs repeat source line numbers in every file.
            if name.is_some() && candidate_name.is_some() && name != candidate_name {
                continue;
            }
            let distance = candidate_line
                .abs_diff(line)
                .saturating_mul(2)
                .saturating_add(usize::from(candidate_removed != removed));
            if self.source_text_matches(i, &text) {
                // Empty lines and closing braces repeat often. Their adjacent
                // source text disambiguates insertions above the viewport.
                let matching_context = [true, false]
                    .into_iter()
                    .zip(&context)
                    .filter(|(backwards, text)| {
                        text.as_ref().is_some_and(|text| {
                            self.adjacent_source_row(i, *backwards)
                                .is_some_and(|neighbor| self.source_text_matches(neighbor, text))
                        })
                    })
                    .count();
                if matching_context > exact_context
                    || (matching_context == exact_context && distance < exact_distance)
                {
                    exact = Some(i);
                    exact_distance = distance;
                    exact_context = matching_context;
                }
            }
            if distance < nearest_distance {
                nearest = Some(i);
                nearest_distance = distance;
            }
        }
        exact
            .or(nearest)
            .map_or(old.scroll, |i| i.saturating_sub(at - old.scroll))
    }

    /// Scroll so the given 1-based source line lands near viewport centre.
    /// Only meaningful in non-diff mode where `scroll` is the logical
    /// source-line index.
    pub(crate) fn jump_to_line(&mut self, line_no: usize) {
        let target = line_no.saturating_sub(1);
        let h = self.page_height();
        if let Some(stream) = &mut self.stream {
            stream.seek(stream::Anchor::line(target.saturating_sub(h / 2)));
            return;
        }
        let max_scroll = self.line_count().saturating_sub(1);
        let scroll = target.saturating_sub(h / 2);
        self.scroll = scroll.min(max_scroll);
        self.voffset = 0;
    }
}

pub(crate) fn content_key(bytes: &[u8]) -> u64 {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hash);
    hash.finish()
}

pub(crate) fn highlight_pending(state: &Option<HlState>, target: usize) -> bool {
    state.as_ref().is_some_and(|s| s.next_line < target)
}

/// Retained colors are only a display cache: the parser still replays changed
/// input in bounded idle slices. Only spans whose text matches the NEW line
/// may be reused, so stale text can never be drawn or copied during a refresh.
fn reuse_highlights(
    content: &str,
    old_content: &str,
    state: &mut Option<HlState>,
    output: &mut Vec<Vec<(String, Style)>>,
    old_state: Option<HlState>,
    old_output: Vec<Vec<(String, Style)>>,
    target: usize,
) {
    if content == old_content {
        *state = old_state;
        *output = old_output;
        return;
    }
    if state.is_none() || old_output.is_empty() {
        return;
    }
    if let Some(ref prev) = old_state {
        let parsed = prev.byte_offset;
        if content.get(..parsed) == old_content.get(..parsed)
            && content.lines().next() == old_content.lines().next()
        {
            *state = old_state;
        }
    }
    let count = target.max(old_output.len());
    let cached: HashMap<String, _> = old_output
        .iter()
        .enumerate()
        .map(|(i, spans)| {
            let text = spans.iter().map(|(text, _)| text.as_str()).collect();
            (text, i)
        })
        .collect();
    *output = content
        .split_inclusive('\n')
        .take(count)
        .enumerate()
        .map(|(i, line)| {
            let line = line.trim_end_matches('\n');
            // Prefer the original position: identical text may occur in different
            // syntax contexts (e.g. a string inside/outside a block comment).
            old_output
                .get(i)
                .filter(|spans| {
                    spans
                        .iter()
                        .flat_map(|(text, _)| text.bytes())
                        .eq(line.bytes())
                })
                .or_else(|| cached.get(line).map(|&i| &old_output[i]))
                .cloned()
                .unwrap_or_else(|| vec![(line.to_owned(), Style::default().fg(crate::C_FG))])
        })
        .collect();
}
