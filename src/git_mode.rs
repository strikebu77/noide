use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender};

use ratatui::{layout::Rect, widgets::ListState};

use crate::git::diff::DiffLoadResult;
use crate::git::log::{Commit, CommitFile};
use crate::git::GitFileStatus;
use crate::tree::Entry;

/// Number of commits to load initially. Plenty for real-world sessions and
/// still cheap on big histories — commits are only peeked, not diffed.
pub(crate) const GIT_MODE_COMMIT_LIMIT: usize = 500;

type CommitFilesLoadResult = (git2::Oid, Vec<CommitFile>);
type WorkingPreviewLoadResult = (u64, bool, Option<DiffLoadResult>);

pub(crate) enum WorkingPreviewPoll {
    Pending,
    Discarded,
    Ready(Option<DiffLoadResult>),
}


/// A visible row in the git-log pane: the synthetic staged/unstaged nodes and
/// their files, or a real commit header and the files it touched. The `staged`
/// flag on the working rows says which node they belong to.
#[derive(Clone)]
pub(crate) enum GitRow {
    /// A "Staged"/"Unstaged" pseudo-commit header, above all real commits.
    Working { staged: bool },
    /// A file/dir entry (depth 1+) belonging to an expanded working node.
    WorkingFile { staged: bool, entry: Entry },
    Commit { ci: usize },
    /// `ci` is the commit index; `entry` is the tree entry (depth 1+).
    File { ci: usize, entry: Entry },
}

impl GitRow {
    pub(crate) fn is_expandable(&self) -> bool {
        match self {
            Self::Working { .. } | Self::Commit { .. } => true,
            Self::WorkingFile { entry, .. } | Self::File { entry, .. } => entry.is_dir,
        }
    }
}

/// One of the synthetic uncommitted-changes nodes (staged = HEAD→index,
/// unstaged = index→workdir). Holds its file list plus its own expansion
/// state. Recomputed from the repo on every git refresh, since unlike a real
/// commit it is mutable.
#[derive(Default)]
pub(crate) struct WorkingNode {
    pub(crate) files: Vec<CommitFile>,
    pub(crate) expanded: bool,
    /// Sub-directory expansion state, keyed by dir rel_path. Missing = the
    /// default (expanded, like commit subtrees).
    pub(crate) dirs_expanded: HashMap<String, bool>,
    pub(crate) added: usize,
    pub(crate) removed: usize,
}

impl WorkingNode {
    /// Build a node from a freshly-loaded file list, carrying expansion state
    /// over from the previous incarnation. None when there are no changes.
    pub(crate) fn rebuilt(files: Vec<CommitFile>, prev: Option<WorkingNode>) -> Option<WorkingNode> {
        if files.is_empty() {
            return None;
        }
        let added = files.iter().map(|f| f.added).sum();
        let removed = files.iter().map(|f| f.removed).sum();
        let (expanded, dirs_expanded) = match prev {
            Some(w) => (w.expanded, w.dirs_expanded),
            None => (false, HashMap::new()),
        };
        Some(WorkingNode {
            files,
            expanded,
            dirs_expanded,
            added,
            removed,
        })
    }
}

/// A selection target stable across a rows rebuild. A working node appearing
/// or disappearing shifts every commit row's index, so selection is preserved
/// by identity (staged-flag / OID / path), never by raw index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RowIdentity {
    Working(bool),
    WorkingFile(bool, String),
    Commit(git2::Oid),
    CommitFile(git2::Oid, String),
}


#[derive(Default)]
pub(crate) struct GitModeState {
    pub(crate) active: bool,
    /// The staged (HEAD→index) and unstaged (index→workdir) pseudo-commits,
    /// each None when that side is clean. Rebuilt on every git refresh; they
    /// live above all real commits, staged first.
    pub(crate) staged: Option<WorkingNode>,
    pub(crate) unstaged: Option<WorkingNode>,
    pub(crate) commits: Vec<Commit>,
    /// Cached per-commit file lists keyed by commit index.
    pub(crate) files_cache: Vec<Option<Vec<CommitFile>>>,
    /// Whether each commit's subtree is expanded.
    pub(crate) expanded: Vec<bool>,
    /// OIDs with a requested file-list expansion that has not completed.
    /// OID keys survive unrelated row rebuilds and commit-index remaps.
    files_loading: HashSet<git2::Oid>,
    /// File-list loads waiting for the event loop to spawn them after a draw.
    pending_file_loads: VecDeque<git2::Oid>,
    /// At most one file-list worker is in flight; further requests queue.
    file_load_inflight: Option<git2::Oid>,
    file_load_rx: Option<Receiver<CommitFilesLoadResult>>,
    /// Working-header combined preview waiting to spawn (Some = staged side).
    /// The request remains set while its worker is in flight so completion can
    /// be checked against the current intent.
    working_preview_requested: Option<bool>,
    /// At most one mutable working-preview worker is in flight. A replacement
    /// request replaces intent while the old receiver holds the worker slot.
    working_preview_inflight: bool,
    working_preview_rx: Option<Receiver<WorkingPreviewLoadResult>>,
    working_preview_generation: u64,
    working_preview_worker_generation: u64,
    /// Sub-directory expansion state inside an expanded commit, keyed by
    /// (commit_idx, dir_rel_path). Missing key = collapsed (the default).
    pub(crate) dirs_expanded: std::collections::HashMap<(usize, String), bool>,
    /// Commits whose full message is expanded in the inner header. Default
    /// (absent) means collapsed — only the first few wrapped rows are shown.
    pub(crate) expanded_messages: HashSet<usize>,
    pub(crate) rows: Vec<GitRow>,
    /// Selection moved since the preview was last rebuilt. The event loop
    /// flushes this once before each draw, so a burst of queued key repeats
    /// costs one diff rebuild instead of one per key.
    pub(crate) preview_dirty: bool,
    /// Identity currently displayed in the shared preview. Refreshes of this
    /// row retain its viewport; navigating to another row starts a new view.
    pub(crate) preview_identity: Option<RowIdentity>,
    pub(crate) state: ListState,
    /// Selection at the start of wheel scrolling; unchanged selection may stay offscreen.
    pub(crate) wheel_selection: Option<usize>,
    pub(crate) list_rect: Rect,
    /// Screen rect of the inner-header "Show more/less" button, or None when
    /// the current commit's message fits without collapsing. Used by the
    /// mouse handler for click hit-testing.
    pub(crate) header_button_rect: Option<Rect>,
    /// True while the commit log or any expanded commit's file list is loading.
    /// The git-mode header uses this aggregate for its existing spinner.
    pub(crate) loading: bool,
    /// Receiver for the initial commit-list load.
    pub(crate) load_rx: Option<Receiver<Vec<Commit>>>,
    pub(crate) pending_spawn: bool,
}

impl GitModeState {
    pub(crate) fn open(&mut self) {
        self.active = true;
        // Always reload: commits may have appeared since the list was last
        // built. With an existing list the reload is a background refresh —
        // the old rows stay visible and per-commit state is remapped by OID.
        self.request_refresh();
    }

    /// Request a background reload of the commit list (external commit
    /// detected, focus regained, or git mode re-opened). No-op while a load
    /// is already in flight.
    pub(crate) fn request_refresh(&mut self) {
        if self.load_rx.is_none() {
            self.pending_spawn = true;
        }
    }

    pub(crate) fn close(&mut self) {
        self.active = false;
        self.preview_dirty = false;
        self.preview_identity = None;
        self.files_loading.clear();
        self.pending_file_loads.clear();
        self.cancel_working_preview();
    }

    /// Start the commit-load worker. Called from the event loop after the
    /// first draw has shown a spinner. `repo_root` is the repository root;
    /// returns the tx the worker should signal on completion.
    pub(crate) fn begin_load(&mut self) -> Sender<Vec<Commit>> {
        self.pending_spawn = false;
        let (tx, rx) = mpsc::channel();
        self.load_rx = Some(rx);
        self.update_loading();
        tx
    }

    /// Consume a completed load if one is ready. Returns true if rows need a
    /// rebuild. An initial load resets state and focuses the first real commit
    /// (`select_first_commit`); a refresh of an existing list remaps per-commit
    /// state by OID (see `remap_after_reload`) so expansion, caches, selection,
    /// and the open preview survive.
    pub(crate) fn try_finish_load(&mut self) -> bool {
        if let Some(rx) = &self.load_rx {
            match rx.try_recv() {
                Ok(commits) => {
                    if self.commits.is_empty() {
                        self.commits = commits;
                        self.expanded = vec![false; self.commits.len()];
                        self.files_cache = vec![None; self.commits.len()];
                        self.rebuild_rows();
                        // Initial focus on the first real commit, not the
                        // uncommitted-changes nodes that may sit above it.
                        self.select_first_commit();
                        self.preview_dirty = true;
                    } else {
                        self.remap_after_reload(commits);
                    }
                    self.load_rx = None;
                    self.update_loading();
                    return true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.load_rx = None;
                    self.preview_dirty = true;
                    self.update_loading();
                    return true;
                }
            }
        }
        self.try_finish_file_load()
    }

    /// Mark an uncached commit file list for off-thread loading. This is only a
    /// state flip; the event loop starts the actual work after the next draw.
    pub(crate) fn request_file_load(&mut self, ci: usize) -> bool {
        if self.files_cache.get(ci).and_then(Option::as_ref).is_some() {
            return false;
        }
        let Some(oid) = self.commits.get(ci).map(|commit| commit.oid) else {
            return false;
        };
        if !self.files_loading.insert(oid) {
            return false;
        }
        self.pending_file_loads.push_back(oid);
        self.update_loading();
        true
    }

    /// Begin the next queued commit-file load. The returned sender belongs to
    /// one worker. Even a cancelled worker occupies its slot until delivery or
    /// disconnection; cancellation only changes which results may be applied.
    pub(crate) fn begin_file_load(
        &mut self,
    ) -> Option<(git2::Oid, Sender<CommitFilesLoadResult>)> {
        if self.file_load_inflight.is_some() {
            return None;
        }
        while let Some(oid) = self.pending_file_loads.pop_front() {
            if !self.files_loading.contains(&oid) {
                continue;
            }
            let (tx, rx) = mpsc::channel();
            self.file_load_inflight = Some(oid);
            self.file_load_rx = Some(rx);
            return Some((oid, tx));
        }
        None
    }

    /// Cancel intent and clear the visible marker. An in-flight receiver stays
    /// until completion so re-expansion cannot spawn overlapping workers.
    pub(crate) fn cancel_file_load(&mut self, oid: git2::Oid) {
        self.files_loading.remove(&oid);
        self.pending_file_loads.retain(|pending| *pending != oid);
        self.update_loading();
    }

    /// Replace any queued or in-flight combined working diff with a request for
    /// `staged`. This is only a state flip; the event loop spawns after drawing
    /// the placeholder and spinner.
    pub(crate) fn request_working_preview(&mut self, staged: bool) {
        self.working_preview_generation = self.working_preview_generation.wrapping_add(1);
        self.working_preview_requested = Some(staged);
        self.update_loading();
    }

    pub(crate) fn begin_working_preview(
        &mut self,
    ) -> Option<(bool, u64, Sender<WorkingPreviewLoadResult>)> {
        if self.working_preview_inflight {
            return None;
        }
        let staged = self.working_preview_requested?;
        let generation = self.working_preview_generation;
        let (tx, rx) = mpsc::channel();
        self.working_preview_inflight = true;
        self.working_preview_worker_generation = generation;
        self.working_preview_rx = Some(rx);
        self.update_loading();
        Some((staged, generation, tx))
    }

    /// Cancel intent; the generation gate rejects the eventual worker result.
    /// Retaining its receiver prevents another job starting before completion.
    pub(crate) fn cancel_working_preview(&mut self) {
        if self.working_preview_requested.is_some()
            || self.working_preview_inflight
            || self.working_preview_rx.is_some()
        {
            self.working_preview_generation = self.working_preview_generation.wrapping_add(1);
        }
        self.working_preview_requested = None;
        self.update_loading();
    }

    /// Cancel when selection no longer names the requested side's header.
    pub(crate) fn cancel_working_preview_if_selection_stale(&mut self) {
        let keep = self.working_preview_requested.is_some_and(|requested| {
            matches!(
                self.current_row(),
                Some(GitRow::Working { staged }) if *staged == requested
            )
        });
        if self.working_preview_requested.is_some() && !keep {
            self.cancel_working_preview();
        }
    }

    /// Poll the mutable-preview worker. Only the current generation for the
    /// still-selected side's header is accepted; every other delivery is
    /// consumed without exposing its result to App.
    pub(crate) fn try_finish_working_preview(&mut self) -> WorkingPreviewPoll {
        let Some(rx) = &self.working_preview_rx else {
            return WorkingPreviewPoll::Pending;
        };
        match rx.try_recv() {
            Ok((generation, staged, result)) => {
                self.working_preview_rx = None;
                self.working_preview_inflight = false;
                let accept = generation == self.working_preview_generation
                    && self.working_preview_requested == Some(staged)
                    && matches!(
                        self.current_row(),
                        Some(GitRow::Working { staged: selected }) if *selected == staged
                    );
                if generation == self.working_preview_generation {
                    self.working_preview_requested = None;
                }
                self.update_loading();
                if accept {
                    WorkingPreviewPoll::Ready(result)
                } else {
                    WorkingPreviewPoll::Discarded
                }
            }
            Err(mpsc::TryRecvError::Empty) => WorkingPreviewPoll::Pending,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.working_preview_rx = None;
                self.working_preview_inflight = false;
                if self.working_preview_worker_generation == self.working_preview_generation {
                    self.working_preview_requested = None;
                }
                self.update_loading();
                WorkingPreviewPoll::Discarded
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn working_preview_pending(&self) -> bool {
        self.working_preview_requested.is_some()
    }

    fn try_finish_file_load(&mut self) -> bool {
        let Some(rx) = &self.file_load_rx else {
            return false;
        };
        match rx.try_recv() {
            Ok((oid, files)) => {
                self.file_load_rx = None;
                self.file_load_inflight = None;
                let was_loading = self.files_loading.remove(&oid);
                self.pending_file_loads.retain(|pending| *pending != oid);
                let ci = self.commits.iter().position(|commit| commit.oid == oid);
                let accept = was_loading
                    && ci.is_some_and(|ci| {
                        self.expanded.get(ci).copied().unwrap_or(false)
                            && self
                                .files_cache
                                .get(ci)
                                .is_some_and(|slot| slot.is_none())
                    });
                if accept {
                    let selection = self.selection_identity();
                    let ci = ci.unwrap();
                    self.files_cache[ci] = Some(files);
                    self.rebuild_rows();
                    self.reselect(selection);
                }
                self.update_loading();
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                if let Some(oid) = self.file_load_inflight.take() {
                    self.files_loading.remove(&oid);
                }
                self.file_load_rx = None;
                self.update_loading();
                true
            }
        }
    }

    fn update_loading(&mut self) {
        self.loading = self.load_rx.is_some()
            || !self.files_loading.is_empty()
            || self.working_preview_requested.is_some();
    }

    /// Replace the commit list with a freshly loaded one, carrying over all
    /// per-commit state from commits that still exist (matched by OID —
    /// indexes shift when new commits arrive at the top, or vanish after a
    /// rebase/amend). Selection is restored by identity (commit OID + file
    /// rel_path); the preview is left untouched when the selected identity
    /// survives — its content is keyed by OID and commits are immutable.
    fn remap_after_reload(&mut self, new_commits: Vec<Commit>) {
        // Captured against the OLD commit list; resolved against the new one
        // after the rebuild. Covers the working node too, which is untouched
        // by a commit reload but whose row indexes shift with the new commits.
        let sel_identity = self.selection_identity();

        let old_index_by_oid: HashMap<git2::Oid, usize> = self
            .commits
            .iter()
            .enumerate()
            .map(|(i, c)| (c.oid, i))
            .collect();

        let mut old_files = std::mem::take(&mut self.files_cache);
        let old_expanded = std::mem::take(&mut self.expanded);
        let old_dirs = std::mem::take(&mut self.dirs_expanded);
        let old_msgs = std::mem::take(&mut self.expanded_messages);

        let mut old_to_new: HashMap<usize, usize> = HashMap::new();
        self.expanded = Vec::with_capacity(new_commits.len());
        self.files_cache = Vec::with_capacity(new_commits.len());
        for (ni, c) in new_commits.iter().enumerate() {
            match old_index_by_oid.get(&c.oid) {
                Some(&oi) => {
                    old_to_new.insert(oi, ni);
                    self.expanded.push(old_expanded.get(oi).copied().unwrap_or(false));
                    self.files_cache
                        .push(old_files.get_mut(oi).and_then(Option::take));
                }
                None => {
                    self.expanded.push(false);
                    self.files_cache.push(None);
                }
            }
        }
        // File-list loads are keyed by immutable OID, not the old commit index.
        // Keep only loads whose commit survived and remains expanded; canceling
        // stale intent rejects delivery. The receiver still holds the worker
        // slot until completion, including after an amend/rebase.
        let expanded_oids: HashSet<git2::Oid> = new_commits
            .iter()
            .zip(&self.expanded)
            .filter_map(|(commit, expanded)| (*expanded).then_some(commit.oid))
            .collect();
        self.files_loading
            .retain(|oid| expanded_oids.contains(oid));
        self.pending_file_loads
            .retain(|oid| expanded_oids.contains(oid));
        self.update_loading();
        self.dirs_expanded = old_dirs
            .into_iter()
            .filter_map(|((oi, path), v)| old_to_new.get(&oi).map(|&ni| ((ni, path), v)))
            .collect();
        self.expanded_messages = old_msgs
            .into_iter()
            .filter_map(|oi| old_to_new.get(&oi).copied())
            .collect();
        self.commits = new_commits;
        self.rebuild_rows();
        // Selected commit gone (rebase/amend) → reselect falls back to the top
        // and flags a preview rebuild; a surviving identity keeps its place,
        // and its OID-keyed preview needs no invalidation (commits immutable).
        self.reselect(sel_identity);
    }

    /// Rebuild the visible rows list from the working nodes + commits +
    /// expansion state. The staged node sits at the very top, then unstaged,
    /// then all real commits. Built into a local so the working-node reads
    /// don't alias the `self.rows` writes.
    pub(crate) fn rebuild_rows(&mut self) {
        let mut rows: Vec<GitRow> = Vec::new();
        for staged in [true, false] {
            if let Some(w) = self.working_node(staged) {
                rows.push(GitRow::Working { staged });
                if w.expanded {
                    for e in build_working_entries(&w.files, &w.dirs_expanded) {
                        rows.push(GitRow::WorkingFile { staged, entry: e });
                    }
                }
            }
        }
        for ci in 0..self.commits.len() {
            rows.push(GitRow::Commit { ci });
            if self.expanded.get(ci).copied().unwrap_or(false) {
                if let Some(Some(files)) = self.files_cache.get(ci) {
                    for e in build_commit_entries(ci, files, &self.dirs_expanded) {
                        rows.push(GitRow::File { ci, entry: e });
                    }
                }
            }
        }
        self.rows = rows;
    }

    pub(crate) fn current_row(&self) -> Option<&GitRow> {
        self.state.selected().and_then(|i| self.rows.get(i))
    }

    /// A header row drives list paging (PageUp/PageDown) rather than diff
    /// scrolling — true for the working nodes and real commit headers alike.
    pub(crate) fn current_row_is_commit_header(&self) -> bool {
        matches!(
            self.current_row(),
            Some(GitRow::Commit { .. }) | Some(GitRow::Working { .. })
        )
    }

    /// Commit index the inner header is showing details for: the current
    /// row when it's a commit, or the parent commit when it's a file. None
    /// for the working nodes (they have no commit identity / message).
    pub(crate) fn header_commit_index(&self) -> Option<usize> {
        match self.current_row()? {
            GitRow::Commit { ci } | GitRow::File { ci, .. } => Some(*ci),
            GitRow::Working { .. } | GitRow::WorkingFile { .. } => None,
        }
    }

    /// The staged or unstaged node.
    pub(crate) fn working_node(&self, staged: bool) -> Option<&WorkingNode> {
        if staged { self.staged.as_ref() } else { self.unstaged.as_ref() }
    }

    fn working_node_mut(&mut self, staged: bool) -> Option<&mut WorkingNode> {
        if staged { self.staged.as_mut() } else { self.unstaged.as_mut() }
    }

    /// List index of the given side's working-node header row, if present.
    pub(crate) fn working_header_index(&self, staged: bool) -> Option<usize> {
        self.rows
            .iter()
            .position(|r| matches!(r, GitRow::Working { staged: s } if *s == staged))
    }

    pub(crate) fn is_header_expanded(&self, ci: usize) -> bool {
        self.expanded_messages.contains(&ci)
    }

    pub(crate) fn toggle_header_expanded(&mut self, ci: usize) {
        if !self.expanded_messages.insert(ci) {
            self.expanded_messages.remove(&ci);
        }
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let cur = self.state.selected().unwrap_or(0) as isize;
        let total = self.rows.len() as isize;
        let new = (cur + delta).clamp(0, total - 1) as usize;
        self.state.select(Some(new));
        self.cancel_working_preview_if_selection_stale();
    }

    /// Rendered height, in terminal rows, of the list item at index `i`.
    /// Commit headers render across two lines (subject, then metadata);
    /// file names wrap to the current pane width. Variable-height items mean
    /// mouse hit-testing, scroll clamping, and paging must consult this
    /// instead of assuming one line per row.
    pub(crate) fn row_height(&self, i: usize) -> u16 {
        match self.rows.get(i) {
            Some(GitRow::Commit { .. }) | Some(GitRow::Working { .. }) => 2,
            Some(GitRow::File { entry, .. } | GitRow::WorkingFile { entry, .. }) =>
                crate::ui::git_mode::render_file_row(entry, false, self.list_rect.width as usize)
                    .height().min(u16::MAX as usize) as u16,
            _ => 1,
        }
    }

    /// Map a click `line` terminal rows below the top of the list viewport to
    /// the row index it lands on, accounting for the current scroll offset and
    /// the per-row heights. None if the click is past the last row.
    pub(crate) fn row_at_line(&self, line: usize) -> Option<usize> {
        let mut acc = 0usize;
        for i in self.state.offset()..self.rows.len() {
            acc += self.row_height(i) as usize;
            if line < acc {
                return Some(i);
            }
        }
        None
    }

    /// Largest scroll offset that still fills the viewport from the bottom —
    /// scrolling past it would leave blank rows below the last commit.
    pub(crate) fn max_scroll_offset(&self) -> usize {
        let vh = self.list_rect.height as usize;
        if vh == 0 {
            return 0;
        }
        let mut acc = 0usize;
        for i in (0..self.rows.len()).rev() {
            acc += self.row_height(i) as usize;
            if acc >= vh {
                return i;
            }
        }
        0
    }

    /// Scroll offset (index of the first rendered row) keeping the selection
    /// visible with up to 3 rows of padding (clamped to what the window can
    /// afford around the cursor), honouring the variable per-row heights.
    /// The git-mode mirror of `ui/helpers::list_scroll_offset` — it lets
    /// `draw_commit_list` build only the on-screen rows instead of one
    /// `ListItem` per commit per frame, and is written back into `state` so
    /// mouse hit-testing (`row_at_line`) keeps lining up.
    pub(crate) fn list_scroll_offset(&self, height: usize) -> usize {
        let total = self.rows.len();
        if total == 0 || height == 0 {
            return 0;
        }
        if self.wheel_selection.is_some() && self.wheel_selection == self.state.selected() {
            return self.state.offset().min(self.max_scroll_offset());
        }
        let sel = self.state.selected().unwrap_or(0).min(total - 1);
        // Padding can't exceed the room around the cursor in the window —
        // the variable-height mirror of the `pad ≤ (height-1)/2` clamp in
        // `ui/helpers::list_scroll_offset`. Without it, a short viewport
        // (the stacked layout's 8-line list holds four 2-line commit rows)
        // makes the padded target eat the whole window, pinning the cursor
        // to the top edge on every Down step (bottom edge on Up).
        let mut pad = 3usize;
        while pad > 0 {
            let lines: usize = (sel.saturating_sub(pad)..=(sel + pad).min(total - 1))
                .map(|i| self.row_height(i) as usize)
                .sum();
            if lines <= height {
                break;
            }
            pad -= 1;
        }
        let max_offset = self.max_scroll_offset();
        let mut offset = self.state.offset().min(max_offset);
        // Pull the window up if the cursor is at/above the top padding band.
        if sel < offset.saturating_add(pad) {
            offset = sel.saturating_sub(pad);
        }
        // Push the window down until the padded target row fits fully on
        // screen: `fit_from` is the smallest offset from which rows
        // `fit_from..=target` all fit within `height` terminal lines.
        let target = (sel + pad).min(total - 1);
        let mut acc = 0usize;
        let mut fit_from = target;
        for i in (0..=target).rev() {
            acc += self.row_height(i) as usize;
            if acc > height {
                break;
            }
            fit_from = i;
        }
        // `fit_from` (the selected row must be fully visible) outranks
        // `max_offset` (don't scroll past the point that fills the viewport
        // from the bottom). A short trailing row — a 1-line file row under an
        // expanded last commit, or an odd viewport height that the 2-line
        // commit rows can't tile — makes `fit_from` exceed `max_offset`, and
        // clamping down to `max_offset` would push the selected row back off
        // the bottom edge (hidden, or clipped to one line). Raise the cap to
        // `fit_from` in that case; a blank tail line is the right trade for a
        // visible cursor. When they don't conflict (`fit_from <= max_offset`)
        // this is exactly `.min(max_offset)`.
        offset.max(fit_from).min(max_offset.max(fit_from))
    }

    /// Number of rows that fit in the viewport at the current offset — the
    /// PageUp/PageDown step, so one page maps to roughly one screen even with
    /// two-line commit rows mixed in.
    pub(crate) fn visible_row_count(&self) -> usize {
        let vh = self.list_rect.height as usize;
        let mut acc = 0usize;
        let mut count = 0usize;
        for i in self.state.offset()..self.rows.len() {
            acc += self.row_height(i) as usize;
            if acc > vh {
                break;
            }
            count += 1;
        }
        count.max(1)
    }

    /// Toggle expansion of the currently-selected commit (or collapse its
    /// parent if a file is selected).
    pub(crate) fn toggle_selected(&mut self) -> Option<usize> {
        let sel = self.state.selected()?;
        let row = self.rows.get(sel)?.clone();
        match row {
            GitRow::Working { staged } => {
                if let Some(w) = self.working_node_mut(staged) {
                    w.expanded = !w.expanded;
                }
                self.rebuild_rows();
                Some(self.working_header_index(staged).unwrap_or(sel))
            }
            GitRow::WorkingFile { staged, entry } => {
                if entry.is_dir {
                    if let Some(w) = self.working_node_mut(staged) {
                        // Default matches the renderer (`build_entry_tree` →
                        // expanded), so the first toggle on an auto-expanded
                        // dir actually collapses it instead of no-opping.
                        let was = w.dirs_expanded.get(&entry.rel_path).copied().unwrap_or(true);
                        w.dirs_expanded.insert(entry.rel_path.clone(), !was);
                    }
                    self.rebuild_rows();
                    let new_sel = self.rows.iter().position(|r| {
                        matches!(r, GitRow::WorkingFile { staged: s, entry: e } if *s == staged && e.rel_path == entry.rel_path)
                    });
                    Some(new_sel.unwrap_or(sel))
                } else {
                    None
                }
            }
            GitRow::Commit { ci } => {
                let was = self.expanded.get(ci).copied().unwrap_or(false);
                self.expanded[ci] = !was;
                if was {
                    if let Some(oid) = self.commits.get(ci).map(|commit| commit.oid) {
                        self.cancel_file_load(oid);
                    }
                }
                self.rebuild_rows();
                Some(self.commit_header_index(ci).unwrap_or(sel))
            }
            GitRow::File { ci, entry } => {
                if entry.is_dir {
                    let key = (ci, entry.rel_path.clone());
                    // Default matches the renderer (expanded), so → toggles an
                    // auto-expanded dir closed rather than no-opping.
                    let was = self.dirs_expanded.get(&key).copied().unwrap_or(true);
                    self.dirs_expanded.insert(key, !was);
                    self.rebuild_rows();
                    let new_sel = self
                        .rows
                        .iter()
                        .position(|r| matches!(r, GitRow::File { ci: c, entry: e } if *c == ci && e.rel_path == entry.rel_path));
                    Some(new_sel.unwrap_or(sel))
                } else {
                    None
                }
            }
        }
    }

    /// Collapse the currently selected row's parent: file → its commit; commit → no-op.
    pub(crate) fn collapse_to_parent(&mut self) -> Option<usize> {
        let sel = self.state.selected()?;
        let row = self.rows.get(sel)?.clone();
        match row {
            GitRow::WorkingFile { staged, entry } => {
                if entry.depth > 1 {
                    let parent = parent_path(&entry.rel_path);
                    if !parent.is_empty() {
                        if let Some(w) = self.working_node_mut(staged) {
                            w.dirs_expanded.insert(parent.clone(), false);
                        }
                        self.rebuild_rows();
                        let new = self.rows.iter().position(|r| {
                            matches!(r, GitRow::WorkingFile { staged: s, entry: e } if *s == staged && e.rel_path == parent)
                        });
                        return Some(new.unwrap_or(sel));
                    }
                }
                if let Some(w) = self.working_node_mut(staged) {
                    w.expanded = false;
                }
                self.rebuild_rows();
                Some(self.working_header_index(staged).unwrap_or(sel))
            }
            GitRow::File { ci, entry } => {
                if entry.depth > 1 {
                    // Collapse the immediate parent directory.
                    let parent = parent_path(&entry.rel_path);
                    if !parent.is_empty() {
                        self.dirs_expanded.insert((ci, parent.clone()), false);
                        self.rebuild_rows();
                        let new = self.rows.iter().position(|r| {
                            matches!(r, GitRow::File { ci: c, entry: e } if *c == ci && e.rel_path == parent)
                        });
                        return Some(new.unwrap_or(sel));
                    }
                }
                self.expanded[ci] = false;
                self.rebuild_rows();
                Some(self.commit_header_index(ci).unwrap_or(sel))
            }
            GitRow::Working { .. } | GitRow::Commit { .. } => None,
        }
    }

    /// Find the list index of the given commit's header row.
    pub(crate) fn commit_header_index(&self, ci: usize) -> Option<usize> {
        self.rows.iter().position(|r| matches!(r, GitRow::Commit { ci: c } if *c == ci))
    }

    /// Capture the current selection as a rebuild-stable identity (OID / path),
    /// so it can be restored after `rebuild_rows` shifts indexes — e.g. when
    /// the working node appears or disappears.
    pub(crate) fn selection_identity(&self) -> Option<RowIdentity> {
        match self.current_row()? {
            GitRow::Working { staged } => Some(RowIdentity::Working(*staged)),
            GitRow::WorkingFile { staged, entry } => {
                Some(RowIdentity::WorkingFile(*staged, entry.rel_path.clone()))
            }
            GitRow::Commit { ci } => self.commits.get(*ci).map(|c| RowIdentity::Commit(c.oid)),
            GitRow::File { ci, entry } => self
                .commits
                .get(*ci)
                .map(|c| RowIdentity::CommitFile(c.oid, entry.rel_path.clone())),
        }
    }

    /// Reselect the row matching `id` after a rebuild. Falls back to the top
    /// (and flags a preview rebuild) when the target is gone — e.g. the
    /// working node went clean, or its file was committed away.
    pub(crate) fn reselect(&mut self, id: Option<RowIdentity>) {
        let idx = id.and_then(|id| match id {
            RowIdentity::Working(staged) => self.working_header_index(staged),
            RowIdentity::WorkingFile(staged, p) => self.rows.iter().position(|r| {
                matches!(r, GitRow::WorkingFile { staged: s, entry } if *s == staged && entry.rel_path == p)
            }),
            RowIdentity::Commit(oid) => {
                let ci = self.commits.iter().position(|c| c.oid == oid)?;
                self.commit_header_index(ci)
            }
            RowIdentity::CommitFile(oid, p) => {
                let ci = self.commits.iter().position(|c| c.oid == oid)?;
                self.rows.iter().position(|r| {
                    matches!(r, GitRow::File { ci: c, entry } if *c == ci && entry.rel_path == p)
                })
            }
        });
        match idx {
            Some(i) => {
                crate::util::reselect_with_scroll(&mut self.state, Some(i));
                self.cancel_working_preview_if_selection_stale();
            }
            None => {
                self.state
                    .select(if self.rows.is_empty() { None } else { Some(0) });
                self.preview_dirty = true;
                self.cancel_working_preview_if_selection_stale();
            }
        }
    }

    /// Initial git-mode focus: the first real commit, skipping the
    /// uncommitted-changes pseudo-nodes that sit above it. While the commit
    /// list is still streaming in there is no commit row yet, so this rests on
    /// the top row and `try_finish_load` re-runs it once the commits arrive.
    /// Falls back to the top when the history has no commits (a fresh repo
    /// whose only rows are working nodes), and to None when there are no rows.
    pub(crate) fn select_first_commit(&mut self) {
        let idx = self
            .rows
            .iter()
            .position(|r| matches!(r, GitRow::Commit { .. }))
            .or_else(|| (!self.rows.is_empty()).then_some(0));
        self.state.select(idx);
        self.cancel_working_preview_if_selection_stale();
    }

}

/// The immediate parent dir of a rel_path ("" at the top level).
fn parent_path(rel_path: &str) -> String {
    rel_path
        .rsplit_once('/')
        .map(|(p, _)| p.to_owned())
        .unwrap_or_default()
}

/// Flatten a changed-file list into the `(rel_path, status, stat)` triples the
/// staged-tree builder consumes.
fn flatten_files(files: &[CommitFile]) -> Vec<(String, GitFileStatus, Option<(usize, usize)>)> {
    files
        .iter()
        .map(|f| (f.rel_path.clone(), f.status, Some((f.added, f.removed))))
        .collect()
}

/// Build the depth-1+ entry tree from a flat changed-file list, expanding each
/// directory when `dir_expanded(rel_path)` is true. Shared by the commit and
/// working-tree trees, which differ only in how they key expansion state.
fn build_entry_tree(
    flat: &[(String, GitFileStatus, Option<(usize, usize)>)],
    dir_expanded: impl Fn(&str) -> bool,
) -> Vec<Entry> {
    crate::tree::build_changed_tree(flat, 1, dir_expanded)
}

/// Build the hierarchical entry list for one commit's file list, honouring
/// per-commit directory-expansion state.
fn build_commit_entries(
    ci: usize,
    files: &[CommitFile],
    dirs_expanded: &std::collections::HashMap<(usize, String), bool>,
) -> Vec<Entry> {
    let flat = flatten_files(files);
    build_entry_tree(&flat, |rel| {
        dirs_expanded.get(&(ci, rel.to_owned())).copied().unwrap_or(true)
    })
}

/// Build the hierarchical entry list for the working node's file list,
/// honouring its (path-keyed) directory-expansion state.
fn build_working_entries(
    files: &[CommitFile],
    dirs_expanded: &std::collections::HashMap<String, bool>,
) -> Vec<Entry> {
    let flat = flatten_files(files);
    build_entry_tree(&flat, |rel| dirs_expanded.get(rel).copied().unwrap_or(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::diff::placeholder_diff_result;

    fn oid(byte: u8) -> git2::Oid {
        git2::Oid::from_bytes(&[byte; 20]).unwrap()
    }

    fn commit(oid: git2::Oid) -> Commit {
        Commit {
            oid,
            short: oid.to_string()[..7].to_owned(),
            subject: "commit".to_owned(),
            body: String::new(),
            author: "author".to_owned(),
            email: "a@example.com".to_owned(),
            relative: "0s".to_owned(),
        }
    }

    fn state_with_commits(oids: &[git2::Oid]) -> GitModeState {
        let mut state = GitModeState {
            commits: oids.iter().copied().map(commit).collect(),
            expanded: vec![false; oids.len()],
            files_cache: vec![None; oids.len()],
            ..GitModeState::default()
        };
        state.rebuild_rows();
        state.state.select((!state.rows.is_empty()).then_some(0));
        state
    }

    fn file(rel_path: &str) -> CommitFile {
        CommitFile {
            rel_path: rel_path.to_owned(),
            status: GitFileStatus::Modified,
            added: 1,
            removed: 1,
        }
    }

    #[test]
    fn collapse_during_file_load_clears_marker_and_drops_result() {
        let target = oid(1);
        let mut state = state_with_commits(&[target]);
        assert!(state.request_file_load(0));
        state.toggle_selected(); // expand
        state.rebuild_rows(); // unrelated rebuild must not lose loading state
        assert!(state.loading);
        assert!(state.files_loading.contains(&target));

        let (started_oid, tx) = state.begin_file_load().unwrap();
        assert_eq!(started_oid, target);
        state.toggle_selected(); // collapse while worker is in flight

        assert!(!state.loading, "collapse must clear the visible loading marker");
        assert!(!state.files_loading.contains(&target));
        assert!(state.begin_file_load().is_none());
        tx.send((target, vec![file("stale.rs")])).unwrap();
        assert!(state.try_finish_file_load());
        assert!(state.file_load_rx.is_none());
        assert!(state.files_cache[0].is_none());
    }

    #[test]
    fn oid_vanishing_during_file_load_drops_result() {
        let vanished = oid(2);
        let survivor = oid(3);
        let mut state = state_with_commits(&[vanished]);
        state.request_file_load(0);
        state.toggle_selected();
        let (_, tx) = state.begin_file_load().unwrap();

        state.remap_after_reload(vec![commit(survivor)]);

        assert!(!state.loading);
        assert!(!state.files_loading.contains(&vanished));
        assert!(state.begin_file_load().is_none());
        tx.send((vanished, vec![file("stale.rs")])).unwrap();
        assert!(state.try_finish_file_load());
        assert!(state.file_load_rx.is_none());
        assert_eq!(state.commits[0].oid, survivor);
        assert!(state.files_cache[0].is_none());
    }

    #[test]
    fn cancelled_workers_hold_slots_and_latest_request_survives() {
        let mut state = state_with_commits(&[oid(1), oid(2)]);
        state.request_file_load(0);
        let (_, first) = state.begin_file_load().unwrap();
        state.cancel_file_load(oid(1));
        state.request_file_load(1);
        assert!(state.begin_file_load().is_none());
        first.send((oid(1), vec![file("stale")])).unwrap();
        state.try_finish_file_load();
        assert!(state.files_cache[0].is_none());
        assert_eq!(state.begin_file_load().unwrap().0, oid(2));

        state.rows = vec![GitRow::Working { staged: true }];
        state.state.select(Some(0));
        state.request_working_preview(false);
        let (side, generation, first) = state.begin_working_preview().unwrap();
        state.cancel_working_preview();
        state.request_working_preview(true);
        assert!(state.begin_working_preview().is_none());
        first.send((generation, side, Some(placeholder_diff_result("first")))).unwrap();
        assert!(matches!(state.try_finish_working_preview(), WorkingPreviewPoll::Discarded));
        let (side, generation, latest) = state.begin_working_preview().unwrap();
        assert!(side);
        latest.send((generation, side, Some(placeholder_diff_result("latest")))).unwrap();
        assert!(matches!(state.try_finish_working_preview(), WorkingPreviewPoll::Ready(Some(_))));

        state.request_working_preview(false);
        let (_, _, abandoned) = state.begin_working_preview().unwrap();
        state.close();
        state.request_working_preview(true);
        assert!(state.begin_working_preview().is_none());
        drop(abandoned);
        assert!(matches!(state.try_finish_working_preview(), WorkingPreviewPoll::Discarded));
        assert!(state.begin_working_preview().unwrap().0);
    }
}
