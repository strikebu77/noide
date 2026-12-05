use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use ratatui::{layout::Rect, widgets::ListState};

use crate::git::diff::DiffLoadResult;
use crate::git::log::{Commit, CommitFile};
use crate::tree::Entry;
use crate::ui::helpers::{list_row_at_line, max_list_offset, wrapped_scroll_offset};

/// Number of commits to load initially. Plenty for real-world sessions and
/// still cheap on big histories — commits are only peeked, not diffed.
pub(crate) const GIT_MODE_COMMIT_LIMIT: usize = 500;

pub(crate) enum CommitBatch {
    First(Vec<Commit>),
    Remaining(Vec<Commit>),
    Complete(Vec<Commit>),
}

struct HistoryLoad {
    rx: Receiver<CommitBatch>,
    stale: bool,
    started: Instant,
}

pub(crate) fn load_history(root: &Path, initial: bool, tx: Sender<CommitBatch>) {
    let mut batch = Vec::new();
    let mut sent_first = false;
    crate::git::log::visit_commits(root, GIT_MODE_COMMIT_LIMIT, |commit| {
        batch.push(commit);
        if initial && !sent_first && batch.len() == crate::git::log::FIRST_SCREEN_COMMITS {
            let _ = tx.send(CommitBatch::First(std::mem::take(&mut batch)));
            sent_first = true;
        }
    });
    let _ = tx.send(if sent_first { CommitBatch::Remaining(batch) } else { CommitBatch::Complete(batch) });
}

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
    fn depth(&self) -> usize {
        match self {
            Self::Working { .. } | Self::Commit { .. } => 0,
            Self::WorkingFile { entry, .. } | Self::File { entry, .. } => entry.depth,
        }
    }
}

/// One of the synthetic uncommitted-changes nodes (staged = HEAD→index,
/// unstaged = index→workdir). Holds its file list plus its own expansion
/// state. Recomputed from the repo on every git refresh, since unlike a real
/// commit it is mutable.
#[derive(Default)]
pub(crate) struct WorkingNode {
    pub(crate) files: std::sync::Arc<Vec<CommitFile>>,
    pub(crate) expanded: bool,
    /// Directories start expanded inside both working and committed trees.
    pub(crate) collapsed_dirs: HashSet<String>,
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
        Some(Self { files: std::sync::Arc::new(files), added, removed, ..prev.unwrap_or_default() })
    }
}

#[derive(Default)]
pub(crate) struct CommitView {
    pub(crate) files: Option<Vec<CommitFile>>,
    pub(crate) expanded: bool,
    pub(crate) message_expanded: bool,
    collapsed_dirs: HashSet<String>,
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
    /// A search jump outside the current page can append one commit to the log.
    extra_commit: Option<git2::Oid>,
    /// Immutable file lists and expansion choices follow commits across reloads.
    pub(crate) views: HashMap<git2::Oid, CommitView>,
    /// OIDs with a requested file-list expansion that has not completed.
    /// OID keys survive unrelated row rebuilds and commit-index remaps.
    files_loading: HashSet<git2::Oid>,
    /// File-list loads waiting for the event loop to spawn them after a draw.
    pending_file_loads: VecDeque<git2::Oid>,
    /// At most one file-list worker is in flight; further requests queue.
    file_load_rx: Option<(git2::Oid, Receiver<CommitFilesLoadResult>)>,
    /// Working-header combined preview waiting to spawn (Some = staged side).
    /// The request remains set while its worker is in flight so completion can
    /// be checked against the current intent.
    working_preview_requested: Option<bool>,
    /// At most one mutable working-preview worker is in flight. A replacement
    /// request replaces intent while the old receiver holds the worker slot.
    working_preview_rx: Option<(u64, Receiver<WorkingPreviewLoadResult>)>,
    working_preview_generation: u64,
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
    /// Wrapped lines for the current commit header, keyed by commit and pane size.
    pub(crate) message_layout: Option<crate::ui::git_mode::CommitMessageLayout>,
    worktree: Option<PathBuf>,
    load_rx: Option<HistoryLoad>,
    pub(crate) pending_spawn: bool,
}

impl GitModeState {
    pub(crate) fn can_refresh_unstaged_path(&self, path: &str) -> bool {
        match self.current_row() {
            Some(GitRow::WorkingFile { staged: false, entry, .. }) => !entry.is_dir && entry.rel_path == path,
            Some(GitRow::Working { staged: false }) => self.unstaged.as_ref().is_some_and(|node| {
                // Large combined diffs share the pending reconciliation so a
                // burst of writes doesn't build the entire preview twice.
                node.files.len() <= crate::git::status::paths::PATH_LIMIT
                    && node.files.binary_search_by(|f| f.rel_path.as_str().cmp(path)).is_ok()
            }),
            _ => false,
        }
    }

    pub(crate) fn set_worktree(&mut self, root: Option<&Path>) {
        if self.worktree.as_deref() == root { return; }
        self.worktree = root.map(Path::to_owned);
        if let Some(load) = &mut self.load_rx { load.stale = true; }
        self.commits.clear();
        self.message_layout = None;
        self.extra_commit = None;
        self.views.clear();
        self.staged = None;
        self.unstaged = None;
        self.rows.clear();
        self.state.select(None);
        self.files_loading.clear();
        self.pending_file_loads.clear();
        self.cancel_working_preview();
        self.preview_identity = None;
        if self.active {
            self.preview_dirty = true;
            self.request_refresh();
        }
    }

    pub(crate) fn open(&mut self, root: &Path) {
        self.set_worktree(Some(root));
        self.active = true;
        self.request_refresh();
    }

    /// Coalesce changes that arrive while a history walk is in flight.
    pub(crate) fn request_refresh(&mut self) {
        self.pending_spawn = true;
    }

    pub(crate) fn ready_for_load(&self) -> bool {
        self.active && self.pending_spawn && self.load_rx.is_none()
    }

    pub(crate) fn close(&mut self) {
        self.active = false;
        self.pending_spawn = false;
        self.preview_dirty = false;
        self.preview_identity = None;
        self.files_loading.clear();
        self.pending_file_loads.clear();
        self.cancel_working_preview();
        if self.remove_extra_commit() {
            self.rebuild_rows();
        }
    }

    /// Reserve the worker slot for this worktree until its final batch arrives.
    pub(crate) fn begin_load(&mut self) -> Sender<CommitBatch> {
        self.pending_spawn = false;
        let (tx, rx) = mpsc::channel();
        self.load_rx = Some(HistoryLoad { rx, stale: false, started: Instant::now() });
        tx
    }

    pub(crate) fn waiting_for_rows(&self) -> bool {
        self.active && (self.load_rx.is_some() || self.file_load_rx.is_some())
    }

    /// First-time syntax detection can take tens of milliseconds in one call.
    /// Let a short history walk reach the terminal first. On a slow walk the
    /// current diff still starts highlighting after this initial interval.
    pub(crate) fn prioritize_history(&self) -> bool {
        self.active && self.load_rx.as_ref().is_some_and(|load| {
            !load.stale && load.started.elapsed() < Duration::from_millis(32)
        })
    }

    /// Wait up to one input slice for new rows. The first batch focuses the
    /// latest commit. Later rows append in order, and refreshes remap by OID.
    pub(crate) fn finish_load(&mut self, wait: Duration) -> bool {
        let Some(load) = &self.load_rx else { return self.finish_file_load(wait) };
        let current = !load.stale;
        let batch = match load.rx.recv_timeout(wait) {
            Ok(batch) => batch,
            Err(mpsc::RecvTimeoutError::Timeout) => return self.finish_file_load(Duration::ZERO),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.load_rx = None;
                self.preview_dirty |= current;
                return true;
            }
        };
        if !matches!(batch, CommitBatch::First(_)) {
            self.load_rx = None;
        }
        if !current {
            return true;
        }
        match batch {
            CommitBatch::Remaining(commits) if self.extra_commit.is_some() => {
                let mut page = self.commits[..self.commits.len() - 1].to_vec();
                page.extend(commits);
                self.remap_after_reload(page);
            }
            CommitBatch::Remaining(commits) => {
                // New rows follow the first screen. Its selection, expanded
                // trees and preview can all stay where the user left them.
                let first = self.commits.len();
                self.commits.extend(commits);
                self.rows.extend((first..self.commits.len()).map(|ci| GitRow::Commit { ci }));
            }
            CommitBatch::First(commits) | CommitBatch::Complete(commits) if self.commits.is_empty() => {
                self.commits = commits;
                self.rebuild_rows();
                self.select_first_commit();
                self.preview_dirty = true;
            }
            CommitBatch::First(commits) | CommitBatch::Complete(commits) => self.remap_after_reload(commits),
        }
        true
    }

    /// Begin the next queued commit-file load. The returned sender belongs to
    /// one worker. Even a cancelled worker occupies its slot until delivery or
    /// disconnection; cancellation only changes which results may be applied.
    pub(crate) fn begin_file_load(
        &mut self,
    ) -> Option<(git2::Oid, Sender<CommitFilesLoadResult>)> {
        if self.file_load_rx.is_some() {
            return None;
        }
        while let Some(oid) = self.pending_file_loads.pop_front() {
            if !self.files_loading.contains(&oid) {
                continue;
            }
            let (tx, rx) = mpsc::channel();
            self.file_load_rx = Some((oid, rx));
            return Some((oid, tx));
        }
        None
    }

    /// Cancel intent and clear the visible marker. An in-flight receiver stays
    /// until completion so re-expansion cannot spawn overlapping workers.
    pub(crate) fn cancel_file_load(&mut self, oid: git2::Oid) {
        self.files_loading.remove(&oid);
        self.pending_file_loads.retain(|pending| *pending != oid);
    }

    /// Replace any queued or in-flight combined working diff with a request for
    /// `staged`. This is only a state flip; the event loop spawns after drawing
    /// the placeholder and spinner.
    pub(crate) fn request_working_preview(&mut self, staged: bool) {
        self.working_preview_generation = self.working_preview_generation.wrapping_add(1);
        self.working_preview_requested = Some(staged);
    }

    pub(crate) fn begin_working_preview(
        &mut self,
    ) -> Option<(bool, u64, Sender<WorkingPreviewLoadResult>)> {
        if self.working_preview_rx.is_some() {
            return None;
        }
        let staged = self.working_preview_requested?;
        let generation = self.working_preview_generation;
        let (tx, rx) = mpsc::channel();
        self.working_preview_rx = Some((generation, rx));
        Some((staged, generation, tx))
    }

    /// Cancel intent; the generation gate rejects the eventual worker result.
    /// Retaining its receiver prevents another job starting before completion.
    pub(crate) fn cancel_working_preview(&mut self) {
        self.working_preview_generation = self.working_preview_generation.wrapping_add(1);
        self.working_preview_requested = None;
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
        let Some((started, rx)) = &self.working_preview_rx else {
            return WorkingPreviewPoll::Pending;
        };
        let (generation, delivery) = match rx.try_recv() {
            Ok((generation, side, result)) => (generation, Some((side, result))),
            Err(mpsc::TryRecvError::Empty) => return WorkingPreviewPoll::Pending,
            Err(mpsc::TryRecvError::Disconnected) => (*started, None),
        };
        self.working_preview_rx = None;
        if generation == self.working_preview_generation {
            let requested = self.working_preview_requested.take();
            if let Some((side, result)) = delivery && requested == Some(side)
                && matches!(self.current_row(), Some(GitRow::Working { staged }) if *staged == side)
            {
                return WorkingPreviewPoll::Ready(result);
            }
        }
        WorkingPreviewPoll::Discarded
    }

    #[cfg(test)]
    pub(crate) fn working_preview_pending(&self) -> bool {
        self.working_preview_requested.is_some()
    }

    fn finish_file_load(&mut self, wait: Duration) -> bool {
        let Some((started, rx)) = &self.file_load_rx else { return false };
        let oid = *started;
        let files = match rx.recv_timeout(wait) {
            Ok((id, files)) if id == oid => Some(files),
            Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => return false,
        };
        self.file_load_rx = None;
        let requested = self.files_loading.remove(&oid);
        if files.is_some() {
            self.pending_file_loads.retain(|pending| *pending != oid);
        }
        if requested
            && let Some(files) = files
            && self.views.get(&oid).is_some_and(|v| v.expanded && v.files.is_none())
        {
            let selection = self.selection_identity();
            self.views.get_mut(&oid).unwrap().files = Some(files);
            self.rebuild_rows();
            self.reselect(selection);
        }
        true
    }

    pub(crate) fn loading(&self) -> bool {
        self.pending_spawn || self.load_rx.is_some() || !self.files_loading.is_empty() || self.working_preview_requested.is_some()
    }

    fn remap_after_reload(&mut self, mut commits: Vec<Commit>) {
        let selection = self.selection_identity();
        let mut live: HashSet<_> = commits.iter().map(|commit| commit.oid).collect();
        if let Some(oid) = self.extra_commit {
            if live.insert(oid) {
                commits.push(self.commits.last().unwrap().clone());
            } else {
                self.extra_commit = None;
            }
        }
        self.views.retain(|oid, _| live.contains(oid));
        self.files_loading.retain(|oid| self.views.get(oid).is_some_and(|v| v.expanded));
        self.pending_file_loads.retain(|oid| self.files_loading.contains(oid));
        self.commits = commits;
        self.rebuild_rows();
        self.reselect(selection);
    }

    fn remove_extra_commit(&mut self) -> bool {
        let Some(oid) = self.extra_commit.take() else { return false };
        self.commits.pop();
        self.views.remove(&oid);
        self.cancel_file_load(oid);
        true
    }

    pub(crate) fn focus_commit(&mut self, commit: Commit) {
        let oid = commit.oid;
        if self.extra_commit != Some(oid) && self.remove_extra_commit() {
            self.rebuild_rows();
        }
        let ci = self.commits.iter().position(|c| c.oid == oid).unwrap_or_else(|| {
            let ci = self.commits.len();
            self.commits.push(commit);
            self.extra_commit = Some(oid);
            self.rebuild_rows();
            ci
        });
        if let Some(row) = self.commit_header_index(ci) {
            self.select_row(row);
            self.preview_dirty = true;
        }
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
                    for e in build_entry_tree(&w.files, |dir| !w.collapsed_dirs.contains(dir)) {
                        rows.push(GitRow::WorkingFile { staged, entry: e });
                    }
                }
            }
        }
        for ci in 0..self.commits.len() {
            rows.push(GitRow::Commit { ci });
            if let Some(view) = self.commit_view(ci) && view.expanded && let Some(files) = &view.files {
                for entry in build_entry_tree(files, |dir| !view.collapsed_dirs.contains(dir)) {
                    rows.push(GitRow::File { ci, entry });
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

    pub(crate) fn commit_view(&self, ci: usize) -> Option<&CommitView> {
        self.views.get(&self.commits.get(ci)?.oid)
    }

    pub(crate) fn is_header_expanded(&self, ci: usize) -> bool {
        self.commit_view(ci).is_some_and(|v| v.message_expanded)
    }

    pub(crate) fn toggle_header_expanded(&mut self, ci: usize) {
        let view = self.views.entry(self.commits[ci].oid).or_default();
        view.message_expanded = !view.message_expanded;
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        let next = self.state.selected().unwrap_or(0).saturating_add_signed(delta);
        self.select_row(next.min(self.rows.len().saturating_sub(1)));
    }

    pub(crate) fn select_row(&mut self, index: usize) {
        self.wheel_selection = None;
        if index < self.rows.len() {
            self.preview_dirty |= self.state.selected() != Some(index);
            self.state.select(Some(index));
            self.cancel_working_preview_if_selection_stale();
        }
    }

    /// Rendered height, in terminal rows, of the list item at index `i`.
    /// Working headers take two lines and file names can wrap. Mouse
    /// hit-testing, scroll clamping, and paging use the actual row height.
    pub(crate) fn row_height(&self, i: usize) -> u16 {
        match self.rows.get(i) {
            Some(GitRow::Working { .. }) => 2,
            Some(GitRow::File { entry, .. } | GitRow::WorkingFile { entry, .. }) =>
                crate::ui::helpers::render_entry_item(entry, false, self.list_rect.width as usize, crate::ui::helpers::EntryView::GitLog)
                    .height().min(u16::MAX as usize) as u16,
            _ => 1,
        }
    }

    /// Map a click `line` terminal rows below the top of the list viewport to
    /// the row index it lands on, accounting for the current scroll offset and
    /// the per-row heights. None if the click is past the last row.
    pub(crate) fn row_at_line(&self, line: usize) -> Option<usize> {
        list_row_at_line(self.state.offset()..self.rows.len(), line, |i| {
            self.row_height(i) as usize
        })
    }

    pub(crate) fn max_scroll_offset(&self) -> usize {
        max_list_offset(self.rows.len(), self.list_rect.height as usize, |i| {
            self.row_height(i) as usize
        })
    }

    pub(crate) fn list_scroll_offset(&self) -> usize {
        let offset = self.state.offset();
        let selected = self.state.selected();
        if self.wheel_selection.is_some() && self.wheel_selection == selected {
            return offset.min(self.max_scroll_offset());
        }
        wrapped_scroll_offset(
            offset,
            selected.unwrap_or(0),
            self.rows.len(),
            self.list_rect.height as usize,
            |i| self.row_height(i) as usize,
        )
    }

    /// Number of rows that fit in the viewport at the current offset — the
    /// PageUp/PageDown step, so one page maps to roughly one screen even with
    /// working headers and wrapped file rows mixed in.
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

    /// Toggling a subtree inserts or removes rows below the selection, so
    /// its index and preview stay valid.
    pub(crate) fn toggle_selected(&mut self) {
        let Some(row) = self.current_row() else {
            return;
        };
        match row {
            GitRow::Working { staged } => {
                if let Some(node) = self.working_node_mut(*staged) {
                    node.expanded = !node.expanded;
                }
            }
            GitRow::Commit { ci } => self.toggle_commit(*ci),
            GitRow::WorkingFile { entry, .. } | GitRow::File { entry, .. } if entry.is_dir => {
                let path = entry.rel_path.clone();
                let collapse = entry.expanded;
                let collapsed = match row {
                    GitRow::WorkingFile { staged, .. } => {
                        let Some(node) = self.working_node_mut(*staged) else { return };
                        &mut node.collapsed_dirs
                    }
                    GitRow::File { ci, .. } => {
                        &mut self.views.entry(self.commits[*ci].oid).or_default().collapsed_dirs
                    }
                    _ => unreachable!(),
                };
                if collapse {
                    collapsed.insert(path);
                } else {
                    collapsed.remove(&path);
                }
            }
            _ => return,
        }
        self.rebuild_rows();
    }

    fn toggle_commit(&mut self, ci: usize) {
        let oid = self.commits[ci].oid;
        let view = self.views.entry(oid).or_default();
        view.expanded = !view.expanded;
        if !view.expanded {
            self.cancel_file_load(oid);
        } else if view.files.is_none() && self.files_loading.insert(oid) {
            // The event loop starts the worker after the loading frame is drawn.
            self.pending_file_loads.push_back(oid);
        }
    }

    fn selected_parent_index(&self) -> Option<usize> {
        let selected = self.state.selected()?;
        let parent_depth = self.rows.get(selected)?.depth().checked_sub(1)?;
        self.rows[..selected]
            .iter()
            .rposition(|row| row.depth() == parent_depth)
    }

    pub(crate) fn collapse_to_parent(&mut self) {
        let Some(parent) = self.selected_parent_index() else {
            return;
        };
        // A visible child's parent is expanded, so toggling it closes it.
        self.state.select(Some(parent));
        self.toggle_selected();
        self.cancel_working_preview();
        self.preview_dirty = true;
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
    /// the top row and `finish_load` re-runs it once the commits arrive.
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

fn build_entry_tree(files: &[CommitFile], expanded: impl Fn(&str) -> bool) -> Vec<Entry> {
    let files = files.iter().map(|f| (f.rel_path.as_str(), f.status, Some((f.added, f.removed))));
    crate::tree::build_changed_tree(files, "", 1, expanded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::GitFileStatus;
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
    fn switching_worktrees_invalidates_history_even_after_returning_to_the_same_path() {
        let mut state = GitModeState::default();
        state.open(Path::new("one"));
        let tx = state.begin_load();
        state.close();
        state.open(Path::new("two"));
        tx.send(CommitBatch::First(vec![commit(oid(1))])).unwrap();
        assert!(state.finish_load(Duration::ZERO));
        assert!(!state.ready_for_load() && state.commits.is_empty());
        state.open(Path::new("one"));
        tx.send(CommitBatch::Remaining(vec![commit(oid(2))])).unwrap();
        assert!(state.finish_load(Duration::ZERO));
        assert!(state.ready_for_load() && state.rows.is_empty());
        let fresh = state.begin_load();
        fresh.send(CommitBatch::Complete(vec![commit(oid(3))])).unwrap();
        assert!(state.finish_load(Duration::ZERO));
        assert_eq!(state.selection_identity(), Some(RowIdentity::Commit(oid(3))));
    }

    #[test]
    fn collapse_during_file_load_clears_marker_and_drops_result() {
        let target = oid(1);
        let mut state = state_with_commits(&[target]);
        state.toggle_selected(); // expand
        state.rebuild_rows(); // unrelated rebuild must not lose loading state
        assert!(state.loading());
        assert!(state.files_loading.contains(&target));

        let (started_oid, tx) = state.begin_file_load().unwrap();
        assert_eq!(started_oid, target);
        state.toggle_selected(); // collapse while worker is in flight

        assert!(!state.loading(), "collapse must clear the visible loading marker");
        assert!(!state.files_loading.contains(&target));
        assert!(state.begin_file_load().is_none());
        tx.send((target, vec![file("stale.rs")])).unwrap();
        assert!(state.finish_load(Duration::ZERO));
        assert!(state.file_load_rx.is_none());
        assert!(state.commit_view(0).is_none_or(|v| v.files.is_none()));
    }

    #[test]
    fn oid_vanishing_during_file_load_drops_result() {
        let vanished = oid(2);
        let survivor = oid(3);
        let mut state = state_with_commits(&[vanished]);
        state.toggle_selected();
        let (_, tx) = state.begin_file_load().unwrap();

        state.remap_after_reload(vec![commit(survivor)]);

        assert!(!state.loading());
        assert!(!state.files_loading.contains(&vanished));
        assert!(state.begin_file_load().is_none());
        tx.send((vanished, vec![file("stale.rs")])).unwrap();
        assert!(state.finish_load(Duration::ZERO));
        assert!(state.file_load_rx.is_none());
        assert_eq!(state.commits[0].oid, survivor);
        assert!(state.commit_view(0).is_none_or(|v| v.files.is_none()));
    }

    #[test]
    fn cancelled_workers_hold_slots_and_latest_request_survives() {
        let mut state = state_with_commits(&[oid(1), oid(2)]);
        state.toggle_selected();
        let (_, first) = state.begin_file_load().unwrap();
        state.toggle_selected();
        state.state.select(Some(1));
        state.toggle_selected();
        assert!(state.begin_file_load().is_none());
        first.send((oid(1), vec![file("stale")])).unwrap();
        state.finish_load(Duration::ZERO);
        assert!(state.commit_view(0).is_none_or(|v| v.files.is_none()));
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
