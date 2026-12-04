use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use memchr::{arch::all::packedpair::Pair, memchr, memchr2_iter, memchr_iter, memmem, memrchr};
use ratatui::layout::Rect;

use crate::BINARY_CHECK_BYTES;

mod history;
mod index;
use index::{Entry as IndexEntry, FileFilter, Index, Kind, Trigrams};

const MAX_RESULTS: usize = 2000;
const MAX_RESULT_BYTES: usize = 8 * 1024 * 1024;
const MAX_LINE_MATCHES: usize = 256;
const MAX_SNIPPET_BYTES: usize = 4096;
const MAX_FILE_BYTES: u64 = 262_144;
/// Hard cap on recursion depth. Guards against pathologically deep trees or
/// misbehaving filesystems even when symlink-cycle detection succeeds.
const MAX_DEPTH: usize = 64;

/// Shift a basename-relative match range onto its position inside the full
/// `rel_path`. Match ranges on File/Folder hits are stored relative to the
/// basename (just the trailing segment), so UI code that displays the full
/// path needs to add the parent-prefix length to land highlights correctly.
pub(crate) fn shift_basename_range(rel_path: &str, range: (usize, usize)) -> (usize, usize) {
    let off = rel_path.rfind('/').map(|p| p + 1).unwrap_or(0);
    (range.0 + off, range.1 + off)
}

/// Dirs we never descend into during a project-wide search.
/// Heavy / build / VCS / IDE directories skipped by both the search walker and
/// the filesystem watcher (`watcher::is_pruned`) — anything devs virtually
/// never track and that would dominate a recursive walk or watch.
pub(crate) const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    ".pnpm-store",
    "target",
    ".next",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".cargo",
    ".idea",
    ".vscode",
];

#[derive(Clone)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) enum SearchHit {
    Commit {
        oid: git2::Oid,
        subject: String,
        author: String,
        relative: String,
        match_range: (usize, usize),
    },
    /// Directory whose name matched the query.
    Folder { rel_path: Arc<str>, match_range: (usize, usize) },
    /// File whose name matched the query.
    File { rel_path: Arc<str>, match_range: (usize, usize) },
    /// Line inside a file matched the query. `match_ranges` keeps up to
    /// MAX_LINE_MATCHES original byte ranges, in order; always non-empty.
    /// The first element is the primary match used for the overlay row.
    Line {
        rel_path: Arc<str>,
        line_no: usize,
        text: String,
        /// Byte offset of the bounded snippet in the original line.
        text_offset: usize,
        match_ranges: Vec<(usize, usize)>,
    },
}

impl SearchHit {
    fn rel_path(&self) -> Option<&Arc<str>> {
        match self {
            Self::Folder { rel_path, .. }
            | Self::File { rel_path, .. }
            | Self::Line { rel_path, .. } => Some(rel_path),
            Self::Commit { .. } => None,
        }
    }

    fn retained_bytes(&self) -> usize {
        let snippet = match self {
            Self::Line { text, match_ranges, .. } => {
                text.capacity() + match_ranges.capacity() * std::mem::size_of::<(usize, usize)>()
            }
            Self::Commit { subject, author, relative, .. } => {
                subject.capacity() + author.capacity() + relative.capacity()
            }
            _ => 0,
        };
        // Charge every hit for the path and its two Arc reference counts.
        let path_bytes = self.rel_path().map_or(0, |path| path.len() + std::mem::size_of::<[usize; 2]>());
        std::mem::size_of::<Self>() + path_bytes + snippet
    }
}

#[derive(Default)]
struct PathHits {
    folder: Option<(usize, usize)>,
    file: Option<(usize, usize)>,
    // Indices keep stream order and let previews borrow the original ranges.
    lines: Vec<usize>,
}

pub(crate) enum SearchMsg {
    Hit(SearchHit),
    Truncated,
    Done { reusable: bool },
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct History {
    pub(crate) root: PathBuf,
    pub(crate) head: git2::Oid,
    shallow: Option<(std::time::SystemTime, u64)>,
    grafts: Option<(std::time::SystemTime, u64)>,
}

impl History {
    pub(crate) fn read(repo: &git2::Repository) -> Option<Self> {
        let revision = |name| {
            let metadata = fs::metadata(repo.commondir().join(name)).ok()?;
            Some((metadata.modified().ok()?, metadata.len()))
        };
        Some(Self {
            root: repo.workdir()?.to_owned(),
            head: repo.refname_to_id("HEAD").ok()?,
            // Fetching a shallow repository can change which parents are
            // reachable even if HEAD does not move.
            shallow: revision("shallow"),
            grafts: revision("info/grafts"),
        })
    }
}

#[derive(Default)]
pub(crate) struct SearchState {
    pub(crate) active: bool,
    pub(crate) query: String,
    /// Byte cursor position in `query`.
    pub(crate) cursor: usize,
    results: Vec<SearchHit>,
    hits_by_path: HashMap<Arc<str>, PathHits>,
    // Measured lazily at results_rect.width. Zero marks an unmeasured row.
    result_heights: Vec<usize>,
    pub(crate) selected: usize,
    pub(crate) pressed_commit: Option<git2::Oid>,
    pub(crate) scroll: usize,
    pub(crate) truncated: bool,
    /// Edits already waiting in the input queue share one search.
    pub(crate) pending: bool,
    // One slot per watched directory. Detached workers
    // can only publish to their original slot after a filesystem change.
    index: Option<Arc<OnceLock<Index>>>,
    reusable_results: bool,
    pub(crate) running: bool,
    pub(crate) spinner_frame: usize,
    pub(crate) done_rx: Option<mpsc::Receiver<SearchMsg>>,
    /// Shared cancel flag for the in-flight worker thread.
    pub(crate) cancel: Option<Arc<AtomicBool>>,
    results_rect: Rect,
    pub(crate) input_rect: Rect,
    /// cwd the current results were gathered from. Persistent highlights are
    /// only valid while the app's cwd still matches this snapshot.
    pub(crate) cwd_at_spawn: Option<PathBuf>,
    pub(crate) history: Option<History>,
    history_loader: history::Loader,
    /// Binary case-sensitivity toggle. False (default) = always case-insensitive,
    /// true = always case-sensitive. Controlled by `Tab` inside the overlay.
    pub(crate) match_case: bool,
}

impl SearchState {
    pub(crate) fn set_history(&mut self, history: Option<History>) {
        if self.history != history {
            self.history_loader.clear();
            self.history = history;
            self.touch();
        }
    }

    pub(crate) fn open(&mut self, cwd: &Path) {
        self.active = true;
        if let Some(history) = &self.history {
            self.history_loader.start(history);
        }
        if self.cwd_at_spawn.as_deref() != Some(cwd) || !(self.running || self.reusable_results) {
            self.touch();
        }
    }

    pub(crate) fn close(&mut self) {
        self.active = false;
        self.cancel_running();
        self.running = false;
        self.done_rx = None;
        self.pending = false;
        self.pressed_commit = None;
    }

    fn cancel_running(&mut self) {
        if let Some(flag) = self.cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn invalidate(&mut self) {
        self.index = None;
        self.cwd_at_spawn = None;
        self.touch();
    }

    pub(crate) fn check_watch_coverage(&mut self, watched: bool) {
        if !watched && self.index.is_some() {
            self.invalidate();
        }
    }

    /// Flip the case-sensitivity toggle and re-run the search if there's a
    /// query. No-op on an empty query since there's nothing to re-scan.
    pub(crate) fn toggle_match_case(&mut self) {
        self.match_case = !self.match_case;
        if !self.query.is_empty() {
            self.touch();
        }
    }

    /// Drop the previous query's stream as soon as the input changes.
    pub(crate) fn touch(&mut self) {
        self.cancel_running();
        self.done_rx = None;
        self.running = false;
        self.pending = self.active && !self.query.is_empty();
        self.reusable_results = false;
        self.clear_results();
        self.truncated = false;
        self.selected = 0;
        self.pressed_commit = None;
        self.scroll = 0;
    }

    pub(crate) fn spawn(&mut self, cwd: PathBuf, watched: bool) {
        self.cancel_running();
        self.running = false;
        self.done_rx = None;
        self.pending = false;
        self.reusable_results = false;
        self.clear_results();
        self.truncated = false;
        self.selected = 0;
        self.scroll = 0;
        if !watched || self.cwd_at_spawn.as_ref() != Some(&cwd) {
            self.index = None;
        }
        self.cwd_at_spawn = Some(cwd.clone());

        let query = self.query.clone();
        if query.is_empty() {
            return;
        }

        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.done_rx = Some(rx);
        self.running = true;
        self.spinner_frame = 0;
        let match_case = self.match_case;
        let index = watched.then(|| self.index.get_or_insert_with(Default::default).clone());
        let history = self.history.clone().map(|history| {
            let index = self.history_loader.start(&history);
            (history, index)
        });

        std::thread::spawn(move || {
            let history = history.as_ref().map(|(history, index)| (history, index.as_ref()));
            run_search(cwd, query, match_case, cancel, tx, index.as_deref(), history);
        });
    }

    /// Wait for the first result, then consume all queued messages in stream order.
    pub(crate) fn drain(&mut self, wait: Duration) -> bool {
        let Some(rx) = self.done_rx.take() else { return false; };
        let first = match rx.recv_timeout(wait) {
            Ok(msg) => msg,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.done_rx = Some(rx);
                return false;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.running = false;
                self.cancel = None;
                return true;
            }
        };
        for msg in std::iter::once(first).chain(rx.try_iter()) {
            match msg {
                SearchMsg::Hit(hit) => self.push_result(hit),
                SearchMsg::Truncated => self.truncated = true,
                SearchMsg::Done { reusable } => {
                    self.running = false;
                    self.cancel = None;
                    self.reusable_results = reusable;
                    return true;
                }
            }
        }
        self.done_rx = Some(rx);
        true
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        if self.results.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let len = self.results.len() as isize;
        let new = (self.selected as isize + delta).clamp(0, len - 1);
        self.selected = new as usize;
        self.ensure_visible();
    }

    pub(crate) fn page(&mut self, delta: isize) {
        let step = self.row_at_line(self.results_rect.height.saturating_sub(1) as usize)
            .map_or(self.results.len().saturating_sub(self.scroll), |i| i + 1 - self.scroll).max(1) as isize;
        self.move_selection(delta * step);
    }

    pub(crate) fn results(&self) -> &[SearchHit] {
        &self.results
    }

    fn clear_results(&mut self) {
        self.results.clear();
        self.result_heights.clear();
        self.hits_by_path.clear();
    }

    fn push_result(&mut self, hit: SearchHit) {
        if let Some(path) = hit.rel_path() {
            let hits = self.hits_by_path.entry(Arc::clone(path)).or_default();
            match &hit {
                SearchHit::Folder { match_range, .. } => {
                    hits.folder.get_or_insert(*match_range);
                }
                SearchHit::File { match_range, .. } => {
                    hits.file.get_or_insert(*match_range);
                }
                SearchHit::Line { .. } => hits.lines.push(self.results.len()),
                SearchHit::Commit { .. } => unreachable!(),
            }
        }
        self.results.push(hit);
        self.result_heights.push(0);
    }

    #[cfg(test)]
    pub(crate) fn set_results(&mut self, results: Vec<SearchHit>) {
        self.clear_results();
        for hit in results {
            self.push_result(hit);
        }
    }

    pub(crate) fn results_rect(&self) -> Rect {
        self.results_rect
    }

    pub(crate) fn set_results_rect(&mut self, area: Rect) -> bool {
        let width_changed = self.results_rect.width != area.width;
        let resized = width_changed || self.results_rect.height != area.height;
        if width_changed {
            self.result_heights.fill(0);
        }
        self.results_rect = area;
        resized
    }

    pub(crate) fn result_height(&mut self, i: usize) -> usize {
        let height = &mut self.result_heights[i];
        if *height == 0 {
            *height = crate::ui::search::result_height(&self.results[i], self.results_rect.width as usize);
        }
        *height
    }

    pub(crate) fn row_at_line(&mut self, line: usize) -> Option<usize> {
        crate::ui::helpers::list_row_at_line(self.scroll..self.results.len(), line, |i| {
            self.result_height(i)
        })
    }

    pub(crate) fn max_scroll(&mut self) -> usize {
        let mut used = 0;
        for i in (0..self.results.len()).rev() {
            used += self.result_height(i);
            if used > self.results_rect.height.max(1) as usize {
                return (i + 1).min(self.results.len() - 1);
            }
        }
        0
    }

    pub(crate) fn ensure_visible(&mut self) {
        if self.results.is_empty() { self.scroll = 0; return; }
        self.selected = self.selected.min(self.results.len() - 1);
        let h = self.results_rect.height.max(1) as usize;
        if self.selected < self.scroll { self.scroll = self.selected; }
        let mut used = 0;
        let mut offset = self.selected;
        for i in (self.scroll..=self.selected).rev() {
            used += self.result_height(i);
            if used > h { break; }
            offset = i;
        }
        self.scroll = offset;
    }

    /// Scroll the viewport without moving the selection.
    pub(crate) fn scroll_by(&mut self, delta: isize) {
        self.scroll = (self.scroll as isize + delta).clamp(0, self.max_scroll() as isize) as usize;
    }

    /// Whether persistent (post-close) highlights should be drawn while the
    /// user browses. False if the query is empty, there are no results, or
    /// the app has navigated to a different cwd since results were gathered.
    pub(crate) fn has_persistent_results(&self, cwd: &Path) -> bool {
        !self.query.is_empty()
            && !self.results.is_empty()
            && self.cwd_at_spawn.as_deref() == Some(cwd)
    }

    /// Byte range inside the basename if this path matched by name.
    pub(crate) fn name_hit(&self, rel_path: &str, is_dir: bool) -> Option<(usize, usize)> {
        let hits = self.hits_by_path.get(rel_path)?;
        if is_dir { hits.folder } else { hits.file }
    }

    /// All Line hits in `rel_path` as (line_no, every byte_range on that line).
    /// Each emitted entry corresponds to one stored `SearchHit::Line`; callers
    /// that want flat `(line_no, range)` pairs should `flat_map` the range Vec.
    pub(crate) fn line_hits<'a>(
        &'a self,
        rel_path: &'a str,
    ) -> impl Iterator<Item = (usize, &'a [(usize, usize)])> + 'a {
        self.hits_by_path
            .get(rel_path)
            .into_iter()
            .flat_map(|hits| &hits.lines)
            .filter_map(|&i| match &self.results[i] {
                SearchHit::Line { line_no, match_ranges, .. } => Some((*line_no, match_ranges.as_slice())),
                _ => None,
            })
    }
}

// ── Worker thread ──────────────────────────────────────────────

/// A live walk streams names and collects the listing. The contents walk is
/// the fallback for listings that exceed the index budget.
#[derive(Clone, Copy, PartialEq)]
enum Pass {
    Names,
    Contents,
}

/// A directory pending traversal in the shared work stack.
struct DirJob {
    path: PathBuf,
    /// Canonical path of this directory (parent canon + name; a resolving
    /// canonicalize only for symlinked dirs) — the cycle-guard key.
    canon: PathBuf,
    rel: String,
    depth: usize,
}

/// Work stack and cycle guard. Directory claims, child batches and completion
/// all use the same lock, which is released during I/O.
#[derive(Default)]
struct WorkQueue {
    dirs: Vec<DirJob>,
    visited: HashSet<PathBuf>,
}

/// Read-only config + coordination shared by the worker pool.
struct SearchShared<'a> {
    case_sensitive: bool,
    /// Lowercased needle when case-insensitive (== needle otherwise). Each
    /// worker builds its SIMD finder over this.
    folded: &'a [u8],
    ci_anchor: CaseAnchor,
    cancel: &'a AtomicBool,
    tx: &'a Sender<SearchMsg>,
    /// Result budget, reserved atomically per emitted hit (see `emit`).
    count: AtomicUsize,
    retained: AtomicUsize,
    budget_full: AtomicBool,
    truncated: AtomicBool,
    available: Condvar,
    /// Workers currently processing a directory. Claimed under the queue
    /// lock together with the pop, so an empty queue is only "this pass is
    /// done" when it is also zero — otherwise a sibling's children may not
    /// be pushed yet. Without this, every worker that loses the initial
    /// single-root pop race would exit and the walk would run 1-threaded.
    in_flight: AtomicUsize,
    /// Set when the result channel dies (the UI dropped the receiver while a
    /// pool was streaming). Workers stop pulling work — the same bail as the
    /// old recursive walker's send-error path.
    tx_closed: AtomicBool,
    queue: Mutex<WorkQueue>,
    listing: Mutex<Option<Index>>,
    // Reuse across queries requires a watched listing. Reuse across overlay
    // visits also requires that the scan found no unwatched content.
    reusable: AtomicBool,
}

impl<'a> SearchShared<'a> {
    fn add_entries(&self, batch: &mut Vec<IndexEntry>) -> bool {
        let mut listing = self.listing.lock().unwrap();
        if let Some(index) = listing.as_mut() && index.append(batch) {
            return true;
        }
        *listing = None;
        batch.clear();
        false
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Whether this worker should stop pulling work: cancelled, the result
    /// budget is gone, or the result channel died mid-stream.
    fn should_stop(&self) -> bool {
        self.cancelled()
            || self.count.load(Ordering::Relaxed) >= MAX_RESULTS
            || self.budget_full.load(Ordering::Relaxed)
            || self.tx_closed.load(Ordering::Relaxed)
    }

    /// A single indicator covers truncated snippets, ranges, and result sets.
    fn mark_truncated(&self) {
        if !self.truncated.swap(true, Ordering::Relaxed) {
            let _ = self.tx.send(SearchMsg::Truncated);
        }
    }

    /// Reserve both count and owned bytes before sending to the UI.
    fn emit(&self, hit: SearchHit) -> bool {
        let bytes = hit.retained_bytes();
        if self.retained.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(bytes).filter(|&n| n <= MAX_RESULT_BYTES)
        }).is_err() {
            self.budget_full.store(true, Ordering::Relaxed);
            self.mark_truncated();
            self.available.notify_all();
            return false;
        }
        let n = self.count.fetch_add(1, Ordering::Relaxed);
        if n >= MAX_RESULTS {
            return false;
        }
        if self.tx.send(SearchMsg::Hit(hit)).is_err() {
            self.tx_closed.store(true, Ordering::Relaxed);
            return false;
        }
        if n + 1 >= MAX_RESULTS {
            self.mark_truncated();
            self.available.notify_all();
            return false;
        }
        true
    }
}

/// Use memchr's byte-frequency heuristic to pick a selective byte in the
/// needle. A common first letter would trigger many full comparisons.
#[derive(Clone, Copy)]
struct CaseAnchor {
    offset: usize,
    lower: u8,
    upper: u8,
}

impl CaseAnchor {
    fn new(folded: &[u8]) -> Self {
        let offset = Pair::new(folded).map_or(0, |pair| usize::from(pair.index1()));
        let lower = folded[offset];
        Self { offset, lower, upper: lower.to_ascii_uppercase() }
    }
}

fn simd_next_match(
    finder: &memmem::Finder,
    anchor: CaseAnchor,
    case_sensitive: bool,
    hay: &[u8],
    from: usize,
) -> Option<usize> {
    let remaining = hay.get(from..)?;
    if case_sensitive {
        return finder.find(remaining).map(|o| from + o);
    }
    let needle = finder.needle();
    let last_start = remaining.len().checked_sub(needle.len())?;
    let anchors = &remaining[anchor.offset..=anchor.offset + last_start];
    memchr2_iter(anchor.lower, anchor.upper, anchors)
        .find(|&i| remaining[i..i + needle.len()].eq_ignore_ascii_case(needle))
        .map(|i| from + i)
}

/// One worker's private state: the SIMD finder over the (folded) needle plus
/// a reusable read buffer. Finder construction is O(needle), so every thread
/// owns one instead of sharing.
struct Worker<'a> {
    shared: &'a SearchShared<'a>,
    finder: memmem::Finder<'a>,
    read_buf: Vec<u8>,
}

impl<'a> Worker<'a> {
    fn new(shared: &'a SearchShared<'a>) -> Self {
        Worker {
            finder: memmem::Finder::new(shared.folded),
            shared,
            read_buf: Vec::new(),
        }
    }

    fn needle_len(&self) -> usize {
        self.finder.needle().len()
    }

    /// Offset of the next needle match at or after `from`, or None.
    fn next_match(&self, hay: &[u8], from: usize) -> Option<usize> {
        simd_next_match(&self.finder, self.shared.ci_anchor, self.shared.case_sensitive, hay, from)
    }

    fn search_name(&self, name: &str, rel_path: &str, is_dir: bool) -> bool {
        let Some(pos) = self.next_match(name.as_bytes(), 0) else { return true };
        let match_range = (pos, pos + self.needle_len());
        let rel_path = Arc::from(rel_path);
        self.shared.emit(if is_dir {
            SearchHit::Folder { rel_path, match_range }
        } else {
            SearchHit::File { rel_path, match_range }
        })
    }

    /// Bounded occurrences of the needle on `line`, in order, non-overlapping —
    /// the SIMD path, not a scalar re-scan per occurrence.
    fn find_all_on_line(&self, line: &[u8]) -> Vec<(usize, usize)> {
        find_all_from(
            &self.finder,
            self.shared.ci_anchor,
            self.shared.case_sensitive,
            line,
        )
    }

    /// Content scan of one file. Returns false only when the worker should
    /// stop (cancelled, or the result budget just ran out).
    fn scan_file(&mut self, path: &Path, rel_path: &str, filter: Option<&FileFilter>) -> bool {
        let Ok(file) = crate::util::open_nonblocking(path) else {
            self.shared.reusable.store(false, Ordering::Relaxed);
            return true;
        };
        // Size cap via fstat on the already-open handle — saves the separate
        // stat the walker used to pay per file just to learn the length.
        let Ok(meta) = file.metadata() else {
            self.shared.reusable.store(false, Ordering::Relaxed);
            return true;
        };
        if !meta.is_file() { return true; }
        // A write through another hard link can originate outside the watch.
        #[cfg(unix)]
        let filter = if std::os::unix::fs::MetadataExt::nlink(&meta) == 1 {
            filter
        } else {
            self.shared.reusable.store(false, Ordering::Relaxed);
            None
        };
        if meta.len() > MAX_FILE_BYTES {
            if let Some(slot) = filter { let _ = slot.set(None); }
            return true;
        }
        // The scratch buffer lives on the worker so it's reused across files;
        // take it out for the duration of the scan so the `&mut` buffer and
        // the `&self` matcher don't collide.
        let mut read_buf = std::mem::take(&mut self.read_buf);
        read_buf.clear();
        let read_ok = file.take(MAX_FILE_BYTES + 1).read_to_end(&mut read_buf).is_ok();
        if !read_ok {
            self.shared.reusable.store(false, Ordering::Relaxed);
        }
        let filter = filter.filter(|_| read_buf.len() as u64 == meta.len());
        let keep = !read_ok || read_buf.len() > MAX_FILE_BYTES as usize || self.scan_bytes(&read_buf, rel_path, filter);
        self.read_buf = read_buf;
        keep
    }

    fn scan_bytes(&self, bytes: &[u8], rel_path: &str, filter: Option<&FileFilter>) -> bool {
        if memchr(0, &bytes[..bytes.len().min(BINARY_CHECK_BYTES)]).is_some() {
            if let Some(slot) = filter { let _ = slot.set(None); }
            return true;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            if let Some(slot) = filter { let _ = slot.set(None); }
            return true;
        };

        // One SIMD pass over the whole buffer decides whether the file matches
        // at all — the common no-match file never pays line iteration.
        let mut line_no = 1usize; // 1-based line number at offset `counted_to`
        let mut counted_to = 0usize; // newlines are tallied up to this offset
        let mut pos = 0usize;
        let mut shared_path = None;
        while let Some(m) = self.next_match(bytes, pos) {
            if self.shared.cancelled() {
                return false;
            }
            let line_start = memrchr(b'\n', &bytes[..m]).map_or(0, |p| p + 1);
            let nl = memchr(b'\n', &bytes[m..]).map_or(bytes.len(), |p| m + p);
            // Trim the \r of a CRLF ending for parity with str::lines().
            let line_end = if nl > line_start && bytes[nl - 1] == b'\r' { nl - 1 } else { nl };
            line_no += memchr_iter(b'\n', &bytes[counted_to..line_start]).count();
            counted_to = line_start;

            let line = &bytes[line_start..line_end];
            let match_ranges = self.find_all_on_line(line);
            // Defensive: a needle containing \n can match the buffer yet no
            // single line, and SearchHit::Line promises non-empty ranges.
            if !match_ranges.is_empty() {
                let line_text = &text[line_start..line_end];
                let mut start = match_ranges[0].0.saturating_sub(128);
                while !line_text.is_char_boundary(start) { start -= 1; }
                let mut end = (start + MAX_SNIPPET_BYTES).min(line.len());
                while !line_text.is_char_boundary(end) { end -= 1; }
                if start > 0 || end < line.len() || match_ranges.len() == MAX_LINE_MATCHES {
                    self.shared.mark_truncated();
                }
                let hit = SearchHit::Line {
                    rel_path: Arc::clone(shared_path.get_or_insert_with(|| Arc::from(rel_path))),
                    line_no,
                    text: line_text[start..end].to_owned(),
                    text_offset: start,
                    match_ranges,
                };
                // One result per line regardless of in-line match count —
                // otherwise a densely-matching file could burn the
                // MAX_RESULTS budget alone.
                if !self.shared.emit(hit) {
                    return false;
                }
            }
            if nl >= bytes.len() {
                break;
            }
            pos = nl + 1; // every match on this line is reported; resume after it
        }
        if let Some(slot) = filter && !self.shared.should_stop() {
            slot.get_or_init(|| Some(Box::new(Trigrams::from_bytes(bytes))));
        }
        true
    }
}

/// Pull directories off the shared stack until the pass is genuinely done
/// (queue empty AND no worker mid-directory), or the walk is cancelled / the
/// budget runs out / the channel dies.
fn worker(shared: &SearchShared, pass: Pass) {
    let mut w = Worker::new(shared);
    while !shared.should_stop() {
        // Pop a job and claim in-flight status under one lock acquisition —
        // that ordering is what makes a zero in_flight read trustworthy.
        let job = {
            let mut q = shared.queue.lock().unwrap();
            loop {
                if shared.should_stop() { return; }
                if let Some(job) = q.dirs.pop() {
                    shared.in_flight.fetch_add(1, Ordering::Relaxed);
                    break job;
                }
                if shared.in_flight.load(Ordering::Relaxed) == 0 { return; }
                // Timed wake also observes UI cancellation, which owns only
                // the atomic token; ordinary work/completion wakes immediately.
                q = shared.available.wait_timeout(q, Duration::from_millis(50)).unwrap().0;
            }
        };
        walk_dir(&job, pass, shared, &mut w);
        let _queue = shared.queue.lock().unwrap();
        shared.in_flight.fetch_sub(1, Ordering::Relaxed);
        shared.available.notify_all();
    }
}

/// Scan one directory's entries: name hits stream in the names pass, files
/// are content-scanned in the contents pass, and subdirectories are pushed
/// back onto the shared stack (queue lock #2, once for the whole batch).
fn walk_dir(job: &DirJob, pass: Pass, shared: &SearchShared, w: &mut Worker) {
    if shared.should_stop() {
        return;
    }
    if job.depth >= MAX_DEPTH {
        return; // cap descent; sibling subtrees are independent jobs
    }
    let Ok(rd) = fs::read_dir(&job.path) else {
        shared.reusable.store(false, Ordering::Relaxed);
        return;
    };

    let mut children: Vec<DirJob> = Vec::new();
    let mut batch = Vec::new();
    let mut collecting = pass == Pass::Names && shared.listing.lock().unwrap().is_some();
    for entry in rd {
        if shared.should_stop() {
            return;
        }
        let Ok(entry) = entry else {
            shared.reusable.store(false, Ordering::Relaxed);
            continue;
        };

        let name_os = entry.file_name();
        let name = match name_os.to_str() {
            Some(s) => s,
            None => continue,
        };

        if SKIP_DIRS.iter().any(|&d| d == name) {
            continue;
        }

        // readdir's d_type is free (std falls back to a stat only when the
        // filesystem doesn't fill it in); symlinks alone pay a resolving stat
        // to learn the target kind.
        let ftype = match entry.file_type() {
            Ok(t) => t,
            Err(_) => {
                shared.reusable.store(false, Ordering::Relaxed);
                continue;
            }
        };
        let is_symlink = ftype.is_symlink();
        let (is_dir, is_file) = if is_symlink {
            shared.reusable.store(false, Ordering::Relaxed);
            match fs::metadata(entry.path()) {
                Ok(m) => (m.is_dir(), m.is_file()),
                Err(_) => continue, // dangling symlink
            }
        } else {
            (ftype.is_dir(), ftype.is_file())
        };

        let rel_path = if job.rel.is_empty() {
            name.to_owned()
        } else {
            format!("{}/{}", job.rel, name)
        };

        if pass == Pass::Names && !w.search_name(name, &rel_path, is_dir) { return; }

        if is_dir {
            let path = entry.path();
            // Cycle guard: canonical-path dedup. Catches symlink loops, bind
            // mounts, and links into already-visited subtrees. A real dir's
            // canonical path is just parent-canon + name (no syscall); only
            // symlinked dirs need a resolving canonicalize.
            let child_canon = if is_symlink {
                match fs::canonicalize(&path) {
                    Ok(c) => c,
                    Err(_) => continue,
                }
            } else {
                job.canon.join(name)
            };
            children.push(DirJob { path, canon: child_canon, rel: rel_path.clone(), depth: job.depth + 1 });
        } else if pass == Pass::Contents && is_file && !w.scan_file(&entry.path(), &rel_path, None) {
            // Non-regular files (sockets, FIFOs, devices) are skipped above:
            // opening one can block a worker indefinitely.
            return;
        }
        if collecting {
            let kind = if is_dir { Kind::Folder } else if is_file { Kind::File } else { Kind::Special };
            batch.push(IndexEntry::new(rel_path, kind));
            if batch.len() == 128 {
                collecting = shared.add_entries(&mut batch);
            }
        }
    }

    if !batch.is_empty() { shared.add_entries(&mut batch); }

    // Queue lock #2 for this directory: cycle-check and push all children
    // under one acquisition. `insert` returning false means another branch
    // of the walk already claimed that canonical path — symlink cycles and
    // dedup behave exactly like the single-threaded walker's visited set.
    if !children.is_empty() {
        let mut q = shared.queue.lock().unwrap();
        for child in children {
            if q.visited.insert(child.canon.clone()) {
                q.dirs.push(child);
            }
        }
        shared.available.notify_all();
    }
}

fn scan_index(index: &Index, cwd: &Path, shared: &SearchShared, threads: usize, search_names: bool) {
    let matcher = Worker::new(shared);
    let bits = Trigrams::query(shared.folded);
    let mut candidates = Vec::new();
    for entry in &index.entries {
        if shared.should_stop() { return; }
        if search_names {
            let name = entry.path.rsplit('/').next().unwrap();
            if !matcher.search_name(name, &entry.path, matches!(entry.kind, Kind::Folder)) { return; }
        }
        if entry.is_candidate(&bits) {
            candidates.push(entry);
        }
    }
    if candidates.is_empty() { return; }

    // File batches let several workers search even a single flat directory.
    // Selective indexed queries often have just a handful of files to open.
    let batch = candidates.len().div_ceil(threads).min(16);
    let next = AtomicUsize::new(0);
    let remember_files = shared.reusable.load(Ordering::Relaxed);
    let scan = || {
        let mut w = Worker::new(shared);
        loop {
            let start = next.fetch_add(batch, Ordering::Relaxed);
            if start >= candidates.len() { return; }
            for entry in &candidates[start..(start + batch).min(candidates.len())] {
                if shared.should_stop() { return; }
                let path = cwd.join(&*entry.path);
                if !w.scan_file(&path, &entry.path, remember_files.then_some(&entry.filter)) {
                    return;
                }
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads.min(candidates.len().div_ceil(batch)) { scope.spawn(&scan); }
        scan();
    });
}

fn run_search(
    cwd: PathBuf,
    query: String,
    match_case: bool,
    cancel: Arc<AtomicBool>,
    tx: Sender<SearchMsg>,
    cache: Option<&OnceLock<Index>>,
    history: Option<(&History, &history::Index)>,
) {
    let needle = query.as_bytes();
    if needle.is_empty() || cancel.load(Ordering::Relaxed) {
        let _ = tx.send(SearchMsg::Done { reusable: false });
        return;
    }
    // Case-insensitive scans keep the haystack untouched and instead fold the
    // needle once and prefilter on both cases of one byte.
    let folded = if match_case { needle.to_vec() } else { needle.to_ascii_lowercase() };
    let shared = SearchShared {
        case_sensitive: match_case,
        folded: &folded,
        ci_anchor: CaseAnchor::new(&folded),
        cancel: &cancel,
        tx: &tx,
        count: AtomicUsize::new(0),
        retained: AtomicUsize::new(0),
        budget_full: AtomicBool::new(false),
        truncated: AtomicBool::new(false),
        available: Condvar::new(),
        in_flight: AtomicUsize::new(0),
        tx_closed: AtomicBool::new(false),
        queue: Mutex::new(WorkQueue::default()),
        listing: Mutex::new(Some(Index::default())),
        reusable: AtomicBool::new(cache.is_some()),
    };
    std::thread::scope(|scope| {
        if let Some((history, index)) = history {
            let shared = &shared;
            scope.spawn(move || history::scan(history, index, shared));
        }
        scan_files(&cwd, &shared, cache);
    });
    let reusable = shared.reusable.load(Ordering::Relaxed);
    let _ = tx.send(SearchMsg::Done { reusable });
}

fn scan_files(cwd: &Path, shared: &SearchShared<'_>, cache: Option<&OnceLock<Index>>) {
    let threads = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    if let Some(index) = cache.and_then(OnceLock::get) {
        scan_index(index, cwd, shared, threads, true);
    } else {
        let root_canon = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned());
        let walk = |pass| {
            {
                let mut q = shared.queue.lock().unwrap();
                q.dirs.push(DirJob {
                    path: cwd.to_owned(), canon: root_canon.clone(), rel: String::new(), depth: 0,
                });
                q.visited.clear();
                q.visited.insert(root_canon.clone());
            }
            std::thread::scope(|scope| {
                for _ in 1..threads { scope.spawn(|| worker(shared, pass)); }
                worker(shared, pass);
            });
        };
        walk(Pass::Names);
        if !shared.should_stop() {
            let index = shared.listing.lock().unwrap().take();
            if let Some(index) = index {
                let index = match cache.filter(|_| shared.reusable.load(Ordering::Relaxed)) {
                    Some(slot) => slot.get_or_init(|| index),
                    None => &index,
                };
                scan_index(index, cwd, shared, threads, false);
            } else {
                walk(Pass::Contents);
            }
        }
    }
}

/// Up to MAX_LINE_MATCHES occurrences of the finder's needle, in order,
/// non-overlapping. Shared by the worker's per-line enumeration and the
/// matcher unit tests below.
fn find_all_from(
    finder: &memmem::Finder,
    anchor: CaseAnchor,
    case_sensitive: bool,
    haystack: &[u8],
) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(s) = simd_next_match(finder, anchor, case_sensitive, haystack, from) {
        let e = s + finder.needle().len();
        out.push((s, e));
        if out.len() == MAX_LINE_MATCHES { break; }
        from = e;
    }
    out
}

/// The free matcher entry points are unit-test conveniences over the SIMD
/// core: production matching runs on the per-worker finder
/// (`Worker::find_all_on_line`), which reuses one Finder across files.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDir;

    #[test]
    fn history_cache_survives_file_invalidation_and_updates_when_shallow_history_changes() {
        let dir = TestDir::with_initial_commit();
        let repo = git2::Repository::open(&dir).unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        let tree = parent.tree().unwrap();
        let sig = repo.signature().unwrap();
        let tip = repo.commit(Some("HEAD"), &sig, &sig, "tip", &tree, &[&parent]).unwrap();
        let history = History::read(&repo).unwrap();
        let mut search = SearchState::default();
        search.set_history(Some(history.clone()));
        search.query = "init".into();
        search.open(&dir);
        let index = search.history_loader.start(&history);

        let run = |search: &mut SearchState| {
            search.spawn(dir.to_path_buf(), false);
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while search.running {
                search.drain(Duration::from_millis(10));
                assert!(std::time::Instant::now() < deadline);
            }
        };
        run(&mut search);
        assert!(matches!(search.results(), [SearchHit::Commit { oid, .. }] if *oid == parent.id()));
        search.invalidate();
        assert!(Arc::ptr_eq(&index, &search.history_loader.start(&history)));

        fs::write(repo.path().join("shallow"), format!("{tip}\n")).unwrap();
        let shallow = History::read(&repo).unwrap();
        assert!(shallow.head == history.head && shallow != history);
        search.set_history(Some(shallow.clone()));
        assert!(!Arc::ptr_eq(&index, &search.history_loader.start(&shallow)));
        run(&mut search);
        assert!(search.results().is_empty(), "the shallow boundary hides the old commit");
    }

    #[test]
    fn dense_results_bound_ranges_snippets_and_total_memory() {
        let cancel = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel();
        let shared = SearchShared {
            case_sensitive: false, folded: b"a", ci_anchor: CaseAnchor::new(b"a"), cancel: &cancel, tx: &tx,
            count: AtomicUsize::new(0), retained: AtomicUsize::new(0), budget_full: AtomicBool::new(false),
            truncated: AtomicBool::new(false), available: Condvar::new(), in_flight: AtomicUsize::new(0),
            tx_closed: AtomicBool::new(false), queue: Mutex::new(WorkQueue::default()),
            listing: Mutex::new(None), reusable: AtomicBool::new(false),
        };
        let worker = Worker::new(&shared);
        let bytes = vec![b'a'; MAX_FILE_BYTES as usize];
        for _ in 0..MAX_RESULTS {
            if !worker.scan_bytes(&bytes, "data.txt", None) { break; }
        }
        let mut bytes = 0;
        let mut truncations = 0;
        let mut hits = 0;
        for msg in rx.try_iter() {
            match msg {
                SearchMsg::Hit(hit) => {
                    bytes += hit.retained_bytes();
                    if let SearchHit::Line { text, match_ranges, text_offset, .. } = hit {
                        assert!(text.len() <= MAX_SNIPPET_BYTES);
                        assert!(match_ranges.len() <= MAX_LINE_MATCHES);
                        assert_eq!(text_offset, 0);
                        hits += 1;
                    }
                }
                SearchMsg::Truncated => truncations += 1,
                _ => {}
            }
        }
        assert!(hits > 0 && hits < MAX_RESULTS);
        assert!(bytes <= MAX_RESULT_BYTES);
        assert_eq!(truncations, 1);
    }

    #[test]
    fn late_unicode_match_keeps_original_offsets_in_bounded_snippet() {
        let dir = TestDir::new();
        let text = format!("{}needle{}", "é".repeat(8000), "界".repeat(8000));
        fs::write(dir.join("file"), &text).unwrap();
        let (tx, rx) = mpsc::channel();
        run_search(dir.to_path_buf(), "needle".into(), false, Arc::new(AtomicBool::new(false)), tx, None, None);
        let hit = rx.try_iter().find_map(|m| match m { SearchMsg::Hit(h @ SearchHit::Line { .. }) => Some(h), _ => None }).unwrap();
        if let SearchHit::Line { text: snippet, text_offset, match_ranges, .. } = hit {
            assert_eq!(match_ranges, vec![(16000, 16006)]);
            assert_eq!(&text[text_offset..text_offset + snippet.len()], snippet);
            assert!(snippet.contains("needle") && snippet.len() <= MAX_SNIPPET_BYTES);
        }
    }

    #[test]
    fn reopening_search_restarts_an_interrupted_query() {
        let cwd = Path::new("/project");
        let mut search = SearchState::default();
        search.open(cwd);
        search.query = "query".into();
        search.touch();
        search.close();
        assert!(!search.pending);
        search.open(cwd);
        assert!(search.pending, "reopening must schedule the retained query");
    }

    #[test]
    fn editing_query_drops_results_from_previous_worker() {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut search = SearchState {
            active: true,
            query: "new query".into(),
            running: true,
            done_rx: Some(rx),
            cancel: Some(cancel.clone()),
            ..SearchState::default()
        };
        tx.send(SearchMsg::Hit(SearchHit::File {
            rel_path: "old-result.rs".into(),
            match_range: (0, 3),
        })).unwrap();
        assert!(search.drain(Duration::ZERO));
        assert_eq!(search.name_hit("old-result.rs", false), Some((0, 3)));
        tx.send(SearchMsg::Hit(SearchHit::File {
            rel_path: "pending-result.rs".into(),
            match_range: (0, 3),
        })).unwrap();

        search.touch();
        search.drain(Duration::ZERO);

        assert!(search.results.is_empty());
        assert_eq!(search.name_hit("old-result.rs", false), None);
        assert_eq!(search.name_hit("pending-result.rs", false), None);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(!search.running);
        assert!(search.pending);
        assert!(tx.send(SearchMsg::Done { reusable: true }).is_err());
    }

    /// ASCII-smart-case substring match returning `(start, end)` byte offsets.
    /// When `case_sensitive` is false, A-Z and a-z are folded; all other bytes
    /// match verbatim. This preserves byte alignment for non-ASCII content.
    fn find_match(
        haystack: &[u8],
        needle: &[u8],
        case_sensitive: bool,
    ) -> Option<(usize, usize)> {
        if needle.is_empty() {
            return None;
        }
        let folded = if case_sensitive { needle.to_vec() } else { needle.to_ascii_lowercase() };
        let finder = memmem::Finder::new(&folded);
        let pos = simd_next_match(&finder, CaseAnchor::new(&folded), case_sensitive, haystack, 0)?;
        Some((pos, pos + needle.len()))
    }

    /// Every occurrence of `needle` in `haystack`, in order, non-overlapping.
    /// Returned ranges are sorted by start offset.
    fn find_all_matches(
        haystack: &[u8],
        needle: &[u8],
        case_sensitive: bool,
    ) -> Vec<(usize, usize)> {
        if needle.is_empty() {
            return Vec::new();
        }
        let folded = if case_sensitive { needle.to_vec() } else { needle.to_ascii_lowercase() };
        let finder = memmem::Finder::new(&folded);
        find_all_from(&finder, CaseAnchor::new(&folded), case_sensitive, haystack)
    }

    #[test]
    fn find_match_literal() {
        assert_eq!(find_match(b"hello world", b"world", true), Some((6, 11)));
        assert_eq!(find_match(b"hello world", b"World", true), None);
    }

    #[test]
    fn find_match_ci() {
        assert_eq!(find_match(b"Hello World", b"hello", false), Some((0, 5)));
        assert_eq!(find_match(b"Hello World", b"WORLD", false), Some((6, 11)));
    }

    #[test]
    fn find_match_empty() {
        assert_eq!(find_match(b"abc", b"", true), None);
        assert_eq!(find_match(b"", b"abc", true), None);
    }

    #[test]
    fn find_match_non_ascii_byte_aligned() {
        // "café" is 5 bytes in UTF-8 (c=1, a=1, f=1, é=2). Ensure byte offsets are preserved.
        let hay = "café_world".as_bytes();
        let (s, e) = find_match(hay, b"world", false).unwrap();
        assert_eq!(&hay[s..e], b"world");
    }

    #[test]
    fn case_insensitive_prefilter_preserves_every_start_offset() {
        let hay = "aaAaAx_aaAaQx_éQ_AAAaqX".as_bytes();
        for needle in ["aaaaqx", "éq", "q", "x_", "___", "longer than the remaining suffix"] {
            let needle = needle.as_bytes();
            let finder = memmem::Finder::new(needle);
            let anchor = CaseAnchor::new(needle);
            for from in 0..=hay.len() + 1 {
                let expected = hay.get(from..).and_then(|suffix| suffix.windows(needle.len())
                    .position(|window| window.eq_ignore_ascii_case(needle))).map(|i| from + i);
                assert_eq!(simd_next_match(&finder, anchor, false, hay, from), expected);
            }
        }
    }

    #[test]
    fn name_hit_matches_kind() {
        let mut s = SearchState::default();
        s.set_results(vec![
            SearchHit::Folder { rel_path: "src".into(), match_range: (0, 1) },
            SearchHit::File { rel_path: "src/main.rs".into(), match_range: (0, 4) },
        ]);
        assert_eq!(s.name_hit("src", true), Some((0, 1)));
        assert_eq!(s.name_hit("src", false), None);
        assert_eq!(s.name_hit("src/main.rs", false), Some((0, 4)));
        assert_eq!(s.name_hit("src/main.rs", true), None);
        assert_eq!(s.name_hit("missing", false), None);
    }

    #[test]
    fn line_hits_filters_to_path() {
        let mut s = SearchState::default();
        s.set_results(vec![
            SearchHit::Line {
                rel_path: "a.txt".into(), line_no: 3, text: "hi".into(), text_offset: 0,
                match_ranges: vec![(0, 2)],
            },
            SearchHit::Line {
                rel_path: "b.txt".into(), line_no: 1, text: "hi".into(), text_offset: 0,
                match_ranges: vec![(0, 2)],
            },
            SearchHit::Line {
                rel_path: "a.txt".into(), line_no: 2, text: "oh".into(), text_offset: 0,
                match_ranges: vec![(1, 2)],
            },
            SearchHit::File { rel_path: "a.txt".into(), match_range: (0, 1) },
        ]);
        let hits: Vec<(usize, Vec<(usize, usize)>)> =
            s.line_hits("a.txt").map(|(n, r)| (n, r.to_vec())).collect();
        assert_eq!(hits, vec![(3, vec![(0, 2)]), (2, vec![(1, 2)])]);
        assert!(s.line_hits("missing").next().is_none());
        s.query.clear();
        s.touch();
        assert!(s.line_hits("a.txt").next().is_none());
    }

    #[test]
    fn find_all_matches_on_repeated_line() {
        // "foo bar foo baz foo" has three "foo" at 0, 8, 16.
        let hits = find_all_matches(b"foo bar foo baz foo", b"foo", true);
        assert_eq!(hits, vec![(0, 3), (8, 11), (16, 19)]);
    }

    #[test]
    fn find_all_matches_non_overlapping() {
        // Ensure the "aaaa" needle "aa" produces non-overlapping pairs.
        let hits = find_all_matches(b"aaaa", b"aa", true);
        assert_eq!(hits, vec![(0, 2), (2, 4)]);
    }

    #[test]
    fn find_all_matches_empty_needle_returns_empty() {
        assert!(find_all_matches(b"abc", b"", true).is_empty());
    }

    #[test]
    fn find_all_matches_case_insensitive() {
        let hits = find_all_matches(b"Foo foo FOO", b"foo", false);
        assert_eq!(hits, vec![(0, 3), (4, 7), (8, 11)]);
    }

    #[test]
    fn has_persistent_results_requires_query_results_and_cwd() {
        let mut s = SearchState::default();
        let cwd = std::path::Path::new("/tmp/x");
        assert!(!s.has_persistent_results(cwd)); // empty query
        s.query = "foo".into();
        assert!(!s.has_persistent_results(cwd)); // no results
        s.set_results(vec![SearchHit::File {
            rel_path: "foo.rs".into(), match_range: (0, 3),
        }]);
        assert!(!s.has_persistent_results(cwd)); // cwd_at_spawn None
        s.cwd_at_spawn = Some(cwd.to_path_buf());
        assert!(s.has_persistent_results(cwd));
        s.cwd_at_spawn = Some(std::path::PathBuf::from("/other"));
        assert!(!s.has_persistent_results(cwd));
    }

    // ── Worker integration tests ─────────────────────────────────
    //
    // These spin up the real worker via `run_search` against temp directories
    // laid out on disk. They exercise the cycle detector, depth cap, and
    // multi-match emission end-to-end rather than unit-testing the pure
    // string helpers in isolation.

    fn collect_hits(cwd: PathBuf, query: &str, case_sensitive: bool) -> Vec<SearchHit> {
        indexed_hits(&cwd, query, case_sensitive, None)
    }

    fn indexed_hits(cwd: &Path, query: &str, case_sensitive: bool, index: Option<&OnceLock<Index>>) -> Vec<SearchHit> {
        let (tx, rx) = mpsc::channel();
        run_search(cwd.to_owned(), query.to_owned(), case_sensitive, Arc::default(), tx, index, None);
        rx.into_iter().filter_map(|msg| match msg {
            SearchMsg::Hit(hit) => Some(hit),
            _ => None,
        }).collect()
    }

    #[test]
    fn indexed_queries_match_fresh_scans_across_edits_and_case_changes() {
        let tmp = TestDir::new();
        let dir = tmp.join("Café");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("CAFÉ.rs"), "abc bcd cde\nCafé CAFé café\r\n界foo界\n").unwrap();
        fs::write(dir.join("binary"), b"\0Caf\n").unwrap();
        fs::write(dir.join("invalid"), b"Caf\xff\n").unwrap();
        fs::write(dir.join("oversize"), vec![b'a'; MAX_FILE_BYTES as usize + 1]).unwrap();
        let index = OnceLock::new();
        indexed_hits(&tmp, "initial miss", false, Some(&index));
        assert!(index.get().unwrap().entries.iter()
            .filter(|entry| matches!(entry.kind, Kind::File)).all(|entry| entry.filter.get().is_some()));
        for (query, case) in [("Café", false), ("Café", true), ("CAFÉ", false), ("界foo", true),
                              ("a", false), ("af", true), ("abcde", false), ("oversize", true)] {
            let mut warm = indexed_hits(&tmp, query, case, Some(&index));
            let mut live = collect_hits(tmp.to_owned(), query, case);
            let key = |hit: &SearchHit| {
                let line = match hit { SearchHit::Line { line_no, .. } => *line_no, _ => 0 };
                (line, Arc::clone(hit.rel_path().unwrap()))
            };
            assert!(warm.windows(2).all(|pair| key(&pair[0]).0 == 0 || key(&pair[1]).0 > 0));
            warm.sort_by_key(key);
            live.sort_by_key(key);
            assert_eq!(warm, live, "{query}, match case {case}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unobserved_symlink_targets_are_searched_live() {
        let tmp = TestDir::new();
        let outside = TestDir::new();
        let target = outside.join("target");
        std::os::unix::fs::symlink(&target, tmp.join("alias")).unwrap();
        let index = OnceLock::new();
        assert!(indexed_hits(&tmp, "needle", false, Some(&index)).is_empty());
        assert!(index.get().is_none());
        fs::write(&target, "new needle").unwrap();
        assert_eq!(indexed_hits(&tmp, "needle", false, Some(&index)).len(), 1);
        assert!(index.get().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn hard_link_writes_outside_the_watched_tree_remain_searchable() {
        let tmp = TestDir::new();
        let outside = TestDir::new();
        let target = outside.join("target");
        fs::write(&target, "before").unwrap();
        fs::hard_link(&target, tmp.join("alias")).unwrap();
        let mut search = SearchState::default();
        search.open(&tmp);
        search.query = "after".into();
        let run = |search: &mut SearchState| {
            search.spawn(tmp.to_path_buf(), true);
            while search.running {
                assert!(search.drain(Duration::from_secs(5)));
            }
        };
        run(&mut search);
        assert!(search.results().is_empty());
        assert!(search.index.as_ref().unwrap().get().is_some());
        search.close();
        fs::write(&target, "after").unwrap();
        search.open(&tmp);
        assert!(search.pending);
        run(&mut search);
        assert_eq!(search.results().len(), 1);
    }

    #[test]
    fn worker_emits_line_hit_with_all_ranges() {
        let tmp = TestDir::new();
        fs::write(tmp.join("a.txt"), "foo bar foo baz foo\n").unwrap();
        let hits = collect_hits(tmp.to_path_buf(), "foo", true);
        let line_ranges: Vec<_> = hits
            .iter()
            .filter_map(|h| match h {
                SearchHit::Line { match_ranges, .. } => Some(match_ranges.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(line_ranges, vec![vec![(0, 3), (8, 11), (16, 19)]]);
    }

    #[test]
    fn worker_finds_nested_folder_hit_with_basename_range() {
        let tmp = TestDir::new();
        let nested = tmp.join("src").join("ui").join("search");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("placeholder.txt"), "ignored").unwrap();
        let hits = collect_hits(tmp.to_path_buf(), "search", true);
        let folder_hit = hits.iter().find_map(|h| match h {
            SearchHit::Folder { rel_path, match_range } => Some((rel_path.clone(), *match_range)),
            _ => None,
        }).expect("expected a folder hit");
        assert_eq!(folder_hit.0.as_ref(), "src/ui/search");
        // Range is basename-relative, covering exactly "search".
        assert_eq!(folder_hit.1, (0, 6));
    }

    #[cfg(unix)]
    #[test]
    fn worker_skips_symlink_cycle() {
        let tmp = TestDir::new();
        let sub = tmp.join("a");
        fs::create_dir(&sub).unwrap();
        // a/loop → ../  (points back to tmp root). Ripe for a cycle.
        std::os::unix::fs::symlink(&tmp, sub.join("loop")).unwrap();
        // Put a marker inside the real tree.
        fs::write(sub.join("marker.txt"), "hit-me").unwrap();
        let hits = collect_hits(tmp.to_path_buf(), "loop", true);
        // We should see exactly ONE folder hit for `a/loop`, not hundreds.
        let loop_hits: Vec<_> = hits
            .iter()
            .filter(|h| matches!(h, SearchHit::Folder { rel_path, .. } if rel_path.contains("loop")))
            .collect();
        assert_eq!(
            loop_hits.len(), 1,
            "expected one folder hit for the loop symlink, got {}",
            loop_hits.len()
        );
    }

    #[test]
    fn worker_line_numbers_and_multiple_lines() {
        let tmp = TestDir::new();
        fs::write(tmp.join("a.txt"), "needle one\nx\ny\nneedle two\n").unwrap();
        let hits = collect_hits(tmp.to_path_buf(), "needle", true);
        let lines: Vec<(usize, String)> = hits
            .iter()
            .filter_map(|h| match h {
                SearchHit::Line { line_no, text, .. } => Some((*line_no, text.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(lines, vec![(1, "needle one".into()), (4, "needle two".into())]);
    }

    #[test]
    fn worker_crlf_line_parity() {
        let tmp = TestDir::new();
        fs::write(tmp.join("a.txt"), "alpha\r\nfound here\r\n").unwrap();
        let hits = collect_hits(tmp.to_path_buf(), "found", true);
        let line = hits
            .iter()
            .find_map(|h| match h {
                SearchHit::Line { line_no, text, match_ranges, .. } => {
                    Some((*line_no, text.clone(), match_ranges.clone()))
                }
                _ => None,
            })
            .expect("expected a line hit");
        // Text excludes the \r, exactly like str::lines().
        assert_eq!(line, (2, "found here".into(), vec![(0, 5)]));
    }

    #[test]
    fn worker_case_insensitive_content_preserves_original_text() {
        let tmp = TestDir::new();
        fs::write(tmp.join("a.txt"), "Hello FOO World\n").unwrap();
        let hits = collect_hits(tmp.to_path_buf(), "foo", false);
        let line = hits
            .iter()
            .find_map(|h| match h {
                SearchHit::Line { text, match_ranges, .. } => {
                    Some((text.clone(), match_ranges.clone()))
                }
                _ => None,
            })
            .expect("expected a line hit");
        // The emitted text keeps the original casing; the range covers "FOO".
        assert_eq!(line, ("Hello FOO World".into(), vec![(6, 9)]));
    }

    #[test]
    fn worker_skips_oversized_files() {
        let tmp = TestDir::new();
        let mut big = vec![b'a'; MAX_FILE_BYTES as usize + 1];
        big.extend_from_slice(b"needle");
        fs::write(tmp.join("big.txt"), &big).unwrap();
        let hits = collect_hits(tmp.to_path_buf(), "needle", true);
        assert!(
            !hits.iter().any(|h| matches!(h, SearchHit::Line { .. })),
            "oversized file should not be content-scanned"
        );
    }

    #[cfg(unix)]
    #[test]
    fn worker_dedups_symlink_into_visited_subtree() {
        let tmp = TestDir::new();
        let sub = tmp.join("a");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("marker.txt"), "x").unwrap();
        // Both `a` and `z` (the symlink → a) are discovered in the same
        // directory batch; whichever canonical path is pushed first claims
        // the visited set and the other is dropped, independent of worker
        // arrival order.
        std::os::unix::fs::symlink(&sub, tmp.join("z")).unwrap();
        let hits = collect_hits(tmp.to_path_buf(), "marker", true);
        let marker_hits = hits
            .iter()
            .filter(|h| matches!(h, SearchHit::File { rel_path, .. } if rel_path.ends_with("marker.txt")))
            .count();
        assert_eq!(marker_hits, 1, "symlink into a visited subtree must not duplicate hits");
    }

    #[test]
    fn worker_emits_all_name_hits_before_content_hits() {
        let tmp = TestDir::new();
        // "aaa.txt" matches only by content; "zzz_needle.txt" matches by
        // name. A folder name match with content matches inside covers the
        // Folder case too.
        fs::write(tmp.join("aaa.txt"), "has needle inside\n").unwrap();
        fs::write(tmp.join("zzz_needle.txt"), "nothing here\n").unwrap();
        let sub = tmp.join("needle_dir");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("bbb.txt"), "needle again\n").unwrap();

        let hits = collect_hits(tmp.to_path_buf(), "needle", true);
        let kinds: Vec<bool> = hits.iter().map(|h| matches!(h, SearchHit::Line { .. })).collect();
        let first_line = kinds.iter().position(|&is_line| is_line).expect("expected line hits");
        let last_name =
            kinds.iter().rposition(|&is_line| !is_line).expect("expected name hits");
        assert!(
            last_name < first_line,
            "every name hit must precede every content hit, got order: {kinds:?}"
        );
        assert_eq!(kinds.iter().filter(|&&l| !l).count(), 2); // zzz_needle.txt + needle_dir
        assert_eq!(kinds.iter().filter(|&&l| l).count(), 2); // aaa.txt + bbb.txt lines
    }

    #[test]
    fn worker_respects_depth_cap() {
        let tmp = TestDir::new();
        // Build a chain of nested dirs well past MAX_DEPTH. Worker should not
        // stack-overflow nor exceed the cap.
        let mut p = tmp.to_path_buf();
        for i in 0..(MAX_DEPTH + 10) {
            p.push(format!("d{i}"));
        }
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("marker.txt"), "x").unwrap();
        // Should complete without panic and without finding the deep marker.
        let hits = collect_hits(tmp.to_path_buf(), "marker", true);
        let has_marker = hits.iter().any(|h| matches!(h, SearchHit::File { rel_path, .. } if rel_path.ends_with("marker.txt")));
        assert!(!has_marker, "depth cap should have prevented descent to deeper marker");
    }

    #[test]
    fn worker_parallel_cancel_terminates_walk() {
        // Enough matching files that the walk is still running when the
        // cancel flag flips. The pool must stop pulling directories and the
        // worker thread must exit on its own (Done arrives, channel closes).
        let tmp = TestDir::new();
        for i in 0..2000 {
            fs::write(tmp.join(format!("f{i:04}.txt")), "needle\n").unwrap();
        }
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        let cwd = tmp.to_path_buf();
        let t = std::thread::spawn(move || run_search(cwd, "needle".into(), true, c2, tx, None, None));
        let mut got_hit = false;
        for msg in rx.iter() {
            if matches!(msg, SearchMsg::Hit(_)) {
                got_hit = true;
                cancel.store(true, Ordering::Relaxed);
                break;
            }
        }
        if got_hit {
            // Drain the rest; the iterator only ends when the worker exits.
            let _ = rx.iter().count();
        }
        t.join().unwrap();
    }

    #[test]
    fn worker_parallel_budget_caps_hits_and_truncates_once() {
        let tmp = TestDir::new();
        // More matching files than the result budget: every file holds one
        // line hit, so the cap must bind mid-walk across several workers.
        let threads = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
        for i in 0..(MAX_RESULTS + threads + 100) {
            fs::write(tmp.join(format!("f{i:04}.txt")), format!("needle token{i:04}\n")).unwrap();
        }
        let index = Arc::new(OnceLock::new());
        assert_eq!(indexed_hits(&tmp, ".txt", true, Some(&index)).len(), MAX_RESULTS);
        assert!(index.get().is_none(), "a capped name walk cannot publish a partial listing");
        let slot = Arc::clone(&index);
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cwd = tmp.to_path_buf();
        let t = std::thread::spawn(move || run_search(cwd, "needle".into(), true, cancel, tx, Some(&slot), None));
        let mut hits = 0usize;
        let mut truncations = 0usize;
        for msg in rx.iter() {
            match msg {
                SearchMsg::Hit(_) => hits += 1,
                SearchMsg::Truncated => truncations += 1,
                SearchMsg::Done { .. } => break,
            }
        }
        t.join().unwrap();
        assert_eq!(hits, MAX_RESULTS, "budget is exact regardless of worker count");
        assert_eq!(truncations, 1, "Truncated must be sent exactly once");
        let unseen = index.get().unwrap().entries.iter().find(|e| e.filter.get().is_none()).unwrap();
        let id = unseen.path.trim_start_matches('f').trim_end_matches(".txt");
        let warm = indexed_hits(&tmp, &format!("token{id}"), true, Some(&index));
        assert!(matches!(warm.as_slice(), [SearchHit::Line { rel_path, .. }] if **rel_path == *unseen.path));
    }

    #[test]
    fn worker_parallel_passes_are_names_then_contents() {
        // Wider tree than the single-threaded ordering test: every name hit
        // must still precede every content hit on the stream, whatever order
        // the workers finished in.
        let tmp = TestDir::new();
        for i in 0..50 {
            let dir = tmp.join(format!("needle_dir_{i:02}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("needle_file.txt"), "nothing\n").unwrap();
            fs::write(dir.join("plain.txt"), "needle here\n").unwrap();
        }
        let hits = collect_hits(tmp.to_path_buf(), "needle", true);
        assert_eq!(hits.iter().filter(|h| matches!(h, SearchHit::Folder { .. })).count(), 50);
        assert_eq!(hits.iter().filter(|h| matches!(h, SearchHit::File { .. })).count(), 50);
        assert_eq!(hits.iter().filter(|h| matches!(h, SearchHit::Line { .. })).count(), 50);
        let kinds: Vec<bool> =
            hits.iter().map(|h| matches!(h, SearchHit::Line { .. })).collect();
        let saw_line = kinds.iter().position(|&is_line| is_line);
        let last_name = kinds.iter().rposition(|&is_line| !is_line);
        if let (Some(first_line), Some(last_name)) = (saw_line, last_name) {
            assert!(
                last_name < first_line,
                "name hits must precede content hits, got order: {kinds:?}"
            );
        }
    }
}
