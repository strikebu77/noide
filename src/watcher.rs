use notify::{RecursiveMode, Watcher as _};
use notify::event::ModifyKind;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Filesystem + git + auto-fetch watcher state, extracted from event::run.
///
/// Owns the notify::Watcher, debounce timers, and the auto-fetch mpsc channel.
/// Does not own the sync channel — that belongs to event::run.
pub(crate) struct Watchers {
    fs_rx: mpsc::Receiver<notify::Event>,
    watcher: Option<notify::RecommendedWatcher>,
    setup: Option<mpsc::Receiver<WatchSetup>>,
    /// Every directory we hold a (non-recursive) inotify watch on: the cwd
    /// subtree minus pruned dirs (`is_pruned` — node_modules/.pnpm-store/…/.git).
    /// Tracked so `on_dir_changed` can drop the whole tree, newly-created dirs
    /// can be watched incrementally, and removed ones cleaned up. On macOS
    /// (`MACOS_RECURSIVE_WATCH`) it holds just the cwd root — a single
    /// recursive FSEvents stream covers the subtree, with pruning done at
    /// event time instead. The `.git` watches live outside this set (see
    /// `watched_git_dir`).
    watched_dirs: HashSet<PathBuf>,
    tree_watch_complete: bool,

    fs_dirty: bool,
    last_fs_event: Instant,
    /// When `fs_dirty` last flipped false→true. The debounce is trailing-edge
    /// (waits for quiet), so a sustained event storm — a long build writing
    /// every <250 ms — would postpone the refresh forever; `DEBOUNCE_MAX_WAIT`
    /// measured from here caps that starvation.
    first_fs_event: Instant,
    fs_debounce: Duration,

    watched_dir: PathBuf,
    watched_git_dir: Option<PathBuf>,
    git_dirty: bool,
    last_git_event: Instant,
    first_git_event: Instant,
    git_debounce: Duration,

    last_git_refresh: Instant,
    git_refresh_interval: Duration,

    fetch_done_rx: mpsc::Receiver<bool>,
    fetch_done_tx: mpsc::Sender<bool>,
    fetch_running: bool,
    last_fetch: Instant,
    fetch_interval: Duration,

    /// Directories whose listings may have changed during this debounce.
    /// An empty scope covers file-only edits. None requests a full reload
    /// after a rescan signal, an unscoped event, or too many directories.
    fs_scope: Option<Vec<PathBuf>>,
    fetch_failures: u32,
}

struct WatchSetup {
    cwd: PathBuf,
    watcher: Option<notify::RecommendedWatcher>,
    dirs: HashSet<PathBuf>,
    tree_watch_complete: bool,
    git_dir: Option<PathBuf>,
}

impl WatchSetup {
    fn open(cwd: PathBuf, tx: mpsc::Sender<notify::Event>) -> Self {
        let mut dirs = HashSet::new();
        let mut tree_watch_complete = true;
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res {
                let _ = tx.send(event);
            }
        })
        .ok();
        if let Some(w) = &mut watcher && !add_watch_tree(w, &mut dirs, &cwd, &mut tree_watch_complete) {
            watcher = None;
            dirs.clear();
        }
        // The worktree watch prunes .git on inotify. Watch the index, HEAD,
        // and refs explicitly, including when the Git directory is elsewhere.
        let git_dir = watcher.as_mut().and_then(|w| {
            let repo = git2::Repository::discover(&cwd).ok()?;
            let git_dir = repo.path().to_path_buf();
            watch_git_dir(w, &git_dir);
            Some(git_dir)
        });
        Self { cwd, watcher, dirs, tree_watch_complete, git_dir }
    }
}

/// Cap for the auto-fetch failure backoff: the effective interval doubles per
/// consecutive failure up to `base << SHIFT` (60s → 8 min), so an unreachable
/// remote is retried gently instead of hammered every interval.
const FETCH_BACKOFF_MAX_SHIFT: u32 = 3;

/// Max directory depth `add_watch_tree` descends. Real source trees are far
/// shallower; this is a guard against pathological depth. Symlinked dirs are
/// never followed, so a real tree always terminates on its own anyway.
const WATCH_MAX_DEPTH: usize = 64;

/// Upper bound on how long a debounce may keep postponing its refresh while
/// events keep arriving. The fs/git debounces are trailing-edge (they fire
/// after a quiet gap), so without this cap a sustained writer — a build, a
/// `git checkout` of thousands of files — starves the UI of refreshes until
/// it finishes.
const DEBOUNCE_MAX_WAIT: Duration = Duration::from_millis(1000);

/// On macOS, watch the cwd with a single **recursive** FSEvents stream instead
/// of the per-directory manual recursion used on inotify platforms. FSEvents
/// is natively recursive — one stream covers the whole subtree for free —
/// while every additional `watch()` pays an `FSEventStreamCreate` (realpath +
/// a synchronous handshake with notify's run-loop thread, ~ms each): the
/// per-dir strategy hard-hung startup for minutes on a 10 000-subdirectory
/// folder (sampled: main thread pinned in FSEventStreamCreate /
/// semaphore_wait). inotify is the opposite — kernel-level recursion doesn't
/// exist and per-dir watches are ~µs — so each platform gets its native
/// strategy. With one recursive stream, pruning can't happen at watch time;
/// pruned-subtree events are dropped at classification time instead
/// (`in_pruned_subtree` in `drain_events`).
const MACOS_RECURSIVE_WATCH: bool = cfg!(target_os = "macos");

/// Scope cap for the debounced FS refresh: at most this many distinct changed
/// directories are tracked for a targeted re-read. A single debounce window
/// touching more directories than this (a huge checkout/build) is cheaper to
/// handle with one full reload than with hundreds of scoped re-reads, so the
/// scope is discarded and a full-reload marker is set instead.
const FS_SCOPE_CAP: usize = 256;

/// What the debounced FS refresh should do, handed from [`Watchers::
/// take_fs_refresh`] (event.rs debounce path) to `App::reload_dir_inner`.
/// `Scoped` names the directories
/// (absolute, under `root` = the watched cwd at accumulation time) whose
/// LISTING changed since the last refresh, enabling a re-read of just those
/// subtrees; `Full` is the traditional rebuild-everything path.
#[derive(Debug)]
pub(crate) enum FsRefresh {
    /// Debounce had not expired — caller should not reload at all.
    None,
    /// Re-read the whole cwd (unchanged behavior).
    Full,
    /// Re-read only the changed directories (and the cwd itself when it is
    /// among them), preserving untouched expanded subtrees. When `dirs` is
    /// empty, refresh the selected preview and Git status only.
    Scoped { root: PathBuf, dirs: Vec<PathBuf> },
}

impl Watchers {
    pub fn new(cwd: &Path) -> Self {
        let (fs_tx, fs_rx) = mpsc::channel();
        let mut watches = Self::unbound(cwd, fs_rx);
        watches.install(WatchSetup::open(cwd.to_path_buf(), fs_tx));
        watches
    }

    pub fn start(cwd: &Path) -> Self {
        if MACOS_RECURSIVE_WATCH {
            // The caller has already painted the first frame. Set up the
            // native recursive stream here so quitting cannot race startup
            // inside FSEvents.
            return Self::new(cwd);
        }
        let (fs_tx, fs_rx) = mpsc::channel();
        let mut watches = Self::unbound(cwd, fs_rx);
        watches.start_setup(fs_tx);
        watches
    }

    fn unbound(cwd: &Path, fs_rx: mpsc::Receiver<notify::Event>) -> Self {
        let (fetch_done_tx, fetch_done_rx) = mpsc::channel::<bool>();
        let now = Instant::now();
        Self {
            fs_rx,
            watcher: None,
            setup: None,
            watched_dirs: HashSet::new(),
            tree_watch_complete: false,
            fs_dirty: false,
            last_fs_event: now,
            first_fs_event: now,
            fs_debounce: Duration::from_millis(250),
            fs_scope: Some(Vec::new()),
            watched_dir: cwd.to_path_buf(),
            watched_git_dir: None,
            git_dirty: false,
            last_git_event: now,
            first_git_event: now,
            git_debounce: Duration::from_millis(300),
            last_git_refresh: now,
            git_refresh_interval: Duration::from_secs(2),
            fetch_done_rx,
            fetch_done_tx,
            fetch_running: false,
            last_fetch: now,
            fetch_interval: Duration::from_secs(60),
            fetch_failures: 0,
        }
    }

    fn start_setup(&mut self, fs_tx: mpsc::Sender<notify::Event>) {
        let (tx, rx) = mpsc::channel();
        let cwd = self.watched_dir.clone();
        self.setup = std::thread::Builder::new()
            .name("noide-watch-setup".into())
            .spawn(move || {
                let _ = tx.send(WatchSetup::open(cwd, fs_tx));
            })
            .ok()
            .map(|_| rx);
    }

    fn install(&mut self, setup: WatchSetup) {
        self.watcher = setup.watcher;
        self.watched_dirs = setup.dirs;
        self.tree_watch_complete = setup.tree_watch_complete;
        self.watched_git_dir = setup.git_dir;
    }

    fn finish_setup(&mut self) {
        let Some(setup) = &self.setup else { return };
        match setup.try_recv() {
            Ok(setup) => {
                self.setup = None;
                if setup.cwd == self.watched_dir {
                    self.install(setup);
                    if self.watcher.is_some() {
                        // Reconcile edits made between the initial listing and watch registration.
                        self.fs_scope = None;
                        self.mark_fs_dirty();
                    }
                } else {
                    let (fs_tx, fs_rx) = mpsc::channel();
                    self.fs_rx = fs_rx;
                    self.start_setup(fs_tx);
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => self.setup = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    /// Drain all buffered FS events and classify them into `fs_dirty` / `git_dirty`.
    /// Filters out pure git/objects/ noise (e.g. pack writes during `git add`).
    pub fn drain_events(&mut self) {
        self.finish_setup();
        if self.setup.is_some() {
            return;
        }
        let git_objects_dir = self.watched_git_dir.as_ref().map(|gd| gd.join("objects"));
        // Drain independently of debounce state. A bounded batch keeps input
        // responsive while later ticks collect the rest of a large burst.
        const EVENT_DRAIN_CAP: usize = 4096;
        for _ in 0..EVENT_DRAIN_CAP {
            let Ok(event) = self.fs_rx.try_recv() else { break };
            // Queue-overflow signal (inotify IN_Q_OVERFLOW → notify surfaces
            // EventKind::Other with the Rescan flag). We dropped events, so
            // treat it as a full-rescan trigger for both fs and git.
            if event.need_rescan() {
                // We dropped events, so whatever scope was accumulated no
                // longer describes the change set — the refresh must be full.
                self.fs_scope = None;
                self.mark_fs_dirty();
                self.mark_git_dirty();
                continue;
            }
            // `.all()` is vacuously true on an empty path list, so a pathless
            // event (some backends emit them) must not be classified as
            // objects-noise and dropped — it falls through and marks fs_dirty.
            let dominated_by_objects = !event.paths.is_empty()
                && git_objects_dir
                    .as_ref()
                    .map_or(false, |od| event.paths.iter().all(|p| p.starts_with(od)));
            if dominated_by_objects {
                continue;
            }
            let is_git_event = self.watched_git_dir.as_ref().map_or(false, |gd| {
                event.paths.iter().any(|p| p.starts_with(gd))
            });
            // Pruned-subtree churn (node_modules, target, …) never triggers a
            // refresh. On inotify those dirs are simply not watched; on macOS
            // the single recursive FSEvents stream can't exclude them at watch
            // time, so their events are dropped here. Checked only for
            // non-git events — `.git` is in SKIP_DIRS but its explicit watches
            // must keep working.
            if !is_git_event
                && !event.paths.is_empty()
                && event
                    .paths
                    .iter()
                    .all(|p| in_pruned_subtree(&self.watched_dir, p))
            {
                continue;
            }
            // Keep the manual recursion current: a newly-created directory needs
            // its own watch (notify won't auto-cover it the way a blanket
            // recursive watch would) and a removed one is dropped from the set
            // so a later re-create re-watches it. Skipped for .git paths — the
            // explicit git watches already cover those.
            if !is_git_event {
                self.sync_tree_watches(&event);
            }
            match event.kind {
                notify::EventKind::Create(_)
                | notify::EventKind::Remove(_)
                | notify::EventKind::Modify(_)
                | notify::EventKind::Any => {
                    if is_git_event {
                        self.mark_git_dirty();
                    } else {
                        self.record_fs_scope(&event);
                        self.mark_fs_dirty();
                    }
                }
                _ => {}
            }
        }
    }

    fn mark_fs_dirty(&mut self) {
        if !self.fs_dirty {
            self.first_fs_event = Instant::now();
        }
        self.fs_dirty = true;
        self.last_fs_event = Instant::now();
    }

    fn mark_git_dirty(&mut self) {
        if !self.git_dirty {
            self.first_git_event = Instant::now();
        }
        self.git_dirty = true;
        self.last_git_event = Instant::now();
    }

    /// Maintain the manual recursion as the tree changes: watch a newly-created
    /// (non-pruned) directory and its already-existing children, forget a
    /// removed directory subtree so a later re-create re-watches it, and treat
    /// renames as remove+create — a rename arrives as `Modify(Name)`, not
    /// Create/Remove, on both FSEvents and inotify.
    fn sync_tree_watches(&mut self, event: &notify::Event) {
        if MACOS_RECURSIVE_WATCH {
            // The single recursive FSEvents stream auto-covers created,
            // removed, and renamed directories; there is nothing to maintain.
            return;
        }
        match event.kind {
            notify::EventKind::Create(_) => {
                for path in &event.paths {
                    if path.starts_with(&self.watched_dir)
                        && !self.watched_dirs.contains(path)
                        && path
                            .file_name()
                            .map_or(false, |n| !is_pruned(&n.to_string_lossy()))
                        && std::fs::metadata(path).map_or(false, |m| m.is_dir())
                    {
                        if let Some(ref mut w) = self.watcher {
                            add_watch_tree(w, &mut self.watched_dirs, path, &mut self.tree_watch_complete);
                        }
                    }
                }
            }
            notify::EventKind::Remove(_) => {
                // The kernel drops the inotify watch when the inode goes; just
                // clear our bookkeeping for the removed path and any descendants.
                for path in &event.paths {
                    self.watched_dirs.retain(|p| !p.starts_with(path));
                }
            }
            notify::EventKind::Modify(notify::event::ModifyKind::Name(_)) => {
                // A rename keeps the inode alive, so unlike a true Remove the
                // kernel watch survives under the stale path — drop it and the
                // bookkeeping explicitly. Without this, a directory re-created
                // under a moved-away name reads as "already watched" and never
                // gets a real watch, so its edits go unseen. The renamed-to
                // path (or a dir moved into the tree) is a fresh subtree to
                // watch, exactly like a Create.
                for path in &event.paths {
                    if !path.starts_with(&self.watched_dir) || path == &self.watched_dir {
                        continue;
                    }
                    let stale: Vec<PathBuf> = self
                        .watched_dirs
                        .iter()
                        .filter(|p| p.starts_with(path))
                        .cloned()
                        .collect();
                    for p in stale {
                        if let Some(ref mut w) = self.watcher {
                            let _ = w.unwatch(&p);
                        }
                        self.watched_dirs.remove(&p);
                    }
                    if path
                        .file_name()
                        .map_or(false, |n| !is_pruned(&n.to_string_lossy()))
                        && std::fs::metadata(path).map_or(false, |m| m.is_dir())
                    {
                        if let Some(ref mut w) = self.watcher {
                            add_watch_tree(w, &mut self.watched_dirs, path, &mut self.tree_watch_complete);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Consumed by the event loop's fs-debounce arm: returns the refresh the
    /// debounce expired for. A known scope can be empty after file-only edits.
    pub fn take_fs_refresh(&mut self) -> FsRefresh {
        if !self.fs_dirty
            || !(self.last_fs_event.elapsed() >= self.fs_debounce
                || self.first_fs_event.elapsed() >= DEBOUNCE_MAX_WAIT)
        {
            return FsRefresh::None;
        }
        self.fs_dirty = false;
        match self.fs_scope.replace(Vec::new()) {
            Some(dirs) => FsRefresh::Scoped { root: self.watched_dir.clone(), dirs },
            None => FsRefresh::Full,
        }
    }

    fn record_fs_scope(&mut self, event: &notify::Event) {
        let Some(dirs) = &mut self.fs_scope else { return };
        if event.paths.is_empty() {
            self.fs_scope = None;
            return;
        }
        let file_update = matches!(
            event.kind,
            notify::EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_))
        );
        for p in &event.paths {
            let dir = if p == &self.watched_dir {
                self.watched_dir.as_path()
            } else if let Some(parent) = p.parent().filter(|d| d.starts_with(&self.watched_dir)) {
                parent
            } else {
                self.fs_scope = None;
                return;
            };
            if dirs.iter().any(|d| d == dir) {
                continue;
            }
            // A write or chmod of an existing regular file affects the
            // preview and Git badges. Names and types change via separate
            // create/remove/rename events, including during atomic saves.
            if file_update && p != &self.watched_dir
                && p.symlink_metadata().is_ok_and(|metadata| metadata.is_file())
            {
                continue;
            }
            if dirs.len() >= FS_SCOPE_CAP {
                self.fs_scope = None;
                return;
            }
            dirs.push(dir.to_path_buf());
        }
    }

    /// Returns true and clears the flag if the git debounce interval has expired
    /// (with the same `DEBOUNCE_MAX_WAIT` storm cap as the FS debounce).
    /// Caller should `load_git_status()` + `refresh_diff_if_changed()` when this fires.
    pub fn take_git_debounced(&mut self) -> bool {
        if self.git_dirty
            && (self.last_git_event.elapsed() >= self.git_debounce
                || self.first_git_event.elapsed() >= DEBOUNCE_MAX_WAIT)
        {
            self.git_dirty = false;
            true
        } else {
            false
        }
    }

    /// Returns true and clears `fetch_running` if the background fetch just
    /// finished. A failed fetch doubles the next interval (capped — see
    /// `FETCH_BACKOFF_MAX_SHIFT`); a successful one resets the backoff.
    pub fn take_fetch_completed(&mut self) -> bool {
        if !self.fetch_running {
            return false;
        }
        let Ok(success) = self.fetch_done_rx.try_recv() else {
            return false;
        };
        self.fetch_running = false;
        if success {
            self.fetch_failures = 0;
        } else {
            self.fetch_failures = self.fetch_failures.saturating_add(1);
        }
        true
    }

    /// Effective auto-fetch interval including failure backoff.
    fn current_fetch_interval(&self) -> Duration {
        self.fetch_interval * (1u32 << self.fetch_failures.min(FETCH_BACKOFF_MAX_SHIFT))
    }

    /// True if no fetch is in flight AND the (backoff-adjusted) fetch interval
    /// has elapsed. Caller must additionally check that no sync is running and
    /// a repo root exists.
    pub fn take_fetch_due(&mut self) -> bool {
        if self.fetch_running || self.last_fetch.elapsed() < self.current_fetch_interval() {
            return false;
        }
        self.last_fetch = Instant::now();
        true
    }

    /// Marks a fetch as started. Returns the Sender the background thread should
    /// signal on completion with the fetch's success.
    pub fn start_fetch(&mut self) -> mpsc::Sender<bool> {
        self.fetch_running = true;
        self.last_fetch = Instant::now();
        self.fetch_done_tx.clone()
    }

    /// Fallback polling: returns true iff `is_fallback_mode()` AND the polling
    /// interval has elapsed. Resets the timer when it fires.
    pub fn fallback_poll_due(&mut self) -> bool {
        if self.watcher.is_none() && self.last_git_refresh.elapsed() >= self.git_refresh_interval {
            self.last_git_refresh = Instant::now();
            true
        } else {
            false
        }
    }

    /// Suggested debounce-aware poll timeout. Returns None if nothing is pending
    /// (caller uses its own default, e.g. 250ms). Accounts for the storm cap so
    /// a `DEBOUNCE_MAX_WAIT`-forced refresh isn't discovered a poll cycle late.
    pub fn pending_debounce_timeout(&self) -> Option<Duration> {
        if self.fs_dirty {
            let quiet = self.fs_debounce.saturating_sub(self.last_fs_event.elapsed());
            let cap = DEBOUNCE_MAX_WAIT.saturating_sub(self.first_fs_event.elapsed());
            Some(quiet.min(cap).max(Duration::from_millis(1)))
        } else if self.git_dirty {
            let quiet = self.git_debounce.saturating_sub(self.last_git_event.elapsed());
            let cap = DEBOUNCE_MAX_WAIT.saturating_sub(self.first_git_event.elapsed());
            Some(quiet.min(cap).max(Duration::from_millis(1)))
        } else {
            None
        }
    }

    /// Re-bind notify watches when `app.cwd` changed. Clears any pending dirty flags
    /// (their source directory is gone).
    pub fn on_dir_changed(&mut self, new_cwd: &Path) {
        if let Some(ref mut w) = self.watcher {
            // Drop the whole previous tree of watches, then re-walk the new cwd.
            for p in self.watched_dirs.drain() {
                let _ = w.unwatch(&p);
            }
            self.tree_watch_complete = true;
            if add_watch_tree(w, &mut self.watched_dirs, new_cwd, &mut self.tree_watch_complete) {
                let new_git_dir = git2::Repository::discover(new_cwd)
                    .ok()
                    .map(|repo| repo.path().to_path_buf());
                if new_git_dir != self.watched_git_dir {
                    if let Some(ref old_gd) = self.watched_git_dir {
                        unwatch_git_dir(w, old_gd);
                    }
                    if let Some(ref new_gd) = new_git_dir {
                        watch_git_dir(w, new_gd);
                    }
                    self.watched_git_dir = new_git_dir;
                }
            } else {
                self.watcher = None;
                self.watched_dirs.clear();
                self.watched_git_dir = None;
            }
        }
        self.watched_dir = new_cwd.to_path_buf();
        // Scope entries reference the previous cwd — meaningless now. Also
        // clears any pending dirty flags (their source directory is gone).
        self.fs_scope = Some(Vec::new());
        self.fs_dirty = false;
        self.git_dirty = false;
    }

    /// True if the currently-watched dir no longer matches the caller's cwd.
    pub fn watched_dir_differs(&self, cwd: &Path) -> bool {
        self.watched_dir != cwd
    }

    pub fn can_index_search(&self, cwd: &Path) -> bool {
        self.watcher.is_some() && self.tree_watch_complete && !self.fs_dirty && self.watched_dir == cwd
    }

    // ── Test-only helpers ──────────────────────────────────────────

    /// Whether events from `path` will be seen — the behavioral question the
    /// watcher tests care about, answered per platform strategy: membership in
    /// the per-dir watch set on inotify platforms; existing + under the root +
    /// not pruned under macOS's single recursive stream.
    #[cfg(test)]
    pub fn test_is_watching(&self, path: &Path) -> bool {
        if MACOS_RECURSIVE_WATCH {
            return self.watched_dirs.contains(&self.watched_dir)
                && path.exists()
                && path.starts_with(&self.watched_dir)
                && !in_pruned_subtree(&self.watched_dir, path);
        }
        self.watched_dirs.contains(path)
    }

    #[cfg(test)]
    pub fn test_mark_fs_dirty_now(&mut self) {
        self.fs_dirty = true;
        self.last_fs_event = Instant::now();
        self.first_fs_event = Instant::now();
    }

    #[cfg(test)]
    pub fn test_mark_fs_dirty_at(&mut self, at: Instant) {
        self.fs_scope = None;
        self.fs_dirty = true;
        self.last_fs_event = at;
        self.first_fs_event = at;
    }

    #[cfg(test)]
    pub fn test_mark_fs_dirty_span(&mut self, first: Instant, last: Instant) {
        self.fs_dirty = true;
        self.first_fs_event = first;
        self.last_fs_event = last;
    }

    #[cfg(test)]
    pub fn test_mark_git_dirty_at(&mut self, at: Instant) {
        self.git_dirty = true;
        self.last_git_event = at;
        self.first_git_event = at;
    }

    #[cfg(test)]
    pub fn test_fs_dirty(&self) -> bool {
        self.fs_dirty
    }

    #[cfg(test)]
    pub fn test_git_dirty(&self) -> bool {
        self.git_dirty
    }

    /// Route `drain_events` through a controlled channel: the real stream keeps
    /// feeding its own (now detached) receiver, so live FS events cannot
    /// pollute a test's scripted event sequence.
    #[cfg(test)]
    pub fn test_install_rx(&mut self, rx: mpsc::Receiver<notify::Event>) {
        self.fs_rx = rx;
    }

    /// Point the classifier at a git dir without a real repository —
    /// classification is purely prefix-based, the directory need not exist.
    #[cfg(test)]
    pub fn test_set_git_dir(&mut self, git_dir: PathBuf) {
        self.watched_git_dir = Some(git_dir);
    }

    #[cfg(test)]
    pub fn test_set_git_refresh_interval(&mut self, d: Duration) {
        self.git_refresh_interval = d;
    }

    #[cfg(test)]
    pub fn test_drop_watcher(&mut self) {
        self.watcher = None;
    }

    #[cfg(test)]
    pub fn test_current_fetch_interval(&self) -> Duration {
        self.current_fetch_interval()
    }
}

/// Heavy / build / VCS / IDE directories we never watch. Shared with the search
/// walker so the two skip-sets can't drift. Skipping these at *every* tree level
/// is what keeps the watch bounded on node_modules-heavy (pnpm monorepo) trees.
fn is_pruned(name: &str) -> bool {
    crate::search::SKIP_DIRS.iter().any(|&d| d == name)
}

/// Whether `path` sits inside a pruned directory under `root` — i.e. any
/// component of its root-relative path is in `SKIP_DIRS`. This is the
/// event-time twin of the watch-time pruning: the macOS recursive stream
/// delivers events for the whole subtree, so node_modules churn is filtered
/// here instead of at watch registration.
fn in_pruned_subtree(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|rel| {
        rel.components().any(|c| match c {
            std::path::Component::Normal(n) => is_pruned(&n.to_string_lossy()),
            _ => false,
        })
    })
}

/// Add a non-recursive watch on `root` and every non-pruned descendant
/// directory, recording each in `watched`. This is the manual, pruned stand-in
/// for `RecursiveMode::Recursive` (which can't exclude paths). Symlinked dirs
/// are never descended (cycle / escape guard — matching notify's own recursive
/// behavior). Returns whether `root` itself got watched; the caller treats a
/// failed root as "no usable watcher" and degrades to polling.
fn add_watch_tree(
    w: &mut notify::RecommendedWatcher,
    watched: &mut HashSet<PathBuf>,
    root: &Path,
    complete: &mut bool,
) -> bool {
    if MACOS_RECURSIVE_WATCH {
        // One recursive FSEvents stream covers the whole subtree — see
        // MACOS_RECURSIVE_WATCH for why per-dir streams are a startup hang
        // on big trees. Only the root is recorded; coverage questions are
        // answered by prefix + prune checks, not per-dir bookkeeping.
        if w.watch(root, RecursiveMode::Recursive).is_ok() {
            watched.insert(root.to_path_buf());
            return true;
        }
        return false;
    }
    let root_ok = watch_one(w, watched, root);
    *complete &= root_ok;
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if depth >= WATCH_MAX_DEPTH {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            *complete = false;
            continue;
        };
        for entry in rd {
            // Trust readdir's d_type; a symlink reports is_dir()==false, so it
            // (and any pruned dir) is skipped without an extra stat.
            let Ok((entry, ft)) = entry.and_then(|e| e.file_type().map(|ft| (e, ft))) else {
                *complete = false;
                continue;
            };
            if !ft.is_dir() || is_pruned(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let child = entry.path();
            if watch_one(w, watched, &child) {
                stack.push((child, depth + 1));
            } else {
                *complete = false;
            }
        }
    }
    root_ok
}

/// Watch one directory non-recursively, recording it. Idempotent: a path
/// already in `watched` is a no-op success (no redundant syscall).
fn watch_one(w: &mut notify::RecommendedWatcher, watched: &mut HashSet<PathBuf>, path: &Path) -> bool {
    if watched.contains(path) {
        return true;
    }
    if w.watch(path, RecursiveMode::NonRecursive).is_ok() {
        watched.insert(path.to_path_buf());
        true
    } else {
        false
    }
}

fn watch_git_dir(watcher: &mut notify::RecommendedWatcher, git_dir: &Path) {
    let _ = watcher.watch(git_dir, RecursiveMode::NonRecursive);
    let refs_dir = git_dir.join("refs");
    if refs_dir.exists() {
        let _ = watcher.watch(&refs_dir, RecursiveMode::Recursive);
    }
}

fn unwatch_git_dir(watcher: &mut notify::RecommendedWatcher, git_dir: &Path) {
    let _ = watcher.unwatch(git_dir);
    let refs_dir = git_dir.join("refs");
    let _ = watcher.unwatch(&refs_dir);
}
