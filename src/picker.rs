//! Standardized modal picker: a centered modal with a type-to-filter query
//! line over a selectable list. This module owns the state + behavior
//! (filtering, selection, query editing, mouse-row math); `ui/picker.rs` owns
//! the rendering on top of `render_modal_frame`. Input capture follows the
//! search-overlay convention: while `open`, `process_key`/`process_mouse`
//! route every event here and nothing behind the modal reacts.
//!
//! To add a new picker: add a `PickerKind` variant, an `open_*` constructor
//! filling generic `PickerItem`s, and a match arm in `App::picker_accept`.
//! Everything else — drawing, filtering, keys, press-effect, click-outside
//! cancel — is shared.

use ratatui::layout::{Position, Rect};

use crate::git::BranchInfo;

/// What accepting the selection means. Dispatched in `App::picker_accept`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum PickerKind {
    /// Switch the checked-out git branch to the accepted item.
    #[default]
    Branches,
}

/// One row of the picker list.
pub(crate) struct PickerItem {
    /// Primary text; the filter query matches against this.
    pub(crate) label: String,
    /// Dim, right-aligned annotation (e.g. branch tip age).
    pub(crate) meta: String,
    /// Rendered with a ✓ (e.g. the currently checked-out branch). Accepting
    /// a marked row is a no-op close — it's already the active one.
    pub(crate) marked: bool,
}

#[derive(Default)]
pub(crate) struct PickerState {
    pub(crate) open: bool,
    pub(crate) kind: PickerKind,
    /// Placeholder shown while the query is empty ("Switch to branch…").
    pub(crate) placeholder: &'static str,
    pub(crate) query: String,
    /// Byte cursor into `query` (same convention as `SearchState::cursor`).
    pub(crate) cursor: usize,
    pub(crate) items: Vec<PickerItem>,
    /// Widest label plus annotation, in characters, for sizing the modal.
    pub(crate) max_item_width: usize,
    /// Indices into `items` that match `query`, preserving `items` order.
    pub(crate) filtered: Vec<usize>,
    /// Index into `filtered`.
    pub(crate) selected: usize,
    /// First visible list row (index into `filtered`).
    pub(crate) scroll: usize,
    /// Modal and inner-list rects, written by `draw_picker` each frame for
    /// mouse hit-testing (same pattern as `SearchState::results_rect`).
    pub(crate) rect: Rect,
    pub(crate) list_rect: Rect,
}

impl PickerState {
    /// Open as the branch switcher. `branches` come pre-sorted by recency
    /// (`git::list_branches`); initial selection lands on the first
    /// non-current branch so a bare `b` + `Enter` toggles to the branch you
    /// most recently worked on.
    pub(crate) fn open_branches(&mut self, branches: Vec<BranchInfo>) {
        self.kind = PickerKind::Branches;
        self.placeholder = "Switch to branch\u{2026}";
        self.items = branches
            .into_iter()
            .map(|b| PickerItem { label: b.name, meta: b.relative, marked: b.is_head })
            .collect();
        self.max_item_width = self.items.iter()
            .map(|item| item.label.chars().count() + item.meta.chars().count())
            .max()
            .unwrap_or(0);
        self.query.clear();
        self.cursor = 0;
        self.refilter();
        self.selected = self
            .filtered
            .iter()
            .position(|&i| !self.items[i].marked)
            .unwrap_or(0);
        self.open = true;
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
        self.items.clear();
        self.max_item_width = 0;
        self.filtered.clear();
        self.query.clear();
        self.cursor = 0;
        self.selected = 0;
        self.scroll = 0;
    }

    /// Recompute `filtered` for the current query (ASCII case-insensitive
    /// substring — the search overlay's default matching) and reset the
    /// selection to the top match, quick-pick style.
    pub(crate) fn refilter(&mut self) {
        let needle = self.query.to_ascii_lowercase();
        self.filtered = (0..self.items.len())
            .filter(|&i| {
                needle.is_empty()
                    || self.items[i].label.to_ascii_lowercase().contains(&needle)
            })
            .collect();
        self.selected = 0;
        self.scroll = 0;
    }

    pub(crate) fn selected_item(&self) -> Option<&PickerItem> {
        self.filtered.get(self.selected).map(|&i| &self.items[i])
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        if self.filtered.is_empty() {
            return;
        }
        let max = self.filtered.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, max) as usize;
    }

    /// Page by the list viewport height (known from the last draw).
    pub(crate) fn page(&mut self, dir: isize) {
        let rows = (self.list_rect.height as isize).max(1);
        self.move_selection(dir * rows);
    }

    /// Map a mouse position to an index into `filtered`, if it's on a row.
    pub(crate) fn row_at(&self, pos: Position) -> Option<usize> {
        if !self.list_rect.contains(pos) {
            return None;
        }
        let idx = self.scroll + (pos.y - self.list_rect.y) as usize;
        (idx < self.filtered.len()).then_some(idx)
    }

    // ── Query editing (byte-cursor ops, mirroring the search overlay) ──

    pub(crate) fn insert_char(&mut self, ch: char) {
        let appending = self.cursor == self.query.len();
        self.query.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
        if appending {
            // An appended query can only narrow the previous matches.
            let needle = self.query.to_ascii_lowercase();
            self.filtered.retain(|&i| self.items[i].label.to_ascii_lowercase().contains(&needle));
            self.selected = 0;
            self.scroll = 0;
        } else {
            self.refilter();
        }
    }

    pub(crate) fn backspace(&mut self) {
        if self.cursor > 0 {
            let prev = self.query[..self.cursor]
                .char_indices()
                .last()
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.query.replace_range(prev..self.cursor, "");
            self.cursor = prev;
            self.refilter();
        }
    }

    pub(crate) fn delete(&mut self) {
        if self.cursor < self.query.len() {
            let ch_len = self.query[self.cursor..]
                .chars()
                .next()
                .map_or(1, |ch| ch.len_utf8());
            self.query.replace_range(self.cursor..self.cursor + ch_len, "");
            self.refilter();
        }
    }

    pub(crate) fn cursor_left(&mut self) {
        if self.cursor > 0 {
            self.cursor = self.query[..self.cursor]
                .char_indices()
                .last()
                .map(|(i, _)| i)
                .unwrap_or(0);
        }
    }

    pub(crate) fn cursor_right(&mut self) {
        if self.cursor < self.query.len() {
            let ch_len = self.query[self.cursor..]
                .chars()
                .next()
                .map_or(1, |ch| ch.len_utf8());
            self.cursor = (self.cursor + ch_len).min(self.query.len());
        }
    }

    pub(crate) fn clear_query(&mut self) {
        self.query.clear();
        self.cursor = 0;
        self.refilter();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn branch(name: &str, is_head: bool, time: i64) -> BranchInfo {
        BranchInfo {
            name: name.to_string(),
            is_head,
            relative: "1h".to_string(),
            time,
        }
    }

    fn open_test_picker() -> PickerState {
        let mut p = PickerState::default();
        // Pre-sorted by recency, current branch on top (most recent commit).
        p.open_branches(vec![
            branch("main", true, 300),
            branch("Feature/Picker", false, 200),
            branch("fix/watcher", false, 100),
        ]);
        p
    }

    #[test]
    fn open_selects_first_non_current_branch() {
        let p = open_test_picker();
        assert!(p.open);
        assert_eq!(p.filtered.len(), 3);
        // "main" is current (marked) — initial selection skips to the next
        // most recent branch so Enter toggles branches immediately.
        assert_eq!(p.selected_item().unwrap().label, "Feature/Picker");
        assert!(!p.selected_item().unwrap().marked);
    }

    #[test]
    fn filter_is_case_insensitive_and_keeps_order() {
        let mut p = open_test_picker();
        for ch in "IC".chars() {
            p.insert_char(ch);
        }
        // "IC" matches Feature/P<ic>ker only — case-insensitive on both sides.
        let labels: Vec<&str> = p.filtered.iter().map(|&i| p.items[i].label.as_str()).collect();
        assert_eq!(labels, vec!["Feature/Picker"]);
        assert_eq!(p.selected, 0);

        p.clear_query();
        let labels: Vec<&str> = p.filtered.iter().map(|&i| p.items[i].label.as_str()).collect();
        assert_eq!(labels, vec!["main", "Feature/Picker", "fix/watcher"]);
    }

    #[test]
    fn typing_resets_selection_and_backspace_restores() {
        let mut p = open_test_picker();
        p.move_selection(1);
        assert_eq!(p.selected_item().unwrap().label, "fix/watcher");
        p.insert_char('f');
        // Selection snapped to the top match after the query changed.
        assert_eq!(p.selected, 0);
        assert_eq!(p.filtered.len(), 2); // Feature/Picker, fix/watcher
        p.backspace();
        assert_eq!(p.query, "");
        assert_eq!(p.filtered.len(), 3);
    }

    #[test]
    fn inserting_inside_query_can_restore_an_excluded_branch() {
        let mut p = open_test_picker();
        p.insert_char('f');
        p.insert_char('x');
        assert!(p.filtered.is_empty());
        p.cursor_left();
        p.insert_char('i');
        assert_eq!(p.selected_item().unwrap().label, "fix/watcher");
    }

    #[test]
    fn selection_clamps_to_filtered_bounds() {
        let mut p = open_test_picker();
        p.move_selection(100);
        assert_eq!(p.selected, 2);
        p.move_selection(-100);
        assert_eq!(p.selected, 0);
        p.insert_char('z'); // no matches
        assert!(p.filtered.is_empty());
        assert!(p.selected_item().is_none());
        p.move_selection(1); // must not panic on empty
    }

    #[test]
    fn row_at_maps_click_through_scroll_offset() {
        let mut p = open_test_picker();
        p.list_rect = Rect::new(10, 5, 30, 2);
        p.scroll = 1;
        assert_eq!(p.row_at(Position { x: 12, y: 5 }), Some(1));
        assert_eq!(p.row_at(Position { x: 12, y: 6 }), Some(2));
        // Outside the list rect.
        assert_eq!(p.row_at(Position { x: 12, y: 7 }), None);
        assert_eq!(p.row_at(Position { x: 9, y: 5 }), None);
    }
}
