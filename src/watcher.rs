use notify::{RecursiveMode, Watcher as _};
use notify::event::ModifyKind;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, mpsc};
use std::time::{Duration, Instant};

const SMALL_BURST: usize = 4;

/// Filesystem + git + auto-fetch watcher state, extracted from event::run.
///
/// Owns the notify::Watcher, debounce timers, and the auto-fetch mpsc channel.
/// Does not own the sync channel — that belongs to event::run.
pub(crate) struct Watchers {
    fs_rx: mpsc::Receiver<notify::Event>,
    watcher: Option<notify::RecommendedWatcher>,
    setup: Option<mpsc::Receiver<WatchSetup>>,
    filter: Option<Arc<RwLock<WatchFilter>>>,
    /// Every directory we hold a (non-recursive) inotify watch on: the cwd
    /// subtree minus pruned dirs (`is_pruned` — node_modules/.pnpm-store/…/.git).
    /// Tracked so `on_dir_changed` can drop the whole tree, newly-created dirs
    /// can be watched incrementally, and removed ones cleaned up. On macOS
    /// (`MACOS_RECURSIVE_WATCH`) it holds just the cwd root — a single
    /// recursive FSEvents stream covers the subtree, with pruning done at
    /// event time instead. The `.git` watches live outside this set (see
    /// `git_watches`).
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
    git_dirs: Option<GitDirs>,
    git_watches: Vec<PathBuf>,
    git_layout_dirty: bool,
    git_dirty: bool,
    index_only: bool,
    last_git_event: Instant,
    first_git_event: Instant,
    git_debounce: Duration,

    last_git_refresh: Instant,
    git_refresh_interval: Duration,
    last_head_check: Instant,
    observed_head: Option<(PathBuf, Option<git2::Oid>)>,

    fetch_done_rx: mpsc::Receiver<bool>,
    fetch_done_tx: mpsc::Sender<bool>,
    fetch_running: bool,
    last_fetch: Instant,
    fetch_interval: Duration,

    /// Directories whose listings may have changed during this debounce.
    /// An empty scope covers file-only edits. None requests a full reload
    /// after a rescan signal, an unscoped event, or too many directories.
    fs_scope: Option<Vec<PathBuf>>,
    /// Exact paths for incremental Git status, or None when this batch could
    /// change a whole subtree or exceeds the bounded path count.
    fs_paths: Option<Vec<PathBuf>>,
    recent_fs_deliveries: [Option<Instant>; SMALL_BURST],
    recent_git_deliveries: [Option<Instant>; SMALL_BURST],
    wake: crate::wake::Wake,
    fetch_failures: u32,
}

struct WatchSetup {
    cwd: PathBuf,
    watcher: Option<notify::RecommendedWatcher>,
    dirs: HashSet<PathBuf>,
    tree_watch_complete: bool,
    git_dirs: Option<GitDirs>,
    git_watches: Vec<PathBuf>,
    filter: Arc<RwLock<WatchFilter>>,
}

#[derive(Clone, PartialEq, Eq)]
struct GitDirs {
    local: PathBuf,
    common: PathBuf,
}

impl GitDirs {
    fn discover(root: &Path) -> Option<Self> {
        if let Ok(repo) = git2::Repository::discover(root) {
            return Some(Self { local: repo.path().into(), common: repo.commondir().into() });
        }
        // Watch a newly created .git even if git init has yet to write HEAD.
        let marker = root.join(".git");
        marker.is_dir().then(|| Self { local: marker.clone(), common: marker })
    }

    fn relative<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.strip_prefix(&self.local).or_else(|_| path.strip_prefix(&self.common)).ok()
    }

    fn update_watches(&self, watcher: &mut notify::RecommendedWatcher, root: &Path, watched: &mut Vec<PathBuf>) {
        let mut paths = vec![(self.common.clone(), RecursiveMode::NonRecursive),
            (self.common.join("refs"), RecursiveMode::Recursive),
            (self.common.join("info"), RecursiveMode::Recursive),
            (self.common.join("logs/refs"), RecursiveMode::NonRecursive),
            (self.local.join("rebase-merge"), RecursiveMode::NonRecursive),
            (self.local.join("rebase-apply"), RecursiveMode::NonRecursive)];
        if self.local != self.common {
            paths.push((self.local.clone(), RecursiveMode::NonRecursive));
        }
        // The recursive macOS worktree watch already covers its own .git.
        paths.retain(|(path, _)| !(MACOS_RECURSIVE_WATCH && path.starts_with(root)) && path.is_dir());
        watched.retain(|path| {
            let keep = paths.iter().any(|(p, _)| p == path);
            if !keep { let _ = watcher.unwatch(path); }
            keep
        });
        for (path, mode) in paths {
            if !watched.contains(&path) && watcher.watch(&path, mode).is_ok() {
                watched.push(path);
            }
        }
    }
}

/// Filter recursive backend noise at the source, before queueing or waking
/// the terminal. The bindings follow the watched root and Git directories.
struct WatchFilter {
    root: PathBuf,
    git: Option<GitDirs>,
}

impl WatchFilter {
    fn new(root: &Path, git: Option<GitDirs>) -> Self {
        Self { root: root.into(), git }
    }

    fn includes(root: &Path, git: Option<&GitDirs>, event: &notify::Event) -> bool {
        if event.need_rescan() { return true; }
        if !matches!(event.kind, notify::EventKind::Create(_) | notify::EventKind::Remove(_)
            | notify::EventKind::Modify(_) | notify::EventKind::Any) { return false; }
        event.paths.is_empty() || event.paths.iter().any(|p| {
            if is_git_marker(root, p) {
                true
            } else if let Some(rel) = git.and_then(|g| g.relative(p)) {
                // Git publishes a new index by renaming index.lock to index.
                // Starting a scan on the lock alone races the transaction.
                !rel.starts_with("objects") && rel != Path::new("index.lock")
            } else {
                p.starts_with(root) && !in_pruned_subtree(root, p)
            }
        })
    }
}

fn is_git_marker(root: &Path, path: &Path) -> bool {
    path.parent() == Some(root) && path.file_name().is_some_and(|name| name == ".git")
}

impl WatchSetup {
    fn open(cwd: PathBuf, tx: mpsc::Sender<notify::Event>, wake: crate::wake::Wake) -> Self {
        let mut dirs = HashSet::new();
        let mut tree_watch_complete = true;
        let git_dirs = GitDirs::discover(&cwd);
        let mut git_watches = Vec::new();
        let filter = Arc::new(RwLock::new(WatchFilter::new(&cwd, git_dirs.clone())));
        let events = filter.clone();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res && events.read().map_or(true, |f| WatchFilter::includes(&f.root, f.git.as_ref(), &event)) {
                let _ = tx.send(event);
                wake.notify();
            }
        })
        .ok();
        if let Some(w) = &mut watcher && !add_watch_tree(w, &mut dirs, &cwd, &mut tree_watch_complete) {
            watcher = None;
            dirs.clear();
        }
        // The worktree watch prunes .git on inotify. Watch the index, HEAD,
        // and refs explicitly, including when the Git directory is elsewhere.
        if let (Some(w), Some(git)) = (&mut watcher, &git_dirs) {
            git.update_watches(w, &cwd, &mut git_watches);
        }
        Self { cwd, watcher, dirs, tree_watch_complete, git_dirs, git_watches, filter }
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

const HEAD_CHECK_INTERVAL: Duration = Duration::from_millis(500);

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
    Scoped { root: PathBuf, dirs: Vec<PathBuf>, paths: Option<Vec<PathBuf>> },
}

impl Watchers {
    #[cfg(test)]
    pub fn new(cwd: &Path) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut watches = Self::unbound(cwd, rx);
        watches.install(WatchSetup::open(cwd.to_owned(), tx, Default::default()));
        watches
    }

    pub fn start(cwd: &Path, wake: crate::wake::Wake) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut watches = Self::unbound(cwd, rx);
        watches.wake = wake.clone();
        if MACOS_RECURSIVE_WATCH {
            watches.install(WatchSetup::open(cwd.to_owned(), tx, wake));
        } else {
            watches.start_setup(tx);
        }
        watches
    }

    fn unbound(cwd: &Path, fs_rx: mpsc::Receiver<notify::Event>) -> Self {
        let (fetch_done_tx, fetch_done_rx) = mpsc::channel::<bool>();
        let now = Instant::now();
        Self {
            fs_rx,
            watcher: None,
            setup: None,
            filter: None,
            watched_dirs: HashSet::new(),
            tree_watch_complete: false,
            fs_dirty: false,
            last_fs_event: now,
            first_fs_event: now,
            fs_debounce: Duration::from_millis(250),
            fs_scope: Some(Vec::new()),
            fs_paths: Some(Vec::new()),
            recent_fs_deliveries: [None; SMALL_BURST],
            recent_git_deliveries: [None; SMALL_BURST],
            wake: Default::default(),
            watched_dir: cwd.to_path_buf(),
            git_dirs: None,
            git_watches: Vec::new(),
            git_layout_dirty: false,
            git_dirty: false,
            index_only: true,
            last_git_event: now,
            first_git_event: now,
            git_debounce: Duration::from_millis(300),
            last_git_refresh: now,
            git_refresh_interval: Duration::from_secs(2),
            last_head_check: now,
            observed_head: None,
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
        let wake = self.wake.clone();
        self.setup = std::thread::Builder::new()
            .name("noide-watch-setup".into())
            .spawn(move || {
                let _ = tx.send(WatchSetup::open(cwd, fs_tx, wake.clone()));
                wake.notify();
            })
            .ok()
            .map(|_| rx);
    }

    fn install(&mut self, setup: WatchSetup) {
        self.filter = Some(setup.filter);
        self.watcher = setup.watcher;
        self.watched_dirs = setup.dirs;
        self.tree_watch_complete = setup.tree_watch_complete;
        self.git_dirs = setup.git_dirs;
        self.git_watches = setup.git_watches;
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
                self.index_only = false;
                self.mark_git_dirty();
                continue;
            }
            // A queued event can outlive a directory change.
            if !WatchFilter::includes(&self.watched_dir, self.git_dirs.as_ref(), &event) { continue; }
            if event.paths.iter().any(|p| is_git_marker(&self.watched_dir, p)) {
                self.git_layout_dirty = true;
                self.fs_scope = None;
                self.mark_fs_dirty();
                self.index_only = false;
                self.mark_git_dirty();
                continue;
            }
            let is_git_event = self.git_dirs.as_ref().is_some_and(|git| {
                event.paths.iter().any(|p| git.relative(p).is_some())
            });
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
                        let git = self.git_dirs.as_ref().unwrap();
                        let is_index = |p: &PathBuf| p.parent() == Some(git.local.as_path())
                            && matches!(p.file_name().and_then(|n| n.to_str()), Some("index" | "index.lock"));
                        self.index_only &= event.paths.iter().all(is_index);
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

    /// Gather the paths in an isolated (possibly atomic) save in one tick.
    /// During a sustained burst, keep the normal quiet window and storm cap.
    fn remaining(last_delivery: Option<Instant>, last: Instant, first: Instant, quiet: Duration) -> Duration {
        let delay = if last_delivery.is_some_and(|t| first.duration_since(t) < quiet) {
            quiet
        } else {
            Duration::from_millis(1)
        };
        delay.saturating_sub(last.elapsed()).min(DEBOUNCE_MAX_WAIT.saturating_sub(first.elapsed()))
    }

    fn fs_wait(&self) -> Duration {
        // Back-to-back interactive saves should both reach the screen. Allow
        // four small batches per quiet window before using the storm policy.
        // Directory rescans and large batches keep the single leading refresh.
        let small = self.fs_scope.is_some() && self.fs_paths.as_ref()
            .is_some_and(|p| (1..=SMALL_BURST).contains(&p.len()));
        let previous = self.recent_fs_deliveries[if small { SMALL_BURST - 1 } else { 0 }];
        Self::remaining(previous, self.last_fs_event, self.first_fs_event, self.fs_debounce)
    }

    fn git_wait(&self) -> Duration {
        // A short sequence of Git commands should stay responsive. Continuous
        // metadata writes still share the trailing debounce and storm cap.
        Self::remaining(self.recent_git_deliveries[SMALL_BURST - 1],
            self.last_git_event, self.first_git_event, self.git_debounce)
    }

    pub fn take_fs_refresh(&mut self) -> FsRefresh {
        if !self.fs_dirty || !self.fs_wait().is_zero() { return FsRefresh::None; }
        self.fs_dirty = false;
        self.recent_fs_deliveries.rotate_right(1);
        self.recent_fs_deliveries[0] = Some(Instant::now());
        let paths = self.fs_paths.replace(Vec::new());
        match self.fs_scope.replace(Vec::new()) {
            Some(dirs) => FsRefresh::Scoped { root: self.watched_dir.clone(), dirs, paths },
            None => FsRefresh::Full,
        }
    }

    fn record_fs_scope(&mut self, event: &notify::Event) {
        if let Some(paths) = &mut self.fs_paths {
            for path in &event.paths {
                if !path.starts_with(&self.watched_dir) || path == &self.watched_dir
                    || matches!(event.kind, notify::EventKind::Create(notify::event::CreateKind::Folder)
                        | notify::EventKind::Remove(notify::event::RemoveKind::Folder))
                {
                    self.fs_paths = None;
                    break;
                }
                if !paths.contains(path) {
                    if paths.len() == crate::git::status::paths::PATH_LIMIT {
                        self.fs_paths = None;
                        break;
                    }
                    paths.push(path.clone());
                }
            }
        }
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

    /// Consume the classification only after this Git burst is delivered.
    pub fn take_index_only(&mut self) -> bool { std::mem::replace(&mut self.index_only, true) }

    /// Returns true and clears the flag if the git debounce interval has expired
    /// (with the same `DEBOUNCE_MAX_WAIT` storm cap as the FS debounce).
    /// Once delivered, `take_index_only` tells the log whether its history needs reloading.
    pub fn take_git_debounced(&mut self) -> bool {
        if self.git_dirty && self.git_wait().is_zero() {
            self.git_dirty = false;
            self.recent_git_deliveries.rotate_right(1);
            self.recent_git_deliveries[0] = Some(Instant::now());
            if !self.index_only {
                self.update_git_watches();
            }
            true
        } else {
            false
        }
    }

    /// Resolve HEAD as a fallback for commit notifications missed by the
    /// watcher, and when an apparent index write may be part of a commit.
    pub fn check_git_head(&mut self, repo: Option<&git2::Repository>, git_event: bool) -> bool {
        let Some(repo) = repo else {
            self.observed_head = None;
            return false;
        };
        let previous = self.observed_head.as_mut().filter(|(dir, _)| dir == repo.path());
        if previous.is_some() && !git_event
            && (self.git_dirty || self.last_head_check.elapsed() < HEAD_CHECK_INTERVAL)
        {
            return false;
        }
        self.last_head_check = Instant::now();
        let head = repo.refname_to_id("HEAD").ok();
        if let Some((_, previous)) = previous {
            std::mem::replace(previous, head) != head
        } else {
            self.observed_head = Some((repo.path().to_owned(), head));
            false
        }
    }

    pub fn take_git_layout_change(&mut self) -> bool {
        if !std::mem::take(&mut self.git_layout_dirty) { return false; }
        self.git_dirs = GitDirs::discover(&self.watched_dir);
        self.update_git_watches();
        true
    }

    fn update_git_watches(&mut self) {
        if let Some(filter) = &self.filter && let Ok(mut filter) = filter.write() {
            *filter = WatchFilter::new(&self.watched_dir, self.git_dirs.clone());
        }
        if let Some(w) = &mut self.watcher {
            if let Some(git) = &self.git_dirs {
                git.update_watches(w, &self.watched_dir, &mut self.git_watches);
            } else {
                for path in self.git_watches.drain(..) { let _ = w.unwatch(&path); }
            }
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
        [self.fs_dirty.then(|| self.fs_wait()), self.git_dirty.then(|| self.git_wait())]
            .into_iter().flatten().min()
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
            if !add_watch_tree(w, &mut self.watched_dirs, new_cwd, &mut self.tree_watch_complete) {
                self.watcher = None;
                self.watched_dirs.clear();
                self.git_watches.clear();
            }
        }
        self.watched_dir = new_cwd.to_path_buf();
        self.git_dirs = GitDirs::discover(new_cwd);
        self.update_git_watches();
        // Scope entries reference the previous cwd — meaningless now. Also
        // clears any pending dirty flags (their source directory is gone).
        self.fs_scope = Some(Vec::new());
        self.fs_paths = Some(Vec::new());
        self.recent_fs_deliveries.fill(None);
        self.recent_git_deliveries.fill(None);
        self.fs_dirty = false;
        self.git_dirty = false;
        self.git_layout_dirty = false;
        self.index_only = true;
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

    #[cfg(test)]
    pub fn test_with_events(cwd: &Path) -> (Self, mpsc::Sender<notify::Event>) {
        let (tx, rx) = mpsc::channel();
        (Self::unbound(cwd, rx), tx)
    }

    /// Point the classifier at a git dir without a real repository —
    /// classification is purely prefix-based, the directory need not exist.
    #[cfg(test)]
    pub fn test_set_git_dir(&mut self, git_dir: PathBuf) {
        self.git_dirs = Some(GitDirs { local: git_dir.clone(), common: git_dir });
    }

    #[cfg(test)]
    pub fn test_set_git_refresh_interval(&mut self, d: Duration) {
        self.git_refresh_interval = d;
    }

    #[cfg(test)]
    pub fn test_set_last_git_refresh(&mut self, at: Instant) {
        self.last_git_refresh = at;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestDir, git};

    #[test]
    fn head_check_detects_external_commit_without_a_ref_event() {
        let root = TestDir::git();
        let repo = git2::Repository::open(&root).unwrap();
        let (mut watchers, _) = Watchers::test_with_events(&root);
        assert!(!watchers.check_git_head(Some(&repo), false));

        git(&root, &["commit", "--allow-empty", "-qm", "first commit"]);
        assert!(watchers.check_git_head(Some(&repo), true), "an index event can accompany a new HEAD");

        git(&root, &["commit", "--allow-empty", "-qm", "second commit"]);
        watchers.last_head_check = Instant::now() - HEAD_CHECK_INTERVAL;
        assert!(watchers.check_git_head(Some(&repo), false));
        watchers.last_head_check = Instant::now() - HEAD_CHECK_INTERVAL;
        assert!(!watchers.check_git_head(Some(&repo), false), "already observed HEAD");
    }
}
