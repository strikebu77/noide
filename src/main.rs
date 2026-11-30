use crossterm::{
    cursor,
    event::{DisableFocusChange, DisableMouseCapture, EnableFocusChange},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    widgets::ListState,
    Terminal,
};
use std::{
    collections::{HashSet, VecDeque},
    env, fs,
    io::{self, stdout, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::SystemTime,
};
use syntect::{
    highlighting::{HighlightState as SynHlState, Highlighter, RangedHighlightIterator, Theme},
    parsing::{ParseState, ScopeStack, SyntaxSet},
};

mod action;
mod clipboard;
mod event;
mod git;
mod git_mode;
mod img;
mod input;
mod picker;
mod preview;
mod search;
mod trash_target;
mod tree;
mod ui;
mod util;
mod watcher;
use action::Action;
use clipboard::{base64_encode, osc52_sequence, Selection};
use util::{platform_opener, spawn_detached, visual_row_count};

// Re-imports used only inside the test module:
#[cfg(test)]
#[allow(unused_imports)]
use action::key_to_action;
#[cfg(test)]
#[allow(unused_imports)]
use git::run_git_sync;
use git::sync::SyncRequest;
use git::{DiffViewLine, GitFileStatus, GitState, HunkPatch};
use preview::PreviewState;
use tree::{Entry, build_staged_tree, collapse_tree, read_dir_entries, staged_dir_children};
use ui::{fill_bg, footer_hints, put_str, render_hline, split_list_preview, VLine};

/// Mouse capture enabling exactly the modes noide uses — click (`?1000h`),
/// button-drag for text selection (`?1002h`), and extended coordinates
/// (`?1015h` urxvt + `?1006h` SGR) — but **not** report-all-motion (`?1003h`).
///
/// crossterm's `EnableMouseCapture` always turns on `?1003h`, which makes the
/// terminal emit a Moved event for every cell the pointer crosses. noide reads
/// no hover/Moved events, so that only floods the event loop and can wedge a raw
/// terminal (tmux silently swallows the flood — hence "works in tmux, hangs
/// outside"). Note we must *not* fix this by sending `?1003l` after
/// `EnableMouseCapture`: a trailing partial disable makes tmux conclude the app
/// relinquished the mouse and stop forwarding it entirely (no clicks, no
/// scroll). Instead enable a coherent set with `?1003h` simply never turned on —
/// correct for tmux and raw terminals alike. Windows reports mouse via the
/// console API (no ANSI modes, no all-motion flood), so defer to crossterm's
/// winapi path there, unchanged from its stock behavior.
pub(crate) struct EnableMouse;

impl crossterm::Command for EnableMouse {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        // ?1000h click · ?1002h button-drag · ?1015h+?1006h extended coords.
        // Deliberately omits ?1003h (report-all-motion). See struct docs.
        f.write_str("\x1b[?1000h\x1b[?1002h\x1b[?1015h\x1b[?1006h")
    }
    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        use crossterm::Command;
        crossterm::event::EnableMouseCapture.execute_winapi()
    }
    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        // Force the winapi path on Windows so mouse behaves exactly as stock
        // crossterm (it reads console records, not these ANSI modes).
        false
    }
}

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);
static THEME: LazyLock<Theme> = LazyLock::new(|| {
    two_face::theme::extra()
        .get(two_face::theme::EmbeddedThemeName::Base16OceanDark)
        .clone()
});
// Highlighter::new rebuilds the theme's selector caches; share one instance
// instead of paying that per highlighted line.
static HIGHLIGHTER: LazyLock<Highlighter<'static>> =
    LazyLock::new(|| Highlighter::new(&THEME));

const IN_MEMORY_PREVIEW_BYTES: u64 = 256 * 1024;
const PREVIEW_CACHE_CAPACITY: usize = 4;
pub(crate) const BINARY_CHECK_BYTES: usize = 8192;
const SPINNER: &[char] = &['◜', '◠', '◝', '◞', '◡', '◟'];
const MAX_TREE_DEPTH: usize = 20;
pub(crate) const TAB_WIDTH: u16 = 4;

// ── Color Palette ──────────────────────────────────────────────
pub(crate) const C_FG: Color = Color::Indexed(253);
pub(crate) const C_FG_DIM: Color = Color::Indexed(243);
pub(crate) const C_FG_MUTED: Color = Color::Indexed(238);
pub(crate) const C_ACCENT: Color = Color::Indexed(105);
pub(crate) const C_ACCENT_DARK: Color = Color::Indexed(60);
pub(crate) const C_DIR: Color = Color::Indexed(111);
pub(crate) const C_GIT_MOD: Color = Color::Yellow;
pub(crate) const C_GIT_ADD: Color = Color::Indexed(114);
pub(crate) const C_GIT_DEL: Color = Color::Red;

pub(crate) const C_BTN_STAGE_FG: Color = Color::Rgb(160, 230, 160);
pub(crate) const C_BTN_STAGE_BG: Color = Color::Rgb(25, 55, 25);
pub(crate) const C_BTN_DISCARD_FG: Color = Color::Rgb(230, 160, 160);
pub(crate) const C_BTN_DISCARD_BG: Color = Color::Rgb(55, 22, 22);
pub(crate) const C_BTN_SYNC_FG: Color = Color::Rgb(180, 210, 240);
pub(crate) const C_BTN_SYNC_BG: Color = Color::Rgb(20, 35, 55);

pub(crate) const C_SEARCH_HL_BG: Color = Color::Rgb(90, 75, 15);

// Background of modal overlays (render_modal_frame: dialogs use their tinted
// C_BTN_*_BG variants, pickers this neutral dark).
pub(crate) const C_MODAL_BG: Color = Color::Rgb(26, 28, 38);

// Diff line backgrounds (full-file + git-mode read-only diff views).
pub(crate) const C_DIFF_ADD_BG: Color = Color::Rgb(20, 40, 20);
pub(crate) const C_DIFF_DEL_BG: Color = Color::Rgb(50, 20, 20);
pub(crate) const C_DIFF_ADD_EMPH_BG: Color = Color::Rgb(40, 80, 40);
pub(crate) const C_DIFF_DEL_EMPH_BG: Color = Color::Rgb(90, 35, 35);

// Text on a C_ACCENT_DARK strip (diff footer + git-mode inner header).
pub(crate) const C_HEADER_FG: Color = Color::White;
pub(crate) const C_HEADER_DIM: Color = Color::Indexed(250);

// Text drawn on top of a C_ACCENT fill (search cursor cell + "Aa" toggle).
pub(crate) const C_ON_ACCENT: Color = Color::Black;

fn syntect_to_color(c: syntect::highlighting::Color) -> Color {
    Color::Rgb(c.r, c.g, c.b)
}

/// UI-side helpers for GitFileStatus that depend on color/modifier constants
/// (kept in main.rs because they reference UI palette).
impl GitFileStatus {
    fn color(self) -> Option<Color> {
        match self {
            Self::Clean => None,
            Self::Modified => Some(C_GIT_MOD),
            Self::Added => Some(C_GIT_ADD),
            Self::Deleted => Some(C_GIT_DEL),
            Self::Untracked => Some(C_FG_DIM),
            Self::Ignored => Some(C_FG_DIM),
            Self::Conflicted => Some(C_GIT_DEL),
        }
    }

    fn modifier(self) -> Modifier {
        match self {
            Self::Conflicted => Modifier::BOLD,
            _ => Modifier::empty(),
        }
    }
}

pub(crate) struct HlState {
    pub(crate) parse: ParseState,
    pub(crate) highlight: SynHlState,
    pub(crate) byte_offset: usize,
    /// Parser progress is independent of retained colors during a refresh.
    pub(crate) next_line: usize,
}

/// One file's highlight state inside a diff view — a single-file diff has one
/// segment spanning the whole view, a combined commit diff has one per file
/// (each possibly a different language). Holds the file's full old/new text and
/// the incrementally-built per-line highlight spans, plus the `[view_start,
/// view_end)` range of `DiffState::view` rows it owns. Syntect state is set up
/// lazily (`hl_inited`) the first time the file scrolls on screen, so a commit
/// touching 200 files only pays to highlight the handful actually viewed.
pub(crate) struct DiffSeg {
    pub(crate) view_start: usize,
    pub(crate) view_end: usize,
    /// Filename for syntax detection (basename extracted by `init_hl_state`).
    pub(crate) name: String,
    pub(crate) content_old: Arc<str>,
    pub(crate) content_new: Arc<str>,
    /// Survives freeing the source text after highlighting reaches EOF.
    pub(crate) source_keys: (u64, u64),
    pub(crate) hl_old: Vec<Vec<(String, Style)>>,
    pub(crate) hl_new: Vec<Vec<(String, Style)>>,
    pub(crate) hl_state_old: Option<HlState>,
    pub(crate) hl_state_new: Option<HlState>,
    /// Whether `hl_state_*` were set up. Tells "not yet touched" (still owes
    /// highlighting) apart from "inited, no syntax" (plain text — nothing to do).
    pub(crate) hl_inited: bool,
}

impl DiffSeg {
    /// Whether view row `i` falls inside this segment's range.
    fn covers(&self, i: usize) -> bool {
        i >= self.view_start && i < self.view_end
    }
}

/// One inline image block in the live diff view: the build-time spec (bytes +
/// reserved rows) plus the lazily built protocol. The protocol is encoded for
/// a specific content width (`built_w`) and rebuilt when the pane resizes.
pub(crate) struct DiffImgSlot {
    pub(crate) spec: git::diff::DiffImage,
    pub(crate) proto: Option<ratatui_image::sliced::SlicedProtocol>,
    pub(crate) built_w: u16,
    /// Background decode currently assigned to this block. Results carry the
    /// same id, so a rebuilt/navigated-away diff cannot consume stale pixels.
    pub(crate) decode_job: Option<u64>,
    pub(crate) render_job: Option<u64>,
    pub(crate) failed: Option<&'static str>,
}

pub(crate) struct DiffState {
    pub(crate) view: Arc<[DiffViewLine]>,
    pub(crate) hunk_starts: Arc<[usize]>,
    pub(crate) hunk_index: Option<usize>,
    pub(crate) hunks: Arc<[HunkPatch]>,
    /// Per-file highlight segments, ordered by and non-overlapping in their
    /// `view` ranges. See [`DiffSeg`].
    pub(crate) segs: Vec<DiffSeg>,
    /// Inline image blocks (image files in the diff), decoded lazily like the
    /// highlight segments. See [`DiffImgSlot`].
    pub(crate) images: Vec<DiffImgSlot>,
    /// How the blocks in `images` were sized — the post-draw relayout check
    /// rebuilds a `SizedFor` diff when the pane geometry it was built for no
    /// longer matches the screen. See [`git::diff::ImgSizing`].
    pub(crate) img_sizing: git::diff::ImgSizing,
    pub(crate) max_old_lineno: usize,
    pub(crate) max_new_lineno: usize,
}

impl DiffState {
    pub(crate) fn clear(&mut self) {
        self.view = Arc::default();
        self.hunk_starts = Arc::default();
        self.hunk_index = None;
        self.hunks = Arc::default();
        self.segs.clear();
        self.images.clear();
        self.img_sizing = git::diff::ImgSizing::Fixed;
        self.max_old_lineno = 0;
        self.max_new_lineno = 0;
    }

    /// Replace the inline image blocks from a freshly loaded diff. Each
    /// starts undecoded; an idle slice starts the single background decoder
    /// for visible blocks (the image analogue of `set_segments`).
    pub(crate) fn set_images(
        &mut self,
        images: Vec<git::diff::DiffImage>,
        sizing: git::diff::ImgSizing,
    ) {
        self.images = images
            .into_iter()
            .map(|spec| DiffImgSlot {
                spec,
                proto: None,
                built_w: 0,
                decode_job: None,
                render_job: None,
                failed: None,
            })
            .collect();
        self.img_sizing = sizing;
    }

    /// Replace the highlight segments from a freshly loaded diff. Each starts
    /// un-highlighted; its syntect state is set up lazily on first view.
    pub(crate) fn set_segments(&mut self, segments: Vec<crate::git::diff::DiffSegment>) {
        self.segs = segments
            .into_iter()
            .map(|s| DiffSeg {
                view_start: s.view_start,
                view_end: s.view_end,
                name: s.name,
                source_keys: s.source_keys,
                content_old: s.content_old,
                content_new: s.content_new,
                hl_old: Vec::new(),
                hl_new: Vec::new(),
                hl_state_old: None,
                hl_state_new: None,
                hl_inited: false,
            })
            .collect();
    }

    /// The segment owning view row `i` — the file that row belongs to — if any.
    /// Segments are sorted by `view_start` and non-overlapping, so this is a
    /// binary search, cheap to call per visible row while drawing.
    pub(crate) fn seg_for_view(&self, i: usize) -> Option<&DiffSeg> {
        let after = self.segs.partition_point(|s| s.view_start <= i);
        self.segs[..after].last().filter(|s| s.covers(i))
    }

    /// Whether any file overlapping the visible window `[scroll, target)` still
    /// owes a row that is on screen. Goes false once the visible files' visible
    /// lines are highlighted — even though `highlighting_pending` may stay true
    /// for files below the fold — so the event loop drops to idle polling
    /// instead of spin-redrawing the off-screen tail. Mirrors the file-preview
    /// gate; the two must agree on the same window as `advance_visible_highlights`.
    pub(crate) fn highlight_pending_for(&self, scroll: usize, target: usize) -> bool {
        let clamped = target.min(self.view.len());
        for s in &self.segs {
            if s.view_end <= scroll || s.view_start >= clamped {
                continue; // file not in the visible window
            }
            if !s.hl_inited {
                // Un-inited but holding text → still owes highlighting.
                if !s.content_old.is_empty() || !s.content_new.is_empty() {
                    return true;
                }
                continue;
            }
            let (max_old, max_new) = self.visible_max_lines(s, scroll, clamped);
            if preview::highlight_pending(&s.hl_state_old, max_old) {
                return true;
            }
            if preview::highlight_pending(&s.hl_state_new, max_new) {
                return true;
            }
        }
        false
    }

    /// Highest old/new source line number among `seg`'s rows within the visible
    /// window `[scroll, clamped)`. FileHeader rows overload the line-number
    /// fields with their `+N -M` stat counts, so they're excluded.
    fn visible_max_lines(&self, seg: &DiffSeg, scroll: usize, clamped: usize) -> (usize, usize) {
        let start = seg.view_start.max(scroll);
        let end = seg.view_end.min(clamped);
        let (mut max_old, mut max_new) = (0usize, 0usize);
        for dl in self.view.get(start..end).unwrap_or(&[]) {
            if dl.kind == crate::git::DiffLineKind::FileHeader {
                continue;
            }
            if let Some(n) = dl.old_lineno {
                max_old = max_old.max(n);
            }
            if let Some(n) = dl.new_lineno {
                max_new = max_new.max(n);
            }
        }
        (max_old, max_new)
    }

    /// Advance per-file highlighting for every file overlapping the visible
    /// window `[scroll, target)`, top file first, until `deadline` passes or
    /// `keep_going()` returns false (input arrived). Each visible file's syntect
    /// state is set up on first touch, only its on-screen lines are highlighted,
    /// and its text is freed once it is fully highlighted. Off-screen files are
    /// never touched, so a big multi-file commit diff only pays for what's on
    /// screen. Must scope to the same window as `highlight_pending_for`.
    pub(crate) fn advance_visible_highlights(
        &mut self,
        scroll: usize,
        target: usize,
        deadline: std::time::Instant,
        mut keep_going: impl FnMut() -> bool,
    ) {
        let clamped = target.min(self.view.len());
        for si in 0..self.segs.len() {
            let (vs, ve) = (self.segs[si].view_start, self.segs[si].view_end);
            if ve <= scroll || vs >= clamped {
                continue; // file not in the visible window
            }
            if !self.segs[si].hl_inited {
                self.init_segment(si);
            }
            let (max_old, max_new) = self.visible_max_lines(&self.segs[si], scroll, clamped);
            loop {
                let seg = &mut self.segs[si];
                let old_done = !preview::highlight_pending(&seg.hl_state_old, max_old);
                let new_done = !preview::highlight_pending(&seg.hl_state_new, max_new);
                if old_done && new_done {
                    break;
                }
                if std::time::Instant::now() >= deadline || !keep_going() {
                    return;
                }
                if !old_done {
                    advance_hl(&seg.content_old, &mut seg.hl_state_old, &mut seg.hl_old);
                }
                if !new_done {
                    advance_hl(&seg.content_new, &mut seg.hl_state_new, &mut seg.hl_new);
                }
            }
            // Free the file's text once both sides hit EOF (state cleared). A
            // partly-highlighted file keeps its content for the next scroll.
            let seg = &mut self.segs[si];
            if seg.hl_state_old.is_none() && seg.hl_state_new.is_none() {
                seg.content_old = Arc::default();
                seg.content_new = Arc::default();
            }
        }
    }

    /// Lazily set up segment `si`'s syntect highlighters from its filename and
    /// first line. Idempotent — flips `hl_inited`.
    fn init_segment(&mut self, si: usize) {
        let first_owned: Option<String> = {
            let seg = &self.segs[si];
            seg.content_new
                .lines()
                .next()
                .or_else(|| seg.content_old.lines().next())
                .map(str::to_owned)
        };
        let name = self.segs[si].name.clone();
        let st_old = init_hl_state(&name, first_owned.as_deref());
        let st_new = init_hl_state(&name, first_owned.as_deref());
        let seg = &mut self.segs[si];
        seg.hl_state_old = st_old;
        seg.hl_state_new = st_new;
        seg.hl_inited = true;
    }
}

impl Default for DiffState {
    fn default() -> Self {
        Self {
            view: Arc::default(),
            hunk_starts: Arc::default(),
            hunk_index: None,
            hunks: Arc::default(),
            segs: Vec::new(),
            images: Vec::new(),
            img_sizing: git::diff::ImgSizing::Fixed,
            max_old_lineno: 0,
            max_new_lineno: 0,
        }
    }
}

#[derive(Default)]
pub(crate) struct SyncState {
    pub(crate) rect: Rect,
    auto_fetch_settings: Option<PathBuf>,
    /// Deferred to next loop iteration so draw() can show spinner before blocking spawn.
    pub(crate) pending: Option<SyncRequest>,
    pub(crate) running: bool,
    pub(crate) spinner_frame: usize,
}

/// Background branch switch (`git checkout`), mirroring `SyncState`'s
/// pending → spawn → running lifecycle: the picker accepts into `pending`,
/// the event loop spawns the worker after a draw, and the header shows a
/// spinner next to the branch name while `running`.
#[derive(Default)]
pub(crate) struct SwitchState {
    /// Branch-name hit-rect in the header (both main and git-log headers via
    /// `draw_git_right`) — click opens the branch picker. Zeroed while a
    /// switch is running, like `SyncState::rect` during a sync.
    pub(crate) rect: Rect,
    /// Worktree and branch to check out, set by `picker_accept`; taken by the event loop.
    pub(crate) pending: Option<(PathBuf, String)>,
    pub(crate) running: bool,
    pub(crate) spinner_frame: usize,
}

#[derive(Default)]
pub(crate) struct DialogState {
    /// Pending discard-file confirmation: (rel_path, is_staged).
    pub(crate) confirm_discard: Option<(PathBuf, bool)>,
    pub(crate) confirm_discard_hunk: Option<input::HunkDiscard>,
    pub(crate) confirm_delete: Option<trash_target::TrashTarget>,
    pub(crate) error: Option<String>,
    /// Sync hit a credentials failure: holds the short reason for the actionable
    /// "couldn't authenticate" dialog. Enter arms `ExitState::auth_retry` (an
    /// interactive, TUI-suspended retry); any other key cancels.
    pub(crate) confirm_auth: Option<(SyncRequest, String)>,
    pub(crate) confirm_auto_fetch: Option<(git::autofetch::AutoFetchRepo, bool)>,
}

#[derive(Default)]
pub(crate) struct SelectionState {
    pub(crate) selection: Option<Selection>,
    /// Button currently held down (for press visual effect).
    pub(crate) pressed_button: Option<PressedButton>,
}

#[derive(Default)]
pub(crate) struct ExitState {
    pub(crate) cd_on_exit: bool,
    pub(crate) open_path: Option<(PathBuf, bool)>,
    /// Set when the user accepts the "couldn't authenticate" dialog: the event
    /// loop suspends the TUI and re-runs the sync interactively so git/ssh can
    /// prompt for credentials on the real terminal (see `event::run`).
    pub(crate) auth_retry: Option<SyncRequest>,
}

struct PreviewCacheEntry {
    path: PathBuf,
    mtime: SystemTime,
    len: u64,
    content: String,
    line_spans: Vec<(usize, usize)>,
}

#[derive(Default)]
struct PreviewCache {
    entries: VecDeque<PreviewCacheEntry>,
}

impl PreviewCache {
    fn get(
        &mut self,
        path: &Path,
        mtime: SystemTime,
        len: u64,
    ) -> Option<(String, Vec<(usize, usize)>)> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.path == path && entry.mtime == mtime && entry.len == len)?;
        let entry = self.entries.remove(index)?;
        let value = (entry.content.clone(), entry.line_spans.clone());
        self.entries.push_front(entry);
        Some(value)
    }

    fn insert(
        &mut self,
        path: PathBuf,
        mtime: SystemTime,
        len: u64,
        content: String,
        line_spans: Vec<(usize, usize)>,
    ) {
        self.entries.retain(|entry| entry.path != path);
        self.entries.push_front(PreviewCacheEntry {
            path,
            mtime,
            len,
            content,
            line_spans,
        });
        if self.entries.len() > PREVIEW_CACHE_CAPACITY {
            self.entries.pop_back();
        }
    }
}

#[derive(Clone)]
struct GitStatusReplyRx(
    std::rc::Rc<std::sync::mpsc::Receiver<git::GitStatusResult>>,
);

impl GitStatusReplyRx {
    fn try_recv(
        &self,
    ) -> Result<git::GitStatusResult, std::sync::mpsc::TryRecvError> {
        self.0.try_recv()
    }
}

pub(crate) struct App {
    pub(crate) cwd: PathBuf,
    pub(crate) entries: Vec<Entry>,
    /// Staged files (index changes vs HEAD), displayed as a tree.
    pub(crate) staged_entries: Vec<Entry>,
    /// Flat list of staged file paths for tree reconstruction on expand.
    pub(crate) staged_files: Vec<(String, GitFileStatus, Option<(usize, usize)>)>,
    pub(crate) state: ListState,
    /// Selection at the start of wheel scrolling; unchanged selection may stay offscreen.
    pub(crate) wheel_selection: Option<usize>,
    /// Preview pane: file content (or diff), scroll, syntax highlighting, screen mirror.
    pub(crate) preview: PreviewState,
    /// Four most recently used text previews, invalidated by metadata identity.
    preview_cache: PreviewCache,
    diff_cache: git::cache::DiffCache,
    pub(crate) git: GitState,
    /// File list area (for mouse click-to-select).
    pub(crate) list_rect: Rect,
    /// Screen rects for hunk stage/discard buttons (rebuilt on each draw).
    pub(crate) hunk_button_rects: Vec<HunkButtonRect>,
    pub(crate) sel: SelectionState,
    pub(crate) dialog: DialogState,
    pub(crate) sync: SyncState,
    /// Background branch switch (picker → `git checkout`).
    pub(crate) switch: SwitchState,
    /// Standardized modal picker (currently: branch switcher).
    pub(crate) picker: picker::PickerState,
    pub(crate) exit: ExitState,
    pub(crate) search: search::SearchState,
    pub(crate) git_mode: git_mode::GitModeState,
    /// Cached repository handle for main-thread git work, keyed by the cwd
    /// it was discovered from (see `ensure_repo`).
    pub(crate) repo_cache: Option<(PathBuf, git2::Repository)>,
    /// Image preview: protocol picker (query-detected once at startup) plus
    /// the decoded-image MRU cache. Tests keep the half-block default.
    pub(crate) img: img::ImgState,
    /// When set, the next render does a full repaint (`swap_buffers`×2) instead
    /// of ratatui's incremental cell-diff, then clears itself. Set on the first
    /// frame, terminal resize, focus-gain, editor-return, and Ctrl+L — the cases
    /// where on-screen state may have diverged from ratatui's previous-buffer
    /// model (the diff is buffer-to-buffer and can't detect a garbled or
    /// externally-overwritten screen). Normal frames diff incrementally, so tmux
    /// only parses the cells that actually changed. See AGENTS.md "Rendering".
    pub(crate) force_full_redraw: bool,
    /// Background git-status scan (large-repo offload). `request_git_status`
    /// arms `spawn` (or `rescan`, if a scan is already running); the event loop
    /// sends work after a draw and drains it via `try_finish_git_status`.
    /// The worker thread and its exclusively-owned repository handle live for
    /// the App lifetime; only the synchronous `load_git_status` path uses
    /// `repo_cache` on the UI thread. Old staged rows and badges remain visible
    /// while a scan is in flight.
    pub(crate) git_status_loading: bool,
    pub(crate) git_status_spawn: bool,
    pub(crate) git_status_rescan: bool,
    pub(crate) git_status_rx: Option<GitStatusReplyRx>,
    status_worker_tx: Option<std::sync::mpsc::Sender<git::status::StatusRequest>>,
    /// Retains the persistent worker's reply receiver while the existing drain
    /// path takes `git_status_rx` back to `None` between scans.
    status_worker_rx: Option<GitStatusReplyRx>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum PressedButton {
    Stage(usize),
    Discard(usize),
    Unstage(usize),
    Sync,
    /// Expand/collapse toggle on the git-mode inner header.
    HeaderExpand,
    /// Branch name in the header — opens the branch picker.
    Branch,
    /// A row of the modal picker (index into `PickerState::filtered`).
    PickerRow(usize),
}

struct HunkButtonRect {
    hunk_idx: usize,
    stage_rect: Rect,
    discard_rect: Rect,
}

/// Advance incremental highlighting by one line. Returns false when done.
pub(crate) fn advance_hl(
    content: &str,
    hl_state: &mut Option<HlState>,
    output: &mut Vec<Vec<(String, Style)>>,
) -> bool {
    let ss = &*SYNTAX_SET;
    let highlighter = &*HIGHLIGHTER;

    let hl = match hl_state.as_mut() {
        Some(hl) if hl.byte_offset <= content.len() => hl,
        _ => return false,
    };

    let remaining = &content[hl.byte_offset..];
    if remaining.is_empty() {
        *hl_state = None;
        return false;
    }

    // Include \n in the line — syntect's parse_line requires it for correct
    // multi-line state tracking (docstrings, heredocs, block comments).
    let line_end = remaining.find('\n').map_or(remaining.len(), |i| i + 1);
    let line = &remaining[..line_end];

    // Skipping a line loses parser context; stop this file's syntax pass so
    // subsequent lines use plain text instead of misleading stale state.
    const HIGHLIGHT_MAX_LINE_BYTES: usize = 4096;
    if line.len() > HIGHLIGHT_MAX_LINE_BYTES {
        output.truncate(hl.next_line);
        *hl_state = None;
        return false;
    }

    let spans = match hl.parse.parse_line(line, ss) {
        Ok(ops) => {
            let iter =
                RangedHighlightIterator::new(&mut hl.highlight, &ops, line, highlighter);
            iter.filter_map(|(style, text, _)| {
                let text = text.trim_end_matches('\n');
                if text.is_empty() { return None; }
                Some((
                    text.to_string(),
                    Style::default().fg(syntect_to_color(style.foreground)),
                ))
            })
            .collect()
        }
        Err(_) => vec![(
            line.trim_end_matches('\n').to_string(),
            Style::default().fg(C_FG),
        )],
    };

    if let Some(cached) = output.get_mut(hl.next_line) {
        *cached = spans;
    } else {
        output.push(spans);
    }
    hl.next_line += 1;
    hl.byte_offset += line_end;

    if hl.byte_offset >= content.len() {
        *hl_state = None;
        return false;
    }
    true
}

/// Maps an extension the bundled syntax set doesn't register to a registered
/// extension token to retry the lookup with. syntect's `find_syntax_by_extension`
/// is an exact (case-insensitive) match against the extensions each grammar
/// declares, and several common ones are simply absent — most notably the JS
/// module variants (`.mjs`/`.cjs`), since the bundled JavaScript grammar lists
/// only `js`/`htc` (whereas TypeScript already lists `mts`/`cts`).
///
/// Deliberately conservative: only genuine variants/supersets where the target
/// grammar is the *correct* answer, never a best-effort guess. Extensions with
/// no honest target in this set (`.ps1`, `.vb`, `.prisma`, `.pug`, `.astro`, …)
/// are intentionally absent — plain text is more truthful than mis-highlighting.
/// `ext` is matched lowercased by the caller.
fn ext_alias(ext: &str) -> Option<&'static str> {
    Some(match ext {
        // JavaScript modules / variants (the bundled JS grammar lists only js/htc).
        // No JSX-specific grammar exists here, so JavaScript is the correct base.
        "mjs" | "cjs" | "es6" | "jsx" => "js",
        // JSON supersets/variants.
        "jsonc" | "json5" | "ndjson" => "json",
        // CUDA is C++.
        "cu" | "cuh" => "cpp",
        // PostCSS is a CSS superset.
        "postcss" => "css",
        // MDX is Markdown (+ JSX); Markdown is the correct base.
        "mdx" => "markdown",
        // `.latex` is LaTeX, same as the registered `.tex`.
        "latex" => "tex",
        _ => return None,
    })
}

/// Initialize an incremental highlight state for the given filename.
/// Detects language by: full filename → file extension → extension alias
/// (see `ext_alias`) → first-line/shebang.
fn init_hl_state(filename: &str, first_line: Option<&str>) -> Option<HlState> {
    let ss = &*SYNTAX_SET;
    let plain = ss.find_syntax_plain_text();
    let is_plain = |s: &syntect::parsing::SyntaxReference| std::ptr::eq(s, plain);
    let path = std::path::Path::new(filename);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");

    let mut syntax = ss.find_syntax_by_extension(name);
    if syntax.is_none_or(|s| is_plain(s)) && !ext.is_empty() {
        if let Some(s) = ss.find_syntax_by_extension(ext) {
            syntax = Some(s);
        }
    }
    if syntax.is_none_or(|s| is_plain(s)) && !ext.is_empty() {
        if let Some(s) = ext_alias(&ext.to_ascii_lowercase())
            .and_then(|alias| ss.find_syntax_by_extension(alias))
        {
            syntax = Some(s);
        }
    }
    if syntax.is_none_or(|s| is_plain(s)) {
        if let Some(line) = first_line {
            if let Some(s) = ss.find_syntax_by_first_line(line) {
                syntax = Some(s);
            }
        }
    }

    let syntax = syntax.unwrap_or(plain);
    if is_plain(syntax) {
        return None;
    }
    Some(HlState {
        parse: ParseState::new(syntax),
        highlight: SynHlState::new(&HIGHLIGHTER, ScopeStack::new()),
        byte_offset: 0,
        next_line: 0,
    })
}

impl App {
    // ── Lifecycle ───────────────────────────────────────────────
    #[cfg(test)]
    fn new(path: PathBuf) -> Self {
        let mut app = Self::start(path);
        app.load_repo_context();
        app.update_preview_auto();
        app
    }

    fn start(path: PathBuf) -> Self {
        let mut app = App {
            cwd: path,
            entries: Vec::new(),
            staged_entries: Vec::new(),
            staged_files: Vec::new(),
            state: ListState::default(),
            wheel_selection: None,
            preview: PreviewState::new(),
            preview_cache: PreviewCache::default(),
            diff_cache: git::cache::DiffCache::default(),
            git: GitState::default(),
            list_rect: Rect::default(),
            hunk_button_rects: Vec::new(),
            sel: SelectionState::default(),
            dialog: DialogState::default(),
            sync: SyncState { auto_fetch_settings: git::autofetch::settings_file(), ..Default::default() },
            switch: SwitchState::default(),
            picker: picker::PickerState::default(),
            exit: ExitState::default(),
            search: search::SearchState::default(),
            git_mode: git_mode::GitModeState::default(),
            repo_cache: None,
            img: img::ImgState::new(),
            force_full_redraw: true,
            git_status_loading: false,
            git_status_spawn: false,
            git_status_rescan: false,
            git_status_rx: None,
            status_worker_tx: None,
            status_worker_rx: None,
        };
        app.load_directory();
        app
    }

    /// Make sure `repo_cache` holds a repository discovered from the current
    /// cwd, re-discovering only when cwd changed. Returns false when cwd is
    /// not inside a git repository.
    pub(crate) fn ensure_repo(&mut self) -> bool {
        if let Some((cwd, _)) = &self.repo_cache {
            if *cwd == self.cwd {
                return true;
            }
        }
        self.repo_cache = git2::Repository::discover(&self.cwd)
            .ok()
            .map(|r| (self.cwd.clone(), r));
        self.repo_cache.is_some()
    }

    // ── Selection & list queries (read-only) ────────────────────
    fn selected_path(&self) -> Option<(PathBuf, bool)> {
        let entry = self.selected_entry()?;
        Some((self.cwd.join(&entry.path), entry.is_dir))
    }

    /// Visual rows: header + entries + bottom border, or 0 if empty.
    fn staged_visual_len(&self) -> usize {
        if self.staged_entries.is_empty() { 0 } else { 1 + self.staged_entries.len() + 1 }
    }

    /// Total items in the unified list (staged section rows + file entries).
    pub(crate) fn total_list_len(&self) -> usize {
        self.staged_visual_len() + self.entries.len()
    }

    /// Whether a unified list index is a non-interactive chrome row
    /// (staged header, bottom border, or spacer).
    pub(crate) fn is_chrome_row(&self, i: usize) -> bool {
        let end = self.staged_entries_end();
        if end == 0 { return false; }
        i == 0 || i == end
    }

    /// End index (exclusive) of staged entries in the unified list.
    fn staged_entries_end(&self) -> usize {
        if self.staged_entries.is_empty() { 0 } else { 1 + self.staged_entries.len() }
    }

    /// Whether the current selection is on a staged entry (not header/border/spacer).
    pub(crate) fn in_staged_section(&self) -> bool {
        let end = self.staged_entries_end();
        if end == 0 { return false; }
        self.state.selected().map_or(false, |i| i >= 1 && i < end)
    }

    /// Find a file's unified list index by rel_path, preferring `prefer_staged` section.
    fn find_unified_index(&self, rel_path: &Path, prefer_staged: bool) -> Option<usize> {
        let sv = self.staged_visual_len();
        let in_staged = self.staged_entries.iter().position(|e| e.path == rel_path).map(|i| 1 + i);
        let in_files = self.entries.iter().position(|e| e.path == rel_path).map(|i| sv + i);
        if prefer_staged { in_staged.or(in_files) } else { in_files.or(in_staged) }
    }

    /// Expand every ancestor directory of `rel_path` (e.g. "src/ui/search.rs"
    /// expands `src`, then `src/ui`) and return the unified list index of the
    /// leaf entry. Returns None if any ancestor or the leaf itself is missing.
    pub(crate) fn reveal_rel_path(&mut self, rel_path: &str) -> Option<usize> {
        let segments: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
        if segments.is_empty() {
            return None;
        }
        // Walk ancestor dirs and expand each if collapsed.
        for depth in 0..segments.len() - 1 {
            let partial = segments[..=depth].join("/");
            let idx = self.entries.iter().position(|e| e.is_dir && e.path == Path::new(&partial))?;
            if !self.entries[idx].expanded {
                self.expand_dir(idx);
                if self.entries[idx].expanded {
                    self.request_git_status();
                }
            }
        }
        let leaf_idx = self.entries.iter().position(|e| e.path == Path::new(rel_path))?;
        let sv = self.staged_visual_len();
        Some(sv + leaf_idx)
    }

    /// Close the search overlay and reveal the target in noide's own view:
    /// folder → cd into it, file → select + preview, line-hit → select +
    /// preview + scroll to the matched line.
    pub(crate) fn open_search_hit(&mut self, hit: &search::SearchHit) {
        use search::SearchHit;
        match hit {
            SearchHit::Folder { rel_path, .. } => {
                let target = self.cwd.join(rel_path.as_ref());
                if target.is_dir() {
                    self.cwd = target;
                    self.load_dir();
                }
            }
            SearchHit::File { rel_path, .. } => {
                if let Some(idx) = self.reveal_rel_path(rel_path) {
                    self.state.select(Some(idx));
                    self.update_preview_auto();
                }
            }
            SearchHit::Line { rel_path, line_no, .. } => {
                if let Some(idx) = self.reveal_rel_path(rel_path) {
                    self.state.select(Some(idx));
                    self.clear_preview_interaction();
                    // Force file view so line_no maps directly to scroll.
                    self.preview.diff_mode = false;
                    self.preview.manual_mode = true;
                    self.update_preview();
                    self.preview.jump_to_line(*line_no);
                }
            }
        }
    }

    /// After a git operation, re-select the entry by rel_path or clamp.
    pub(crate) fn reselect_after_git_op(&mut self, rel_path: impl AsRef<Path>, prefer_staged: bool) {
        let rel_path = rel_path.as_ref();
        let total = self.total_list_len();
        if total == 0 {
            self.state.select(None);
        } else if let Some(idx) = self.find_unified_index(rel_path, prefer_staged) {
            util::reselect_with_scroll(&mut self.state, Some(idx));
        } else {
            let sel = self.state.selected().unwrap_or(0).min(total - 1);
            self.state.select(Some(sel));
        }
    }

    /// Get the currently selected entry (from staged or file list).
    pub(crate) fn selected_entry(&self) -> Option<&Entry> {
        let i = self.state.selected()?;
        let end = self.staged_entries_end();
        let sv = self.staged_visual_len();
        if end > 0 && i >= 1 && i < end {
            self.staged_entries.get(i - 1)
        } else if sv > 0 && i >= sv {
            self.entries.get(i - sv)
        } else if sv == 0 {
            self.entries.get(i)
        } else {
            None // on staged header, border, or spacer
        }
    }

    /// Get the index into self.entries for the current selection (None if in staged section).
    fn selected_file_index(&self) -> Option<usize> {
        let i = self.state.selected()?;
        let sv = self.staged_visual_len();
        if sv > 0 {
            if i >= sv { Some(i - sv) } else { None }
        } else {
            Some(i)
        }
    }


    // ── Directory loading & reload ──────────────────────────────
    fn load_dir(&mut self) {
        self.load_directory();
        self.load_repo_context();
        self.update_preview_auto();
    }

    fn load_directory(&mut self) {
        // Resolve symlinks in cwd (every load_dir caller just changed it:
        // startup, Enter on a dir, go-to-parent, search folder-open). git and
        // the FS watcher only speak physical paths — libgit2's workdir and
        // FSEvents/inotify events come back resolved — so a logical cwd (a
        // symlinked dir, macOS's /var → /private/var) silently breaks the
        // repo-relative path mapping: no diffs, wrong badges, missed events.
        if let Ok(canonical) = fs::canonicalize(&self.cwd) {
            self.cwd = canonical;
        }
        self.populate_entries();
        // These paths belonged to the previous cwd. Keeping them across cd
        // would display (and allow operations on) unrelated staged entries.
        // Same-directory background reloads preserve decoration separately.
        self.clear_git_status();
        self.state.select((!self.entries.is_empty()).then_some(0));
    }

    fn load_repo_context(&mut self) {
        if self.ensure_repo() && let Some((_, repo)) = &self.repo_cache {
            self.git = GitState::for_directory(repo);
            // The worker computes badges and tracking counts while branch and
            // worktree metadata are already available for navigation.
            self.request_git_status();
        }
    }

    pub(crate) fn reload_dir(&mut self) {
        self.reload_dir_inner(false, watcher::FsRefresh::Full);
    }

    /// Background variant for the watcher / focus paths: the directory re-read
    /// and selection restore happen now, but the O(repo) git status scan is
    /// offloaded (badges and the staged section refresh a frame later) so a file
    /// save in a huge repo doesn't freeze the UI. The previous staged section
    /// stays visible during the scan, so the selection restore below maps
    /// against stable indices.
    pub(crate) fn reload_dir_bg(&mut self) {
        self.reload_dir_inner(true, watcher::FsRefresh::Full);
    }

    /// Refresh the preview and Git status after a write. If the watcher also
    /// reports listing changes, rebuild those directories and preserve the
    /// untouched expanded subtrees. A stale scope triggers a full reload.
    pub(crate) fn reload_dir_bg_scoped(&mut self, refresh: watcher::FsRefresh) {
        if let watcher::FsRefresh::Scoped { root, dirs } = &refresh
            && *root == self.cwd && dirs.is_empty()
        {
            self.search.invalidate_index();
            self.request_git_status();
            if !self.git_mode.active {
                self.update_preview_auto();
            }
            return;
        }
        self.reload_dir_inner(true, refresh);
    }

    fn reload_dir_inner(&mut self, async_status: bool, refresh: watcher::FsRefresh) {
        self.search.invalidate_index();
        // Determine what was previously selected: staged or file entry
        let was_staged = self.in_staged_section();
        let selected_rel = self.selected_entry().map(|e| e.path.clone());
        let previous_state = self.state.clone();
        let deleted: std::collections::HashMap<String, Option<(u32, u32)>> = if async_status {
            self.entries.iter().filter(|e| !e.is_dir && e.git_status == GitFileStatus::Deleted)
                .map(|e| (e.rel_path.clone(), e.diff_stat)).collect()
        } else { std::collections::HashMap::new() };

        // Rebuild the entry list: scoped in-place refresh when the watcher's
        // scope is usable, otherwise the traditional full rebuild. Both arms
        // complete the git-status step (async request or synchronous scan).
        self.full_or_scoped_reload(async_status, &refresh);
        if !deleted.is_empty() {
            self.inject_deleted_entries(deleted.keys().cloned());
            for entry in &mut self.entries {
                if entry.git_status == GitFileStatus::Deleted {
                    if let Some(stat) = deleted.get(&entry.rel_path) { entry.diff_stat = *stat; }
                }
            }
        }

        let sv = self.staged_visual_len();
        let found = selected_rel.as_ref().and_then(|rel| {
            if was_staged {
                // Look in staged entries first
                self.staged_entries.iter().position(|e| e.path == *rel)
                    .map(|i| 1 + i)
            } else {
                self.entries.iter().position(|e| e.path == *rel)
                    .map(|i| sv + i)
            }
        });
        let total = self.total_list_len();
        let new_index = found.or_else(|| {
            if total > 0 {
                let mut idx = sv.min(total.saturating_sub(1));
                // Avoid landing on a chrome row (staged header/border)
                if self.is_chrome_row(idx) {
                    // Try the last staged entry instead
                    let end = self.staged_entries_end();
                    if end > 1 { idx = end - 1; } else { idx = 0; }
                    if self.is_chrome_row(idx) { return None; }
                }
                Some(idx)
            } else {
                None
            }
        });
        self.state = previous_state;
        util::reselect_with_scroll(&mut self.state, new_index);
        // While git mode is active the shared preview belongs to it (the commit
        // diff is managed via git_mode.preview_dirty). Rebuilding it here from
        // the hidden main-view selection would blank the commit diff until the
        // user next navigates — same guard as refresh_diff_if_changed /
        // flush_nav_preview. exit_git_mode rebuilds the preview on its way out.
        if !self.git_mode.active {
            self.update_preview_auto();
        }
    }

    /// The entry-list rebuild half of `reload_dir_inner`: the traditional full
    /// rebuild (whole-cwd re-read + re-expand), or the scoped in-place rebuild
    /// when the refresh carries a usable scope.
    fn full_or_scoped_reload(&mut self, async_status: bool, refresh: &watcher::FsRefresh) {
        if let watcher::FsRefresh::Scoped { root, dirs } = refresh {
            if *root == self.cwd {
                match self.scoped_rebuild_entries(dirs) {
                    Ok(()) => {
                        if async_status {
                            // Region rebuilds carried the surviving rows'
                            // decoration in place; just arm the scan.
                            self.request_git_status();
                        } else {
                            self.load_git_status();
                        }
                        return;
                    }
                    Err(()) => {} // fall back to the full rebuild
                }
            }
        }

        // Collect expanded directory rel_paths (shallow-first order is preserved)
        let expanded: Vec<PathBuf> = self
            .entries
            .iter()
            .filter(|e| e.is_dir && e.expanded)
            .map(|e| e.path.clone())
            .collect();

        // Snapshot the current git decoration before `populate_entries` wipes
        // it (read_dir_entries returns every entry Clean / no stat / no summary).
        // The async path re-applies it onto the rebuilt entries so the list
        // keeps its badges between the dir re-read and the off-thread status
        // scan landing — otherwise every file save blanks all git decoration
        // for a frame and it visibly flickers back. Empty (and the carry-over
        // skipped) on the synchronous path, which re-applies status this tick.
        // The old entries are moved (populate_entries replaces them anyway),
        // so a huge expanded tree doesn't clone every path + summary per save.
        let prev_decoration: std::collections::HashMap<
            PathBuf,
            (GitFileStatus, Option<(u32, u32)>, Option<String>),
        > = if async_status {
            std::mem::take(&mut self.entries)
                .into_iter()
                .map(|e| (e.path, (e.git_status, e.diff_stat, e.git_dir_summary)))
                .collect()
        } else {
            std::collections::HashMap::new()
        };

        self.populate_entries();

        // Re-expand previously expanded directories
        for rel in &expanded {
            if let Some(idx) = self.entries.iter().position(|e| e.path == *rel && e.is_dir) {
                self.expand_dir(idx);
            }
        }
        if async_status {
            self.request_git_status();
            // Carry the snapshot decoration onto the freshly-read entries
            // (matched by rel_path) so the badges / `+N −M` stats / colors stay
            // put until the background scan's apply_git_status overwrites them.
            // Untouched files keep the correct status; the one file you just
            // saved at worst shows its new badge a frame late instead of the
            // whole list blanking and flickering back.
            for e in &mut self.entries {
                if let Some((status, stat, summary)) = prev_decoration.get(&e.path) {
                    e.git_status = *status;
                    e.diff_stat = *stat;
                    e.git_dir_summary = summary.clone();
                }
            }
        } else {
            self.load_git_status();
        }
    }

    /// Scoped rebuild: re-read the listing of each changed directory in place
    /// (`Ok`), or report `Err` when the scope no longer maps onto disk (a
    /// scoped dir vanished) so the caller falls back to a full reload. Rows
    /// for dirs that are collapsed or not displayed need no refresh — nothing
    /// of theirs is on screen — so they are skipped, not treated as failures.
    fn scoped_rebuild_entries(&mut self, dirs: &[PathBuf]) -> Result<(), ()> {
        let root_in_scope = dirs.iter().any(|d| *d == self.cwd);
        if root_in_scope {
            let cwd = self.cwd.clone();
            let len = self.entries.len();
            self.rebuild_region(&cwd, Path::new(""), 0, 0..len)?;
        }
        let mut rels: Vec<(PathBuf, PathBuf)> = Vec::new();
        for d in dirs {
            if d == &self.cwd {
                continue;
            }
            if let Ok(rel) = d.strip_prefix(&self.cwd) {
                rels.push((rel.to_path_buf(), d.clone()));
            }
        }
        for (rel, abs) in rels {
            let Some(idx) = self.entries.iter().position(|e| e.is_dir && e.path == rel) else {
                continue; // not displayed (collapsed ancestor / beyond screen tree)
            };
            if !self.entries[idx].expanded {
                continue; // collapsed: its children are not on screen
            }
            let depth = self.entries[idx].depth + 1;
            let sub_start = idx + 1;
            let sub_end = sub_start
                + self.entries[sub_start..]
                    .iter()
                    .position(|e| e.depth < depth)
                    .unwrap_or(self.entries.len() - sub_start);
            self.rebuild_region(&abs, &rel, depth, sub_start..sub_end)?;
        }
        Ok(())
    }

    /// Replace `span` in `self.entries` with a fresh listing of `abs` (rows at
    /// `depth`, rel-paths prefixed `rel`), preserving (a) the subtrees of
    /// expanded dirs — re-attached whole, so the user's expansion state and
    /// their rows' caches survive — and (b) the git decoration + emptiness
    /// cache of surviving rows, matched by rel_path and kind. `Err` means the
    /// directory could not be read (vanished): the caller falls back to a full
    /// reload.
    fn rebuild_region(
        &mut self,
        abs: &Path,
        rel: &Path,
        depth: usize,
        span: std::ops::Range<usize>,
    ) -> Result<(), ()> {
        if fs::read_dir(abs).is_err() {
            return Err(());
        }
        let fresh = read_dir_entries(abs, rel, depth);
        let old: Vec<Entry> = self.entries[span.clone()].to_vec();

        // Detach expanded dirs' subtrees (contiguous rows deeper than `depth`
        // following each expanded dir row) so they can be re-attached whole.
        let mut expanded: std::collections::HashMap<PathBuf, (Entry, Vec<Entry>)> =
            std::collections::HashMap::new();
        let mut i = 0;
        while i < old.len() {
            let row = &old[i];
            let extent = if row.is_dir && row.expanded {
                old[i + 1..]
                    .iter()
                    .position(|e| e.depth <= depth)
                    .unwrap_or(old.len() - i - 1)
            } else {
                0
            };
            if row.is_dir && row.expanded {
                let sub = if extent > 0 {
                    old[i + 1..i + 1 + extent].to_vec()
                } else {
                    Vec::new()
                };
                expanded.insert(row.path.clone(), (row.clone(), sub));
            }
            i += 1 + extent;
        }
        let old_by_rel: std::collections::HashMap<PathBuf, Entry> =
            old.into_iter().map(|e| (e.path.clone(), e)).collect();

        let mut merged: Vec<Entry> = Vec::with_capacity(fresh.len());
        for mut row in fresh {
            if row.is_dir {
                if let Some((old_row, sub)) = expanded.remove(&row.path) {
                    // Surviving expanded dir: keep the OLD row (expanded flag,
                    // emptiness cache, decoration) and re-attach its subtree.
                    merged.push(old_row);
                    merged.extend(sub);
                    continue;
                }
            }
            if let Some(old) = old_by_rel.get(&row.path).filter(|o| o.is_dir == row.is_dir) {
                row.git_status = old.git_status;
                row.diff_stat = old.diff_stat;
                row.git_dir_summary = old.git_dir_summary.clone();
                row.item_count = old.item_count;
            }
            merged.push(row);
        }
        self.entries.splice(span, merged);
        Ok(())
    }

    // ── Tree traversal & expansion ──────────────────────────────
    fn populate_entries(&mut self) {
        self.entries = read_dir_entries(&self.cwd, "", 0);
    }

    fn expand_dir(&mut self, idx: usize) {
        if !self.entries[idx].is_dir || self.entries[idx].expanded {
            return;
        }
        if self.entries[idx].depth >= MAX_TREE_DEPTH {
            return;
        }
        let parent_rel = self.entries[idx].path.clone();
        let depth = self.entries[idx].depth + 1;
        let dir_path = self.cwd.join(&parent_rel);

        // Symlink cycle detection: only a symlink can resolve back to an
        // ancestor (any symlinked ancestor was already vetted when it was
        // expanded), so real directories skip the canonicalize walk.
        let is_symlink = fs::symlink_metadata(&dir_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if is_symlink {
            if let Ok(canonical) = fs::canonicalize(&dir_path) {
                let mut ancestor = dir_path.parent();
                while let Some(a) = ancestor {
                    if fs::canonicalize(a).ok().as_ref() == Some(&canonical) {
                        return; // cycle detected
                    }
                    ancestor = a.parent();
                }
            }
        }

        let children = read_dir_entries(&dir_path, &parent_rel, depth);

        self.entries[idx].expanded = true;
        let insert_pos = idx + 1;
        self.entries.splice(insert_pos..insert_pos, children);
    }

    fn collapse_dir(&mut self, idx: usize) {
        collapse_tree(&mut self.entries, idx);
    }

    /// Toggle expand/collapse on the currently selected staged directory.
    fn toggle_staged_tree(&mut self) {
        let i = match self.state.selected() { Some(i) => i, None => return };
        let si = i - 1;
        if si < self.staged_entries.len() && self.staged_entries[si].is_dir {
            if self.staged_entries[si].expanded {
                self.collapse_staged_dir(si);
            } else {
                self.expand_staged_dir(si);
            }
            self.update_preview_auto();
        }
    }

    fn expand_staged_dir(&mut self, idx: usize) {
        if !self.staged_entries[idx].is_dir || self.staged_entries[idx].expanded {
            return;
        }
        let parent_rel = self.staged_entries[idx].rel_path.clone();
        let depth = self.staged_entries[idx].depth + 1;
        let children = staged_dir_children(&self.staged_files, &parent_rel, depth);
        self.staged_entries[idx].expanded = true;
        let insert_pos = idx + 1;
        self.staged_entries.splice(insert_pos..insert_pos, children);
    }

    fn collapse_staged_dir(&mut self, idx: usize) {
        collapse_tree(&mut self.staged_entries, idx);
    }

    fn go_to_parent(&mut self) {
        let dir_name = self.cwd.file_name().map(|n| n.to_os_string());
        if let Some(parent) = self.cwd.parent().map(|p| p.to_path_buf()) {
            self.cwd = parent;
            self.load_dir();
            if let Some(name) = dir_name {
                let sv = self.staged_visual_len();
                if let Some(pos) = self.entries.iter().position(|e| e.path.as_os_str() == name && e.depth == 0) {
                    self.state.select(Some(sv + pos));
                    self.update_preview();
                }
            }
        }
    }

    // ── Git status loading ──────────────────────────────────────
    pub(crate) fn load_git_status(&mut self) {
        if self.ensure_repo() {
            let include_working = self.git_mode.active;
            let result = {
                let (_, repo) = self
                    .repo_cache
                    .as_ref()
                    .expect("ensure_repo returned true");
                git::scan_status_with_repo(repo, self.cwd.clone(), include_working)
            };
            self.apply_git_status(result);
        } else {
            self.clear_git_status();
        }
    }

    /// Arm the async status scan (large-repo offload): the high-frequency
    /// watch / fetch / poll / focus refresh paths call this instead of the
    /// synchronous `load_git_status`, so a status walk on a huge repo runs off
    /// the UI thread. Coalesces — a request that arrives mid-scan re-runs once
    /// the in-flight scan lands instead of piling up threads.
    pub(crate) fn request_git_status(&mut self) {
        if self.git_status_loading {
            self.git_status_rescan = true;
        } else {
            self.git_status_spawn = true;
        }
    }

    /// Send a request to the persistent background status worker. Called from
    /// the event loop after a draw, mirroring the git-log / sync / fetch
    /// threads. While git mode is active the scan also loads the working
    /// pseudo-commit file lists, so those index/workdir walks stay off the UI
    /// thread too.
    pub(crate) fn spawn_git_status(&mut self) {
        self.git_status_spawn = false;
        let request = git::status::StatusRequest {
            cwd: self.cwd.clone(),
            include_working: self.git_mode.active,
        };

        if self.status_worker_tx.is_none() {
            let (reply_tx, reply_rx) = std::sync::mpsc::channel();
            let reply_rx = GitStatusReplyRx(std::rc::Rc::new(reply_rx));
            self.status_worker_rx = Some(reply_rx.clone());
            self.status_worker_tx = Some(git::status::StatusWorker::start(reply_tx));
        }
        self.git_status_rx = self.status_worker_rx.clone();
        self.git_status_loading = true;
        if let Some(tx) = &self.status_worker_tx {
            let _ = tx.send(request);
        }
    }

    /// Drain a completed background scan if one is ready; returns true if a
    /// result was consumed (the event loop then redraws).
    pub(crate) fn try_finish_git_status(&mut self) -> bool {
        let Some(rx) = &self.git_status_rx else { return false };
        match rx.try_recv() {
            Ok(result) => {
                self.git_status_loading = false;
                self.git_status_rx = None;
                // Drop a scan whose directory we've since left: a `cd` ran a
                // fresh synchronous scan, and applying this stale result would
                // paint the new directory's entries with old-directory status.
                if result.cwd == self.cwd {
                    self.apply_git_status(result);
                    // The index/HEAD and even the selected section may have
                    // changed without touching the worktree file's mtime.
                    if !self.git_mode.active {
                        self.update_preview_auto();
                    }
                }
                self.rearm_git_status();
                true
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.git_status_loading = false;
                self.git_status_rx = None;
                self.rearm_git_status();
                true
            }
        }
    }

    /// Re-arm a scan that was requested while one was already in flight.
    fn rearm_git_status(&mut self) {
        if self.git_status_rescan {
            self.git_status_rescan = false;
            self.git_status_spawn = true;
        }
    }

    /// Clear all git decoration (cwd is not in a repository).
    fn clear_git_status(&mut self) {
        self.git = GitState::default();
        self.staged_entries.clear();
        self.staged_files.clear();
        for e in &mut self.entries {
            e.git_status = GitFileStatus::Clean;
            e.git_dir_summary = None;
            e.diff_stat = None;
        }
    }

    /// Apply a finished status scan onto the file list: per-entry badges,
    /// git-deleted row injection, staged-section rebuild. Cheap (O(visible
    /// entries)) — the expensive walk already ran in `scan_status*`. Everything
    /// is matched by rel_path, so a scan that completed after the list changed
    /// applies safely (paths no longer present are simply skipped).
    fn apply_git_status(&mut self, result: git::GitStatusResult) {
        let was_staged = self.in_staged_section();
        let selected_rel = self.selected_entry().map(|e| e.path.clone());
        let git::GitStatusResult {
            cwd: _,
            git,
            rel_prefix,
            cwd_ignored,
            status_map,
            dir_counts,
            ignored_dirs,
            untracked_dirs,
            unstaged_stats,
            staged_files,
            working,
        } = result;

        self.git = git;

        // Git mode's working pseudo-nodes rode along on the scan (never
        // recomputed on the UI thread for background refreshes). Applied
        // before the early returns below so they refresh even when the cwd
        // itself carries no decoration.
        if let Some((staged_wf, unstaged_wf)) = working {
            self.git_mode_apply_working(staged_wf, unstaged_wf);
        }

        // Not a repo (or bare / no workdir) → clear all decoration.
        if self.git.repo_root.is_none() {
            self.staged_entries.clear();
            self.staged_files.clear();
            for e in &mut self.entries {
                e.git_status = GitFileStatus::Clean;
                e.git_dir_summary = None;
                e.diff_stat = None;
            }
            if let Some(rel) = selected_rel { self.reselect_after_git_op(rel, false); }
            return;
        }

        // Preserve the selected entry across the staged-section rebuild below:
        // an async scan may have changed the staged section's size since it was
        // requested, which shifts every unified-list index.
        let prefix_with_slash = if rel_prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", rel_prefix)
        };
        // A deletion that was committed/staged away is no longer an unstaged
        // synthetic row. Keep restored files, which now have real contents.
        self.entries.retain(|entry| {
            entry.git_status != GitFileStatus::Deleted
                || status_map.get(&format!("{prefix_with_slash}{}", entry.rel_path)) == Some(&GitFileStatus::Deleted)
                || self.cwd.join(&entry.path).exists()
        });
        // A collapsed untracked directory can contain displayed descendants
        // when the user expands it. Convert the repo-relative markers to this
        // cwd once, then derive those descendant badges without enumerating the
        // subtree in libgit2.
        let mut cwd_inside_untracked = false;
        let mut untracked_prefixes: HashSet<String> = HashSet::with_capacity(untracked_dirs.len());
        for dir in &untracked_dirs {
            if rel_prefix.is_empty() {
                untracked_prefixes.insert(dir.clone());
            } else if dir == &rel_prefix
                || rel_prefix
                    .strip_prefix(dir)
                    .is_some_and(|rest| rest.starts_with('/'))
            {
                cwd_inside_untracked = true;
            } else if let Some(rest) = dir.strip_prefix(&prefix_with_slash) {
                untracked_prefixes.insert(rest.to_owned());
            }
        }

        for entry in &mut self.entries {
            entry.git_status = GitFileStatus::Clean;
            entry.git_dir_summary = None;
            entry.diff_stat = None;
            // UTF-8 status maps must never decorate a different raw filename.
            if entry.path.to_str().is_none() { continue; }

            if cwd_ignored && !dir_counts.contains_key(&entry.rel_path)
                && !status_map.contains_key(&format!("{prefix_with_slash}{}", entry.rel_path))
            {
                entry.git_status = GitFileStatus::Ignored;
            } else if entry.is_dir && entry.name == ".git" {
                entry.git_status = GitFileStatus::Ignored;
            } else if entry.is_dir {
                if let Some(counts) = dir_counts.get(&entry.rel_path) {
                    let all_ignored = counts.len() == 1
                        && counts.contains_key(&GitFileStatus::Ignored);

                    if all_ignored {
                        // Painted Ignored only if the dir is itself in .gitignore
                        // (precomputed by the worker — apply needs no repo handle).
                        if ignored_dirs.contains(&entry.rel_path) {
                            entry.git_status = GitFileStatus::Ignored;
                        }
                    } else {
                        let display_order = [
                            GitFileStatus::Modified,
                            GitFileStatus::Added,
                            GitFileStatus::Deleted,
                            GitFileStatus::Untracked,
                            GitFileStatus::Conflicted,
                        ];
                        let mut parts: Vec<String> = Vec::new();
                        for gs in &display_order {
                            if let Some(&n) = counts.get(gs) {
                                parts.push(format!("{n}{}", gs.char()));
                            }
                        }
                        if !parts.is_empty() {
                            entry.git_dir_summary = Some(format!("[{}]", parts.join(" ")));
                        }

                        // The folder's own badge/name color takes its worst
                        // *non-deleted* child. A folder is never itself deleted
                        // just because a file inside it is — painting its whole
                        // row red and struck-through (the Deleted styling) reads
                        // as if the folder were gone. Deletions still surface in
                        // the `[..D]` summary built above.
                        let priority = [
                            GitFileStatus::Conflicted,
                            GitFileStatus::Modified,
                            GitFileStatus::Added,
                            GitFileStatus::Untracked,
                        ];
                        for gs in priority {
                            if counts.contains_key(&gs) {
                                entry.git_status = gs;
                                break;
                            }
                        }
                    }
                }
            } else {
                let file_git_rel;
                let key = if rel_prefix.is_empty() {
                    entry.rel_path.as_str()
                } else {
                    file_git_rel = format!("{}/{}", rel_prefix, entry.rel_path);
                    file_git_rel.as_str()
                };
                if let Some(&gs) = status_map.get(key) {
                    entry.git_status = gs;
                }
            }

            if !(entry.is_dir && entry.name == ".git")
                && (cwd_inside_untracked
                    || has_untracked_ancestor(&entry.rel_path, &untracked_prefixes))
            {
                entry.git_status = GitFileStatus::Untracked;
            }
        }

        self.inject_deleted_entries(status_map.iter().filter_map(|(path, status)| {
            (*status == GitFileStatus::Deleted)
                .then(|| path.strip_prefix(&prefix_with_slash).map(str::to_owned))
                .flatten()
        }));

        // Propagate ignored status to children of ignored expanded directories
        for i in 0..self.entries.len() {
            if self.entries[i].is_dir
                && self.entries[i].expanded
                && self.entries[i].git_status == GitFileStatus::Ignored
            {
                let parent_depth = self.entries[i].depth;
                for j in (i + 1)..self.entries.len() {
                    if self.entries[j].depth <= parent_depth {
                        break;
                    }
                    self.entries[j].git_status = GitFileStatus::Ignored;
                }
            }
        }

        // Assign per-file unstaged diff stats (computed in the worker).
        for entry in &mut self.entries {
            if !entry.is_dir {
                if let Some(stat) = entry.path.to_str().and_then(|rel| unstaged_stats.get(rel)) {
                    let (a, b) = *stat;
                    entry.diff_stat = Some((tree::clamp_u32(a), tree::clamp_u32(b)));
                }
            }
        }

        // Rebuild the staged tree (HEAD→index stats already merged by the
        // worker), preserving any dirs the user had collapsed.
        self.staged_files = staged_files;
        let collapsed_staged: Vec<String> = self
            .staged_entries
            .iter()
            .filter(|e| e.is_dir && !e.expanded)
            .map(|e| e.rel_path.clone())
            .collect();
        self.staged_entries = build_staged_tree(&self.staged_files);
        for rel in &collapsed_staged {
            if let Some(idx) = self
                .staged_entries
                .iter()
                .position(|e| e.rel_path == *rel && e.is_dir)
            {
                self.collapse_staged_dir(idx);
            }
        }

        // Restore the selection across any staged-section size change.
        if let Some(rel) = selected_rel {
            self.reselect_after_git_op(&rel, was_staged);
        }
    }

    /// Merge synthetic deleted files in sorted order, also used to keep them
    /// visible during the gap between a directory reload and a status reply.
    fn inject_deleted_entries(&mut self, paths: impl Iterator<Item = String>) {
        // One O(entries) pass replaces the per-deleted-file linear scans
        // (`find`/`position` over the whole list for every deleted path —
        // O(deleted × entries), a seconds-long UI freeze on a branch switch
        // that removes thousands of files): index existing paths, index the
        // expanded dirs by rel_path for parent lookup, locate the depth-0
        // file region, and note whether the flat list is in the canonical
        // read_dir layout (depth-0 files form a sorted tail — dirs and
        // their subtrees all come first).
        let mut existing: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(self.entries.len());
        let mut dir_index: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::new();
        let mut files_start: Option<usize> = None;
        let mut d0_tail_canonical = true;
        let mut last_d0_plus1 = 0usize;
        for (i, e) in self.entries.iter().enumerate() {
            if e.path.to_str().is_some() {
                existing.insert(e.rel_path.as_str());
                if e.is_dir && e.expanded {
                    dir_index.insert(e.rel_path.as_str(), i);
                }
            }
            if e.depth == 0 {
                last_d0_plus1 = i + 1;
                if e.is_dir {
                    if files_start.is_some() {
                        d0_tail_canonical = false;
                    }
                } else if files_start.is_none() {
                    files_start = Some(i);
                }
            } else if files_start.is_some() {
                d0_tail_canonical = false;
            }
        }

        // Compute every insertion position against the current list. The
        // ordering key is exactly the old scan's: dirs first, then
        // case-insensitive by name (Unicode `to_lowercase`, matching
        // read_dir_entries' sort).
        let mut to_insert: Vec<(usize, String, Entry)> = Vec::new();
        for path in paths {
            let rel = path.as_str();
            if existing.contains(rel) {
                continue;
            }
            match rel.rfind('/') {
                None => {
                    let key = rel.to_lowercase();
                    let pos = match (files_start, d0_tail_canonical) {
                        // Canonical layout: the depth-0 file tail is sorted
                        // case-insensitively, so the old "first file with a
                        // greater name" scan is a binary search.
                        (Some(fs), true) => {
                            fs + self.entries[fs..]
                                .partition_point(|e| e.name.to_lowercase() <= key)
                        }
                        // Anomalous layout (a depth-0 file ahead of a dir
                        // subtree can only exist via this injection's own
                        // end-of-region fallback): replicate the exact
                        // linear scan.
                        (Some(_), false) => self
                            .entries
                            .iter()
                            .position(|e| {
                                e.depth == 0 && !e.is_dir && e.name.to_lowercase() > key
                            })
                            .unwrap_or(last_d0_plus1),
                        // No depth-0 files at all: after the last depth-0
                        // entry (0 in an empty list) — as before.
                        (None, _) => last_d0_plus1,
                    };
                    to_insert.push((pos, key, Entry {
                        name: rel.to_owned(),
                        path: PathBuf::from(rel),
                        rel_path: rel.to_owned(),
                        is_dir: false,
                        depth: 0,
                        expanded: false,
                        item_count: None,
                        diff_stat: None,
                        git_status: GitFileStatus::Deleted,
                        git_dir_summary: None,
                    }));
                }
                Some(slash_pos) => {
                    // Only expanded dirs can receive injected children (the
                    // old collect pass required `e.expanded` too).
                    let Some(&parent_idx) = dir_index.get(&rel[..slash_pos]) else {
                        continue;
                    };
                    let depth = self.entries[parent_idx].depth + 1;
                    let key = rel[slash_pos + 1..].to_lowercase();
                    let siblings_start = parent_idx + 1;
                    let siblings_end = siblings_start
                        + self.entries[siblings_start..]
                            .partition_point(|e| e.depth >= depth);
                    // Within the subtree, same-depth files are a sorted tail
                    // (child dirs and their subtrees first), so the old
                    // scan is a binary search here as well.
                    let files_at = siblings_start
                        + self.entries[siblings_start..siblings_end]
                            .partition_point(|e| !(e.depth == depth && !e.is_dir));
                    let pos = files_at
                        + self.entries[files_at..siblings_end]
                            .partition_point(|e| e.name.to_lowercase() <= key);
                    to_insert.push((pos, key, Entry {
                        name: rel[slash_pos + 1..].to_owned(),
                        path: PathBuf::from(rel),
                        rel_path: rel.to_owned(),
                        is_dir: false,
                        depth,
                        expanded: false,
                        item_count: None,
                        diff_stat: None,
                        git_status: GitFileStatus::Deleted,
                        git_dir_summary: None,
                    }));
                }
            }
        }

        // Splice everything in one ordered merge: emit each deleted entry
        // bound for index `i` before the original `entries[i]`, keys
        // ascending — the exact arrangement the old per-file
        // `Vec::insert` loop produced, without its O(deleted × entries)
        // memmoves.
        if !to_insert.is_empty() {
            to_insert.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            let old = std::mem::take(&mut self.entries);
            let mut merged = Vec::with_capacity(old.len() + to_insert.len());
            let mut ins = to_insert.into_iter().peekable();
            for (i, e) in old.into_iter().enumerate() {
                while ins.peek().is_some_and(|(p, _, _)| *p <= i) {
                    let (_, _, del) = ins.next().unwrap();
                    merged.push(del);
                }
                merged.push(e);
            }
            for (_, _, del) in ins {
                merged.push(del);
            }
            self.entries = merged;
        }
    }

    // ── Preview updating ────────────────────────────────────────
    pub(crate) fn update_preview(&mut self) {
        let input = self.selected_diff_input();
        self.update_preview_from(input);
    }

    fn selected_diff_input(&mut self) -> Option<git::diff::FullDiffInput> {
        if !self.preview.diff_mode || self.selected_entry()?.is_dir || !self.ensure_repo() {
            return None;
        }
        git::diff::FileDiffView::Browser.read(
            &self.repo_cache.as_ref()?.1,
            &self.cwd,
            self.selected_entry()?,
            self.in_staged_section(),
            self.img_layout(),
        )
    }

    fn update_preview_from(&mut self, input: Option<git::diff::FullDiffInput>) {
        self.preview.nav_dirty = false;
        self.preview.content.clear();
        self.preview.stream = None;
        self.preview.line_spans.clear();
        self.preview.placeholder = None;
        self.preview.diff.clear();
        self.preview.highlights.clear();
        self.preview.hl_state = None;
        self.preview.image = None;
        self.preview.image_key = None;
        self.preview.main_source = None;
        self.preview.text_diff_input = None;
        self.preview.scroll = 0;
        self.preview.voffset = 0;
        let Some(entry) = self.selected_entry().cloned() else { return };
        let path = self.cwd.join(&entry.path);
        self.preview.main_source = Some(path.clone());

        if let Some(input) = input
            && let Some((_, repo)) = &self.repo_cache
            && let Some((diff, source)) = self.diff_cache.load_file(repo, input)
        {
            self.apply_diff(diff);
            self.preview.text_diff_input = source;
            return;
        }

        if entry.is_dir {
            return;
        }

        // Deleted files don't exist on disk — show placeholder
        if entry.git_status == GitFileStatus::Deleted {
            self.preview.placeholder = Some("(file deleted)");
            return;
        }

        let metadata = fs::metadata(&path).ok();
        if metadata.as_ref().is_some_and(|m| !m.is_file()) {
            self.preview.placeholder = Some("(not a regular file)");
            return;
        }
        let size = metadata.as_ref().map_or(0, |metadata| metadata.len());

        // Image files: stash the bytes; an idle slice starts the background
        // decoder and the pane renders the eventual pixels.
        if img::is_image_name(&entry.name) {
            match img::read_image_file(&path) {
                Ok(bytes) => {
                    self.preview.image_key = Some(preview::content_key(&bytes));
                    self.preview.image = Some(img::PaneImg::Pending { bytes: bytes.into() })
                }
                Err(reason) => self.preview.placeholder = Some(reason),
            }
            return;
        }

        if let Some(metadata) = &metadata && size > IN_MEMORY_PREVIEW_BYTES {
            self.preview.stream = Some(preview::TextStream::new(path, metadata));
            return;
        }
        let cache_key = metadata.as_ref().and_then(|metadata| {
            metadata
                .modified()
                .ok()
                .map(|mtime| (mtime, metadata.len()))
        });
        if let Some((mtime, len)) = cache_key.as_ref() {
            if let Some((content, line_spans)) =
                self.preview_cache.get(&path, *mtime, *len)
            {
                self.preview.content = content;
                self.preview.line_spans = line_spans;
                let first_line = self.preview.content.lines().next();
                self.preview.hl_state = init_hl_state(&entry.name, first_line);
                return;
            }
        }

        let Ok((file, opened_metadata)) = util::open_nonblocking(&path)
            .and_then(|file| file.metadata().map(|metadata| (file, metadata)))
        else {
            self.preview.placeholder = Some("(cannot read file)");
            return;
        };
        if !opened_metadata.is_file() {
            self.preview.placeholder = Some("(not a regular file)");
            return;
        }
        if opened_metadata.len() > IN_MEMORY_PREVIEW_BYTES {
            self.preview.stream = Some(preview::TextStream::new(path, &opened_metadata));
            return;
        }
        let mut bytes = Vec::with_capacity(opened_metadata.len() as usize);
        if file.take(IN_MEMORY_PREVIEW_BYTES + 1).read_to_end(&mut bytes).is_err() {
            self.preview.placeholder = Some("(cannot read file)");
            return;
        }
        let check_len = bytes.len().min(BINARY_CHECK_BYTES);
        if bytes[..check_len].contains(&0) {
            self.preview.placeholder = Some("(binary file)");
            return;
        }
        if bytes.len() as u64 > IN_MEMORY_PREVIEW_BYTES {
            self.preview.stream = Some(preview::TextStream::new(path, &opened_metadata));
            return;
        }
        let read_matches_metadata = bytes.len() as u64 == opened_metadata.len();
        self.preview.content = String::from_utf8(bytes)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        self.preview.rebuild_line_spans();
        if read_matches_metadata && let Ok(mtime) = opened_metadata.modified() {
            self.preview_cache.insert(
                path,
                mtime,
                opened_metadata.len(),
                self.preview.content.clone(),
                self.preview.line_spans.clone(),
            );
        }
        let first_line = self.preview.content.lines().next();
        self.preview.hl_state = init_hl_state(&entry.name, first_line);
    }

    /// Advance at most one pending preview image: drain the single background
    /// decoder/encoder, use an MRU hit, or start one job. No pixel processing
    /// runs on the event thread. Returns true when visible state changed.
    pub(crate) fn advance_pending_images(&mut self) -> bool {
        if let Some(result) = self.img.try_finish_render() {
            if let Some(img::PaneImg::Ready { proto, render_job, .. }) = &mut self.preview.image {
                if *render_job == Some(result.job_id) {
                    *render_job = None;
                    if result.size == img::pane_image_size(self.preview.rect) {
                        match result.rendered {
                            Ok(img::RenderedImage::Pane(p)) => {
                                *proto = Some((p, result.size.width, result.size.height));
                            }
                            Err(msg) => self.preview.image = Some(img::PaneImg::Failed(msg)),
                            _ => unreachable!("pane job returned a diff protocol"),
                        }
                        return true;
                    }
                }
            }
            if let Some(slot) = self.preview.diff.images.iter_mut()
                .find(|s| s.render_job == Some(result.job_id))
            {
                slot.render_job = None;
                if result.size == ratatui::layout::Size::new(
                    self.preview.content_w as u16, slot.spec.rows,
                ) {
                    match result.rendered {
                        Ok(img::RenderedImage::Diff(p)) => {
                            slot.proto = Some(p);
                            slot.built_w = result.size.width;
                        }
                        Err(msg) => slot.failed = Some(msg),
                        _ => unreachable!("diff job returned a pane protocol"),
                    }
                    return true;
                }
            }
            // Navigation, resize, or a refresh invalidated this render. The
            // current view claims the free worker below; never show old pixels.
        }
        // First drain a completed worker. A result whose job id no longer
        // appears in the live view is stale: it stays in the MRU, but is never
        // painted into the selection the user navigated to.
        if let Some(result) = self.img.try_finish_decode() {
            if matches!(
                self.preview.image,
                Some(img::PaneImg::Loading { job_id }) if job_id == result.job_id
            ) {
                self.preview.image = Some(match result.decoded {
                    Ok((img, dims)) => img::PaneImg::Ready { img, dims, proto: None, render_job: None },
                    Err(msg) => img::PaneImg::Failed(msg),
                });
                return true;
            }
            if let Some(idx) = self
                .preview
                .diff
                .images
                .iter()
                .position(|slot| slot.decode_job == Some(result.job_id))
            {
                self.preview.diff.images[idx].decode_job = None;
                self.install_diff_image(idx, result.decoded);
                return true;
            }
            // Stale result. Continue below so the current pending image can
            // claim the now-idle decoder without waiting for another tick.
        }

        if self.img.work_running() {
            return false;
        }

        // Pane image (file view). Arc keeps scheduling/cache hits cheap and
        // means the worker receives the encoded bytes without copying them.
        if let Some(img::PaneImg::Pending { bytes }) = &self.preview.image {
            let bytes = Arc::clone(bytes);
            self.preview.image = Some(match self.img.cached_or_start(bytes) {
                img::DecodeStart::Ready(img, dims) => {
                    img::PaneImg::Ready { img, dims, proto: None, render_job: None }
                }
                img::DecodeStart::Started(job_id) => img::PaneImg::Loading { job_id },
                img::DecodeStart::Busy => return false,
                img::DecodeStart::Failed(msg) => img::PaneImg::Failed(msg),
            });
            return true;
        }

        if let Some(img::PaneImg::Ready { img: pixels, proto, render_job, .. }) = &mut self.preview.image {
            let size = img::pane_image_size(self.preview.rect);
            if size.width > 0 && size.height > 0 && render_job.is_none()
                && proto.as_ref().is_none_or(|(_, w, h)| (*w, *h) != (size.width, size.height))
            {
                match self.img.start_render(Arc::clone(pixels), size, img::RenderKind::Pane) {
                    Ok(job) => *render_job = job,
                    Err(msg) => self.preview.image = Some(img::PaneImg::Failed(msg)),
                }
                return true;
            }
        }

        // Diff image blocks: first visible one with no protocol yet (or one
        // encoded for a stale pane width).
        let scroll = self.preview.scroll;
        let target = scroll + self.preview.page_height();
        let content_w = self.preview.content_w as u16;
        if content_w == 0 {
            return false;
        }
        let Some(idx) = self.preview.diff.images.iter().position(|s| {
            s.failed.is_none()
                && s.decode_job.is_none()
                && s.render_job.is_none()
                && (s.proto.is_none() || s.built_w != content_w)
                && s.spec.view_start < target
                && s.spec.view_start + s.spec.rows as usize > scroll
        }) else {
            return false;
        };
        let bytes = Arc::clone(&self.preview.diff.images[idx].spec.bytes);
        match self.img.cached_or_start(bytes) {
            img::DecodeStart::Ready(decoded, dims) => {
                self.install_diff_image(idx, Ok((decoded, dims)));
            }
            img::DecodeStart::Started(job_id) => {
                self.preview.diff.images[idx].decode_job = Some(job_id);
            }
            img::DecodeStart::Busy => return false,
            img::DecodeStart::Failed(msg) => {
                self.preview.diff.images[idx].failed = Some(msg);
            }
        }
        true
    }

    /// Start background encoding for one live diff slot and patch its label.
    fn install_diff_image(&mut self, idx: usize, decoded: img::DecodeOutcome) {
        let content_w = self.preview.content_w as u16;
        let slot = &mut self.preview.diff.images[idx];
        match decoded {
            Ok((decoded, dims)) => {
                let size = ratatui::layout::Size::new(content_w, slot.spec.rows);
                match self.img.start_render(decoded, size, img::RenderKind::Diff) {
                    Ok(job) => {
                        slot.render_job = job;
                        if let Some(row) = Arc::make_mut(&mut self.preview.diff.view).get_mut(slot.spec.label_row) {
                            row.spans = git::diff::make_single_span(
                                &self.img.caption(dims),
                                false,
                            );
                        }
                    }
                    Err(msg) => slot.failed = Some(msg),
                }
            }
            Err(msg) => slot.failed = Some(msg),
        }
    }

    /// Drop every built image protocol (keeping the decoded pixels) so the
    /// idle slice rebuilds them with fresh image ids. Called on focus-gain
    /// and Ctrl+L: a kitty terminal may have evicted the transmitted image
    /// data (background tab, reset), and transmit-once protocols would
    /// render blank placeholders forever (ratatui-image#184) — a rebuild
    /// retransmits. Cheap: re-encode of already-decoded, bounded pixels.
    pub(crate) fn invalidate_image_protocols(&mut self) {
        if let Some(img::PaneImg::Ready { proto, render_job, .. }) = &mut self.preview.image {
            *proto = None;
            *render_job = None;
        }
        for slot in &mut self.preview.diff.images {
            if slot.failed.is_none() {
                slot.proto = None;
                slot.built_w = 0;
                slot.render_job = None;
            }
        }
    }

    /// Pane geometry for sizing image blocks in a single-file diff, read
    /// from the last draw's screen mirror. `None` until a draw has set a
    /// real content width (first frame) — the post-draw relayout check
    /// rebuilds the diff once it's known.
    fn img_layout(&self) -> Option<img::ImgLayout> {
        if self.preview.content_w == 0 {
            return None;
        }
        Some(img::ImgLayout {
            // The label row shares the pane with the block, so label + image
            // field together fill the pane exactly — one page per side.
            max_rows: (self.preview.page_height() as u16).saturating_sub(1).max(1),
        })
    }

    /// Rebuild the current diff when its image blocks were sized for a pane
    /// geometry that no longer matches the screen — the first draw (geometry
    /// unknown at build), a terminal resize, or a git-mode inner-header
    /// height change. Runs right after each draw (the draw is what
    /// establishes the geometry) and settles in one rebuild: the new diff
    /// records the geometry it was sized for. Fixed-size blocks (combined
    /// many-file diffs) never relayout.
    pub(crate) fn relayout_images_if_needed(&mut self) -> bool {
        if self.preview.diff.images.is_empty() {
            return false;
        }
        let git::diff::ImgSizing::SizedFor(built) = self.preview.diff.img_sizing else {
            return false;
        };
        let current = self.img_layout();
        if current.is_none() || built == current {
            return false;
        }
        if self.git_mode.active {
            // The event loop rebuilds it just before the next draw.
            self.git_mode.preview_dirty = true;
        } else {
            self.refresh_preview();
        }
        true
    }

    fn preview_is_selected(&self) -> bool {
        self.selected_entry().is_some_and(|e| {
            self.preview.main_source.as_ref().is_some_and(|path| *path == self.cwd.join(&e.path))
        })
    }

    /// Called on file navigation: auto-enable diff mode for files with git changes.
    pub(crate) fn update_preview_auto(&mut self) {
        let same_file = self.preview_is_selected();
        if !same_file { self.preview.manual_mode = false; }
        if !self.preview.manual_mode {
            self.preview.diff_mode = self.selected_entry().is_some_and(|e| e.can_diff());
        }
        if same_file {
            self.refresh_preview();
        } else {
            self.clear_preview_interaction();
            self.update_preview();
        }
    }

    /// Refresh the same file atomically, retaining source position, colors,
    /// and decoded images. A changed selection gets a fresh viewport.
    pub(crate) fn refresh_preview(&mut self) {
        let same_file = self.preview_is_selected();
        let input = self.selected_diff_input();
        if same_file && let Some(git::diff::FullDiffInput::Text(next)) = &input
            && self.preview.text_diff_input.as_deref() == Some(next)
        {
            self.preview.nav_dirty = false;
            return;
        }
        let old = self.preview.take_for_refresh();
        self.update_preview_from(input);
        if same_file && self.preview.restore_after_refresh(old) {
            self.clear_preview_interaction();
        }
    }

    fn clear_preview_interaction(&mut self) {
        self.sel.selection = None;
        self.hunk_button_rects.clear();
        if matches!(self.sel.pressed_button, Some(PressedButton::Stage(_) | PressedButton::Unstage(_) | PressedButton::Discard(_))) {
            self.sel.pressed_button = None;
        }
    }

    /// Rebuild the preview if Up/Down navigation left it stale. Called once
    /// per frame from `draw`, and before any action that reads preview state.
    pub(crate) fn flush_nav_preview(&mut self) {
        if self.preview.nav_dirty && !self.git_mode.active {
            self.update_preview_auto();
        }
    }

    pub(crate) fn refresh_diff_if_changed(&mut self) {
        // The git-mode preview shows commit diffs (immutable, rebuilt via
        // preview_dirty); rebuilding here would clobber it with the hidden
        // main-view selection — diff_mode belongs to the main view.
        if self.git_mode.active {
            return;
        }
        if self.preview.nav_dirty {
            self.update_preview_auto();
        } else {
            self.refresh_preview();
        }
    }

    // ── Predicates ──────────────────────────────────────────────
    /// Whether any background operation needs a spinner animation.
    /// Add new background tasks here to get automatic spinner timing.
    pub(crate) fn spinner_active(&self) -> bool {
        self.sync.running
            || self.switch.running
            || self.search.running
            || self.git_mode.loading
            || self.git_status_loading
    }

    pub(crate) fn git_mutation_busy(&self) -> bool {
        self.sync.running || self.sync.pending.is_some() || self.switch.running || self.switch.pending.is_some()
    }

    // ── Branch picker ───────────────────────────────────────────
    /// Open the branch-switcher picker (header branch click / `b`). Loads
    /// local branches synchronously off the cached repo handle — a refs walk
    /// plus one commit peek per branch, cheap even with hundreds of branches.
    pub(crate) fn open_branch_picker(&mut self) {
        if self.git_mutation_busy() || self.picker.open {
            return;
        }
        if !self.ensure_repo() {
            self.dialog.error = Some("Not a git repository".to_string());
            return;
        }
        let branches = git::list_branches(&self.repo_cache.as_ref().unwrap().1);
        if branches.is_empty() {
            self.dialog.error = Some("No local branches yet".to_string());
            return;
        }
        self.picker.open_branches(branches);
    }

    /// Accept the picker's selected row. For the branch picker this arms the
    /// background switch (`SwitchState::pending`, spawned by the event loop
    /// after the next draw); accepting the already-checked-out branch just
    /// closes the modal.
    pub(crate) fn picker_accept(&mut self) {
        let (label, marked) = match self.picker.selected_item() {
            Some(item) => (item.label.clone(), item.marked),
            None => {
                self.picker.close();
                return;
            }
        };
        self.picker.close();
        match self.picker.kind {
            picker::PickerKind::Branches => {
                if !marked && !self.git_mutation_busy() && let Some(root) = &self.git.repo_root {
                    self.switch.pending = Some((root.clone(), label));
                }
            }
        }
    }

    // ── Action dispatch ─────────────────────────────────────────
    pub(crate) fn apply(&mut self, action: Action) -> bool {
        // Any non-navigation action may read preview state (hunks, diff mode,
        // scroll bounds) — bring it up to date first. Up/Down stay deferred
        // so key-repeat bursts coalesce into one rebuild per frame.
        if !matches!(action, Action::Up | Action::Down | Action::Quit | Action::QuitCd) {
            self.flush_nav_preview();
        }
        match action {
            Action::Quit => return true,
            Action::QuitCd => {
                self.exit.cd_on_exit = true;
                return true;
            }
            Action::Up => {
                self.wheel_selection = None;
                if let Some(i) = self.state.selected() {
                    if i > 0 {
                        let mut target = i - 1;
                        // Skip staged chrome rows (border, spacer)
                        while target > 0 && self.is_chrome_row(target) {
                            target -= 1;
                        }
                        if !self.is_chrome_row(target) {
                            self.state.select(Some(target));
                            self.preview.nav_dirty = true;
                        }
                    }
                }
            }
            Action::Down => {
                self.wheel_selection = None;
                if let Some(i) = self.state.selected() {
                    let total = self.total_list_len();
                    if i + 1 < total {
                        let mut target = i + 1;
                        // Skip staged chrome rows (border, spacer)
                        while target + 1 < total && self.is_chrome_row(target) {
                            target += 1;
                        }
                        if !self.is_chrome_row(target) {
                            self.state.select(Some(target));
                            self.preview.nav_dirty = true;
                        }
                    }
                }
            }
            Action::Enter => {
                if self.in_staged_section() {
                    self.toggle_staged_tree();
                } else if let Some(fi) = self.selected_file_index() {
                    if self.entries[fi].is_dir {
                        let rel = self.entries[fi].path.clone();
                        self.cwd.push(&rel);
                        self.load_dir();
                    }
                }
            }
            Action::ToggleTree => {
                if self.in_staged_section() {
                    self.toggle_staged_tree();
                } else if let Some(fi) = self.selected_file_index() {
                    if self.entries[fi].is_dir {
                        if self.entries[fi].expanded {
                            self.collapse_dir(fi);
                        } else {
                            self.expand_dir(fi);
                            // Async: newly spliced children show Clean until the
                            // coalesced scan lands a frame later and apply_git_status
                            // decorates every row by rel_path — same pop-in the
                            // watcher refresh path already uses. A synchronous
                            // O(repo) walk here froze every directory expansion
                            // on huge repos.
                            self.request_git_status();
                        }
                        self.update_preview_auto();
                    }
                }
            }
            Action::Back => {
                if self.in_staged_section() {
                    let i = self.state.selected().unwrap();
                    let si = i - 1; // index into staged_entries
                    if si < self.staged_entries.len() && self.staged_entries[si].depth > 0 {
                        let target_depth = self.staged_entries[si].depth - 1;
                        if let Some(parent_si) = (0..=si).rev().find(|&j| {
                            self.staged_entries[j].is_dir && self.staged_entries[j].depth == target_depth
                        }) {
                            self.collapse_staged_dir(parent_si);
                            self.state.select(Some(1 + parent_si));
                            self.update_preview_auto();
                        }
                    }
                    // At depth 0 in staged section — no-op (don't go to parent)
                } else if let Some(fi) = self.selected_file_index() {
                    if self.entries[fi].depth > 0 {
                        let target_depth = self.entries[fi].depth - 1;
                        if let Some(parent_idx) = (0..=fi).rev().find(|&j| {
                            self.entries[j].is_dir && self.entries[j].depth == target_depth
                        }) {
                            self.collapse_dir(parent_idx);
                            let sv = self.staged_visual_len();
                            self.state.select(Some(parent_idx + sv));
                            self.update_preview_auto();
                        }
                    } else {
                        self.go_to_parent();
                    }
                } else {
                    self.go_to_parent();
                }
            }
            Action::ScrollUp => {
                self.preview.scroll_up(1);
                self.preview.diff.hunk_index = None;
            }
            Action::ScrollDown => {
                self.preview.scroll_down(1);
                self.preview.diff.hunk_index = None;
            }
            Action::ScrollPageUp => {
                let page = self.preview.page_height();
                self.preview.scroll_up(page);
                self.preview.diff.hunk_index = None;
            }
            Action::ScrollPageDown => {
                let page = self.preview.page_height();
                self.preview.scroll_down(page);
                self.preview.diff.hunk_index = None;
            }
            Action::ToggleDiff => {
                let can_diff = self.selected_entry().map_or(false, |e| e.can_diff());
                if can_diff {
                    self.preview.diff_mode = !self.preview.diff_mode;
                    self.preview.manual_mode = !self.preview.diff_mode;
                    self.refresh_preview();
                }
            }
            Action::NextHunk | Action::PrevHunk => {
                if self.git_mode.active && self.git_mode.preview_dirty {
                    self.git_mode_refresh_preview();
                }
                self.preview.navigate_hunk(matches!(action, Action::NextHunk));
            }
            Action::EditFile => {
                if let Some((path, false)) = self.selected_path() {
                    self.exit.open_path = Some((path, false));
                }
            }
            Action::OpenDir => {
                self.exit.open_path = Some((self.cwd.clone(), true));
            }
            Action::StageHunk(_) => {
                if self.preview.diff_mode && !self.in_staged_section() {
                    git::ops::apply_hunk_action(self, action);
                }
            }
            Action::DiscardHunk(_) => {
                if self.preview.diff_mode {
                    git::ops::apply_hunk_action(self, action);
                }
            }
            Action::UnstageHunk(_) => {
                if self.preview.diff_mode && self.in_staged_section() {
                    git::ops::apply_hunk_action(self, action);
                }
            }
            Action::StageFile => {
                if !self.in_staged_section() {
                    git::ops::stage_file(self);
                }
            }
            Action::UnstageFile => {
                if self.in_staged_section() {
                    git::ops::unstage_file(self);
                }
            }
            Action::GitSync => {
                if !self.git_mutation_busy()
                    && let (Some(root), Some(branch), Some((ahead, behind))) =
                        (&self.git.repo_root, &self.git.branch, self.git.ahead_behind)
                {
                    self.sync.pending = Some(SyncRequest {
                        root: root.clone(), branch: branch.clone(), ahead, behind,
                    });
                }
            }
        }
        false
    }

    // ── Selection & clipboard ───────────────────────────────────
    fn extract_selection_text(&self) -> Option<String> {
        let sel = self.sel.selection.as_ref()?;
        let (sx, sy, ex, ey) = sel.normalized();
        let py = self.preview.rect.y;
        let px = self.preview.rect.x;
        let content_col = (self.preview.content_x.saturating_sub(px)) as usize;
        if sy < py || ey < py { return None; }
        let mut lines = Vec::new();
        for y in sy..=ey {
            let row_idx = (y - py) as usize;
            if row_idx >= self.preview.screen_chars.len() { continue; }
            let row = &self.preview.screen_chars[row_idx];
            if row.is_empty() { lines.push(String::new()); continue; }
            let sel_start = if y == sy { (sx.saturating_sub(px)) as usize } else { 0 };
            let sel_end = if y == ey { (ex.saturating_sub(px)) as usize } else { row.len().saturating_sub(1) };
            let start_x = sel_start.max(content_col);
            let end_x = sel_end.min(row.len().saturating_sub(1));
            if start_x > end_x {
                lines.push(String::new());
                continue;
            }
            let line: String = row[start_x..=end_x].iter().collect();
            lines.push(line.trim_end().to_string());
        }
        // Remove trailing empty lines
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        if lines.is_empty() { return None; }
        Some(lines.join("\n"))
    }

    pub(crate) fn copy_selection_to_clipboard(&self) {
        if let Some(text) = self.extract_selection_text() {
            let encoded = base64_encode(text.as_bytes());
            let sequence = osc52_sequence(&encoded, std::env::var_os("TMUX").is_some());
            let _ = std::io::stdout().write_all(&sequence);
            let _ = std::io::stdout().flush();
        }
    }

    // ── Git mode ────────────────────────────────────────────────
    pub(crate) fn enter_git_mode(&mut self) {
        if self.git.repo_root.is_none() {
            self.dialog.error = Some("Not inside a git repository".to_string());
            return;
        }
        self.git_mode.open();
        self.preview.main_source = None;
        self.preview.text_diff_input = None;
        self.preview.nav_dirty = false;
        // The pane image is main-view state: drop it like the rest of the
        // preview. A Pending/Loading one would otherwise keep decoding
        // invisibly — pinning the idle fast path and delaying the git-mode
        // diff's own image blocks behind the single decode worker (the
        // draw-side guard hides it visually, but not from the idle slice).
        self.preview.image = None;
        self.preview.diff.clear();
        self.preview.content.clear();
        self.preview.stream = None;
        self.preview.line_spans.clear();
        self.preview.highlights.clear();
        self.preview.placeholder = None;
        self.preview.scroll = 0;
        self.preview.voffset = 0;
        // Show the "uncommitted changes" node immediately, before the commit
        // list streams in. Initial focus lands on the first real commit, not
        // the uncommitted-changes nodes (select_first_commit) — while the list
        // is still loading there is no commit row yet, so it rests on the top
        // node and snaps to the first commit once try_finish_load fills it in.
        self.git_mode_recompute_working();
        self.git_mode.select_first_commit();
        self.git_mode.preview_dirty = true;
    }

    pub(crate) fn exit_git_mode(&mut self) {
        self.git_mode.close();
        self.preview.diff.clear();
        self.preview.content.clear();
        self.preview.stream = None;
        self.preview.line_spans.clear();
        self.preview.highlights.clear();
        self.preview.placeholder = None;
        self.preview.scroll = 0;
        self.preview.voffset = 0;
        self.update_preview_auto();
    }

    pub(crate) fn git_mode_move(&mut self, delta: isize) {
        self.git_mode.wheel_selection = None;
        let selected = self.git_mode.state.selected();
        self.git_mode.move_selection(delta);
        if selected != self.git_mode.state.selected() {
            self.git_mode.preview_dirty = true;
        }
    }

    pub(crate) fn git_mode_toggle(&mut self) {
        // Expanding an uncached commit is an immediate state flip. The event
        // loop starts its content-diff file-list worker after the loading
        // spinner has drawn; cached commits still expand with no worker.
        if let Some(crate::git_mode::GitRow::Commit { ci }) =
            self.git_mode.current_row().cloned()
        {
            let already_expanded = self.git_mode.expanded.get(ci).copied().unwrap_or(false);
            if !already_expanded {
                self.git_mode.request_file_load(ci);
            }
        }
        if let Some(new_idx) = self.git_mode.toggle_selected() {
            self.git_mode.state.select(Some(new_idx));
            // Expansion only changes the left-pane tree; toggle_selected keeps
            // the selected row's identity. In particular, rebuilding an
            // uncached working-node preview here would synchronously walk and
            // render the full mutable diff again on every expand/collapse.
            // Leave an already-dirty preview dirty (e.g. a mouse selection),
            // but never invalidate a displayed preview just for expansion.
        }
    }

    /// Flip the "expanded message" state of the currently-focused commit's
    /// inner header. No-op if no commit is currently on screen.
    pub(crate) fn git_mode_toggle_message(&mut self) {
        if let Some(ci) = self.git_mode.header_commit_index() {
            self.git_mode.toggle_header_expanded(ci);
        }
    }

    pub(crate) fn git_mode_collapse(&mut self) {
        if let Some(new_idx) = self.git_mode.collapse_to_parent() {
            self.git_mode.state.select(Some(new_idx));
            self.git_mode.cancel_working_preview();
            self.git_mode.preview_dirty = true;
        }
    }

    /// `Enter` on a file leaf: exit git-mode and reveal the file in the main
    /// view, mirroring search-overlay's file-hit behaviour. Returns `true`
    /// when the current row is a file (so the caller knows to skip the
    /// default toggle-expand fallback). Keep the file browser's selection if
    /// the file no longer exists in workdir or lives outside `cwd`.
    pub(crate) fn git_mode_enter_file(&mut self) -> bool {
        let rel_path = match self.git_mode.current_row() {
            Some(crate::git_mode::GitRow::File { entry, .. })
            | Some(crate::git_mode::GitRow::WorkingFile { entry, .. })
                if !entry.is_dir =>
            {
                entry.rel_path.clone()
            }
            _ => return false,
        };
        // Git rows are relative to the repository root, while the file
        // browser may be rooted in one of its subdirectories.
        let browser_path = self.git.repo_root.as_ref()
            .and_then(|root| self.cwd.strip_prefix(root).ok())
            .and_then(|prefix| Path::new(&rel_path).strip_prefix(prefix).ok())
            .and_then(Path::to_str);
        self.exit_git_mode();
        if let Some(path) = browser_path && let Some(idx) = self.reveal_rel_path(path) {
            self.state.select(Some(idx));
            self.update_preview_auto();
        }
        true
    }

    /// Recompute the staged (HEAD→index) and unstaged (index→workdir, incl.
    /// untracked) pseudo-commits from the working tree, synchronously. No-op
    /// unless git mode is active. Only `enter_git_mode` uses this (the nodes
    /// must show the moment the browser opens); every background refresh gets
    /// the lists from the off-thread status scan instead (`scan_status` with
    /// `include_working`), applied via `git_mode_apply_working` — two full
    /// index/workdir diff walks per fs event would otherwise run on the UI
    /// thread while the commit browser is open.
    pub(crate) fn git_mode_recompute_working(&mut self) {
        if !self.git_mode.active {
            return;
        }
        use crate::git::WorkingSide;
        let (staged_files, unstaged_files) = if self.ensure_repo() {
            match &self.repo_cache {
                Some((_, repo)) => (
                    crate::git::load_working_files(repo, WorkingSide::Staged),
                    crate::git::load_working_files(repo, WorkingSide::Unstaged),
                ),
                None => (Vec::new(), Vec::new()),
            }
        } else {
            (Vec::new(), Vec::new())
        };
        self.git_mode_apply_working(staged_files, unstaged_files);
    }

    /// Install freshly-loaded working file lists into git mode's pseudo-nodes.
    /// Expansion state survives (WorkingNode::rebuilt), selection is held by
    /// identity through the rows rebuild, and the preview is flagged dirty
    /// only when the selection sits on a working row (mutable diff).
    fn git_mode_apply_working(
        &mut self,
        staged_files: Vec<crate::git::log::CommitFile>,
        unstaged_files: Vec<crate::git::log::CommitFile>,
    ) {
        if !self.git_mode.active {
            return;
        }
        // Any status refresh makes an in-flight mutable diff stale, even when
        // selection stays on the same working header. The dirty flag below
        // queues a new generation after the rebuilt rows are installed.
        self.git_mode.cancel_working_preview();
        use crate::git_mode::WorkingNode;
        self.git_mode.staged = WorkingNode::rebuilt(staged_files, self.git_mode.staged.take());
        self.git_mode.unstaged =
            WorkingNode::rebuilt(unstaged_files, self.git_mode.unstaged.take());

        let on_working = matches!(
            self.git_mode.current_row(),
            Some(crate::git_mode::GitRow::Working { .. })
                | Some(crate::git_mode::GitRow::WorkingFile { .. })
        );
        let id = self.git_mode.selection_identity();
        self.git_mode.rebuild_rows();
        self.git_mode.reselect(id);
        // The working diff is mutable, so a selection still on it must rebuild.
        if on_working {
            self.git_mode.preview_dirty = true;
        }
    }

    /// Rebuild the right-pane diff from the currently selected git-mode row.
    /// Built diffs land in an MRU cache (commit content is immutable), so
    /// revisiting a row while navigating skips the rebuild entirely.
    pub(crate) fn git_mode_refresh_preview(&mut self) {
        self.git_mode.cancel_working_preview_if_selection_stale();
        self.git_mode.preview_dirty = false;
        let identity = self.git_mode.selection_identity();
        let same_row = identity.is_some() && identity == self.git_mode.preview_identity;
        self.git_mode.preview_identity = identity;
        if same_row {
            if let Some(crate::git_mode::GitRow::Working { staged }) = self.git_mode.current_row() {
                // Refresh in the background while the current diff (including
                // its live scroll position) stays visible until delivery.
                self.git_mode.request_working_preview(*staged);
                return;
            }
        }
        let previous = self.preview.take_for_refresh();
        if !same_row { self.clear_preview_interaction(); }

        let row = match self.git_mode.current_row() {
            Some(r) => r.clone(),
            None => return,
        };
        match row {
            crate::git_mode::GitRow::Working { staged } => {
                // Combined working diffs can walk and render hundreds of
                // mutable files. Queue the work only; the event loop spawns it
                // after this placeholder and the header spinner have drawn.
                self.git_mode.request_working_preview(staged);
                self.preview.placeholder = Some("(loading diff…)");
            }
            crate::git_mode::GitRow::WorkingFile { staged, entry } => {
                if entry.is_dir {
                    self.preview.placeholder = Some("(directory)");
                    return;
                }
                if let Some(result) =
                    self.git_mode_load_working_file_diff(staged, &entry)
                {
                    self.apply_diff(result);
                    // Jump to the first hunk (highlighting is lazy — set_segments).
                    if let Some(&start) = self.preview.diff.hunk_starts.first() {
                        self.preview.scroll = start.saturating_sub(1);
                    }
                } else {
                    self.preview.placeholder = Some("(no changes)");
                }
            }
            crate::git_mode::GitRow::Commit { ci } => {
                let Some(c) = self.git_mode.commits.get(ci) else { return };
                let key = (c.oid, None);
                if let Some(result) = self.git_mode_load_diff(key) {
                    self.apply_diff(result);
                } else {
                    self.preview.placeholder = Some("(no changes)");
                }
            }
            crate::git_mode::GitRow::File { ci, entry } => {
                if entry.is_dir {
                    self.preview.placeholder = Some("(directory)");
                    return;
                }
                let Some(c) = self.git_mode.commits.get(ci) else { return };
                let key = (c.oid, Some(entry.rel_path.clone()));
                if let Some(result) = self.git_mode_load_diff(key) {
                    self.apply_diff(result);
                    // Jump to the first hunk (highlighting is lazy — set_segments).
                    if let Some(&start) = self.preview.diff.hunk_starts.first() {
                        self.preview.scroll = start.saturating_sub(1);
                    }
                } else {
                    self.preview.placeholder = Some("(no changes)");
                }
            }
        }
        if same_row && self.preview.restore_after_refresh(previous) {
            self.clear_preview_interaction();
        }
    }

    /// Validate the selected working file against HEAD, the index and the worktree.
    fn git_mode_load_working_file_diff(
        &mut self,
        staged: bool,
        entry: &Entry,
    ) -> Option<git::diff::DiffLoadResult> {
        if !self.ensure_repo() {
            return None;
        }
        let (_, repo) = self.repo_cache.as_ref()?;
        // Git log rows carry paths relative to the worktree root even when
        // the file browser was opened in a subdirectory.
        let input = git::diff::FileDiffView::GitLog.read(
            repo, repo.workdir()?, entry, staged, self.img_layout(),
        )?;
        self.diff_cache.load_file(repo, input).map(|(diff, _)| diff)
    }
    /// Spawn the queued combined working-header diff after its loading frame
    /// has drawn. The worker opens its own libgit2 handle because Repository
    /// cannot cross the thread boundary.
    pub(crate) fn spawn_git_mode_working_preview(&mut self) -> bool {
        let Some((staged, generation, tx)) = self.git_mode.begin_working_preview() else {
            return false;
        };
        let Some(root) = self.git.repo_root.clone() else {
            self.git_mode.cancel_working_preview();
            return false;
        };
        std::thread::spawn(move || {
            let side = if staged {
                crate::git::WorkingSide::Staged
            } else {
                crate::git::WorkingSide::Unstaged
            };
            let result = git2::Repository::open(&root)
                .ok()
                .and_then(|repo| crate::git::load_working_full_diff(&repo, side));
            let _ = tx.send((generation, staged, result));
        });
        true
    }

    /// Consume a combined working-preview completion. GitModeState performs
    /// the generation/selection gate before exposing a result for application.
    pub(crate) fn try_finish_git_mode_working_preview(&mut self) -> bool {
        match self.git_mode.try_finish_working_preview() {
            crate::git_mode::WorkingPreviewPoll::Pending => false,
            crate::git_mode::WorkingPreviewPoll::Discarded => true,
            crate::git_mode::WorkingPreviewPoll::Ready(Some(result)) => {
                let previous = self.preview.take_for_refresh();
                self.apply_diff(result);
                if self.preview.restore_after_refresh(previous) {
                    self.clear_preview_interaction();
                }
                true
            }
            crate::git_mode::WorkingPreviewPoll::Ready(None) => {
                self.preview.take_for_refresh();
                self.preview.placeholder = Some("(no changes)");
                self.clear_preview_interaction();
                true
            }
        }
    }


    /// Fetch the diff for one git-mode row: MRU cache first, then a fresh
    /// build via the cached repo handle.
    fn git_mode_load_diff(
        &mut self,
        key: git::cache::CommitDiffKey,
    ) -> Option<git::diff::DiffLoadResult> {
        if let Some(result) = self.diff_cache.get_commit(&key) {
            return Some(result);
        }
        if !self.ensure_repo() {
            return None;
        }
        let layout = self.img_layout();
        let mut result = None;
        if let Some((_, repo)) = &self.repo_cache {
            result = match &key.1 {
                None => crate::git::load_commit_full_diff(repo, key.0),
                Some(rel_path) => {
                    crate::git::load_commit_file_diff(repo, key.0, rel_path, layout)
                }
            };
        }
        if let Some(r) = &result {
            self.diff_cache.store_commit(key, r);
        }
        result
    }

    fn apply_diff(&mut self, result: git::diff::DiffLoadResult) {
        self.preview.diff.view = result.view;
        self.preview.diff.hunk_starts = result.hunk_starts;
        self.preview.diff.hunks = result.hunks;
        self.preview.diff.max_old_lineno = result.max_old_lineno;
        self.preview.diff.max_new_lineno = result.max_new_lineno;
        // Per-file highlight segments (one per file for a combined commit/working
        // diff, one for a single file) — highlighted lazily as they scroll in.
        self.preview.diff.set_segments(result.segments);
        // Image blocks decode just as lazily, in the same idle slice.
        self.preview.diff.set_images(result.images, result.img_sizing);
    }

    // ── Diff navigation ─────────────────────────────────────────
    pub(crate) fn current_hunk_index(&self) -> Option<usize> {
        if self.preview.diff.hunks.is_empty() { return None; }
        // If user navigated with n/N, use that
        if let Some(idx) = self.preview.diff.hunk_index { return Some(idx); }

        let scroll = self.preview.scroll;
        let bottom = scroll.saturating_add(self.preview.height);

        // Prefer the first hunk whose start is visible in the viewport
        if let Some(idx) = self.preview.diff.hunk_starts.iter()
            .position(|&s| s >= scroll && s < bottom)
        {
            return Some(idx);
        }
        // Fallback: scrolled past a hunk's start but still inside its content
        let idx = self.preview.diff.hunk_starts.iter()
            .rposition(|&s| s < scroll)
            .unwrap_or(0);
        Some(idx)
    }

}

fn has_untracked_ancestor(mut path: &str, roots: &HashSet<String>) -> bool {
    loop {
        if roots.contains(path) { return true; }
        match path.rsplit_once('/') {
            Some((parent, _)) => path = parent,
            None => return false,
        }
    }
}

pub(crate) fn draw(f: &mut ratatui::Frame, app: &mut App) {
    // Coalesced rebuild: Up/Down only marked the preview stale; build it
    // exactly once per rendered frame.
    app.flush_nav_preview();
    let area = f.area();
    if area.is_empty() {
        return;
    }

    // Global search overlay replaces the file/preview view entirely while active.
    // Dialogs still render on top of it (AGENTS.md invariant #4).
    if app.search.active {
        ui::search::draw_search(f, area, app);
        ui::dialogs::draw_dialogs(f, area, app);
        return;
    }

    // Git mode replaces the normal layout in the same way.
    if app.git_mode.active {
        ui::git_mode::draw_git_mode(f, area, app);
        ui::picker::draw_picker(f, area, app);
        ui::dialogs::draw_dialogs(f, area, app);
        return;
    }

    // ── Layout: header(2) + content + footer(2) ────────────────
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

    // ── Fill all chrome areas ──────────────────────────────────
    let fill_style = Style::default().fg(C_FG);
    fill_bg(f, header, fill_style);
    fill_bg(f, footer, fill_style);

    // ── Header ─────────────────────────────────────────────────
    ui::header::draw_header(f, header, app);

    // ── Footer ─────────────────────────────────────────────────
    // Top border of footer
    render_hline(f, Rect { height: 1, ..footer });
    let footer_content_y = footer.y + 1;
    let hints = footer_hints(app);
    let fr = footer.right();
    let key_style = Style::default().fg(C_FG);
    let desc_style = Style::default().fg(C_FG_DIM);
    let mut hx = footer.x + 1;
    for (i, (key, desc)) in hints.iter().enumerate() {
        if i > 0 { hx += 2; }
        hx = put_str(f, hx, footer_content_y, fr, key, key_style);
        hx += 1;
        hx = put_str(f, hx, footer_content_y, fr, desc, desc_style);
    }

    // ── Content area ───────────────────────────────────────────
    let panes = split_list_preview(content, 30);

    app.preview.rect = panes.preview;
    app.list_rect = panes.list;
    app.preview.height = panes.preview.height as usize;

    // ── File list ──────────────────────────────────────────────
    ui::list::draw_list(f, panes.list, app);

    // ── Separator ──────────────────────────────────────────────
    if panes.stacked {
        render_hline(f, panes.separator);
    } else {
        f.render_widget(VLine(Style::default().fg(C_FG_MUTED)), panes.separator);
    }

    // ── Preview ────────────────────────────────────────────────
    ui::preview::draw_preview(f, panes.preview, app);

    // Modal picker overlays the content; dialogs still render above it.
    ui::picker::draw_picker(f, area, app);

    // AGENTS.md invariant #4: dialogs MUST be drawn last (overlay everything).
    ui::dialogs::draw_dialogs(f, area, app);
}

fn print_init(shell: &str) -> bool {
    match shell {
        "zsh" | "bash" => {
            print!(
                r#"noide() {{
    local tmp dir='' noide_status=0
    tmp="$(mktemp -t noide_cd.XXXXXX)" || return
    NOIDE_CD_FILE="$tmp" command noide "$@" || noide_status=$?
    if [ "$noide_status" -eq 0 ] && [ -s "$tmp" ]; then
        # The marker keeps command substitution from removing trailing newlines.
        dir="$(cat -- "$tmp" && printf '.')" || noide_status=$?
        dir="${{dir%.}}"
    fi
    rm -f -- "$tmp"
    if [ "$noide_status" -eq 0 ] && [ -n "$dir" ] && [ "$dir" != "$PWD" ]; then
        cd -- "$dir" || noide_status=$?
    fi
    return "$noide_status"
}}
"#
            );
            true
        }
        "fish" => {
            print!(
                r#"function noide
    set -l tmp (mktemp -t noide_cd.XXXXXX)
    or return
    NOIDE_CD_FILE="$tmp" command noide $argv
    set -l noide_status $status
    set -l dir
    if test "$noide_status" -eq 0; and test -s "$tmp"
        set dir (string collect --no-trim-newlines < "$tmp")
        or set noide_status $status
    end
    rm -f -- "$tmp"
    if test "$noide_status" -eq 0; and test -n "$dir"; and test "$dir" != "$PWD"
        cd -- "$dir"
        or set noide_status $status
    end
    return "$noide_status"
end
"#
            );
            true
        }
        _ => {
            eprintln!("noide: unsupported shell '{shell}'. Supported: zsh, bash, fish");
            false
        }
    }
}

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    if matches!(args.get(1).map(|s| s.as_str()), Some("--version" | "-V")) {
        // NOIDE_VERSION is set by build.rs (git-derived, falls back to CARGO_PKG_VERSION).
        println!("noide {}", env!("NOIDE_VERSION"));
        return Ok(());
    }
    if args.get(1).map(|s| s.as_str()) == Some("init") {
        if let Some(shell) = args.get(2) {
            if !print_init(shell) {
                std::process::exit(1);
            }
        } else {
            eprintln!("Usage: noide init <shell>\nSupported shells: zsh, bash, fish");
            std::process::exit(1);
        }
        return Ok(());
    }

    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut app = App::start(cwd);

    terminal::enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableMouse, EnableFocusChange, cursor::Hide)?;
    let mut term =
        Terminal::new(ratatui::backend::CrosstermBackend::new(BufWriter::with_capacity(64 * 1024, stdout())))?;
    // Write-only clear. ratatui 0.30's Terminal::clear() first *reads* the
    // cursor position from the tty, which errors out (killing startup) on a
    // pty whose terminal never answers escape queries (`script`, CI). The
    // first draw is a full paint anyway (`force_full_redraw` starts true).
    execute!(stdout(), terminal::Clear(terminal::ClearType::All))?;

    let result = event::run(&mut term, &mut app);

    terminal::disable_raw_mode()?;
    execute!(stdout(), cursor::Show, DisableMouseCapture, DisableFocusChange, LeaveAlternateScreen)?;

    if app.exit.cd_on_exit {
        if let Ok(cd_file) = env::var("NOIDE_CD_FILE") {
            if let Err(e) = fs::write(&cd_file, app.cwd.as_os_str().as_encoded_bytes()) {
                eprintln!("noide: failed to write cd file: {e}");
            }
        } else {
            eprintln!("noide: cd-on-exit requires shell integration; add to your shell config:");
            eprintln!("  eval \"$(noide init zsh)\"");
        }
    }

    result
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    use std::time::{Duration, Instant};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn apply_opt(app: &mut App, action: &Option<Action>) {
        if let Some(&a) = action.as_ref() {
            app.apply(a);
        }
    }

    fn tmp() -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        // Physical base path: macOS's TMPDIR sits behind the /var →
        // /private/var symlink, while libgit2 workdirs and FSEvents paths come
        // back resolved — a logical base makes every repo-relative
        // strip_prefix and watcher prefix check miss. The real app always
        // starts from a physical cwd (getcwd resolves symlinks), so tests
        // must too.
        let base = env::temp_dir();
        let base = base.canonicalize().unwrap_or(base);
        let dir = base.join(format!("noide_test_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    use crossterm::event::{KeyCode, KeyModifiers};
    const NONE: KeyModifiers = KeyModifiers::NONE;
    const SHIFT: KeyModifiers = KeyModifiers::SHIFT;

    // -- key_to_action --

    #[test]
    fn key_quit() {
        assert!(matches!(key_to_action(KeyCode::Char('q'), NONE), Some(Action::Quit)));
        assert!(matches!(key_to_action(KeyCode::Esc, NONE), Some(Action::Quit)));
    }

    #[test]
    fn key_navigation() {
        assert!(matches!(key_to_action(KeyCode::Up, NONE), Some(Action::Up)));
        assert!(matches!(key_to_action(KeyCode::Down, NONE), Some(Action::Down)));
        assert!(key_to_action(KeyCode::Char('k'), NONE).is_none());
        assert!(key_to_action(KeyCode::Char('j'), NONE).is_none());
    }

    #[test]
    fn key_enter_back() {
        assert!(matches!(key_to_action(KeyCode::Enter, NONE), Some(Action::Enter)));
        assert!(matches!(key_to_action(KeyCode::Right, NONE), Some(Action::ToggleTree)));
        assert!(matches!(key_to_action(KeyCode::Backspace, NONE), Some(Action::Back)));
        assert!(matches!(key_to_action(KeyCode::Left, NONE), Some(Action::Back)));
        assert!(key_to_action(KeyCode::Char('l'), NONE).is_none());
        assert!(key_to_action(KeyCode::Char('h'), NONE).is_none());
    }

    #[test]
    fn key_scroll() {
        assert!(matches!(key_to_action(KeyCode::Up, SHIFT), Some(Action::ScrollUp)));
        assert!(matches!(key_to_action(KeyCode::Down, SHIFT), Some(Action::ScrollDown)));
        assert!(key_to_action(KeyCode::Char('K'), NONE).is_none());
        assert!(key_to_action(KeyCode::Char('J'), NONE).is_none());
        assert!(matches!(key_to_action(KeyCode::PageUp, NONE), Some(Action::ScrollPageUp)));
        assert!(matches!(key_to_action(KeyCode::PageDown, NONE), Some(Action::ScrollPageDown)));
    }

    #[test]
    fn key_unknown_returns_none() {
        assert!(key_to_action(KeyCode::Char('x'), NONE).is_none());
        assert!(key_to_action(KeyCode::Tab, NONE).is_none());
    }

    // -- load_dir: sorting --

    #[test]
    fn dirs_sorted_before_files() {
        let dir = tmp();
        fs::write(dir.join("b.txt"), "").unwrap();
        fs::write(dir.join("a.txt"), "").unwrap();
        fs::create_dir(dir.join("zdir")).unwrap();
        fs::create_dir(dir.join("adir")).unwrap();

        let app = App::new(dir.clone());

        assert_eq!(app.entries[0].name, "adir");
        assert!(app.entries[0].is_dir);
        assert_eq!(app.entries[1].name, "zdir");
        assert!(app.entries[1].is_dir);
        assert_eq!(app.entries[2].name, "a.txt");
        assert!(!app.entries[2].is_dir);
        assert_eq!(app.entries[3].name, "b.txt");
        assert!(!app.entries[3].is_dir);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_dir() {
        let dir = tmp();
        let app = App::new(dir.clone());

        assert!(app.entries.is_empty());
        assert!(app.state.selected().is_none());
        assert!(app.preview.content.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rendering_survives_tiny_terminal_sizes() {
        let dir = tmp();
        fs::write(dir.join("file.rs"), "content\n").unwrap();
        let mut app = App::new(dir.clone());
        for mode in 0..5 {
            app.search.active = mode == 1;
            app.git_mode.active = mode == 2;
            app.dialog.error = (mode == 3).then(|| "error".into());
            app.picker.open = mode == 4;
            for width in [0, 1, 2, 5, 20] {
                for height in 0..6 {
                    let mut term = Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
                    term.draw(|f| draw(f, &mut app)).unwrap();
                }
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn selection_starts_at_zero() {
        let dir = tmp();
        fs::write(dir.join("file"), "").unwrap();
        let app = App::new(dir.clone());

        assert_eq!(app.state.selected(), Some(0));

        fs::remove_dir_all(&dir).unwrap();
    }

    // -- navigation --

    #[test]
    fn move_down_and_up() {
        let dir = tmp();
        fs::write(dir.join("a"), "").unwrap();
        fs::write(dir.join("b"), "").unwrap();
        fs::write(dir.join("c"), "").unwrap();
        let mut app = App::new(dir.clone());

        assert_eq!(app.state.selected(), Some(0));
        app.apply(Action::Down);
        assert_eq!(app.state.selected(), Some(1));
        app.apply(Action::Down);
        assert_eq!(app.state.selected(), Some(2));
        // clamp at bottom
        app.apply(Action::Down);
        assert_eq!(app.state.selected(), Some(2));
        app.apply(Action::Up);
        assert_eq!(app.state.selected(), Some(1));
        app.apply(Action::Up);
        assert_eq!(app.state.selected(), Some(0));
        // clamp at top
        app.apply(Action::Up);
        assert_eq!(app.state.selected(), Some(0));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn enter_directory_navigates_into() {
        let dir = tmp();
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("inner.txt"), "hello").unwrap();

        let mut app = App::new(dir.clone());
        assert_eq!(app.entries[0].name, "sub");
        app.apply(Action::Enter);
        assert!(app.cwd.ends_with("sub"));
        assert_eq!(app.entries[0].name, "inner.txt");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn enter_nested_expanded_dir_navigates_correctly() {
        let dir = tmp();
        let sub = dir.join("aaa");
        let nested = sub.join("bbb");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("deep.txt"), "found").unwrap();

        let mut app = App::new(dir.clone());
        // "aaa/" is first entry at depth 0
        assert_eq!(app.entries[0].name, "aaa");
        // Expand aaa/
        app.apply(Action::ToggleTree);
        assert!(app.entries[0].expanded);
        // Now entries[1] should be "bbb/" at depth 1
        assert_eq!(app.entries[1].name, "bbb");
        assert_eq!(app.entries[1].depth, 1);
        assert_eq!(app.entries[1].rel_path, "aaa/bbb");

        // Navigate down to "bbb/" and press Enter
        app.apply(Action::Down);
        assert_eq!(app.state.selected(), Some(1));
        app.apply(Action::Enter);
        // cwd should now be dir/aaa/bbb, NOT dir/bbb
        assert_eq!(app.cwd, dir.join("aaa").join("bbb"));
        assert_eq!(app.entries[0].name, "deep.txt");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn right_toggles_tree() {
        let dir = tmp();
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("inner.txt"), "hello").unwrap();

        let mut app = App::new(dir.clone());
        assert_eq!(app.entries[0].name, "sub");
        assert!(!app.entries[0].expanded);

        app.apply(Action::ToggleTree);
        assert_eq!(app.cwd, dir);
        assert!(app.entries[0].expanded);
        assert_eq!(app.entries[1].name, "inner.txt");
        assert_eq!(app.entries[1].depth, 1);

        app.apply(Action::ToggleTree);
        assert!(!app.entries[0].expanded);
        assert_eq!(app.entries.len(), 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn enter_on_file_does_nothing() {
        let dir = tmp();
        fs::write(dir.join("f.txt"), "").unwrap();
        let mut app = App::new(dir.clone());

        let cwd_before = app.cwd.clone();
        app.apply(Action::Enter);
        assert_eq!(app.cwd, cwd_before);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn go_back() {
        let dir = tmp();
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();

        let mut app = App::new(sub);
        app.apply(Action::Back);
        assert_eq!(app.cwd, dir);
        // Focus should remain on the directory we just exited
        let sel = app.state.selected().unwrap();
        assert_eq!(app.entries[sel].name, "sub");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quit_returns_true() {
        let dir = tmp();
        fs::write(dir.join("f"), "").unwrap();
        let mut app = App::new(dir.clone());

        assert!(!app.apply(Action::Down));
        assert!(app.apply(Action::Quit));

        fs::remove_dir_all(&dir).unwrap();
    }

    // -- preview --

    #[test]
    fn preview_file_content() {
        let dir = tmp();
        fs::write(dir.join("hello.txt"), "world").unwrap();
        let app = App::new(dir.clone());

        assert_eq!(app.preview.content, "world");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_cache_hit_and_metadata_invalidation() {
        let dir = tmp();
        let path = dir.join("cached.txt");
        fs::write(&path, "one").unwrap();
        let first_metadata = fs::metadata(&path).unwrap();
        let first_mtime = first_metadata.modified().unwrap();
        let first_len = first_metadata.len();
        let mut cache = PreviewCache::default();

        assert!(cache.get(&path, first_mtime, first_len).is_none());
        cache.insert(
            path.clone(),
            first_mtime,
            first_len,
            "one".to_string(),
            vec![(0, 3)],
        );
        assert_eq!(
            cache.get(&path, first_mtime, first_len),
            Some(("one".to_string(), vec![(0, 3)]))
        );

        fs::write(&path, "rewritten with a different length").unwrap();
        let second_metadata = fs::metadata(&path).unwrap();
        let second_mtime = second_metadata.modified().unwrap();
        let second_len = second_metadata.len();
        assert_ne!((first_mtime, first_len), (second_mtime, second_len));
        assert!(cache.get(&path, second_mtime, second_len).is_none());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_cache_evicts_oldest_of_five() {
        let mut cache = PreviewCache::default();
        let paths: Vec<PathBuf> = (0..5)
            .map(|index| PathBuf::from(format!("file-{index}")))
            .collect();
        for (index, path) in paths.iter().enumerate() {
            cache.insert(
                path.clone(),
                SystemTime::UNIX_EPOCH + Duration::from_secs(index as u64),
                index as u64,
                index.to_string(),
                vec![(0, 1)],
            );
        }

        assert_eq!(cache.entries.len(), PREVIEW_CACHE_CAPACITY);
        assert!(
            cache
                .get(&paths[0], SystemTime::UNIX_EPOCH, 0)
                .is_none()
        );
        assert!(
            cache
                .get(
                    &paths[1],
                    SystemTime::UNIX_EPOCH + Duration::from_secs(1),
                    1,
                )
                .is_some()
        );
    }

    #[test]
    fn preview_cache_hit_matches_fresh_preview_state() {
        let dir = tmp();
        fs::write(dir.join("sample.rs"), "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
        let fresh = App::new(dir.clone());
        let mut cached = App::new(dir.clone());
        assert_eq!(cached.preview_cache.entries.len(), 1);

        cached.preview.content = "stale".to_string();
        cached.preview.line_spans = vec![(0, 5)];
        cached.preview.placeholder = Some("stale");
        cached.preview.scroll = 17;
        cached.preview.voffset = 3;
        cached.preview.highlights.push(Vec::new());
        cached.preview.hl_state = None;
        cached.update_preview();

        assert_eq!(cached.preview.content, fresh.preview.content);
        assert_eq!(cached.preview.line_spans, fresh.preview.line_spans);
        assert_eq!(cached.preview.placeholder, fresh.preview.placeholder);
        assert_eq!(cached.preview.scroll, fresh.preview.scroll);
        assert_eq!(cached.preview.voffset, fresh.preview.voffset);
        assert_eq!(cached.preview.highlights, fresh.preview.highlights);
        assert_eq!(
            cached.preview.hl_state.is_some(),
            fresh.preview.hl_state.is_some()
        );
        assert!(cached.preview.image.is_none());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_large_file() {
        use std::io::{Seek, SeekFrom};

        let dir = tmp();
        let big = dir.join("big.log");
        let mut file = fs::File::create(&big).unwrap();
        let first_row = b"first sample row\n";
        file.write_all(&first_row.repeat(20_000)).unwrap();
        file.write_all(b"after the old limit\n").unwrap();
        file.set_len(8 * 1024 * 1024 * 1024).unwrap();
        drop(file);

        let mut app = App::new(dir.clone());
        assert!(app.preview.content.is_empty());
        assert!(app.preview.line_spans.is_empty());
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        let render_page = |app: &mut App, terminal: &mut Terminal<ratatui::backend::TestBackend>| {
            terminal.draw(|f| draw(f, app)).unwrap();
            wait_for_file_page(app.preview.stream.as_mut().unwrap());
            terminal.draw(|f| draw(f, app)).unwrap();
        };
        render_page(&mut app, &mut terminal);
        assert_eq!(&*app.preview.stream.as_ref().unwrap().rows[0].text, "first sample row");

        app.preview.jump_to_line(20_001);
        render_page(&mut app, &mut terminal);
        assert!(app.preview.stream.as_ref().unwrap().rows.iter().any(|row| {
            row.line_number == Some(20_001) && &*row.text == "after the old limit"
        }));
        let first_line = app.preview.stream.as_ref().unwrap().rows[0].line_number;

        app.refresh_preview();
        assert_eq!(app.preview.stream.as_ref().unwrap().rows[0].line_number, first_line);

        let mut file = fs::OpenOptions::new().write(true).open(&big).unwrap();
        file.seek(SeekFrom::Start((first_row.len() * 20_000) as u64)).unwrap();
        file.write_all(b"refreshed large row\n").unwrap();
        file.set_len(8 * 1024 * 1024 * 1024 + 1).unwrap();
        drop(file);
        app.refresh_preview();
        render_page(&mut app, &mut terminal);
        let rows = &app.preview.stream.as_ref().unwrap().rows;
        assert_eq!(rows[0].line_number, first_line);
        assert!(rows.iter().any(|row| row.line_number == Some(20_001) && &*row.text == "refreshed large row"));

        fs::write(&big, "rewritten\n").unwrap();
        app.refresh_preview();
        assert!(app.preview.stream.is_none());
        assert_eq!(app.preview.content, "rewritten\n");
        assert_eq!(app.preview.scroll, 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    fn wait_for_file_page(stream: &mut preview::TextStream) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while stream.pending() && !stream.poll() {
            assert!(Instant::now() < deadline, "timed out waiting for file page");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn streamed_preview_scrolls_and_reflows_a_long_line() {
        let dir = tmp();
        let path = dir.join("one-long-line.log");
        let long_line_chars = 5 * 64 * 1024_usize;
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(&vec![b'a'; long_line_chars - 1]).unwrap();
        file.write_all("🍏\r\nabc\tX\r\n\r\nlast".as_bytes()).unwrap();
        drop(file);

        let mut app = App::new(dir.clone());
        let stream = app.preview.stream.as_mut().unwrap();
        stream.scroll(long_line_chars.div_ceil(17) as isize);
        stream.request_page(17, 3);
        wait_for_file_page(stream);
        assert_eq!(stream.rows[0].line_number, Some(2));
        assert_eq!(&*stream.rows[0].text, "abc X");

        stream.request_page(3, 4);
        wait_for_file_page(stream);
        let visible = stream.rows.iter().map(|row| &*row.text).collect::<Vec<_>>();
        assert_eq!(visible, ["abc", " X", "", "las"]);
        assert_eq!(stream.rows[2].line_number, Some(3));

        stream.scroll(-1);
        stream.request_page(3, 4);
        wait_for_file_page(stream);
        assert_eq!(&*stream.rows[0].text, "a🍏");
        assert_eq!(stream.rows[0].line_number, None);
        assert_eq!(stream.rows[1].line_number, Some(2));

        stream.scroll(100);
        stream.request_page(3, 4);
        wait_for_file_page(stream);
        assert_eq!(stream.rows.len(), 1);
        assert_eq!(&*stream.rows[0].text, "t");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn streamed_preview_detects_binary_in_the_prefix() {
        let dir = tmp();
        let file = fs::File::create(dir.join("large.bin")).unwrap();
        file.set_len(IN_MEMORY_PREVIEW_BYTES + 1).unwrap();
        drop(file);
        let mut app = App::new(dir.clone());
        let stream = app.preview.stream.as_mut().unwrap();
        stream.request_page(40, 10);
        wait_for_file_page(stream);
        assert_eq!(stream.error, Some("(binary file)"));
        assert!(stream.rows.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_empty_for_directory() {
        let dir = tmp();
        let sub = dir.join("mydir");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("x"), "").unwrap();

        let app = App::new(dir.clone());
        assert_eq!(app.entries[0].name, "mydir");
        assert!(app.preview.content.is_empty(), "directory preview should be empty");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_updates_on_move() {
        let dir = tmp();
        fs::write(dir.join("a.txt"), "content_a").unwrap();
        fs::write(dir.join("b.txt"), "content_b").unwrap();
        let mut app = App::new(dir.clone());

        assert_eq!(app.preview.content, "content_a");
        app.apply(Action::Down);
        // Navigation defers the rebuild to the next frame; draw() flushes it.
        app.flush_nav_preview();
        assert_eq!(app.preview.content, "content_b");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nav_coalesces_preview_rebuild() {
        let dir = tmp();
        fs::write(dir.join("a.txt"), "content_a").unwrap();
        fs::write(dir.join("b.txt"), "content_b").unwrap();
        fs::write(dir.join("c.txt"), "content_c").unwrap();
        let mut app = App::new(dir.clone());

        // A burst of nav keys leaves the preview untouched (one rebuild per
        // frame, not per key)…
        app.apply(Action::Down);
        app.apply(Action::Down);
        assert_eq!(app.preview.content, "content_a");
        assert!(app.preview.nav_dirty);

        // …and the frame flush lands directly on the final selection.
        app.flush_nav_preview();
        assert_eq!(app.preview.content, "content_c");
        assert!(!app.preview.nav_dirty);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_binary_file() {
        let dir = tmp();
        fs::write(dir.join("bin"), b"\x00\x01\xff\xfe").unwrap();
        let app = App::new(dir.clone());

        assert!(app.preview.content.is_empty());
        assert_eq!(app.preview.placeholder, Some("(binary file)"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn preview_skips_special_files_and_device_symlinks() {
        let dir = tmp();
        std::os::unix::fs::symlink("/dev/null", dir.join("device")).unwrap();
        let mut app = App::new(dir.clone());
        app.update_preview();
        assert_eq!(app.preview.placeholder, Some("(not a regular file)"));
        assert!(app.preview.content.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn diff_too_large_skips_line_differ() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "big.txt", "small original\n");
        // Overwrite with a body past the diff cap. Building a full-file diff
        // view here would be O(file size) on the UI thread; instead the guard
        // returns a single-line placeholder and no hunks.
        let huge = "x\n".repeat(crate::git::diff::DIFF_MAX_BYTES / 2 + 1024);
        fs::write(dir.join("big.txt"), &huge).unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "big.txt");
        app.state.select(Some(idx));
        app.update_preview_auto();

        assert!(app.preview.diff_mode, "a changed file opens in diff mode");
        assert_eq!(app.preview.diff.view.len(), 1, "placeholder is a single row");
        assert!(app.preview.diff.hunks.is_empty(), "no stageable hunks");
        assert!(
            app.preview.diff.view[0].spans[0].text().contains("too large"),
            "got: {:?}", app.preview.diff.view[0].spans[0].text()
        );
        assert!(app.preview.diff.view[0].spans[0].text().contains("press d"));
        app.apply(Action::ToggleDiff);
        assert!(app.preview.diff.view.is_empty());
        let stream = app.preview.stream.as_mut().unwrap();
        stream.request_page(40, 10);
        wait_for_file_page(stream);
        assert_eq!(&*stream.rows[0].text, "x");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn diff_binary_content_skips_line_differ() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "data", "text original\n");
        // A NUL byte (valid UTF-8 as U+0000) makes the workdir side read as a
        // string, but the binary heuristic must still divert it.
        fs::write(dir.join("data"), b"abc\x00def\n").unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "data");
        app.state.select(Some(idx));
        app.update_preview_auto();

        // A tracked file overwritten with binary content reads as "modified":
        // both sides have content, so neither add nor delete.
        assert_eq!(app.preview.diff.view.len(), 1);
        assert_eq!(app.preview.diff.view[0].spans[0].text(), "Binary file modified");
        assert!(app.preview.diff.hunks.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn diff_binary_added_and_deleted_are_labeled() {
        use crate::git::DiffLineKind;

        // Added: a brand-new untracked file containing a NUL byte. No line diff
        // is possible, but the placeholder must say which way the change went —
        // and color it like an addition (green).
        let dir = tmp();
        git_init(&dir);
        fs::write(dir.join("added.bin"), b"\x00new binary\x00").unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "added.bin");
        app.state.select(Some(idx));
        app.update_preview_auto();

        assert_eq!(app.preview.diff.view.len(), 1);
        assert!(matches!(app.preview.diff.view[0].kind, DiffLineKind::Added));
        assert_eq!(app.preview.diff.view[0].spans[0].text(), "Binary file added");
        fs::remove_dir_all(&dir).unwrap();

        // Deleted: a committed binary file removed from disk → red placeholder.
        let dir = tmp();
        git_init(&dir);
        fs::write(dir.join("gone.bin"), b"\x00committed\x00").unwrap();
        git_run(&dir, &["add", "gone.bin"]);
        git_run(&dir, &["commit", "-m", "add bin", "-q"]);
        fs::remove_file(dir.join("gone.bin")).unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "gone.bin");
        app.state.select(Some(idx));
        app.update_preview_auto();

        assert_eq!(app.preview.diff.view.len(), 1);
        assert!(matches!(app.preview.diff.view[0].kind, DiffLineKind::Removed));
        assert_eq!(app.preview.diff.view[0].spans[0].text(), "Binary file deleted");
        fs::remove_dir_all(&dir).unwrap();
    }

    // -- inline image preview --

    /// A tiny real PNG (4×2, red) encoded with the same `image` crate the
    /// preview decodes with.
    fn test_png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([200, 30, 30, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        png
    }

    /// Drive the non-blocking image idle work until the visible window is
    /// ready. Production does the same through 1 ms event-loop polls while
    /// still servicing input between passes.
    fn finish_visible_images(app: &mut App) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let target = app.preview.scroll + app.preview.page_height();
            if !app.preview.image_pending_for(target) && !app.img.work_running() {
                return;
            }
            app.advance_pending_images();
            assert!(
                std::time::Instant::now() < deadline,
                "background image decode timed out"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn preview_image_decodes_lazily_and_renders_halfblocks() {
        let dir = tmp();
        fs::write(dir.join("photo.png"), test_png(4, 2)).unwrap();
        let mut app = App::new(dir.clone());

        // Selection stashes bytes; nothing decoded yet (no idle slice ran).
        assert!(matches!(app.preview.image, Some(img::PaneImg::Pending { .. })));
        assert!(app.preview.placeholder.is_none());
        assert!(
            app.preview.image_pending_for(app.preview.page_height()),
            "pane image must arm the idle fast path"
        );

        // The idle slice starts a worker and returns without decoding on the
        // input thread. Later polls drain the result.
        assert!(app.advance_pending_images());
        assert!(matches!(app.preview.image, Some(img::PaneImg::Loading { .. })));
        finish_visible_images(&mut app);
        match &app.preview.image {
            Some(img::PaneImg::Ready { dims, .. }) => assert_eq!(*dims, (4, 2)),
            other => panic!(
                "expected Ready, got {:?}",
                match other {
                    Some(img::PaneImg::Pending { .. }) => "Pending",
                    Some(img::PaneImg::Loading { .. }) => "Loading",
                    Some(img::PaneImg::Failed(m)) => m,
                    _ => "None",
                }
            ),
        }
        assert!(!app.advance_pending_images(), "no more pending work");

        // Tests run with the half-block picker, so the rendered image is
        // ordinary cells: upper-half-block glyphs in the preview pane.
        let mut term = test_terminal();
        render_snapshot(&mut term, &mut app); // establish the pixel viewport
        assert!(matches!(app.preview.image, Some(img::PaneImg::Ready {
            proto: None, render_job: None, ..
        })), "drawing must not perform or schedule pixel work");
        finish_visible_images(&mut app);
        let snapshot = render_snapshot(&mut term, &mut app);
        assert!(
            snapshot.contains('\u{2580}'),
            "half-block cells must appear in the pane:\n{snapshot}"
        );
        // Dim `W×H` caption under the image.
        assert!(snapshot.contains("4\u{d7}2"), "caption missing:\n{snapshot}");
        // The image area is excluded from text copy — the mirror holds blanks
        // where the image sits (exercised via the selection overlay path).
        assert!(!app.preview.image_areas.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_image_too_large_shows_placeholder() {
        let dir = tmp();
        // Header of a real PNG followed by junk padding past the cap — never
        // read, the metadata size check trips first.
        let mut bytes = test_png(2, 2);
        bytes.resize(crate::img::IMG_MAX_BYTES as usize + 1, 0);
        fs::write(dir.join("huge.png"), &bytes).unwrap();

        let app = App::new(dir.clone());
        assert!(app.preview.image.is_none());
        assert_eq!(app.preview.placeholder, Some("(image too large to preview)"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn image_reader_rejects_a_fifo_without_waiting_for_a_writer() {
        use std::{process::Command, sync::mpsc, time::Duration};

        let dir = tmp();
        let path = dir.join("pipe.png");
        assert!(Command::new("mkfifo").arg(&path).status().unwrap().success());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || { let _ = tx.send(img::read_image_file(&path)); });
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap_err(), "(not a regular file)");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn image_worker_never_paints_a_stale_navigation_result() {
        let dir = tmp();
        fs::write(dir.join("a.png"), test_png(4, 2)).unwrap();
        fs::write(dir.join("b.png"), test_png(7, 3)).unwrap();
        let mut app = App::new(dir.clone());

        // Start a.png, then navigate away before the event thread has polled
        // its worker result. The worker may already be done, but the old job
        // id still belongs only to the discarded pane state.
        assert!(app.advance_pending_images());
        assert!(matches!(app.preview.image, Some(img::PaneImg::Loading { .. })));
        let b = app.entries.iter().position(|e| e.name == "b.png").unwrap();
        app.state.select(Some(b));
        app.update_preview_auto();
        assert!(matches!(app.preview.image, Some(img::PaneImg::Pending { .. })));

        finish_visible_images(&mut app);
        match &app.preview.image {
            Some(img::PaneImg::Ready { dims, .. }) => assert_eq!(*dims, (7, 3)),
            _ => panic!("new selection never received its own decode result"),
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn image_renderer_discards_stale_viewports_and_rebuilds_from_source() {
        let dir = tmp();
        fs::write(dir.join("a.png"), test_png(800, 400)).unwrap();
        let mut app = App::new(dir.clone());
        app.preview.rect = Rect::new(0, 0, 82, 22);
        finish_visible_images(&mut app);
        let source = match &app.preview.image {
            Some(img::PaneImg::Ready { img, proto: Some(_), .. }) => Arc::clone(img),
            _ => panic!("initial image never rendered"),
        };

        // A render launched for the old viewport must not be installed after
        // a resize, even if its worker already finished before we poll it.
        app.invalidate_image_protocols();
        assert!(app.advance_pending_images());
        assert!(matches!(app.preview.image, Some(img::PaneImg::Ready { render_job: Some(_), .. })));
        app.preview.rect = Rect::new(0, 0, 22, 10);
        finish_visible_images(&mut app);
        match &app.preview.image {
            Some(img::PaneImg::Ready { img, proto: Some((p, w, h)), .. }) => {
                assert_eq!((*w, *h), (20, 9));
                assert!(p.size().width <= 20 && p.size().height <= 9);
                assert!(Arc::ptr_eq(img, &source));
            }
            _ => panic!("resize never rendered"),
        }
        // Growing again must use the source, not enlarge the smaller preview.
        app.preview.rect = Rect::new(0, 0, 82, 22);
        finish_visible_images(&mut app);
        match &app.preview.image {
            Some(img::PaneImg::Ready { proto: Some((p, w, h)), .. }) => {
                assert_eq!((*w, *h), (80, 21));
                assert_eq!(p.size(), ratatui::layout::Size::new(80, 20));
            }
            _ => panic!("larger viewport never rendered"),
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn image_renderer_never_installs_a_previous_files_protocol() {
        let dir = tmp();
        fs::write(dir.join("a.png"), test_png(40, 20)).unwrap();
        fs::write(dir.join("b.png"), test_png(70, 30)).unwrap();
        let mut app = App::new(dir.clone());
        app.preview.rect = Rect::new(0, 0, 82, 22);
        finish_visible_images(&mut app);
        app.invalidate_image_protocols();
        assert!(app.advance_pending_images());
        assert!(app.img.work_running());
        app.state.select(app.entries.iter().position(|e| e.name == "b.png"));
        app.update_preview_auto();
        finish_visible_images(&mut app);
        match &app.preview.image {
            Some(img::PaneImg::Ready { dims, proto: Some((p, _, _)), .. }) => {
                assert_eq!(*dims, (70, 30));
                assert_eq!(p.size(), ratatui::layout::Size::new(7, 2));
            }
            _ => panic!("new file never rendered"),
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_entry_drops_pending_pane_image() {
        let dir = tmp();
        git_init(&dir);
        // A tracked, unmodified image opens in the plain file view (no diff),
        // so its bytes sit Pending in the pane state.
        fs::write(dir.join("photo.png"), test_png(4, 2)).unwrap();
        git_run(&dir, &["add", "photo.png"]);
        git_run(&dir, &["commit", "-m", "add photo", "-q"]);

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = app.entries.iter().position(|e| e.name == "photo.png").unwrap();
        app.state.select(Some(idx));
        app.update_preview_auto();
        assert!(matches!(app.preview.image, Some(img::PaneImg::Pending { .. })));

        // Entering the commit browser drops the pane image: decoding it there
        // would be invisible work on the single worker, ahead of the git-mode
        // diff's own image blocks.
        app.enter_git_mode();
        assert!(app.preview.image.is_none());
        assert!(
            !app.preview.image_pending_for(app.preview.page_height()),
            "a dropped pane image must not arm the idle fast path"
        );

        // Leaving git mode rebuilds the file view and re-arms the image.
        app.exit_git_mode();
        assert!(matches!(app.preview.image, Some(img::PaneImg::Pending { .. })));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn diff_image_modified_shows_old_and_new_blocks() {
        use crate::git::DiffLineKind;

        let dir = tmp();
        git_init(&dir);
        fs::write(dir.join("icon.png"), test_png(4, 2)).unwrap();
        git_run(&dir, &["add", "icon.png"]);
        git_run(&dir, &["commit", "-m", "add icon", "-q"]);
        fs::write(dir.join("icon.png"), test_png(6, 4)).unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "icon.png");
        app.state.select(Some(idx));
        app.update_preview_auto();

        // Old block above new block, each: 1 label row + IMG_DIFF_ROWS rows.
        let rows = crate::img::IMG_DIFF_ROWS as usize;
        assert_eq!(app.preview.diff.images.len(), 2);
        assert_eq!(app.preview.diff.view.len(), 2 * (rows + 1));
        assert!(app.preview.diff.hunks.is_empty(), "image diffs have no hunks");

        let old = &app.preview.diff.images[0].spec;
        let new = &app.preview.diff.images[1].spec;
        assert!(old.old_side && !new.old_side);
        assert_eq!(old.label_row, 0);
        assert_eq!(old.view_start, 1);
        assert_eq!(new.label_row, rows + 1);
        assert_eq!(new.view_start, rows + 2);
        assert!(matches!(app.preview.diff.view[0].kind, DiffLineKind::Removed));
        assert!(
            app.preview.diff.view[0].spans.is_empty(),
            "label carries no text until the decode patches the resolution in"
        );
        assert!(matches!(app.preview.diff.view[rows + 1].kind, DiffLineKind::Added));
        // Reserved rows carry (slot, row-within) in the overloaded linenos.
        assert!(matches!(app.preview.diff.view[1].kind, DiffLineKind::Image));
        assert_eq!(app.preview.diff.view[1].old_lineno, Some(0));
        assert_eq!(app.preview.diff.view[rows + 2].old_lineno, Some(1));

        // Label rows must not count as changed lines anywhere (they have no
        // linenos), and the image rows are 1 row tall for scroll math.
        assert_eq!(app.preview.line_visual_height(1), 1);

        // Background decode + idle result handling builds both protocols
        // (half-blocks in tests) and
        // patches the source resolution — and only the resolution — into
        // the labels (the side is said by the block's tint, not by words).
        app.preview.content_w = 40;
        finish_visible_images(&mut app);
        assert!(!app.advance_pending_images());
        assert!(app.preview.diff.images.iter().all(|s| s.proto.is_some()));
        assert_eq!(app.preview.diff.view[0].spans[0].text(), "4\u{d7}2 · text preview");
        assert_eq!(app.preview.diff.view[rows + 1].spans[0].text(), "6\u{d7}4 · text preview");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn diff_image_added_shows_single_new_block() {
        use crate::git::DiffLineKind;

        let dir = tmp();
        git_init(&dir);
        fs::write(dir.join("new.png"), test_png(2, 2)).unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "new.png");
        app.state.select(Some(idx));
        app.update_preview_auto();

        assert_eq!(app.preview.diff.images.len(), 1);
        assert!(!app.preview.diff.images[0].spec.old_side);
        assert!(matches!(app.preview.diff.view[0].kind, DiffLineKind::Added));
        assert!(app.preview.diff.view[0].spans.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn commit_full_diff_embeds_image_block_between_text_diffs() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.txt", "one\n");
        fs::write(dir.join("logo.png"), test_png(3, 3)).unwrap();
        fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        git_run(&dir, &["add", "."]);
        git_run(&dir, &["commit", "-m", "logo + text", "-q"]);

        let repo = git2::Repository::open(&dir).unwrap();
        let head = repo.head().unwrap().target().unwrap();
        let result = crate::git::load_commit_full_diff(&repo, head).unwrap();

        // The image file contributes an image block (no binary notice), the
        // text file a normal highlighted segment.
        assert_eq!(result.images.len(), 1);
        assert!(!result.images[0].old_side);
        assert!(!result.segments.is_empty(), "text file still highlighted");
        let all_text: String = result
            .view
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.text())
            .collect();
        assert!(!all_text.contains("Binary file"), "got: {all_text}");
        // Image rows sit inside the combined view exactly where the spec
        // says, under an added-tinted (new-side) label row.
        let spec = &result.images[0];
        assert!(matches!(
            result.view[spec.label_row].kind,
            crate::git::DiffLineKind::Added
        ));
        assert!(matches!(
            result.view[spec.view_start].kind,
            crate::git::DiffLineKind::Image
        ));
        // Combined (many-file) blocks keep the fixed height and never
        // relayout — only single-file diffs stretch to the pane.
        assert!(matches!(result.img_sizing, git::diff::ImgSizing::Fixed));
        assert_eq!(spec.rows, crate::img::IMG_DIFF_ROWS);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nav_flush_builds_image_diff_and_renders_blocks() {
        // Navigation onto an untracked image goes through the coalesced
        // nav_dirty flush (draw-time rebuild), not a direct update_preview —
        // the image diff must come up, and once the worker result lands the
        // reserved rows render as half-block cells.
        let dir = tmp();
        git_init(&dir);
        fs::write(dir.join("a.png"), test_png(4, 2)).unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let mut term = test_terminal();
        // Initial selection is the `.git/` dir row in this minimal repo.
        app.apply(Action::Down);
        let snapshot = render_snapshot(&mut term, &mut app);
        assert!(
            snapshot.contains("(decoding image"),
            "nav flush must build the image diff:\n{snapshot}"
        );
        // The visible block — label row + reserved image rows — carries
        // the added-side tint, including when the stacked pane clips it.
        let buf = term.backend().buffer();
        let tinted_rows: std::collections::HashSet<u16> = (0..buf.area.height)
            .filter(|&y| (0..buf.area.width).any(|x| buf[(x, y)].bg == C_DIFF_ADD_BG))
            .collect();
        assert!(
            tinted_rows.len() >= (1 + crate::img::IMG_DIFF_ROWS as usize)
                .min(app.preview.height),
            "expected the visible image block tinted, got {} rows",
            tinted_rows.len()
        );

        // Idle slice decodes (draw set content_w), next frame shows pixels
        // and the label becomes the bare source resolution.
        finish_visible_images(&mut app);
        let snapshot = render_snapshot(&mut term, &mut app);
        assert!(
            snapshot.contains('\u{2580}'),
            "decoded diff block must render half-block cells:\n{snapshot}"
        );
        assert!(
            snapshot.contains("4\u{d7}2"),
            "label must show the bare resolution:\n{snapshot}"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn single_file_image_diff_relayouts_to_pane() {
        let dir = tmp();
        git_init(&dir);
        fs::write(dir.join("tall.png"), test_png(4, 300)).unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "tall.png");
        app.state.select(Some(idx));
        app.update_preview_auto();

        // Built before any draw (content_w == 0): fixed fallback rows.
        assert_eq!(app.preview.diff.images[0].spec.rows, crate::img::IMG_DIFF_ROWS);
        assert!(
            !app.relayout_images_if_needed(),
            "no relayout while the geometry is still unknown"
        );

        // A draw establishes geometry; the post-draw relayout rebuilds the
        // block at the full pane height minus the label row — the file-view
        // presentation (the image itself fits and centers inside the field).
        app.preview.content_w = 40;
        app.preview.height = 18;
        assert!(app.relayout_images_if_needed());
        assert_eq!(app.preview.diff.images[0].spec.rows, 17);
        assert!(
            !app.relayout_images_if_needed(),
            "settles after one rebuild for the same geometry"
        );

        // Pane height changes re-derive the row budget.
        app.preview.height = 10;
        assert!(app.relayout_images_if_needed());
        assert_eq!(app.preview.diff.images[0].spec.rows, 9);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn image_pending_scoped_to_visible_window() {
        let dir = tmp();
        git_init(&dir);
        fs::write(dir.join("pic.png"), test_png(2, 2)).unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "pic.png");
        app.state.select(Some(idx));
        app.update_preview_auto();

        // Before any draw, content_w is 0 — pending must be false so the
        // event loop can't spin against an advance that can't build.
        app.preview.content_w = 0;
        assert!(!app.preview.image_pending_for(app.preview.page_height()));
        assert!(!app.advance_pending_images());

        // Once drawn (width known), the visible block reports pending.
        app.preview.content_w = 40;
        assert!(app.preview.image_pending_for(app.preview.page_height()));
        finish_visible_images(&mut app);
        assert!(!app.preview.image_pending_for(app.preview.page_height()));

        fs::remove_dir_all(&dir).unwrap();
    }

    // -- rendering --

    fn test_terminal() -> Terminal<ratatui::backend::TestBackend> {
        Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap()
    }

    fn ansi_terminal(width: u16, height: u16) -> Terminal<ratatui::backend::CrosstermBackend<Vec<u8>>> {
        let backend = ratatui::backend::CrosstermBackend::new(Vec::new());
        // A fixed viewport avoids querying the real TTY for its size or cursor
        // position, so these ANSI-output tests also work in headless CI.
        // Fresh buffers already start blank; clear() would query the TTY again.
        Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, width, height)),
            },
        )
        .unwrap()
    }

    /// Render a frame and return all buffer cell symbols as a flat string
    fn render_snapshot(term: &mut Terminal<ratatui::backend::TestBackend>, app: &mut App) -> String {
        term.draw(|f| draw(f, app)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buf.area().height {
            for x in 0..buf.area().width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn no_stale_content_after_switching_files() {
        let dir = tmp();
        // File with many lines
        let long_content = (0..20).map(|i| format!("LONG_LINE_{i}")).collect::<Vec<_>>().join("\n");
        fs::write(dir.join("a_long.txt"), &long_content).unwrap();
        // File with one line
        fs::write(dir.join("b_short.txt"), "tiny").unwrap();

        let mut app = App::new(dir.clone());
        let mut term = test_terminal();

        // Frame 1: preview of long file
        let snap1 = render_snapshot(&mut term, &mut app);
        assert!(snap1.contains("LONG_LINE_0"));
        assert!(snap1.contains("LONG_LINE_10"));

        // Switch to short file
        app.apply(Action::Down);

        // Frame 2: preview of short file — no trace of long file
        let snap2 = render_snapshot(&mut term, &mut app);
        assert!(snap2.contains("tiny"), "short file content must be visible");
        assert!(!snap2.contains("LONG_LINE"), "stale content from long file leaked into frame 2");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_stale_content_after_entering_directory() {
        let dir = tmp();
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("inner.txt"), "").unwrap();
        fs::write(dir.join("z_file.txt"), "MARKER_TEXT_ABC").unwrap();

        let mut app = App::new(dir.clone());
        let mut term = test_terminal();

        // Navigate to file, render its preview
        app.apply(Action::Down); // z_file.txt (dirs first, then files)
        let snap1 = render_snapshot(&mut term, &mut app);
        assert!(snap1.contains("MARKER_TEXT_ABC"));

        // Go back to dir entry and enter it
        app.apply(Action::Up);
        app.apply(Action::Enter);

        // Render inside sub/ — old preview must be gone
        let snap2 = render_snapshot(&mut term, &mut app);
        assert!(!snap2.contains("MARKER_TEXT_ABC"), "stale preview leaked after entering directory");

        fs::remove_dir_all(&dir).unwrap();
    }

    /// The real artifact test: render two frames through ratatui's diff pipeline,
    /// then render the second frame from scratch into a fresh terminal.
    /// Compare cell-by-cell. Any difference means the diff left stale content.
    #[test]
    fn diff_matches_fresh_render() {
        let dir = tmp();
        let long = (0..20).map(|i| format!("LONG_LINE_{i}")).collect::<Vec<_>>().join("\n");
        fs::write(dir.join("a_long.txt"), &long).unwrap();
        fs::write(dir.join("b_short.txt"), "tiny").unwrap();

        // Path 1: render long file, then switch to short file (diff path)
        let mut app = App::new(dir.clone());
        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap(); // frame 1: long file
        app.apply(Action::Down);
        term.draw(|f| draw(f, &mut app)).unwrap(); // frame 2: short file via diff
        let diffed = term.backend().buffer().clone();

        // Path 2: render short file from scratch (no prior frame)
        let mut app2 = App::new(dir.clone());
        app2.apply(Action::Down); // select short file
        let mut fresh_term = test_terminal();
        fresh_term.draw(|f| draw(f, &mut app2)).unwrap();
        let fresh = fresh_term.backend().buffer().clone();

        // Every cell must match — if not, the diff left an artifact
        for y in 0..fresh.area().height {
            for x in 0..fresh.area().width {
                assert_eq!(
                    diffed[(x, y)].symbol(),
                    fresh[(x, y)].symbol(),
                    "artifact at ({x}, {y}): diff shows {:?}, fresh render shows {:?}",
                    diffed[(x, y)].symbol(),
                    fresh[(x, y)].symbol(),
                );
            }
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Perf lock-in for the tmux win: a forced full repaint (`swap_buffers`×2,
    /// what event.rs does when `force_full_redraw` is set) must emit far more
    /// bytes than an incremental frame that only moved the selection one row.
    /// If the two are close, ratatui's cell-diff is no longer in play (e.g. the
    /// unconditional `swap_buffers`×2 was reintroduced before every `draw`).
    #[test]
    fn incremental_draw_emits_fewer_bytes_than_full_repaint() {
        let dir = tmp();
        for i in 0..8 {
            fs::write(
                dir.join(format!("f{i}.txt")),
                format!("content of file {i}\nsecond line\n"),
            )
            .unwrap();
        }
        let mut app = App::new(dir.clone());
        let mut term = ansi_terminal(80, 24);
        term.draw(|f| draw(f, &mut app)).unwrap(); // frame 1 (prev buffer was blank)

        // Incremental frame after a one-row selection move.
        app.apply(Action::Down);
        let before = term.backend().writer().len();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let incremental = term.backend().writer().len() - before;

        // Forced full repaint of the SAME state re-emits the whole screen.
        let before_full = term.backend().writer().len();
        term.swap_buffers();
        term.swap_buffers();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let full = term.backend().writer().len() - before_full;

        assert!(
            full > incremental * 3,
            "forced full repaint emitted {full} bytes but the incremental \
             selection-move frame emitted {incremental}; the full repaint \
             should be far larger (did the cell-diff regress to full repaint?)",
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A one-row selection move should change only a small fraction of cells —
    /// the two list rows whose accent flips plus the preview of the newly
    /// selected small file. Header, footer, separator and the rest of the list
    /// are identical frame-to-frame, so ratatui's diff has little to emit.
    #[test]
    fn selection_move_changes_few_cells() {
        let dir = tmp();
        for i in 0..8 {
            fs::write(dir.join(format!("f{i}.txt")), format!("content {i}\n")).unwrap();
        }
        let mut app = App::new(dir.clone());
        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let prev = term.backend().buffer().clone();
        app.apply(Action::Down);
        term.draw(|f| draw(f, &mut app)).unwrap();
        let cur = term.backend().buffer().clone();

        let changed = (0..cur.area().height)
            .flat_map(|y| (0..cur.area().width).map(move |x| (x, y)))
            .filter(|&(x, y)| prev[(x, y)] != cur[(x, y)])
            .count();
        let total = (80 * 24) as usize;
        assert!(
            changed < total / 3,
            "a one-row selection move changed {changed} of {total} cells; \
             expected a small fraction",
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// End-to-end artifact test: uses CrosstermBackend writing to a buffer,
    /// feeds the ANSI output through a virtual terminal (vt100), and checks
    /// that no stale content from the previous frame remains on screen.
    #[test]
    fn no_artifacts_through_crossterm_backend() {
        let dir = tmp();
        let long = (0..20).map(|i| format!("LONG_LINE_{i}")).collect::<Vec<_>>().join("\n");
        fs::write(dir.join("a_long.txt"), &long).unwrap();
        fs::write(dir.join("b_short.txt"), "tiny").unwrap();

        let mut app = App::new(dir.clone());
        let mut term = ansi_terminal(80, 24);

        // Frame 1: long file preview
        term.draw(|f| draw(f, &mut app)).unwrap();

        // Switch to short file
        app.apply(Action::Down);

        // Frame 2: short file preview (through diff)
        term.draw(|f| draw(f, &mut app)).unwrap();

        // Feed all ANSI output through a virtual terminal
        let output = term.backend().writer();
        let mut vt = vt100::Parser::new(24, 80, 0);
        vt.process(output);

        let screen = vt.screen();
        for row in 0..24 {
            let line = screen.contents_between(row, 0, row, 80);
            assert!(
                !line.contains("LONG_LINE"),
                "artifact on row {row}: {line:?}"
            );
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Helper: render current app state through CrosstermBackend + vt100,
    /// return the screen as a vector of strings (one per row).
    fn vt_screenshot(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut term = ansi_terminal(width, height);
        term.draw(|f| draw(f, app)).unwrap();

        let output = term.backend().writer();
        let mut vt = vt100::Parser::new(height, width, 0);
        vt.process(output);

        let screen = vt.screen();
        (0..height)
            .map(|row| screen.contents_between(row, 0, row, width))
            .collect()
    }

    #[test]
    fn highlight_does_not_stick() {
        let dir = tmp();
        fs::write(dir.join("aaa.txt"), "a").unwrap();
        fs::write(dir.join("bbb.txt"), "b").unwrap();
        fs::write(dir.join("ccc.txt"), "c").unwrap();
        fs::write(dir.join("ddd.txt"), "d").unwrap();

        let mut app = App::new(dir.clone());
        let (w, h) = (60u16, 10u16);

        // Navigate down through all files, then back up
        let steps: &[(&str, Option<Action>)] = &[
            ("start at aaa", None),
            ("down to bbb", Some(Action::Down)),
            ("down to ccc", Some(Action::Down)),
            ("down to ddd", Some(Action::Down)),
            ("up to ccc", Some(Action::Up)),
            ("up to bbb", Some(Action::Up)),
            ("up to aaa", Some(Action::Up)),
        ];

        let mut term = ansi_terminal(w, h);

        for (i, (label, action)) in steps.iter().enumerate() {
            apply_opt(&mut app, action);
            term.draw(|f| draw(f, &mut app)).unwrap();

            let output = term.backend().writer();
            let mut vt = vt100::Parser::new(h, w, 0);
            vt.process(output);
            let screen = vt.screen();

            let selected = app.state.selected().unwrap();

            // Use the rendered list rect and offset in either pane arrangement.
            eprintln!("\n=== Step {i}: {label} (selected={selected}) ===");
            for row in app.list_rect.y..app.list_rect.bottom() {
                let entry_idx = app.state.offset() + (row - app.list_rect.y) as usize;
                let mut has_bg = false;
                for col in app.list_rect.x..app.list_rect.right() {
                    if let Some(cell) = screen.cell(row, col) {
                        if cell.bgcolor() != vt100::Color::Default {
                            has_bg = true;
                        }
                    }
                }
                let marker = if entry_idx == selected { ">>>" } else if has_bg { "BUG" } else { "   " };
                let line = screen.contents_between(row, app.list_rect.x, row, app.list_rect.right());
                eprintln!("  {marker} row {row}: |{line}| bg={has_bg}");

                if entry_idx != selected && has_bg {
                    panic!(
                        "step {i} ({label}): row {row} has background color but is NOT selected (selected={selected})"
                    );
                }
            }
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    // Regression: the idle event loop must stop fast-polling once the *visible*
    // window is highlighted. `highlighting_pending` stays true until EOF, so a
    // file taller than the pane used to pin the loop at a 1ms poll, redrawing the
    // whole screen ~1000×/s. `highlight_pending_for(target)` settles instead.
    #[test]
    fn highlight_pending_settles_after_visible_window() {
        let content: String = (0..400).map(|i| format!("let v{i} = {i};\n")).collect();
        let mut p = PreviewState::new();
        p.content = content;
        p.rebuild_line_spans();
        p.hl_state = init_hl_state("a.rs", p.content.lines().next());
        assert!(p.hl_state.is_some(), "precondition: rust file highlights");

        // Drive highlighting the way the event loop does: fill the visible window.
        let target = p.scroll + 40;
        let mut guard = 0;
        while p.highlights.len() < target {
            if !advance_hl(&p.content, &mut p.hl_state, &mut p.highlights) {
                break;
            }
            guard += 1;
            assert!(guard < 10_000, "highlighting made no progress");
        }

        assert!(p.highlights.len() >= target, "visible window fully highlighted");
        // Coarse flag still set (the file continues past the window)...
        assert!(p.hl_state.is_some(), "syntect state persists until EOF");
        // ...but no on-screen work remains, so the loop must drop to idle polling.
        assert!(
            !p.highlight_pending_for(target),
            "no visible highlight work left — must not keep spin-redrawing"
        );

        // Scrolling into un-highlighted rows re-arms the pass.
        p.scroll = 200;
        assert!(
            p.highlight_pending_for(p.scroll + 40),
            "scrolling past the highlighted region must resume highlighting"
        );
    }

    #[test]
    fn list_scroll_offset_keeps_selection_visible() {
        use crate::ui::helpers::list_scroll_offset;
        // Cursor near the top stays at offset 0 until it hits the bottom padding.
        assert_eq!(list_scroll_offset(0, 0, 100, 10, 3), 0);
        assert_eq!(list_scroll_offset(0, 6, 100, 10, 3), 0);
        assert_eq!(list_scroll_offset(0, 7, 100, 10, 3), 1);
        // Offset is stable while the cursor stays inside the padded band.
        assert_eq!(list_scroll_offset(45, 50, 100, 10, 3), 45);
        // Jumping to the ends clamps — no over-scroll past the last page.
        assert_eq!(list_scroll_offset(0, 99, 100, 10, 3), 90);
        assert_eq!(list_scroll_offset(89, 1, 100, 10, 3), 0);
        // A list shorter than the window never scrolls.
        assert_eq!(list_scroll_offset(5, 3, 4, 10, 3), 0);
        // Invariant: the selection is always within the rendered window.
        for prev in [0usize, 20, 50, 90] {
            for sel in 0..100 {
                let off = list_scroll_offset(prev, sel, 100, 10, 3);
                assert!(
                    off <= sel && sel < off + 10,
                    "sel {sel} (prev {prev}) not visible at offset {off}"
                );
                assert!(off <= 90, "offset {off} over-scrolls past the last page");
            }
        }
    }

    #[test]
    fn visual_inspection() {
        let dir = tmp();
        fs::create_dir(dir.join("src")).unwrap();
        fs::write(dir.join("src").join("main.rs"), "fn main() {\n    println!(\"hello\");\n}\n").unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        fs::write(dir.join("README.md"), "# Demo\nA test project.\n").unwrap();

        let mut app = App::new(dir.clone());

        // Frame 1: first entry selected (src/ directory)
        let screen = vt_screenshot(&mut app, 60, 15);
        eprintln!("\n=== Frame 1: src/ selected ===");
        for line in &screen {
            eprintln!("|{line}|");
        }

        // Frame 2: move to Cargo.toml
        app.apply(Action::Down);
        let screen = vt_screenshot(&mut app, 60, 15);
        eprintln!("\n=== Frame 2: Cargo.toml selected ===");
        for line in &screen {
            eprintln!("|{line}|");
        }

        // Frame 3: move to README.md
        app.apply(Action::Down);
        let screen = vt_screenshot(&mut app, 60, 15);
        eprintln!("\n=== Frame 3: README.md selected ===");
        for line in &screen {
            eprintln!("|{line}|");
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn interactive_session_no_artifacts() {
        let dir = tmp();
        fs::create_dir(dir.join("src")).unwrap();
        fs::write(dir.join("src").join("main.rs"), "fn main() {\n    println!(\"hello\");\n}\n").unwrap();
        fs::write(dir.join("src").join("lib.rs"), "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n").unwrap();
        fs::create_dir(dir.join("tests")).unwrap();
        fs::write(dir.join("tests").join("test.rs"), "#[test]\nfn it_works() { assert!(true); }\n").unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n").unwrap();
        fs::write(dir.join("README.md"), "# My Project\nThis is a demo.\n").unwrap();

        let mut app = App::new(dir.clone());
        let (w, h) = (70, 18);

        let steps: &[(&str, Option<Action>)] = &[
            ("start", None),
            ("down", Some(Action::Down)),
            ("down", Some(Action::Down)),
            ("down", Some(Action::Down)),
            ("down", Some(Action::Down)),
            ("up", Some(Action::Up)),
            ("up", Some(Action::Up)),
            ("up", Some(Action::Up)),
            ("up", Some(Action::Up)),
            ("enter dir", Some(Action::Enter)),
            ("down inside", Some(Action::Down)),
            ("back", Some(Action::Back)),
            ("down", Some(Action::Down)),
            ("down", Some(Action::Down)),
            ("down", Some(Action::Down)),
        ];

        // Collect the "expected" screen for each state rendered fresh
        let mut app_fresh = App::new(dir.clone());
        let mut fresh_screens: Vec<Vec<String>> = Vec::new();

        // Replay same actions on fresh app, each time rendering from scratch
        for (_, action) in steps {
            apply_opt(&mut app_fresh, action);
            fresh_screens.push(vt_screenshot(&mut app_fresh, w, h));
        }

        // Now do the real session: sequential frames with diff accumulation
        // Use a SINGLE terminal (stateful, diff-based)
        let mut term = ansi_terminal(w, h);

        for (i, (label, action)) in steps.iter().enumerate() {
            apply_opt(&mut app, action);
            term.draw(|f| draw(f, &mut app)).unwrap();

            // Read the screen through vt100
            let output = term.backend().writer();
            let mut vt = vt100::Parser::new(h, w, 0);
            vt.process(output);
            let screen: Vec<String> = (0..h)
                .map(|row| vt.screen().contents_between(row, 0, row, w))
                .collect();

            // Compare with fresh render
            let fresh = &fresh_screens[i];
            eprintln!("\n=== Step {i}: {label} ===");
            for line in &screen {
                eprintln!("  |{line}|");
            }

            for (row, (got, want)) in screen.iter().zip(fresh.iter()).enumerate() {
                assert_eq!(
                    got, want,
                    "step {i} ({label}), row {row} differs:\n  got:  |{got}|\n  want: |{want}|"
                );
            }
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn all_cells_covered_by_widgets() {
        let dir = tmp();
        fs::write(dir.join("test.txt"), "hello").unwrap();
        let mut app = App::new(dir.clone());
        let mut term = test_terminal();

        // Render two frames (double-buffer needs two frames to expose gaps)
        render_snapshot(&mut term, &mut app);
        render_snapshot(&mut term, &mut app);

        let buf = term.backend().buffer().clone();
        for y in 0..buf.area().height {
            for x in 0..buf.area().width {
                let cell = &buf[(x, y)];
                // Every cell must have been written to — symbol should not be
                // the raw default uninitialized state. A space " " is fine
                // (it means a widget explicitly or implicitly filled it).
                // An empty string "" means no widget touched this cell.
                assert!(
                    !cell.symbol().is_empty(),
                    "cell ({x}, {y}) has empty symbol — no widget covers it"
                );
            }
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn staged_tree_structure() {
        // Test that staged_dir_children builds proper tree from flat paths
        let files = vec![
            ("src/main.rs".to_owned(), GitFileStatus::Modified, Some((2, 1))),
            ("src/components/foo.rs".to_owned(), GitFileStatus::Added, None),
            ("README.md".to_owned(), GitFileStatus::Modified, Some((1, 0))),
        ];

        let tree = build_staged_tree(&files);

        // Should have: src/ (dir, expanded), main.rs, components/ (dir, expanded), foo.rs, README.md
        // Sorted: dirs first, then files, case-insensitive
        // Top level: src/ (expanded), README.md
        // Under src/: components/ (expanded), main.rs
        // Under src/components/: foo.rs

        assert!(tree.len() >= 5, "tree has {} entries, expected >= 5", tree.len());

        // Top-level dir first
        assert_eq!(tree[0].name, "src");
        assert!(tree[0].is_dir);
        assert!(tree[0].expanded);
        assert_eq!(tree[0].depth, 0);

        // Under src/: components dir first, then main.rs
        assert_eq!(tree[1].name, "components");
        assert!(tree[1].is_dir);
        assert!(tree[1].expanded);
        assert_eq!(tree[1].depth, 1);

        // Under components/: foo.rs
        assert_eq!(tree[2].name, "foo.rs");
        assert!(!tree[2].is_dir);
        assert_eq!(tree[2].depth, 2);
        assert_eq!(tree[2].git_status, GitFileStatus::Added);

        // Back to src/: main.rs
        assert_eq!(tree[3].name, "main.rs");
        assert!(!tree[3].is_dir);
        assert_eq!(tree[3].depth, 1);
        assert_eq!(tree[3].git_status, GitFileStatus::Modified);
        assert_eq!(tree[3].diff_stat, Some((2, 1)));

        // Top-level file
        assert_eq!(tree[4].name, "README.md");
        assert!(!tree[4].is_dir);
        assert_eq!(tree[4].depth, 0);
    }

    #[test]
    fn staged_visual_len_with_entries() {
        let files = vec![
            ("a.rs".to_owned(), GitFileStatus::Modified, None),
            ("b.rs".to_owned(), GitFileStatus::Added, None),
        ];
        let tree = build_staged_tree(&files);
        assert_eq!(tree.len(), 2);
        // staged_visual_len = 1 (header) + 2 (entries) = 3
    }

    #[test]
    fn python_docstring_not_all_grey() {
        let content = "#!/usr/bin/env python3\n\"\"\"\nDocstring body.\n\"\"\"\n\nimport os\n";
        let mut state = init_hl_state("test.py", content.lines().next());
        assert!(state.is_some(), "Python syntax should be detected");
        let mut output = Vec::new();
        while advance_hl(content, &mut state, &mut output) {}
        // Lines: 0=shebang, 1=""", 2=Docstring body., 3=""", 4=(empty), 5=import os
        assert!(output.len() >= 6, "Expected 6+ highlighted lines, got {}", output.len());
        let shebang_fg = output[0][0].1;  // comment color (grey)
        let import_line = &output[5];
        assert!(!import_line.is_empty(), "import line should have spans");
        let import_fg = import_line[0].1;  // should be keyword color, NOT grey
        assert_ne!(
            shebang_fg, import_fg,
            "\"import\" should not be the same color as the shebang comment"
        );
    }

    /// Highlight `content` end-to-end under `filename`, returning the per-line
    /// (text, style) spans — the same pipeline the preview uses.
    fn highlight_as(filename: &str, content: &str) -> Vec<Vec<(String, ratatui::style::Style)>> {
        let mut state = init_hl_state(filename, content.lines().next());
        let mut out = Vec::new();
        while advance_hl(content, &mut state, &mut out) {}
        out
    }

    #[test]
    fn js_variant_extensions_highlight_like_js() {
        // .mjs/.cjs/.jsx etc. aren't registered by the bundled JavaScript
        // grammar (only js/htc); ext_alias must route them to JavaScript so
        // they highlight identically to a .js file — not fall back to plain.
        let src = "import fs from 'node:fs';\nconst answer = 42;\nexport default answer;\n";
        let baseline = highlight_as("mod.js", src);
        assert!(!baseline.is_empty());
        // A keyword must actually be colored (proves the grammar ran, not plain text).
        assert!(
            baseline.iter().flatten().any(|(_, st)| st.fg != Some(C_FG)),
            "baseline .js should be syntax-highlighted"
        );
        for name in ["mod.mjs", "mod.cjs", "app.jsx", "legacy.es6", "MOD.MJS"] {
            assert_eq!(
                highlight_as(name, src),
                baseline,
                "{name} should highlight identically to .js"
            );
        }
    }

    #[test]
    fn json_and_other_variant_aliases_resolve() {
        // JSON supersets route to the JSON grammar...
        let json = "{\n  \"a\": 1\n}\n";
        let base = highlight_as("a.json", json);
        for name in ["a.jsonc", "a.json5", "a.ndjson"] {
            assert_eq!(highlight_as(name, json), base, "{name} should map to JSON");
        }
        // ...and the remaining aliases at least enable highlighting (Some state).
        assert!(init_hl_state("k.cu", None).is_some(), ".cu (CUDA) → C++");
        assert!(init_hl_state("s.postcss", None).is_some(), ".postcss → CSS");
        assert!(init_hl_state("d.mdx", None).is_some(), ".mdx → Markdown");
        assert!(init_hl_state("p.latex", None).is_some(), ".latex → LaTeX");
    }

    #[test]
    fn unknown_extension_stays_plain() {
        // Extensions with no honest target must NOT be aliased — plain text
        // (None) is more truthful than mis-highlighting (e.g. .ps1, .prisma).
        assert!(init_hl_state("a.zzzznope", None).is_none());
        assert!(init_hl_state("script.ps1", None).is_none());
        assert!(init_hl_state("schema.prisma", None).is_none());
    }

    // ── M0: TDD guardrails for untested paths ────────────────────

    /// Initialize a git repository at `dir` with user config and an initial empty commit.
    fn git_init(dir: &std::path::Path) {
        let run = |args: &[&str]| -> bool {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map_or(false, |s| s.success())
        };
        assert!(run(&["init", "-q"]), "git init failed");
        // Force branch name to "main" regardless of git default (cross-version safe).
        assert!(run(&["symbolic-ref", "HEAD", "refs/heads/main"]),
            "git symbolic-ref HEAD failed");
        assert!(run(&["config", "user.email", "t@t.t"]), "git config email failed");
        assert!(run(&["config", "user.name", "t"]), "git config name failed");
        assert!(run(&["commit", "--allow-empty", "-m", "init", "-q"]),
            "initial commit failed");
    }

    /// Write `content` to `rel` inside `dir` and commit it.
    fn git_commit_file(dir: &std::path::Path, rel: &str, content: &str) {
        let abs = dir.join(rel);
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&abs, content).unwrap();
        let run = |args: &[&str]| -> bool {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map_or(false, |s| s.success())
        };
        assert!(run(&["add", rel]), "git add failed");
        assert!(run(&["commit", "-m", "c", "-q"]), "git commit failed");
    }

    /// Run `git <args>` in `dir`, panic on failure.
    fn git_run(dir: &std::path::Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_or(false, |s| s.success());
        assert!(ok, "git {args:?} failed");
    }

    /// Unified-list index of an unstaged entry by rel_path.
    fn unstaged_idx(app: &App, rel: &str) -> usize {
        let sv = app.staged_visual_len();
        sv + app.entries.iter().position(|e| e.rel_path == rel)
            .unwrap_or_else(|| panic!("{rel} not in unstaged entries"))
    }

    #[test]
    fn stage_file_moves_entry_to_staged_section() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "original\nsecond\n");
        fs::write(dir.join("a.rs"), "modified\nsecond\n").unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "a.rs");
        app.state.select(Some(idx));

        app.apply(Action::StageFile);

        assert!(app.staged_files.iter().any(|(p, _, _)| p == "a.rs"),
            "a.rs should be in staged_files after StageFile");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_operations_treat_wildcard_names_literally() {
        let dir = tmp();
        git_init(&dir);
        for name in ["a*.rs", "abc.rs"] {
            fs::write(dir.join(name), "original\n").unwrap();
        }
        git_run(&dir, &["add", "."]);
        git_run(&dir, &["commit", "-qm", "files"]);
        for name in ["a*.rs", "abc.rs"] {
            fs::write(dir.join(name), "modified\n").unwrap();
        }
        let mut app = App::new(dir.clone());
        app.load_git_status();
        app.state.select(Some(unstaged_idx(&app, "a*.rs")));
        app.apply(Action::StageFile);
        assert_eq!(app.staged_files.len(), 1, "only the selected file should be staged");
        assert_eq!(app.staged_files[0].0, "a*.rs");

        git::ops::discard_file(&mut app, Path::new("a*.rs"), true);
        assert_eq!(fs::read(dir.join("a*.rs")).unwrap(), b"original\n");
        assert_eq!(fs::read(dir.join("abc.rs")).unwrap(), b"modified\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changing_directory_drops_previous_staged_paths_immediately() {
        let dir = tmp();
        git_init(&dir);
        fs::write(dir.join("staged.rs"), "staged\n").unwrap();
        git_run(&dir, &["add", "staged.rs"]);
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/child.rs"), "child\n").unwrap();
        let mut app = App::new(dir.clone());
        app.load_git_status();
        assert!(!app.staged_entries.is_empty());
        app.state.select(Some(unstaged_idx(&app, "sub")));

        app.apply(Action::Enter);

        assert_eq!(app.cwd, dir.join("sub"));
        assert!(app.staged_entries.is_empty());
        assert!(app.staged_files.is_empty());
        assert_eq!(app.selected_entry().unwrap().rel_path, "child.rs");
        assert_eq!(app.git.repo_root.as_ref(), Some(&dir));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn async_git_status_matches_sync() {
        // The offloaded scan + apply must produce exactly the same badges,
        // staged section, and diff stats as the synchronous path.
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "original\nsecond\n");
        git_commit_file(&dir, "keep.rs", "kept\n");
        fs::write(dir.join("a.rs"), "modified\nsecond\n").unwrap(); // unstaged modify
        fs::write(dir.join("new.rs"), "brand new\n").unwrap(); // untracked

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline
        let sync_badges: Vec<(String, GitFileStatus)> = app
            .entries
            .iter()
            .map(|e| (e.rel_path.clone(), e.git_status))
            .collect();
        let sync_stats: Vec<Option<(u32, u32)>> =
            app.entries.iter().map(|e| e.diff_stat).collect();
        let sync_staged = app.staged_files.clone();

        // Drive the async path end to end.
        app.request_git_status();
        assert!(app.git_status_spawn, "request must arm the spawn flag");
        app.spawn_git_status();
        assert!(app.git_status_loading && !app.git_status_spawn);

        let mut finished = false;
        for _ in 0..3000 {
            if app.try_finish_git_status() {
                finished = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(finished, "background scan never completed");
        assert!(!app.git_status_loading, "loading must clear on completion");

        let async_badges: Vec<(String, GitFileStatus)> = app
            .entries
            .iter()
            .map(|e| (e.rel_path.clone(), e.git_status))
            .collect();
        let async_stats: Vec<Option<(u32, u32)>> =
            app.entries.iter().map(|e| e.diff_stat).collect();
        assert_eq!(async_badges, sync_badges, "async badges must match the sync scan");
        assert_eq!(async_stats, sync_stats, "async diff stats must match");
        assert_eq!(app.staged_files, sync_staged, "async staged section must match");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn persistent_status_worker_handles_multiple_app_scans() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\n");
        let mut app = App::new(dir.clone());

        app.spawn_git_status();
        for _ in 0..3000 {
            if app.try_finish_git_status() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!app.git_status_loading, "first worker scan must finish");
        assert!(app.status_worker_tx.is_some(), "worker must remain installed");
        assert!(
            app.git_status_rx.is_none() && app.status_worker_rx.is_some(),
            "persistent reply receiver must survive the existing drain reset"
        );

        fs::write(dir.join("a.rs"), "two\n").unwrap();
        app.request_git_status();
        app.spawn_git_status();
        for _ in 0..3000 {
            if app.try_finish_git_status() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!app.git_status_loading, "second worker scan must finish");
        let entry = app.entries.iter().find(|e| e.rel_path == "a.rs").unwrap();
        assert_eq!(entry.git_status, GitFileStatus::Modified);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn async_scan_refreshes_git_mode_working_nodes() {
        // While the commit browser is open, the background status scan carries
        // the staged/unstaged pseudo-node file lists (include_working) so the
        // UI thread never re-walks the index/workdir on watch/focus refreshes.
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\n");
        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        app.enter_git_mode();
        assert!(app.git_mode.unstaged.is_none(), "clean tree: no unstaged node");

        fs::write(dir.join("a.rs"), "two\n").unwrap();
        app.request_git_status();
        app.spawn_git_status();
        let mut finished = false;
        for _ in 0..3000 {
            if app.try_finish_git_status() {
                finished = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(finished, "background scan never completed");

        let unstaged = app
            .git_mode
            .unstaged
            .as_ref()
            .expect("async scan must refresh the unstaged working node");
        assert_eq!(unstaged.files.len(), 1);
        assert_eq!(unstaged.files[0].rel_path, "a.rs");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_status_request_coalesces_while_loading() {
        let dir = tmp();
        git_init(&dir);
        let mut app = App::new(dir.clone());

        // An idle request arms the spawn flag.
        app.git_status_loading = false;
        app.git_status_spawn = false;
        app.git_status_rescan = false;
        app.request_git_status();
        assert!(app.git_status_spawn && !app.git_status_rescan);

        // A request that arrives while a scan is in flight defers via `rescan`
        // instead of spawning a second worker.
        app.git_status_spawn = false;
        app.git_status_loading = true;
        app.request_git_status();
        assert!(
            app.git_status_rescan && !app.git_status_spawn,
            "a mid-scan request must defer via rescan, not spawn",
        );

        // When the in-flight scan lands, rearm turns the pending rescan into a
        // single fresh spawn.
        app.rearm_git_status();
        assert!(
            app.git_status_spawn && !app.git_status_rescan,
            "rearm must convert a pending rescan into one spawn",
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unstage_file_moves_back_to_files() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "original\n");
        fs::write(dir.join("a.rs"), "modified\n").unwrap();
        git_run(&dir, &["add", "a.rs"]);

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        assert!(app.staged_files.iter().any(|(p, _, _)| p == "a.rs"),
            "precondition: a.rs staged");

        app.state.select(Some(1));
        assert!(app.in_staged_section(), "selection must be in staged section");

        app.apply(Action::UnstageFile);

        assert!(app.staged_files.iter().all(|(p, _, _)| p != "a.rs"),
            "a.rs should be unstaged");
        assert!(
            app.entries.iter().any(|e| e.rel_path == "a.rs"
                && e.git_status == GitFileStatus::Modified),
            "a.rs should return to entries as Modified"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_diff_hunk_keys_stay_at_the_end_after_scrolling() {
        let dir = tmp();
        git_init(&dir);
        let original: String = (0..40).map(|i| format!("line {i}\n")).collect();
        git_commit_file(&dir, "a.rs", &original);
        let modified = original.replace("line 5\n", "first\n").replace("line 25\n", "second\n");
        fs::write(dir.join("a.rs"), modified).unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status();
        app.state.select(Some(unstaged_idx(&app, "a.rs")));
        app.update_preview_auto();
        let [first, second] = app.preview.diff.hunk_starts[..] else {
            panic!("expected two hunks");
        };

        let next = crossterm::event::KeyEvent::new(KeyCode::Char('n'), NONE);
        let previous = crossterm::event::KeyEvent::new(KeyCode::Char('n'), SHIFT);
        input::process_key(&mut app, next);
        assert_eq!(app.preview.scroll, first - 1);
        input::process_key(&mut app, next);
        assert_eq!(app.preview.scroll, second - 1);

        app.apply(Action::ScrollPageDown);
        let end = app.preview.scroll;
        assert!(end > second);
        input::process_key(&mut app, next);
        assert_eq!(app.preview.scroll, end);
        input::process_key(&mut app, previous);
        assert_eq!(app.preview.scroll, second - 1);
        input::process_key(&mut app, previous);
        assert_eq!(app.preview.scroll, first - 1);
        input::process_key(&mut app, previous);
        assert_eq!(app.preview.scroll, first - 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stage_hunk_reduces_diff() {
        let dir = tmp();
        git_init(&dir);
        let orig: String = (0..50).map(|i| format!("line {i}\n")).collect();
        git_commit_file(&dir, "a.rs", &orig);
        let modified: String = (0..50).map(|i| match i {
            5 => "line 5 CHANGED\n".to_string(),
            40 => "line 40 CHANGED\n".to_string(),
            _ => format!("line {i}\n"),
        }).collect();
        fs::write(dir.join("a.rs"), &modified).unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "a.rs");
        app.state.select(Some(idx));
        app.update_preview_auto();
        assert_eq!(app.preview.diff.hunks.len(), 2, "two hunks expected initially");

        app.apply(Action::StageHunk(0));

        assert_eq!(app.preview.diff.hunks.len(), 1,
            "after staging hunk 0, one unstaged hunk should remain");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn working_diffs_read_symlink_targets_instead_of_target_contents() {
        let dir = tmp();
        git_init(&dir);
        fs::write(dir.join("old-target"), "unrelated old content\n").unwrap();
        fs::write(dir.join("new-target"), "unrelated new content\n").unwrap();
        std::os::unix::fs::symlink("old-target", dir.join("link")).unwrap();
        git_run(&dir, &["add", "."]);
        git_run(&dir, &["commit", "-qm", "link"]);
        fs::remove_file(dir.join("link")).unwrap();
        std::os::unix::fs::symlink("new-target", dir.join("link")).unwrap();
        let mut app = App::new(dir.clone());
        app.load_git_status();
        app.state.select(Some(unstaged_idx(&app, "link")));
        app.update_preview_auto();
        assert_eq!(&*app.preview.diff.segs[0].content_new, "new-target");
        let link = app.selected_entry().unwrap().clone();
        let result = app.git_mode_load_working_file_diff(false, &link).unwrap();
        assert_eq!(&*result.segments[0].content_new, "new-target");
        assert!(git::ops::apply_patch(&app, 0, &["--cached"]));
        let repo = git2::Repository::open(&dir).unwrap();
        let ie = repo.index().unwrap().get_path(Path::new("link"), 0).unwrap();
        assert_eq!(repo.find_blob(ie.id).unwrap().content(), b"new-target");
        assert!(git::ops::apply_patch(&app, 0, &["--reverse"]));
        assert_eq!(fs::read_link(dir.join("link")).unwrap(), Path::new("old-target"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn staging_new_file_hunks_preserves_executable_and_symlink_modes() {
        use std::os::unix::fs::PermissionsExt;
        for mode in [0o100755, 0o120000] {
            let dir = tmp();
            git_init(&dir);
            if mode == 0o120000 {
                std::os::unix::fs::symlink("missing-target", dir.join("new-file")).unwrap();
            } else {
                fs::write(dir.join("new-file"), "#!/bin/sh\necho hello\n").unwrap();
                fs::set_permissions(dir.join("new-file"), fs::Permissions::from_mode(0o755)).unwrap();
            }
            let mut app = App::new(dir.clone());
            app.load_git_status();
            app.state.select(Some(unstaged_idx(&app, "new-file")));
            app.update_preview_auto();
            assert!(git::ops::apply_patch(&app, 0, &["--cached"]));
            let repo = git2::Repository::open(&dir).unwrap();
            let ie = repo.index().unwrap().get_path(Path::new("new-file"), 0).unwrap();
            assert_eq!(ie.mode, mode);
            fs::remove_file(dir.join("new-file")).unwrap();
            app.load_git_status();
            app.state.select(Some(unstaged_idx(&app, "new-file")));
            app.update_preview_auto();
            assert!(git::ops::apply_patch(&app, 0, &["--reverse"]));
            let metadata = fs::symlink_metadata(dir.join("new-file")).unwrap();
            if mode == 0o120000 {
                assert!(metadata.is_symlink());
            } else {
                assert_ne!(metadata.permissions().mode() & 0o111, 0);
            }
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn staging_a_new_hunk_uses_gits_owner_execute_bit_rule() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tmp();
        git_init(&dir);
        git_run(&dir, &["config", "core.filemode", "true"]);
        let file = dir.join("new-file");
        fs::write(&file, "line\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o654)).unwrap();
        let mut app = App::new(dir.clone());
        app.load_git_status();
        app.state.select(Some(unstaged_idx(&app, "new-file")));
        app.update_preview_auto();

        assert!(git::ops::apply_patch(&app, 0, &["--cached"]));
        let repo = git2::Repository::open(&dir).unwrap();
        let index = repo.index().unwrap();
        assert_eq!(index.get_path(Path::new("new-file"), 0).unwrap().mode, 0o100644);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hunk_patches_quote_unusual_file_names() {
        for name in ["tab\tname.rs", "line\nname.rs", "quote\"name.rs", "back\\slash.rs", "имя.rs"] {
            let dir = tmp();
            git_init(&dir);
            git_commit_file(&dir, name, "old\n");
            fs::write(dir.join(name), "new\n").unwrap();
            let mut app = App::new(dir.clone());
            app.load_git_status();
            app.state.select(Some(unstaged_idx(&app, name)));
            app.update_preview_auto();
            assert!(git::ops::apply_patch(&app, 0, &["--cached"]), "{name:?}");
            let repo = git2::Repository::open(&dir).unwrap();
            let ie = repo.index().unwrap().get_path(Path::new(name), 0).unwrap();
            assert_eq!(repo.find_blob(ie.id).unwrap().content(), b"new\n");
            assert!(git::ops::apply_patch(&app, 0, &["--reverse"]));
            assert_eq!(fs::read(dir.join(name)).unwrap(), b"old\n");
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn whitespace_only_diff_has_no_hunks() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "fn main() {\n    call();\n}\n");
        let formatted = "fn main (){ \n\tcall ();\t\n} \n";
        fs::write(dir.join("a.rs"), formatted).unwrap();
        let mut app = App::new(dir.clone());
        app.load_git_status();
        app.state.select(Some(unstaged_idx(&app, "a.rs")));
        app.update_preview_auto();
        assert!(app.preview.diff.hunks.is_empty());
        assert!(app.preview.diff.hunk_starts.is_empty());
        assert_eq!(app.preview.diff.view.len(), 3);
        assert!(app.preview.diff.view.iter().all(|l| l.kind == git::DiffLineKind::Unchanged));
        assert_eq!(app.preview.diff.view[1].spans[0].text(), "\tcall ();\t");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn whitespace_context_survives_hunk_actions() {
        for staged in [false, true] {
            for discard in [false, true] {
                let dir = tmp();
                git_init(&dir);
                let original = "before();\nold();\nafter();\n";
                let modified = "  before (); \nnew();\n\tafter ();\n";
                let formatting_only = "  before (); \nold();\n\tafter ();\n";
                git_commit_file(&dir, "a.rs", original);
                fs::write(dir.join("a.rs"), modified).unwrap();
                if staged { git_run(&dir, &["add", "a.rs"]); }
                let mut app = App::new(dir.clone());
                app.load_git_status();
                app.state.select(Some(if staged { 1 } else { unstaged_idx(&app, "a.rs") }));
                app.update_preview_auto();
                assert_eq!(app.preview.diff.hunks.len(), 1);
                app.apply(if discard { Action::DiscardHunk(0) }
                    else if staged { Action::UnstageHunk(0) } else { Action::StageHunk(0) });
                assert!(app.dialog.error.is_none(), "{:?}", app.dialog.error);
                let repo = git2::Repository::open(&dir).unwrap();
                let ie = repo.index().unwrap().get_path(Path::new("a.rs"), 0).unwrap();
                let expected_index = if staged { formatting_only }
                    else if discard { original } else { "before();\nnew();\nafter();\n" };
                assert_eq!(repo.find_blob(ie.id).unwrap().content(), expected_index.as_bytes());
                assert_eq!(fs::read(dir.join("a.rs")).unwrap(),
                    if discard { formatting_only } else { modified }.as_bytes());
                fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[test]
    fn hunk_actions_preserve_original_line_endings() {
        for (old, new) in [
            ("old", "new"),
            ("old\n", "new"),
            ("old", "new\n"),
            ("first\r\nold\r\nlast\r\n", "first\r\nnew\r\nlast\r\n"),
        ] {
            let dir = tmp();
            git_init(&dir);
            git_commit_file(&dir, "a.rs", old);
            fs::write(dir.join("a.rs"), new).unwrap();
            let mut app = App::new(dir.clone());
            app.load_git_status();
            app.state.select(Some(unstaged_idx(&app, "a.rs")));
            app.update_preview_auto();
            assert_eq!(app.preview.diff.hunks.len(), 1);
            assert!(git::ops::apply_patch(&app, 0, &["--cached"]), "{old:?} -> {new:?}");
            let repo = git2::Repository::open(&dir).unwrap();
            let ie = repo.index().unwrap().get_path(Path::new("a.rs"), 0).unwrap();
            assert_eq!(repo.find_blob(ie.id).unwrap().content(), new.as_bytes());
            assert!(git::ops::apply_patch(&app, 0, &["--reverse"]));
            assert_eq!(fs::read(dir.join("a.rs")).unwrap(), old.as_bytes());
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn hunk_actions_distinguish_empty_files_from_absent_files() {
        for old in [None, Some(""), Some("old\n")] {
            for new in [None, Some(""), Some("new\n")] {
                if old.unwrap_or("") == new.unwrap_or("") { continue; }
                let dir = tmp();
                git_init(&dir);
                if let Some(content) = old { git_commit_file(&dir, "a.rs", content); }
                if let Some(content) = new {
                    fs::write(dir.join("a.rs"), content).unwrap();
                } else {
                    fs::remove_file(dir.join("a.rs")).unwrap();
                }
                let mut app = App::new(dir.clone());
                app.load_git_status();
                app.state.select(Some(unstaged_idx(&app, "a.rs")));
                app.update_preview_auto();
                assert!(git::ops::apply_patch(&app, 0, &["--cached"]), "{old:?} -> {new:?}");
                let repo = git2::Repository::open(&dir).unwrap();
                let ie = repo.index().unwrap().get_path(Path::new("a.rs"), 0);
                assert_eq!(ie.is_some(), new.is_some(), "{old:?} -> {new:?}");
                if let Some(ie) = ie {
                    assert_eq!(repo.find_blob(ie.id).unwrap().content(), new.unwrap().as_bytes());
                }
                assert!(git::ops::apply_patch(&app, 0, &["--cached", "--reverse"]));
                let mut index = repo.index().unwrap();
                index.read(true).unwrap();
                let ie = index.get_path(Path::new("a.rs"), 0);
                assert_eq!(ie.is_some(), old.is_some(), "reverse {old:?} -> {new:?}");
                fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[test]
    fn discard_hunk_unstaged_reverts_workdir() {
        let dir = tmp();
        git_init(&dir);
        let orig = "hello\nworld\n";
        git_commit_file(&dir, "a.rs", orig);
        fs::write(dir.join("a.rs"), "hello\nCHANGED\n").unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "a.rs");
        app.state.select(Some(idx));
        app.update_preview_auto();
        assert!(!app.preview.diff.hunks.is_empty(), "precondition: hunks exist");

        app.apply(Action::DiscardHunk(0));

        let content = fs::read_to_string(dir.join("a.rs")).unwrap();
        assert_eq!(content, orig, "workdir content must revert to committed");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn discard_hunk_staged_removes_from_index_and_workdir() {
        let dir = tmp();
        git_init(&dir);
        let orig = "a\nb\nc\n";
        git_commit_file(&dir, "f.rs", orig);
        fs::write(dir.join("f.rs"), "a\nX\nc\n").unwrap();
        git_run(&dir, &["add", "f.rs"]);

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        assert!(app.staged_files.iter().any(|(p, _, _)| p == "f.rs"));

        app.state.select(Some(1));
        assert!(app.in_staged_section());
        app.update_preview_auto();
        assert!(!app.preview.diff.hunks.is_empty(), "precondition: staged diff has hunks");

        app.apply(Action::DiscardHunk(0));

        assert!(app.staged_files.iter().all(|(p, _, _)| p != "f.rs"),
            "staged entry for f.rs removed after discard");
        let content = fs::read_to_string(dir.join("f.rs")).unwrap();
        assert_eq!(content, orig, "workdir reverted to original");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hunk_discard_requires_confirmation_for_the_same_patch() {
        let dir = tmp();
        let file = dir.join("a.rs");
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "original\n");
        fs::write(&file, "edited\n").unwrap();
        let mut app = App::new(dir.clone());
        app.load_git_status();
        app.state.select(Some(unstaged_idx(&app, "a.rs")));
        app.update_preview_auto();
        let key = |code| crossterm::event::KeyEvent::new(code, NONE);

        input::process_key(&mut app, key(KeyCode::Char('x')));
        assert!(app.dialog.confirm_discard_hunk.is_some());
        assert_eq!(fs::read_to_string(&file).unwrap(), "edited\n");
        input::process_key(&mut app, key(KeyCode::Esc));
        assert!(app.dialog.confirm_discard_hunk.is_none());
        assert_eq!(fs::read_to_string(&file).unwrap(), "edited\n");

        input::process_key(&mut app, key(KeyCode::Char('x')));
        fs::write(&file, "new edit\n").unwrap();
        input::process_key(&mut app, key(KeyCode::Char('y')));
        assert!(app.dialog.error.is_some());
        assert_eq!(fs::read_to_string(&file).unwrap(), "new edit\n");
        input::process_key(&mut app, key(KeyCode::Enter));

        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let button = app.hunk_button_rects[0].discard_rect;
        input::process_mouse(&mut app, mouse_at(MouseEventKind::Down(MouseButton::Left), button.x, button.y));
        input::process_mouse(&mut app, mouse_at(MouseEventKind::Up(MouseButton::Left), button.x, button.y));
        assert!(app.dialog.confirm_discard_hunk.is_some());
        assert_eq!(fs::read_to_string(&file).unwrap(), "new edit\n");
        input::process_key(&mut app, key(KeyCode::Char('y')));
        assert_eq!(fs::read_to_string(&file).unwrap(), "original\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn discard_staged_hunk_refuses_overlapping_workdir_edit() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "f.rs", "original\n");
        fs::write(dir.join("f.rs"), "staged\n").unwrap();
        git_run(&dir, &["add", "f.rs"]);
        fs::write(dir.join("f.rs"), "unstaged edit\n").unwrap();
        let mut app = App::new(dir.clone());
        app.load_git_status();
        app.state.select(Some(1));
        app.update_preview_auto();

        app.apply(Action::DiscardHunk(0));

        assert!(app.dialog.error.is_some(), "failed workdir apply must be reported");
        let repo = git2::Repository::open(&dir).unwrap();
        let ie = repo.index().unwrap().get_path(Path::new("f.rs"), 0).unwrap();
        assert_eq!(repo.find_blob(ie.id).unwrap().content(), b"staged\n");
        assert_eq!(fs::read(dir.join("f.rs")).unwrap(), b"unstaged edit\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn full_diff_loads_for_modified_file() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "x\ny\nz\n");
        fs::write(dir.join("a.rs"), "x\nY\nz\n").unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "a.rs");
        app.state.select(Some(idx));
        app.update_preview_auto();

        assert!(app.preview.diff_mode, "Modified file enters diff mode after selection");
        assert!(!app.preview.diff.view.is_empty(), "diff view populated");
        assert!(app.preview.diff.hunks.len() >= 1, "at least one hunk");
        assert!(app.preview.diff.max_new_lineno > 0, "max_new_lineno set");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn diff_mode_snapshot_stable() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "alpha\nbravo\ncharlie\n");
        fs::write(dir.join("a.rs"), "alpha\nBRAVO\ncharlie\n").unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "a.rs");
        app.state.select(Some(idx));
        app.update_preview_auto();
        let screen = vt_screenshot(&mut app, 80, 24);
        let joined = screen.join("\n");

        assert!(joined.contains("Hunk 1"),
            "diff UI must render 'Hunk 1' header:\n{joined}");
        assert!(joined.contains(" Stage "),
            "diff UI must render ' Stage ' button:\n{joined}");
        assert!(joined.contains(" Discard "),
            "diff UI must render ' Discard ' button:\n{joined}");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn staged_section_header_rendered() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "a\n");
        fs::write(dir.join("a.rs"), "A\n").unwrap();
        git_run(&dir, &["add", "a.rs"]);

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let screen = vt_screenshot(&mut app, 80, 24);
        let joined = screen.join("\n");

        assert!(joined.contains(" Staged (1) "),
            "staged section header must contain ' Staged (1) ':\n{joined}");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sync_button_pressed_state_inverts_colors() {
        let dir = tmp();
        fs::write(dir.join("f"), "").unwrap();
        let mut app = App::new(dir.clone());
        app.git.branch = Some("main".into());
        app.git.ahead_behind = Some((1, 0));
        app.sel.pressed_button = Some(PressedButton::Sync);

        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();

        assert!(app.sync.rect.width > 0,
            "sync_rect must be populated when remote exists and counts non-zero");
        let buf = term.backend().buffer();
        let mut inverted_count = 0;
        for x in app.sync.rect.x..app.sync.rect.x + app.sync.rect.width {
            for y in app.sync.rect.y..app.sync.rect.y + app.sync.rect.height {
                if buf[(x, y)].fg == C_BTN_SYNC_BG {
                    inverted_count += 1;
                }
            }
        }
        assert!(inverted_count > 0,
            "pressed sync button must render with inverted fg (C_BTN_SYNC_BG)");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn confirm_discard_dialog_rendered_last() {
        let dir = tmp();
        fs::write(dir.join("some.rs"), "hello world content here").unwrap();
        let mut app = App::new(dir.clone());
        app.dialog.confirm_discard = Some(("some.rs".into(), false));

        let mut term = test_terminal();
        let snap = render_snapshot(&mut term, &mut app);

        assert!(snap.contains("Discard all changes to some.rs?"),
            "discard dialog title must overlay preview:\n{snap}");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refresh_diff_if_changed_preserves_scroll() {
        let dir = tmp();
        git_init(&dir);
        let orig: String = (0..60).map(|i| format!("line {i}\n")).collect();
        git_commit_file(&dir, "a.rs", &orig);
        let modified: String = (0..60).map(|i| {
            if i == 10 { "line 10 CHANGED\n".to_string() } else { format!("line {i}\n") }
        }).collect();
        fs::write(dir.join("a.rs"), &modified).unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "a.rs");
        app.state.select(Some(idx));
        app.update_preview_auto();
        assert!(app.preview.diff_mode, "precondition: diff_mode on for Modified file");
        app.preview.scroll = 5;

        // Force a fresh mtime — FS timestamps often have 1s granularity.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let modified2: String = (0..60).map(|i| {
            if i == 10 { "line 10 CHANGED again\n".to_string() } else { format!("line {i}\n") }
        }).collect();
        fs::write(dir.join("a.rs"), &modified2).unwrap();

        app.refresh_diff_if_changed();

        let view_len = app.preview.diff.view.len();
        assert!(view_len > 0, "diff view must be populated");
        assert!(app.preview.scroll < view_len,
            "scroll out of bounds: scroll={}, view_len={view_len}",
            app.preview.scroll);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sync_uses_configured_upstream_remote_and_branch() {
        let dir = tmp();
        let remote = tmp();
        let peer = tmp();
        git_init(&dir);
        git_run(&dir, &["branch", "-M", "feature"]);
        git_run(&remote, &["init", "--bare", "-q"]);
        git_run(&dir, &["remote", "add", "upstream", remote.to_str().unwrap()]);
        git_run(&dir, &["push", "-u", "upstream", "feature:trunk"]);
        git_commit_file(&dir, "local.rs", "local\n");

        let result = git::run_git_sync(dir.clone(), "feature".into(), 1, 0, git::SyncMode::Background);
        assert!(result.error.is_none(), "{:?}", result.error);
        let repo = git2::Repository::open(&dir).unwrap();
        let bare = git2::Repository::open_bare(&remote).unwrap();
        assert_eq!(repo.head().unwrap().target(), bare.refname_to_id("refs/heads/trunk").ok());
        assert!(bare.find_reference("refs/heads/feature").is_err());

        git_run(&peer, &["clone", "-q", "-b", "trunk", remote.to_str().unwrap(), "."]);
        git_run(&peer, &["config", "user.email", "t@t"]);
        git_run(&peer, &["config", "user.name", "t"]);
        git_commit_file(&peer, "remote.rs", "remote\n");
        git_run(&peer, &["push"]);
        let settings = peer.join("noide-settings");
        let permission = git::autofetch::AutoFetchRepo::open(&dir).unwrap();
        permission.set_enabled(&settings, true).unwrap();
        assert!(git::sync::run_git_fetch(&git::autofetch::AutoFetchRepo::approved(&dir, &settings).unwrap()));
        let result = git::run_git_sync(dir.clone(), "feature".into(), 0, 1, git::SyncMode::Background);
        assert!(result.error.is_none(), "{:?}", result.error);
        assert_eq!(fs::read(dir.join("remote.rs")).unwrap(), b"remote\n");
        for path in [dir, remote, peer] { fs::remove_dir_all(path).unwrap(); }
    }

    #[test]
    fn git_state_branch_and_repo_root_for_clean_repo() {
        let dir = tmp();
        git_init(&dir);
        let repo = git2::Repository::open(&dir).unwrap();
        let state = GitState::from_repo(&repo);

        assert_eq!(state.branch.as_deref(), Some("main"),
            "branch must read 'main' from initialised repo");
        assert!(state.repo_root.is_some(), "repo_root must be set");
        // No upstream configured → ahead_behind stays None
        assert!(state.ahead_behind.is_none(),
            "ahead_behind must be None when no upstream exists");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_state_detached_head_shows_short_hash() {
        let dir = tmp();
        git_init(&dir);
        git_run(&dir, &["checkout", "-q", "--detach"]);
        let repo = git2::Repository::open(&dir).unwrap();
        let state = GitState::from_repo(&repo);

        let b = state.branch.expect("branch must be set for a detached HEAD");
        assert!(b.starts_with('@') && b.len() == 8,
            "detached HEAD must render as @shorthash, got {b:?}");
        assert!(state.ahead_behind.is_none(),
            "ahead_behind must be None for a detached HEAD");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_state_op_badge_for_merge_in_progress() {
        let dir = tmp();
        git_init(&dir);
        let repo = git2::Repository::open(&dir).unwrap();
        assert!(GitState::from_repo(&repo).op.is_none(),
            "clean repo must have no op badge");

        // libgit2 derives RepositoryState::Merge from MERGE_HEAD's presence.
        let head = repo.head().unwrap().target().unwrap();
        fs::write(dir.join(".git").join("MERGE_HEAD"), format!("{head}\n")).unwrap();
        assert_eq!(GitState::from_repo(&repo).op.as_deref(), Some("MERGING"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_state_op_badge_for_rebase_with_progress() {
        let dir = tmp();
        git_init(&dir);
        let rm = dir.join(".git").join("rebase-merge");
        fs::create_dir_all(&rm).unwrap();
        fs::write(rm.join("msgnum"), "2\n").unwrap();
        fs::write(rm.join("end"), "5\n").unwrap();

        let repo = git2::Repository::open(&dir).unwrap();
        assert_eq!(GitState::from_repo(&repo).op.as_deref(), Some("REBASING 2/5"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_state_stash_count() {
        let dir = tmp();
        git_init(&dir);
        let repo = git2::Repository::open(&dir).unwrap();
        assert_eq!(GitState::from_repo(&repo).stash_count, 0);

        git_commit_file(&dir, "a.rs", "a\n");
        fs::write(dir.join("a.rs"), "changed\n").unwrap();
        git_run(&dir, &["stash", "-q"]);
        assert_eq!(GitState::from_repo(&repo).stash_count, 1,
            "one stash entry must be counted");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn header_renders_op_badge_and_stash_count() {
        let dir = tmp();
        fs::write(dir.join("f"), "").unwrap();
        let mut app = App::new(dir.clone());
        app.git.branch = Some("main".into());
        app.git.op = Some("REBASING 2/5".into());
        app.git.stash_count = 2;

        let screen = vt_screenshot(&mut app, 80, 24);
        let joined = screen.join("\n");
        assert!(joined.contains("REBASING 2/5"),
            "header must show the in-progress op badge:\n{joined}");
        assert!(joined.contains("main *2"),
            "header must show the stash count after the branch:\n{joined}");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watcher_fetch_backoff_doubles_and_resets() {
        let dir = tmp();
        let mut w = crate::watcher::Watchers::new(&dir);
        let base = w.test_current_fetch_interval();

        let finish_fetch = |w: &mut crate::watcher::Watchers, success: bool| {
            let tx = w.start_fetch();
            tx.send(success).unwrap();
            assert!(w.take_fetch_completed(), "completion must be observed");
        };

        finish_fetch(&mut w, false);
        assert_eq!(w.test_current_fetch_interval(), base * 2,
            "one failure must double the interval");
        finish_fetch(&mut w, false);
        finish_fetch(&mut w, false);
        finish_fetch(&mut w, false);
        finish_fetch(&mut w, false);
        assert_eq!(w.test_current_fetch_interval(), base * 8,
            "backoff must cap at 8x the base interval");

        finish_fetch(&mut w, true);
        assert_eq!(w.test_current_fetch_interval(), base,
            "a successful fetch must reset the backoff");

        fs::remove_dir_all(&dir).unwrap();
    }

    fn test_commit(n: u8, subject: &str) -> crate::git::log::Commit {
        crate::git::log::Commit {
            oid: git2::Oid::from_str(&format!("{n:040x}")).unwrap(),
            short: format!("{n:07x}"),
            subject: subject.into(),
            body: String::new(),
            author: "t".into(),
            email: "t@t.t".into(),
            relative: "now".into(),
        }
    }

    #[test]
    fn git_mode_refresh_remaps_state_by_oid() {
        use crate::git::log::CommitFile;
        use crate::git_mode::{GitModeState, GitRow};

        let mut gm = GitModeState::default();
        gm.active = true;
        gm.commits = vec![test_commit(2, "second"), test_commit(1, "first")];
        gm.expanded = vec![true, false];
        gm.files_cache = vec![
            Some(vec![CommitFile {
                rel_path: "a.rs".into(),
                status: GitFileStatus::Modified,
                added: 1,
                removed: 0,
            }]),
            None,
        ];
        gm.expanded_messages.insert(0);
        gm.rebuild_rows();
        let file_row = gm.rows.iter()
            .position(|r| matches!(r, GitRow::File { .. }))
            .expect("expanded commit must produce a file row");
        gm.state.select(Some(file_row));

        // A new commit arrives on top; "second"/"first" shift to indexes 1/2.
        let tx = gm.begin_load();
        tx.send(vec![
            test_commit(3, "third"),
            test_commit(2, "second"),
            test_commit(1, "first"),
        ]).unwrap();
        assert!(gm.try_finish_load(), "finished load must report rows rebuilt");

        assert_eq!(gm.expanded, vec![false, true, false],
            "expansion must follow the commit OID, not the index");
        assert!(gm.files_cache[1].is_some(),
            "files cache must follow the commit OID");
        assert!(gm.expanded_messages.contains(&1) && !gm.expanded_messages.contains(&0),
            "expanded-message flag must follow the commit OID");
        match gm.current_row() {
            Some(GitRow::File { ci, entry }) => {
                assert_eq!(*ci, 1, "selected file row must point at the shifted commit");
                assert_eq!(entry.rel_path, "a.rs");
            }
            other => panic!("selection must stay on the file row, got {:?}",
                other.map(|r| matches!(r, GitRow::Commit { .. }))),
        }
        assert!(!gm.preview_dirty,
            "preview must not be rebuilt when the selected identity survives");
    }

    fn working_node(files: &[(&str, GitFileStatus)]) -> crate::git_mode::WorkingNode {
        crate::git_mode::WorkingNode {
            files: files
                .iter()
                .map(|(p, s)| crate::git::log::CommitFile {
                    rel_path: (*p).into(),
                    status: *s,
                    added: 1,
                    removed: 0,
                })
                .collect(),
            expanded: false,
            dirs_expanded: std::collections::HashMap::new(),
            added: files.len(),
            removed: 0,
        }
    }

    #[test]
    fn working_nodes_sit_above_commits_staged_first() {
        use crate::git_mode::{GitModeState, GitRow};

        let mut gm = GitModeState::default();
        gm.active = true;
        gm.commits = vec![test_commit(2, "second"), test_commit(1, "first")];
        gm.expanded = vec![false, false];
        gm.files_cache = vec![None, None];
        gm.staged = Some(working_node(&[("staged.rs", GitFileStatus::Added)]));
        gm.unstaged = Some(working_node(&[
            ("src/a.rs", GitFileStatus::Modified),
            ("README.md", GitFileStatus::Untracked),
        ]));
        gm.rebuild_rows();

        // Staged header is first, unstaged second, both above the commits.
        assert!(matches!(gm.rows[0], GitRow::Working { staged: true }));
        assert!(matches!(gm.rows[1], GitRow::Working { staged: false }));
        assert_eq!(gm.working_header_index(true), Some(0));
        assert_eq!(gm.working_header_index(false), Some(1));
        // Collapsed: headers only, no file rows yet.
        assert!(!gm.rows.iter().any(|r| matches!(r, GitRow::WorkingFile { .. })));

        // Expanding the unstaged node reveals its files (a dir + two leaves).
        gm.state.select(Some(1));
        gm.toggle_selected();
        let mut files: Vec<String> = gm
            .rows
            .iter()
            .filter_map(|r| match r {
                GitRow::WorkingFile { staged: false, entry } if !entry.is_dir => {
                    Some(entry.rel_path.clone())
                }
                _ => None,
            })
            .collect();
        files.sort();
        assert_eq!(files, vec!["README.md".to_string(), "src/a.rs".to_string()]);
    }

    #[test]
    fn working_selection_survives_commit_reload() {
        use crate::git_mode::{GitModeState, GitRow};

        let mut gm = GitModeState::default();
        gm.active = true;
        gm.commits = vec![test_commit(2, "second"), test_commit(1, "first")];
        gm.expanded = vec![false, false];
        gm.files_cache = vec![None, None];
        gm.unstaged = Some(working_node(&[("src/a.rs", GitFileStatus::Modified)]));
        gm.unstaged.as_mut().unwrap().expanded = true;
        gm.rebuild_rows();

        // Select the working file row.
        let file_row = gm
            .rows
            .iter()
            .position(|r| matches!(r, GitRow::WorkingFile { entry, .. } if !entry.is_dir))
            .unwrap();
        gm.state.select(Some(file_row));

        // A new commit lands on top — every commit row shifts down, but the
        // working node is untouched and the selection must hold its place.
        let tx = gm.begin_load();
        tx.send(vec![
            test_commit(3, "third"),
            test_commit(2, "second"),
            test_commit(1, "first"),
        ])
        .unwrap();
        assert!(gm.try_finish_load());

        match gm.current_row() {
            Some(GitRow::WorkingFile { staged: false, entry }) => {
                assert_eq!(entry.rel_path, "src/a.rs")
            }
            other => panic!(
                "selection must stay on the working file, got {:?}",
                other.map(|r| matches!(r, GitRow::Working { .. }))
            ),
        }
        assert!(matches!(gm.rows.first(), Some(GitRow::Working { staged: false })));
    }

    #[test]
    fn working_dir_toggle_collapses_then_reexpands() {
        use crate::git_mode::{GitModeState, GitRow};

        let mut gm = GitModeState::default();
        gm.active = true;
        gm.unstaged = Some(working_node(&[
            ("src/a.rs", GitFileStatus::Modified),
            ("src/b.rs", GitFileStatus::Modified),
        ]));
        gm.unstaged.as_mut().unwrap().expanded = true;
        gm.rebuild_rows();

        let leaves = |gm: &GitModeState| {
            gm.rows
                .iter()
                .filter(|r| matches!(r, GitRow::WorkingFile { entry, .. } if !entry.is_dir))
                .count()
        };
        let dir_row = |gm: &GitModeState| {
            gm.rows
                .iter()
                .position(|r| matches!(r, GitRow::WorkingFile { entry, .. } if entry.is_dir))
                .unwrap()
        };

        // The "src" dir renders expanded by default → its two leaves show.
        assert_eq!(leaves(&gm), 2);

        // First → on the auto-expanded dir must collapse it (regression: the
        // toggle default once mismatched the render default and no-opped).
        gm.state.select(Some(dir_row(&gm)));
        gm.toggle_selected();
        assert_eq!(leaves(&gm), 0, "first toggle must collapse the dir");

        // → again re-expands it.
        gm.state.select(Some(dir_row(&gm)));
        gm.toggle_selected();
        assert_eq!(leaves(&gm), 2, "second toggle must re-expand the dir");
    }

    #[test]
    fn git_mode_refresh_falls_back_to_top_when_commit_vanishes() {
        use crate::git_mode::GitModeState;

        let mut gm = GitModeState::default();
        gm.active = true;
        gm.commits = vec![test_commit(2, "will be amended"), test_commit(1, "first")];
        gm.expanded = vec![false, false];
        gm.files_cache = vec![None, None];
        gm.rebuild_rows();
        gm.state.select(Some(0));

        // The selected commit was amended away (new OID replaces it).
        let tx = gm.begin_load();
        tx.send(vec![test_commit(3, "amended"), test_commit(1, "first")]).unwrap();
        assert!(gm.try_finish_load());

        assert_eq!(gm.state.selected(), Some(0), "selection must fall back to the top");
        assert!(gm.preview_dirty, "preview must be rebuilt when the selected commit vanished");
    }

    #[test]
    fn working_nodes_split_staged_from_unstaged() {
        use crate::git_mode::GitRow;

        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "staged.rs", "one\n");
        git_commit_file(&dir, "unstaged.rs", "one\n");

        // staged.rs: modified + staged → staged node. unstaged.rs: modified,
        // left in workdir, and fresh.rs untracked → unstaged node.
        fs::write(dir.join("staged.rs"), "two\n").unwrap();
        git_run(&dir, &["add", "staged.rs"]);
        fs::write(dir.join("unstaged.rs"), "two\n").unwrap();
        fs::write(dir.join("fresh.rs"), "new\n").unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        app.enter_git_mode();

        let files = |w: &crate::git_mode::WorkingNode| {
            let mut v: Vec<(String, GitFileStatus)> =
                w.files.iter().map(|f| (f.rel_path.clone(), f.status)).collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        };

        // Staged node holds only the staged change.
        let staged = app.git_mode.staged.as_ref().expect("staged change → staged node");
        assert_eq!(files(staged), vec![("staged.rs".into(), GitFileStatus::Modified)]);

        // Unstaged node holds the workdir edit + the untracked file.
        let unstaged = app.git_mode.unstaged.as_ref().expect("workdir change → unstaged node");
        assert_eq!(
            files(unstaged),
            vec![
                ("fresh.rs".into(), GitFileStatus::Untracked),
                ("unstaged.rs".into(), GitFileStatus::Modified),
            ]
        );

        // Staged node is the first row. Selection rests on it only because the
        // commit list has not streamed in yet (enter_git_mode does not load it
        // synchronously); once it does, focus snaps to the first real commit —
        // see git_mode_initial_focus_skips_working_nodes.
        assert!(matches!(app.git_mode.rows.first(), Some(GitRow::Working { staged: true })));
        assert_eq!(app.git_mode.state.selected(), Some(0));

        // Working-header previews queue their combined diff; complete the same
        // generation handoff the event loop worker uses.
        app.git_mode_refresh_preview();
        assert_eq!(app.preview.placeholder, Some("(loading diff…)"));
        git_mode_sync_working_preview(&mut app);
        assert!(
            app.preview.diff.view.iter().any(|l| matches!(
                l.kind,
                crate::git::diff::DiffLineKind::FileHeader
            )),
            "working node preview must be the combined per-file diff"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn working_nodes_absent_on_clean_tree() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "a\n");

        let mut app = App::new(dir.clone());
        app.enter_git_mode();
        assert!(
            app.git_mode.staged.is_none() && app.git_mode.unstaged.is_none(),
            "a clean tree must show no uncommitted-changes nodes"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cached_repo_handle_builds_diff_after_external_amend() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "a\n");
        let repo = git2::Repository::open(&dir).unwrap();
        // Prime the handle the way the app does: status scan + head lookup.
        let _ = repo.head().unwrap().target().unwrap();
        let mut opts = git2::StatusOptions::new();
        let _ = repo.statuses(Some(&mut opts)).unwrap();

        // External amend creates a brand-new commit object.
        fs::write(dir.join("a.rs"), "b\n").unwrap();
        git_run(&dir, &["add", "a.rs"]);
        git_run(&dir, &["commit", "--amend", "-m", "amended", "-q"]);

        let new_oid = git2::Repository::open(&dir).unwrap()
            .head().unwrap().target().unwrap();
        assert!(crate::git::load_commit_full_diff(&repo, new_oid).is_some(),
            "stale cached handle must still resolve and diff the new commit");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn commit_full_diff_header_carries_status_and_stats() {
        use crate::git::DiffLineKind;

        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\ntwo\nthree\n");
        // Drop a line, append two → a Modified file with both +/- counts.
        git_commit_file(&dir, "a.rs", "one\nthree\nfour\nfive\n");

        let repo = git2::Repository::open(&dir).unwrap();
        let head = repo.head().unwrap().target().unwrap();
        let result = crate::git::load_commit_full_diff(&repo, head).expect("combined diff");

        let header = result
            .view
            .iter()
            .find(|l| l.kind == DiffLineKind::FileHeader)
            .expect("a FileHeader banner");
        assert_eq!(header.spans[0].text(), "a.rs");
        assert_eq!(header.file_status, Some(GitFileStatus::Modified));

        // old_lineno carries removed, new_lineno carries added (make_file_header),
        // and both must match the green/red lines rendered right below.
        let added = header.new_lineno.unwrap();
        let removed = header.old_lineno.unwrap();
        let shown_added = result.view.iter().filter(|l| l.kind == DiffLineKind::Added).count();
        let shown_removed = result.view.iter().filter(|l| l.kind == DiffLineKind::Removed).count();
        assert!(added > 0 && removed > 0, "modified file shows +{added} -{removed}");
        assert_eq!(added, shown_added, "header +N matches rendered additions");
        assert_eq!(removed, shown_removed, "header -M matches rendered removals");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn commit_full_diff_labels_binary_file() {
        use crate::git::DiffLineKind;

        let dir = tmp();
        git_init(&dir);
        fs::write(dir.join("logo.bin"), b"\x00\x01PNG\x00\x02").unwrap();
        git_run(&dir, &["add", "logo.bin"]);
        git_run(&dir, &["commit", "-m", "add logo", "-q"]);

        let repo = git2::Repository::open(&dir).unwrap();
        let head = repo.head().unwrap().target().unwrap();
        let result = crate::git::load_commit_full_diff(&repo, head).expect("combined diff");

        // The header names the file + status; the notice line says which way a
        // blob with no line diff changed.
        let header = result
            .view
            .iter()
            .find(|l| l.kind == DiffLineKind::FileHeader)
            .expect("a FileHeader banner");
        assert_eq!(header.spans[0].text(), "logo.bin");
        assert_eq!(header.file_status, Some(GitFileStatus::Added));
        assert!(
            result.view.iter().any(|l| l.spans.iter().any(|s| s.text() == "Binary file added")),
            "binary add must be labeled in the combined diff"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_event_refresh_must_not_clobber_git_mode_diff() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "a\n");
        fs::write(dir.join("a.rs"), "modified\n").unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        // Select a.rs (Modified) in the main view → diff_mode sticks while
        // git mode is open — the precondition for the clobber.
        let idx = unstaged_idx(&app, "a.rs");
        app.state.select(Some(idx));
        app.update_preview_auto();
        assert!(app.preview.diff_mode, "precondition: main-view diff mode on");

        app.enter_git_mode();
        let head_oid = git2::Repository::open(&dir).unwrap()
            .head().unwrap().target().unwrap();
        let mut c = test_commit(1, "init");
        c.oid = head_oid;
        app.git_mode.commits = vec![c];
        app.git_mode.expanded = vec![false];
        app.git_mode.files_cache = vec![None];
        app.git_mode.rebuild_rows();
        app.git_mode
            .state
            .select(app.git_mode.commit_header_index(0));
        app.git_mode_refresh_preview();

        let is_commit_diff = |app: &App| {
            app.preview.diff.view.iter()
                .any(|l| matches!(l.kind, crate::git::diff::DiffLineKind::FileHeader))
        };
        assert!(is_commit_diff(&app), "precondition: commit diff with FileHeader built");
        let len_before = app.preview.diff.view.len();

        // External git event while the commit browser is open (the event
        // loop calls this on git_dirty / focus-gain).
        app.refresh_diff_if_changed();

        assert_eq!(app.preview.diff.view.len(), len_before,
            "refresh_diff_if_changed must not rebuild the git-mode preview");
        assert!(is_commit_diff(&app),
            "git-mode commit diff must survive a git-event refresh");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn run_git_sync_pull_failure_returns_error() {
        let dir = tmp();
        let result = run_git_sync(dir.clone(), "main".into(), 0, 1, git::SyncMode::Background);
        assert!(result.error.is_some(),
            "run_git_sync on non-git dir with behind=1 must report an error");
        assert!(!result.auth_failed,
            "a 'not a git repository' failure is not a credentials error");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn is_auth_error_classifies_credentials_vs_network() {
        use git::sync::is_auth_error;
        // Credentials failures → interactive retry would help.
        assert!(is_auth_error("git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository."));
        assert!(is_auth_error("remote: Support for password authentication was removed.\nfatal: Authentication failed for 'https://github.com/x/y.git/'"));
        assert!(is_auth_error("fatal: could not read Username for 'https://github.com': terminal prompts disabled"));
        assert!(is_auth_error("Host key verification failed.\nfatal: Could not read from remote repository."));
        // Network / merge failures → plain error dialog, no auth retry.
        assert!(!is_auth_error("ssh: Could not resolve hostname github.com: Name or service not known"));
        assert!(!is_auth_error("fatal: unable to access 'https://...': Failed to connect: Connection timed out"));
        assert!(!is_auth_error("error: failed to push some refs (non-fast-forward)"));
    }

    #[test]
    fn harden_noninteractive_blocks_tty_prompts() {
        use std::collections::HashMap;
        let mut cmd = std::process::Command::new("git");
        git::sync::harden_noninteractive(&mut cmd);
        let envs: HashMap<String, String> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v?.to_str()?.to_owned())))
            .collect();

        // git's own HTTPS prompt off.
        assert_eq!(envs.get("GIT_TERMINAL_PROMPT").map(String::as_str), Some("0"));
        // BatchMode handles a passphrase-protected private key.
        assert!(envs.get("GIT_SSH_COMMAND").is_some_and(|s| s.contains("BatchMode=yes")),
            "ssh must run in BatchMode");
        // Forced askpass handles what BatchMode misses (a security-key PIN), so
        // ssh never opens /dev/tty and corrupts the TUI on background fetch/sync.
        assert_eq!(envs.get("SSH_ASKPASS_REQUIRE").map(String::as_str), Some("force"),
            "askpass must be forced even when a tty is present");
        assert!(envs.get("SSH_ASKPASS").is_some_and(|s| !s.is_empty()),
            "a no-op askpass program must be set so the PIN prompt can't reach /dev/tty");
    }

    #[test]
    fn confirm_auth_dialog_is_modal_and_enter_arms_retry() {
        use crossterm::event::KeyEvent;
        let dir = tmp();
        git_init(&dir);
        let mut app = App::new(dir.clone());

        let request = SyncRequest {
            root: app.git.repo_root.clone().unwrap(), branch: "main".into(), ahead: 1, behind: 0,
        };

        // Mouse is blocked while the dialog is up (same as confirm/error dialogs).
        app.dialog.confirm_auth = Some((request.clone(), "Push failed: Permission denied (publickey).".into()));
        let down = mouse_at(MouseEventKind::Down(MouseButton::Left), 0, 0);
        assert!(!input::process_mouse(&mut app, down),
            "mouse must be blocked while confirm_auth is active");

        // A non-Enter key cancels without arming the retry.
        input::process_key(&mut app, KeyEvent::new(KeyCode::Esc, NONE));
        assert!(app.dialog.confirm_auth.is_none(), "Esc must clear confirm_auth");
        assert!(app.exit.auth_retry.is_none(), "Esc must not arm auth_retry");

        // Enter cancels the dialog and arms the interactive retry.
        app.dialog.confirm_auth = Some((request.clone(), "Push failed: Permission denied (publickey).".into()));
        app.git.branch = Some("another-branch".into());
        input::process_key(&mut app, KeyEvent::new(KeyCode::Enter, NONE));
        assert!(app.dialog.confirm_auth.is_none(), "Enter must clear confirm_auth");
        assert_eq!(app.exit.auth_retry.as_ref(), Some(&request));

        fs::remove_dir_all(&dir).unwrap();
    }

    // ── M12: watcher debounce guardrails ───────────────────────────

    #[test]
    fn watcher_drain_fs_event_within_debounce_returns_false() {
        let dir = tmp();
        let mut w = crate::watcher::Watchers::new(&dir);
        w.test_mark_fs_dirty_now();
        // Immediately ask: debounce (250ms) not yet elapsed, must return false.
        assert!(matches!(w.take_fs_refresh(), watcher::FsRefresh::None),
            "fs debounce must NOT fire instantly");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watcher_drain_after_debounce_returns_true() {
        let dir = tmp();
        let mut w = crate::watcher::Watchers::new(&dir);
        // Pretend the event arrived 500ms ago: past the 250ms fs_debounce.
        let past = Instant::now() - Duration::from_millis(500);
        w.test_mark_fs_dirty_at(past);
        assert!(matches!(w.take_fs_refresh(), watcher::FsRefresh::Full),
            "fs debounce must fire after interval");
        // Second call must NOT fire again (flag cleared).
        assert!(matches!(w.take_fs_refresh(), watcher::FsRefresh::None),
            "debounce flag must be cleared after firing");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watcher_fetch_due_first_call_is_false() {
        let dir = tmp();
        let mut w = crate::watcher::Watchers::new(&dir);
        // Brand-new Watchers: last_fetch = now; fetch_due requires 60s elapsed.
        assert!(!w.take_fetch_due(),
            "fetch must NOT be due on first tick (last_fetch just set)");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn folder_with_deleted_file_is_not_styled_as_deleted() {
        fn entry_idx(app: &App, rel: &str) -> usize {
            app.entries.iter().position(|e| e.rel_path == rel)
                .unwrap_or_else(|| panic!("{rel} not in entries"))
        }

        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "pkg/keep.rs", "keep\n");
        git_commit_file(&dir, "pkg/gone.rs", "gone\n");
        git_commit_file(&dir, "top.rs", "top\n");
        // Delete a tracked file inside pkg/, and one at the top level.
        fs::remove_file(dir.join("pkg/gone.rs")).unwrap();
        fs::remove_file(dir.join("top.rs")).unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)

        // The folder containing the deletion must NOT take Deleted status — the
        // renderer paints that red + struck-through, which reads as if the whole
        // folder were gone. It still flags the deletion via its [..D] summary.
        let pkg = &app.entries[entry_idx(&app, "pkg")];
        assert!(pkg.is_dir);
        assert_ne!(pkg.git_status, GitFileStatus::Deleted,
            "a folder is not itself deleted just because a file inside it is");
        assert_eq!(pkg.git_status, GitFileStatus::Clean,
            "a deletion-only folder has no non-deleted change to badge");
        assert_eq!(pkg.git_dir_summary.as_deref(), Some("[1D]"),
            "the deletion still surfaces in the folder summary");

        // The deleted file itself stays flagged Deleted — that styling is right
        // for an actual file.
        let top = &app.entries[entry_idx(&app, "top.rs")];
        assert!(!top.is_dir);
        assert_eq!(top.git_status, GitFileStatus::Deleted);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deleted_inject_lands_sorted_depth0_and_nested_without_duplicates() {
        fn entry_idx(app: &App, rel: &str) -> usize {
            app.entries.iter().position(|e| e.rel_path == rel)
                .unwrap_or_else(|| panic!("{rel} not in entries"))
        }

        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a_dir/keep.txt", "x\n");
        git_commit_file(&dir, "z_dir/keep.txt", "x\n");
        git_commit_file(&dir, "aa_file.txt", "x\n");
        git_commit_file(&dir, "b_file.txt", "x\n");
        git_commit_file(&dir, "m_file.txt", "x\n");
        git_commit_file(&dir, "z_file.txt", "x\n");
        git_commit_file(&dir, "src/aaa.rs", "x\n");
        git_commit_file(&dir, "src/zzz.rs", "x\n");
        git_commit_file(&dir, "src/deep/d_keep.txt", "x\n");

        // Remove tracked files: three at depth 0 (spanning before/between/after
        // the surviving root files), one nested under `src/` (which will be
        // expanded), and one under the collapsed `a_dir/` (which must NOT be
        // injected — only expanded dirs can receive injected children).
        fs::remove_file(dir.join("a_dir/keep.txt")).unwrap();
        fs::remove_file(dir.join("aa_file.txt")).unwrap();
        fs::remove_file(dir.join("m_file.txt")).unwrap();
        fs::remove_file(dir.join("z_file.txt")).unwrap();
        fs::remove_file(dir.join("src/aaa.rs")).unwrap();

        let mut app = App::new(dir.clone());
        app.expand_dir(entry_idx(&app, "src"));
        app.load_git_status();

        // Exact depth-0 arrangement (read_dir lists `.git` too): dirs first,
        // then the surviving + injected files merged into one case-insensitive
        // ascending sequence.
        let root_rels: Vec<&str> = app.entries.iter()
            .filter(|e| e.depth == 0)
            .map(|e| e.rel_path.as_str())
            .collect();
        assert_eq!(root_rels, [
            ".git", "a_dir", "src", "z_dir", "aa_file.txt", "b_file.txt", "m_file.txt", "z_file.txt"
        ], "deleted files must merge into the sorted depth-0 sequence, dirs first");
        for rel in ["aa_file.txt", "m_file.txt", "z_file.txt"] {
            let e = &app.entries[entry_idx(&app, rel)];
            assert_eq!(e.depth, 0);
            assert_eq!(e.git_status, GitFileStatus::Deleted);
            assert!(!e.is_dir);
        }

        // Nested: `src` is expanded, so the deleted child sorts among its
        // remaining children — dir subtree first, then files ascending.
        let src = entry_idx(&app, "src");
        let child_rels: Vec<&str> = app.entries[src + 1..]
            .iter()
            .take_while(|e| e.depth > app.entries[src].depth)
            .map(|e| e.rel_path.as_str())
            .collect();
        assert_eq!(child_rels, ["src/deep", "src/aaa.rs", "src/zzz.rs"],
            "nested deleted file must land sorted within the expanded parent");
        let aaa = &app.entries[entry_idx(&app, "src/aaa.rs")];
        assert_eq!(aaa.depth, 1);
        assert_eq!(aaa.git_status, GitFileStatus::Deleted);

        // Collapsed parent: no injection, no duplicate.
        assert!(app.entries.iter().all(|e| e.rel_path != "a_dir/keep.txt"),
            "a deleted file under a collapsed dir is not injected");

        // Re-applying the same scan must not duplicate the injected entries.
        let len_before = app.entries.len();
        app.load_git_status();
        assert_eq!(app.entries.len(), len_before,
            "re-applied scan must dedup injected deleted files via the existing-set guard");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deleted_inject_2000_deleted_into_100k_entries_under_1s() {
        // Perf regression bound for the apply_git_status deleted-file injection:
        // the old per-deleted `position()` scans cost O(deleted × entries) —
        // ~7 s measured for 2000 deletions × 100k entries. The binary-search +
        // single-merge rewrite must stay two orders of magnitude under a
        // generous 1 s (debug build, slow CI).
        let dir = tmp();
        let mut app = App::new(dir.clone());
        app.entries = (0..100_000)
            .map(|i| {
                let name = format!("file{i:05}.txt");
                Entry {
                    path: PathBuf::from(&name),
                    rel_path: name.clone(),
                    name,
                    is_dir: false,
                    depth: 0,
                    expanded: false,
                    item_count: None,
                    diff_stat: None,
                    git_status: GitFileStatus::Clean,
                    git_dir_summary: None,
                }
            })
            .collect();

        // 2000 distinct deletions scattered across the whole key range (37 is
        // coprime to 100_000). A tracked deleted file never exists on disk, so
        // the names must NOT collide with the surviving entries: the `x`
        // suffix sorts between `fileNNNNN.txt` and `fileNNNN+1.txt`, landing
        // every insertion mid-gap instead of past the end.
        let status_map: std::collections::HashMap<String, GitFileStatus> = (0..2_000)
            .map(|i| (format!("file{:05}x.txt", i * 37 % 100_000), GitFileStatus::Deleted))
            .collect();
        let result = crate::git::GitStatusResult {
            cwd: dir.clone(),
            git: crate::git::GitState {
                repo_root: Some(dir.clone()),
                ..Default::default()
            },
            rel_prefix: String::new(),
            cwd_ignored: false,
            status_map,
            dir_counts: Default::default(),
            ignored_dirs: Default::default(),
            untracked_dirs: Default::default(),
            unstaged_stats: Default::default(),
            staged_files: Vec::new(),
            working: None,
        };

        let t = std::time::Instant::now();
        app.apply_git_status(result);
        let elapsed = t.elapsed();

        assert_eq!(app.entries.len(), 102_000, "all deletions must be injected");
        assert_eq!(app.entries.iter().filter(|e| e.git_status == GitFileStatus::Deleted).count(), 2_000);
        // Ordering fully preserved: still one case-insensitive ascending run.
        assert!(app.entries.windows(2).all(|w| w[0].name.to_lowercase() <= w[1].name.to_lowercase()),
            "injection must keep the flat list sorted");
        assert!(elapsed < std::time::Duration::from_secs(1),
            "2000 deletions × 100k entries took {elapsed:?}; the O(deleted × entries) scan is back");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collapsed_untracked_directory_badges_displayed_descendants() {
        let dir = tmp();
        git_init(&dir);
        fs::create_dir_all(dir.join("newdir/sub")).unwrap();
        fs::write(dir.join("newdir/one.txt"), "one\n").unwrap();
        fs::write(dir.join("newdir/sub/two.txt"), "two\n").unwrap();

        let mut app = App::new(dir.clone());
        let newdir = app
            .entries
            .iter()
            .position(|e| e.rel_path == "newdir")
            .unwrap();
        app.expand_dir(newdir);
        let sub = app
            .entries
            .iter()
            .position(|e| e.rel_path == "newdir/sub")
            .unwrap();
        app.expand_dir(sub);
        app.load_git_status();

        for rel in ["newdir", "newdir/one.txt", "newdir/sub", "newdir/sub/two.txt"] {
            let entry = app
                .entries
                .iter()
                .find(|e| e.rel_path == rel)
                .unwrap_or_else(|| panic!("{rel} not displayed"));
            assert_eq!(
                entry.git_status,
                GitFileStatus::Untracked,
                "{rel} must derive Untracked from the collapsed directory marker"
            );
        }
        let newdir = app.entries.iter().find(|e| e.rel_path == "newdir").unwrap();
        assert_eq!(newdir.git_dir_summary.as_deref(), Some("[1?]"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collapsed_untracked_child_preserves_mixed_directory_summary() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "mixed/tracked.txt", "old\n");
        fs::write(dir.join("mixed/tracked.txt"), "new\n").unwrap();
        fs::create_dir_all(dir.join("mixed/newdir")).unwrap();
        fs::write(dir.join("mixed/newdir/fresh.txt"), "fresh\n").unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status();
        let mixed = app.entries.iter().find(|e| e.rel_path == "mixed").unwrap();

        assert_eq!(mixed.git_status, GitFileStatus::Modified);
        assert_eq!(
            mixed.git_dir_summary.as_deref(),
            Some("[1M 1?]"),
            "collapsing the untracked child must preserve mixed-status summary math"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn expand_dir_badges_pop_in_via_async_scan() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "src/keep.rs", "original\n");
        let mut app = App::new(dir.clone());
        // Consume the startup scan request so this test observes the
        // expand-triggered one specifically.
        app.git_status_spawn = false;
        fs::write(dir.join("src/keep.rs"), "modified\n").unwrap();

        let src = app.entries.iter().position(|e| e.rel_path == "src").unwrap();
        app.state.select(Some(src));
        app.apply(Action::ToggleTree);
        assert!(app.entries[src].expanded, "ToggleTree must expand the dir");
        assert!(app.git_status_spawn,
            "expand must arm the async scan instead of walking the repo on the UI thread");
        let child = app.entries.iter().find(|e| e.rel_path == "src/keep.rs").unwrap();
        assert_eq!(child.git_status, GitFileStatus::Clean,
            "newly spliced children render Clean until the scan lands");

        // Land the scan (the event loop spawns + drains it; drive it here).
        app.spawn_git_status();
        let mut landed = false;
        for _ in 0..5000 {
            if app.try_finish_git_status() { landed = true; break; }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(landed, "background scan never completed");
        let child_idx = app.entries.iter().position(|e| e.rel_path == "src/keep.rs").unwrap();
        assert_eq!(app.entries[child_idx].git_status, GitFileStatus::Modified,
            "badges pop in when the async scan lands");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_dir_badges_land_via_async_scan() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "original\n");
        let mut app = App::new(dir.clone());
        let a = app.entries.iter().position(|e| e.rel_path == "a.rs").unwrap();
        assert_eq!(app.entries[a].git_status, GitFileStatus::Clean,
            "App::new must not run a synchronous O(repo) scan");
        assert!(app.git_status_spawn, "load_dir must arm the async scan");
        fs::write(dir.join("a.rs"), "modified\n").unwrap();
        app.spawn_git_status();
        let mut landed = false;
        for _ in 0..5000 {
            if app.try_finish_git_status() { landed = true; break; }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(landed, "background scan never completed");
        let a = app.entries.iter().position(|e| e.rel_path == "a.rs").unwrap();
        assert_eq!(app.entries[a].git_status, GitFileStatus::Modified,
            "badges land a frame later via the async scan");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn entry_diff_stat_packed_u32_and_entry_shrunk() {
        // Keep compact stats while retaining the raw filesystem path alongside
        // display text; the additional PathBuf occupies three machine words.
        assert_eq!(std::mem::size_of::<crate::tree::Entry>(), 128,
            "Entry includes a lossless PathBuf alongside its display path");
        assert_eq!(tree::clamp_u32(3), 3u32);
        assert_eq!(tree::clamp_u32(0), 0u32);
        assert_eq!(tree::clamp_u32(usize::MAX), u32::MAX,
            "absurd counts clamp at the u32 bound — never panic, never truncate");
    }

    #[test]
    fn watcher_fs_scope_accumulates_parents_dedups_and_skips_pruned() {
        let dir = tmp();
        let mut w = crate::watcher::Watchers::new(&dir);
        let (tx, rx) = std::sync::mpsc::channel();
        w.test_install_rx(rx);
        w.test_set_git_dir(dir.join(".git"));
        let mk = |p: std::path::PathBuf| {
            notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::File))
                .add_path(p)
        };
        tx.send(mk(dir.join("a/x.rs"))).unwrap();
        tx.send(mk(dir.join("a/y.rs"))).unwrap(); // same parent → deduped
        tx.send(mk(dir.join("node_modules/pkg/index.js"))).unwrap(); // pruned
        tx.send(mk(dir.join("b/z.rs"))).unwrap();
        tx.send(mk(dir.join(".git/HEAD"))).unwrap(); // git → never in the fs scope
        drop(tx);
        w.drain_events();

        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        w.test_mark_fs_dirty_span(past, past); // expire the debounce
        match w.take_fs_refresh() {
            crate::watcher::FsRefresh::Scoped { root, dirs } => {
                assert_eq!(root, dir, "scope root is the watched cwd");
                assert_eq!(dirs, vec![dir.join("a"), dir.join("b")],
                    "scope holds deduped changed parents, pruned and git paths excluded");
            }
            other => panic!("expected Scoped, got {other:?}"),
        }
        assert!(matches!(w.take_fs_refresh(), crate::watcher::FsRefresh::None),
            "scope is consumed by the take");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watcher_fs_scope_overflows_to_full_marker_past_cap() {
        let dir = tmp();
        let mut w = crate::watcher::Watchers::new(&dir);
        let (tx, rx) = std::sync::mpsc::channel();
        w.test_install_rx(rx);
        let mk = |p: std::path::PathBuf| {
            notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::File))
                .add_path(p)
        };
        for i in 0..300 {
            tx.send(mk(dir.join(format!("d{i}/f.rs")))).unwrap();
        }
        drop(tx);
        w.drain_events();
        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        w.test_mark_fs_dirty_span(past, past);
        assert!(matches!(w.take_fs_refresh(), crate::watcher::FsRefresh::Full),
            "past FS_SCOPE_CAP distinct dirs the scope must degrade to a full reload");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scoped_reload_replaces_only_scoped_range_and_preserves_untouched_subtrees() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "src/old.rs", "x\n");
        git_commit_file(&dir, "src/deep/inner.rs", "x\n");
        git_commit_file(&dir, "top.rs", "x\n");

        let mut app = App::new(dir.clone());
        app.load_git_status();
        // Expand src/, then src/deep/ inside it.
        let src = app.entries.iter().position(|e| e.rel_path == "src").unwrap();
        app.state.select(Some(src));
        app.apply(Action::ToggleTree);
        let deep = app.entries.iter().position(|e| e.rel_path == "src/deep").unwrap();
        app.state.select(Some(deep));
        app.apply(Action::ToggleTree);
        // Decoration on a surviving row: the scoped path must carry it in
        // place (flicker guard) just like the full path does.
        let old_rs = app.entries.iter().position(|e| e.rel_path == "src/old.rs").unwrap();
        app.entries[old_rs].git_status = GitFileStatus::Modified;
        // Select a row inside the scoped subtree: selection must survive.
        app.state.select(Some(old_rs));
        app.git_status_spawn = false; // observe the scoped reload's own request

        // A new file lands in src/ on disk; nothing else changes.
        fs::write(dir.join("src/new.rs"), "x\n").unwrap();
        app.reload_dir_bg_scoped(crate::watcher::FsRefresh::Scoped {
            root: dir.clone(),
            dirs: vec![dir.join("src")],
        });

        assert!(app.entries.iter().any(|e| e.rel_path == "src/new.rs"),
            "the scoped re-read must pick up the new file");
        assert!(app.entries.iter().any(|e| e.rel_path == "top.rs"),
            "rows outside the scope are untouched");
        let deep_row = app.entries.iter().find(|e| e.rel_path == "src/deep").unwrap();
        assert!(deep_row.expanded, "untouched expanded subtree survives in place");
        assert!(app.entries.iter().any(|e| e.rel_path == "src/deep/inner.rs"),
            "the preserved subtree keeps its rows");
        let old_row = app.entries.iter().find(|e| e.rel_path == "src/old.rs").unwrap();
        assert_eq!(old_row.git_status, GitFileStatus::Modified,
            "surviving rows keep their decoration across the scoped rebuild");
        let sel = app.state.selected().unwrap();
        let sv = app.staged_visual_len();
        assert_eq!(app.entries[sel - sv].rel_path, "src/old.rs",
            "selection is restored by rel_path");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scoped_reload_falls_back_on_vanished_dir_and_cwd_mismatch() {
        // (a) The scoped dir vanished between the event and the reload:
        // rebuild_region reports Err and the caller degrades to a full reload.
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "src/old.rs", "x\n");
        git_commit_file(&dir, "top.rs", "x\n");
        let mut app = App::new(dir.clone());
        app.load_git_status();
        let src = app.entries.iter().position(|e| e.rel_path == "src").unwrap();
        app.state.select(Some(src));
        app.apply(Action::ToggleTree);
        fs::remove_dir_all(dir.join("src")).unwrap();
        app.reload_dir_bg_scoped(crate::watcher::FsRefresh::Scoped {
            root: dir.clone(),
            dirs: vec![dir.join("src")],
        });
        assert!(!app.entries.iter().any(|e| e.rel_path == "src"),
            "full fallback re-reads cwd: the vanished dir's rows are gone");
        assert!(app.entries.iter().any(|e| e.rel_path == "top.rs"));
        fs::remove_dir_all(&dir).unwrap();

        // (b) Scope root != cwd: the scope is meaningless — full reload of the
        // actual cwd.
        let dir_a = tmp();
        git_init(&dir_a);
        git_commit_file(&dir_a, "in_a.rs", "x\n");
        let dir_b = tmp();
        let mut app = App::new(dir_a.clone());
        app.reload_dir_bg_scoped(crate::watcher::FsRefresh::Scoped {
            root: dir_b.clone(),
            dirs: vec![dir_b.join("somewhere")],
        });
        assert!(app.entries.iter().any(|e| e.rel_path == "in_a.rs"),
            "cwd mismatch must fall back to a full reload of the actual cwd");
        assert!(app.entries.iter().all(|e| !e.rel_path.ends_with("somewhere")));
        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn watcher_drain_collects_mixed_bursts_before_debounce() {
        use notify::event::{DataChange, ModifyKind};
        let dir = tmp();
        let mut w = crate::watcher::Watchers::new(&dir);
        // Scripted channel: the real stream's events go to the discarded
        // receiver and cannot pollute this sequence.
        let (tx, rx) = std::sync::mpsc::channel();
        w.test_install_rx(rx);
        // Classification is prefix-based; no real .git needed.
        w.test_set_git_dir(dir.join(".git"));

        let fs_event = |p: std::path::PathBuf| {
            notify::Event::new(notify::EventKind::Modify(ModifyKind::Data(DataChange::Any)))
                .add_path(p)
        };
        tx.send(fs_event(dir.join("a.rs"))).unwrap(); // arms fs_dirty
        tx.send(notify::Event::new(notify::EventKind::Modify(ModifyKind::Any))
            .add_path(dir.join(".git/HEAD"))).unwrap(); // arms git_dirty
        tx.send(fs_event(dir.join("b.rs"))).unwrap(); // same batch
        drop(tx);

        w.drain_events();
        assert!(w.test_fs_dirty(), "fs event must arm the fs debounce");
        assert!(w.test_git_dirty(), "git event must arm the git debounce");

        // Consuming the debounces must consume the entire queued burst.
        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        w.test_mark_fs_dirty_span(past, past);
        assert!(matches!(w.take_fs_refresh(), watcher::FsRefresh::Scoped { .. }));
        w.test_mark_git_dirty_at(past);
        assert!(w.take_git_debounced());
        assert!(!w.test_fs_dirty() && !w.test_git_dirty());

        w.drain_events();
        assert!(!w.test_fs_dirty(), "the drained burst must not re-arm a new debounce");
        assert!(!w.test_git_dirty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reload_dir_updates_deep_file_git_status_and_ancestor_summary() {
        fn entry_idx(app: &App, rel: &str) -> usize {
            app.entries.iter().position(|e| e.rel_path == rel)
                .unwrap_or_else(|| panic!("{rel} not in entries"))
        }

        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "src/ui/deep/file.rs", "original\n");

        let mut app = App::new(dir.clone());
        // Expand src/ and src/ui/; leave "deep/" collapsed so we also cover the
        // collapsed-summary refresh path.
        app.expand_dir(entry_idx(&app, "src"));
        app.expand_dir(entry_idx(&app, "src/ui"));

        assert!(app.entries[entry_idx(&app, "src/ui/deep")].git_dir_summary.is_none(),
            "precondition: clean deep/ dir has no summary");

        fs::write(dir.join("src/ui/deep/file.rs"), "modified\n").unwrap();
        app.reload_dir();

        // 1. Expanded ancestor dirs must show the M summary.
        assert_eq!(app.entries[entry_idx(&app, "src")].git_dir_summary.as_deref(),
            Some("[1M]"), "src/ summary must reflect deep change");
        assert_eq!(app.entries[entry_idx(&app, "src/ui")].git_dir_summary.as_deref(),
            Some("[1M]"), "src/ui/ summary must update");

        // 2. Collapsed "deep/" dir must show the summary too (depth-independent).
        assert_eq!(app.entries[entry_idx(&app, "src/ui/deep")].git_dir_summary.as_deref(),
            Some("[1M]"), "collapsed src/ui/deep/ summary must update");

        // 3. Interactive expand (expand + load_git_status, mirroring input.rs:1192)
        //    must reveal the deep file as Modified.
        app.expand_dir(entry_idx(&app, "src/ui/deep"));
        app.load_git_status();
        assert_eq!(app.entries[entry_idx(&app, "src/ui/deep/file.rs")].git_status,
            GitFileStatus::Modified, "deep file must be marked Modified after reload");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reload_dir_bg_keeps_badges_until_async_scan_lands() {
        // Regression (flicker on file save): reload_dir_bg offloads the O(repo)
        // status scan to a background thread, but rebuilds the entry list now via
        // populate_entries — which returns every entry Clean / no stat / no
        // summary. Before the carry-over, the file list rendered with *all* git
        // decoration blanked for the frame(s) between the dir re-read and the
        // scan's apply_git_status, so every save flickered its badges off and
        // back on. reload_dir_bg must preserve the prior decoration synchronously.
        fn entry_idx(app: &App, rel: &str) -> usize {
            app.entries.iter().position(|e| e.rel_path == rel)
                .unwrap_or_else(|| panic!("{rel} not in entries"))
        }

        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "file.rs", "original\n");

        let mut app = App::new(dir.clone());
        fs::write(dir.join("file.rs"), "modified\n").unwrap();
        // Synchronous reload establishes the Modified badge + `+N −M` stat — the
        // decoration a live session is already showing when the next save fires.
        app.reload_dir();
        let i = entry_idx(&app, "file.rs");
        assert_eq!(app.entries[i].git_status, GitFileStatus::Modified,
            "precondition: sync reload marks the file Modified");
        assert!(app.entries[i].diff_stat.is_some(),
            "precondition: sync reload records a +N −M stat");

        // The async path (watcher / focus) rebuilds entries and only *requests* a
        // scan (request_git_status sets a flag; the thread is spawned by the
        // event loop, never here). So immediately after it returns nothing could
        // have re-applied status — the badge and stat must already be carried
        // over from the snapshot, not blanked to Clean.
        app.reload_dir_bg();
        let i = entry_idx(&app, "file.rs");
        assert_eq!(app.entries[i].git_status, GitFileStatus::Modified,
            "reload_dir_bg must carry the Modified badge across the async gap (no flicker)");
        assert!(app.entries[i].diff_stat.is_some(),
            "reload_dir_bg must carry the +N −M stat across the async gap");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reload_dir_preserves_git_mode_commit_diff() {
        // Regression: an fs event (any file save) while the commit browser is
        // showing a commit's diff routed through the event loop's reload_dir,
        // which called update_preview_auto unconditionally. That clears the
        // shared preview and rebuilds it from the *hidden main-view* selection —
        // blanking the commit diff ("no diffs") until the user next navigated,
        // at which point git_mode_refresh_preview rebuilt it correctly. While
        // git mode owns the preview, reload_dir must leave it untouched.
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\ntwo\n");
        git_commit_file(&dir, "a.rs", "one\ntwo\nthree\n");

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        app.enter_git_mode();

        // Drive the background commit-list load to completion synchronously,
        // the way the other git-mode tests feed begin_load/try_finish_load.
        let root = app.git.repo_root.clone().expect("repo root");
        let commits = crate::git::load_commits(&root, crate::git_mode::GIT_MODE_COMMIT_LIMIT);
        let tx = app.git_mode.begin_load();
        tx.send(commits).unwrap();
        assert!(app.git_mode.try_finish_load(), "initial commit load must populate rows");

        // The event loop builds this when preview_dirty; do it explicitly here.
        app.git_mode_refresh_preview();
        let shown = app.preview.diff.view.len();
        assert!(shown > 0, "precondition: selected commit's diff must be visible");

        // An unrelated workdir change keeps the (clean, committed) selected
        // main-view file out of diff mode, so the bug — if present — clears the
        // commit diff to empty rather than swapping in another file's diff.
        fs::write(dir.join("b.txt"), "scratch\n").unwrap();
        app.reload_dir();

        assert_eq!(app.preview.diff.view.len(), shown,
            "reload_dir must not clobber the git-mode commit diff");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watcher_recursive_catches_deep_file_event() {
        // Regression test: NonRecursive cwd watch missed deep edits; Recursive must catch them.
        let dir = tmp();
        fs::create_dir_all(dir.join("a/b")).unwrap();
        let mut w = crate::watcher::Watchers::new(&dir);
        // Allow notify to finish binding recursive watches on macOS/Linux.
        std::thread::sleep(Duration::from_millis(100));

        fs::write(dir.join("a/b/c.txt"), b"hello").unwrap();

        // Poll drain_events for up to 2s waiting for the deep event to arrive
        // AND the 250ms fs_debounce to elapse.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut fired = false;
        while Instant::now() < deadline {
            w.drain_events();
            if !matches!(w.take_fs_refresh(), watcher::FsRefresh::None) {
                fired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(fired, "recursive watch must fire on deeply-nested file creation");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watcher_prunes_heavy_dirs_keeps_source() {
        // The whole point of the pruned manual recursion: source dirs at every
        // depth are watched, but node_modules/.pnpm-store are never descended.
        let dir = tmp();
        fs::create_dir_all(dir.join("src/inner")).unwrap();
        fs::create_dir_all(dir.join("packages/app/node_modules/dep")).unwrap();
        fs::create_dir_all(dir.join(".pnpm-store/v3")).unwrap();
        let w = crate::watcher::Watchers::new(&dir);

        assert!(w.test_is_watching(&dir.join("src")), "source dir watched");
        assert!(w.test_is_watching(&dir.join("src/inner")), "nested source dir watched");
        assert!(w.test_is_watching(&dir.join("packages/app")), "monorepo package watched");
        // Pruned at every level — including a nested package's node_modules.
        assert!(!w.test_is_watching(&dir.join("packages/app/node_modules")),
            "nested node_modules must be pruned");
        assert!(!w.test_is_watching(&dir.join("packages/app/node_modules/dep")),
            "node_modules children must be pruned");
        assert!(!w.test_is_watching(&dir.join(".pnpm-store")),
            ".pnpm-store must be pruned");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watcher_watches_newly_created_dir() {
        // A dir created after startup must get its own watch (manual recursion
        // has no kernel-side auto-cover), so edits inside it still fire.
        let dir = tmp();
        let mut w = crate::watcher::Watchers::new(&dir);
        std::thread::sleep(Duration::from_millis(100));
        fs::create_dir_all(dir.join("new/deep")).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut wrote = false;
        let mut fired = false;
        while Instant::now() < deadline {
            w.drain_events();
            if !wrote && w.test_is_watching(&dir.join("new/deep")) {
                fs::write(dir.join("new/deep/f.txt"), b"x").unwrap();
                wrote = true;
            }
            if wrote && !matches!(w.take_fs_refresh(), watcher::FsRefresh::None) {
                fired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(wrote, "newly-created deep dir must become watched");
        assert!(fired, "edits in a newly-watched dir must fire fs_dirty");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watcher_polls_if_new_directory_cannot_be_watched() {
        let dir = tmp();
        let mut watchers = watcher::Watchers::new(&dir);
        watchers.on_dir_changed(&dir.join("vanished"));
        watchers.test_set_git_refresh_interval(Duration::ZERO);
        assert!(watchers.fallback_poll_due());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn watcher_fallback_poll_fires_after_interval() {
        let dir = tmp();
        let mut w = crate::watcher::Watchers::new(&dir);
        // Without this, fallback_poll_due returns false because watcher is Some.
        w.test_drop_watcher();
        // Shorten interval so we don't sleep 2s in tests.
        w.test_set_git_refresh_interval(Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(5));
        assert!(w.fallback_poll_due(),
            "fallback poll must fire when watcher is None and interval passed");
        // Immediately after firing, timer reset — second call must be false.
        assert!(!w.fallback_poll_due(),
            "fallback_poll_due must reset its timer on each fire");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watcher_debounce_storm_cap_fires() {
        // The fs debounce is trailing-edge; a sustained event storm (a build
        // writing every <250ms) used to postpone the refresh indefinitely.
        // Once events have been arriving for DEBOUNCE_MAX_WAIT the refresh
        // must fire even though the latest event is fresh.
        let dir = tmp();
        let mut w = crate::watcher::Watchers::new(&dir);
        let now = Instant::now();
        w.test_mark_fs_dirty_span(now - Duration::from_millis(1500), now);
        assert!(
            !matches!(w.take_fs_refresh(), watcher::FsRefresh::None),
            "storm cap must force a refresh");
        // A brand-new burst: neither the quiet gap nor the cap has elapsed.
        w.test_mark_fs_dirty_now();
        assert!(matches!(w.take_fs_refresh(), watcher::FsRefresh::None),
            "fresh burst must still debounce");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn watcher_watches_dir_renamed_within_tree() {
        // A rename arrives as Modify(Name), not Create/Remove. The renamed-in
        // path must be watched (edits inside it fire), and the moved-away
        // name's stale bookkeeping must be dropped so a later re-create under
        // that name gets a real watch instead of reading "already watched".
        let dir = tmp();
        fs::create_dir(dir.join("sub")).unwrap();
        let mut w = crate::watcher::Watchers::new(&dir);
        std::thread::sleep(Duration::from_millis(100));
        assert!(w.test_is_watching(&dir.join("sub")), "precondition: sub watched");

        fs::rename(dir.join("sub"), dir.join("moved")).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut wrote = false;
        let mut fired = false;
        while Instant::now() < deadline {
            w.drain_events();
            if !wrote
                && w.test_is_watching(&dir.join("moved"))
                && !w.test_is_watching(&dir.join("sub"))
            {
                fs::write(dir.join("moved/x.txt"), b"x").unwrap();
                wrote = true;
            }
            if wrote && !matches!(w.take_fs_refresh(), watcher::FsRefresh::None) {
                fired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(wrote, "renamed-in dir must become watched and the stale name dropped");
        assert!(fired, "edits inside a renamed-in dir must fire fs events");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_dir_tag_probed_lazily_on_render() {
        // Listing a directory must not probe every subdirectory for emptiness
        // (that's one opendir per child — a syscall storm on huge dirs); the
        // probe runs lazily for on-screen rows and is cached on the entry.
        let dir = tmp();
        fs::create_dir(dir.join("hollow")).unwrap();
        fs::write(dir.join("z.txt"), "x").unwrap();
        let mut app = App::new(dir.clone());
        let i = app.entries.iter().position(|e| e.name == "hollow").unwrap();
        assert_eq!(app.entries[i].item_count, None, "read_dir must not probe subdirs");

        let mut term = test_terminal();
        let snap = render_snapshot(&mut term, &mut app);
        assert!(snap.contains("empty"), "empty tag must render for the on-screen dir:\n{snap}");
        let i = app.entries.iter().position(|e| e.name == "hollow").unwrap();
        assert_eq!(app.entries[i].item_count, Some(0), "probe result cached on the entry");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_windowed_list_scrolls_selection_into_view() {
        // The commit list builds only on-screen rows; the offset it writes
        // back must keep the (variable-height) selected row fully visible.
        let dir = tmp();
        fs::write(dir.join("f"), "").unwrap();
        let mut app = App::new(dir.clone());
        app.git_mode.active = true;
        app.git_mode.commits = (0..40u8).map(|i| test_commit(i, "subject")).collect();
        app.git_mode.expanded = vec![false; 40];
        app.git_mode.files_cache = vec![None; 40];
        app.git_mode.rebuild_rows();
        let last = app.git_mode.rows.len() - 1;
        app.git_mode.state.select(Some(last));

        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();

        let off = app.git_mode.state.offset();
        assert!(off > 0, "selecting the last of 40 two-line commits must scroll (offset={off})");
        let h = app.git_mode.list_rect.height as usize;
        let used: usize = (off..=last).map(|i| app.git_mode.row_height(i) as usize).sum();
        assert!(used <= h, "selected row must be fully visible: {used} lines used of {h}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_scroll_keeps_context_row_around_cursor() {
        use crate::git::log::CommitFile;
        use crate::git_mode::{GitModeState, GitRow};

        // The 80-col test terminal uses the stacked layout: an 8-line commit
        // list holding four 2-line rows. The fixed 3-row scroll padding used
        // to eat that whole window, so every Down step landed the cursor on
        // the top visible row (and every Up step on the bottom one); the pad
        // must shrink to what fits so a mid-list cursor keeps at least one
        // context row on each side, and neither edge may push the cursor out
        // of the window.
        let dir = tmp();
        fs::write(dir.join("f"), "").unwrap();
        let mut app = App::new(dir.clone());
        app.git_mode.active = true;
        app.git_mode.commits = (0..40u8).map(|i| test_commit(i, "subject")).collect();
        app.git_mode.expanded = vec![false; 40];
        app.git_mode.files_cache = vec![None; 40];
        app.git_mode.rebuild_rows();
        let total = app.git_mode.rows.len();

        // Terminal lines the rows a..=b occupy (row_height is 2 for commit
        // rows, 1 for file rows) — the metric the scroll offset must respect.
        let visible_lines =
            |gm: &GitModeState, from: usize, to: usize| -> usize {
                (from..=to).map(|i| gm.row_height(i) as usize).sum()
            };

        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let h = app.git_mode.list_rect.height as usize;
        // The fixture must actually overflow the viewport, or the visibility
        // asserts are vacuous. Compare terminal lines to terminal lines — the
        // total content height, not the row count (mixed units).
        assert!(
            visible_lines(&app.git_mode, 0, total - 1) > h,
            "fixture must be taller than the {h}-line viewport to exercise scrolling",
        );

        // Scroll down through the whole list; the cursor must never leave the
        // window at either edge.
        for sel in 0..total {
            app.git_mode.state.select(Some(sel));
            term.draw(|f| draw(f, &mut app)).unwrap();
            let off = app.git_mode.state.offset();
            assert!(off <= sel, "Down at sel={sel}: cursor scrolled above the window (off={off})");
            if sel > 0 {
                assert!(off < sel, "Down at sel={sel} pinned the cursor to the top edge");
            }
            let used = visible_lines(&app.git_mode, off, sel);
            assert!(used <= h, "cursor must stay fully visible at sel={sel}: {used} of {h}");
        }

        // Scroll back up: the cursor itself must stay fully visible (a bare
        // `visible_lines(off, sel+1) <= h` passes vacuously on an empty range
        // when the cursor is scrolled clean above the window, so assert
        // `off <= sel` too), and keep the row below it visible for context.
        for sel in (0..total).rev() {
            app.git_mode.state.select(Some(sel));
            term.draw(|f| draw(f, &mut app)).unwrap();
            let off = app.git_mode.state.offset();
            assert!(off <= sel, "Up at sel={sel}: cursor scrolled above the window (off={off})");
            assert!(
                visible_lines(&app.git_mode, off, sel) <= h,
                "Up at sel={sel}: cursor not fully visible",
            );
            if sel + 1 < total {
                let used = visible_lines(&app.git_mode, off, sel + 1);
                assert!(used <= h, "Up at sel={sel} pinned the cursor to the bottom edge");
            }
        }

        // Mixed heights: expand the last commit so the bottom row is a 1-line
        // file row under 2-line commit rows — a tail the 8-line viewport can't
        // tile evenly. With the cursor on it, the selection-visibility floor
        // must outrank the fill-the-viewport cap, or the file row is clamped
        // right off the bottom edge (regression guard for the offset clamp).
        let n = app.git_mode.commits.len();
        app.git_mode.expanded[n - 1] = true;
        app.git_mode.files_cache[n - 1] = Some(vec![CommitFile {
            rel_path: "f.rs".into(),
            status: GitFileStatus::Modified,
            added: 1,
            removed: 0,
        }]);
        app.git_mode.rebuild_rows();
        let last = app.git_mode.rows.len() - 1;
        assert!(
            matches!(app.git_mode.rows[last], GitRow::File { .. }),
            "expanded last commit must put a 1-line file row at the bottom",
        );
        app.git_mode.state.select(Some(last));
        term.draw(|f| draw(f, &mut app)).unwrap();
        let off = app.git_mode.state.offset();
        let h = app.git_mode.list_rect.height as usize;
        let used = visible_lines(&app.git_mode, off, last);
        assert!(off <= last, "trailing file row scrolled above the window (off={off})");
        assert!(
            used <= h,
            "selected trailing 1-line file row must be fully visible, not clipped or \
             hidden: {used} of {h} (off={off})",
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn diff_handles_invalid_utf8_text_file() {
        // A text file with a stray invalid-UTF-8 byte (no NUL, so not binary)
        // must still produce a diff — strict read_to_string used to bail and
        // silently drop the whole diff view.
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "latin.txt", "cafe nights\n");
        fs::write(dir.join("latin.txt"), b"caf\xE9 nights forever\n").unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "latin.txt");
        app.state.select(Some(idx));
        app.update_preview_auto();

        assert!(app.preview.diff_mode, "modified file opens in diff mode");
        assert!(!app.preview.diff.view.is_empty(), "invalid-UTF-8 text must still diff");
        assert!(!app.preview.diff.hunks.is_empty(), "hunks must still build");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_git_op_shows_error_dialog() {
        // A failing stage/unstage/discard must surface the error-dialog
        // invariant instead of silently no-opping.
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\n");
        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)

        let ok = git::ops::run_git_on_file(
            &mut app, &["checkout", "HEAD", "--"], Path::new("no_such_file.rs"), false,
        );
        assert!(!ok, "checkout of a path not in HEAD must fail");
        assert!(app.dialog.error.is_some(), "failure must raise the error dialog");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn wheel_scroll_preserves_selection_and_keyboard_restores_focus() {
        for git_mode in [false, true] {
            let dir = tmp();
            for i in 0..80 {
                fs::write(dir.join(format!("f{i:02}.txt")), "content").unwrap();
            }
            let mut app = App::new(dir.clone());
            if git_mode {
                app.git_mode.active = true;
                app.git_mode.commits = (0..80u8).map(|i| test_commit(i, "subject")).collect();
                app.git_mode.expanded = vec![false; 80];
                app.git_mode.files_cache = vec![None; 80];
                app.git_mode.rebuild_rows();
                app.git_mode.state.select(Some(0));
            }
            let mut term = test_terminal();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let lr = if git_mode { app.git_mode.list_rect } else { app.list_rect };
            let preview = app.preview.content.clone();
            for _ in 0..40 {
                input::process_mouse(&mut app, mouse_at(MouseEventKind::ScrollDown, lr.x + 1, lr.y + 1));
                term.draw(|f| draw(f, &mut app)).unwrap();
            }
            let state = if git_mode { &app.git_mode.state } else { &app.state };
            assert_eq!(state.selected(), Some(0));
            assert!(state.offset() > 1, "wheel must scroll beyond the selection");
            assert_eq!(app.preview.content, preview);
            let offset = state.offset();
            input::process_mouse(&mut app, mouse_at(MouseEventKind::ScrollUp, lr.x + 1, lr.y + 1));
            term.draw(|f| draw(f, &mut app)).unwrap();
            let state = if git_mode { &app.git_mode.state } else { &app.state };
            assert_eq!(state.offset(), offset - 1);
            assert_eq!(state.selected(), Some(0));
            // Up at the first row must restore focus even without changing selection.
            if git_mode { app.git_mode_move(-1); } else { app.apply(Action::Up); }
            term.draw(|f| draw(f, &mut app)).unwrap();
            let state = if git_mode { &app.git_mode.state } else { &app.state };
            assert_eq!(state.offset(), 0);
            for _ in 0..40 {
                input::process_mouse(&mut app, mouse_at(MouseEventKind::ScrollDown, lr.x + 1, lr.y + 1));
            }
            if git_mode { app.git_mode_move(1); } else { app.apply(Action::Down); }
            term.draw(|f| draw(f, &mut app)).unwrap();
            let state = if git_mode { &app.git_mode.state } else { &app.state };
            assert_eq!(state.selected(), Some(1));
            assert!(state.offset() <= 1);
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    // ── M11: mouse handler guardrails ──────────────────────────────
    // These pin down the behavior of input::process_mouse so the verbatim
    // move from event::run cannot silently regress.

    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    fn mouse_at(kind: MouseEventKind, col: u16, row: u16) -> MouseEvent {
        MouseEvent { kind, column: col, row, modifiers: NONE }
    }

    #[test]
    fn mouse_down_on_sync_button_sets_pressed() {
        let dir = tmp();
        let mut app = App::new(dir.clone());
        // Simulate sync button rendered at (30,0..6,1) in an area outside list/preview.
        app.sync.rect = Rect::new(30, 0, 6, 1);
        app.list_rect = Rect::new(0, 2, 20, 20);
        app.preview.rect = Rect::new(20, 2, 60, 20);

        let redraw = input::process_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), 32, 0),
        );

        assert!(redraw, "sync button press should request redraw");
        assert_eq!(app.sel.pressed_button, Some(PressedButton::Sync));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mouse_up_on_sync_button_fires_sync() {
        let dir = tmp();
        git_init(&dir);
        let mut app = App::new(dir.clone());
        app.git.branch = Some("main".into());
        app.git.ahead_behind = Some((1, 0));
        app.sync.rect = Rect::new(30, 0, 6, 1);
        app.list_rect = Rect::new(0, 2, 20, 20);
        app.preview.rect = Rect::new(20, 2, 60, 20);
        app.sel.pressed_button = Some(PressedButton::Sync);

        let redraw = input::process_mouse(
            &mut app,
            mouse_at(MouseEventKind::Up(MouseButton::Left), 32, 0),
        );

        assert!(redraw, "sync button release should request redraw");
        assert_eq!(app.sel.pressed_button, None);
        assert!(app.sync.pending.is_some(), "Action::GitSync must set sync.pending");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mouse_up_outside_sync_cancels() {
        let dir = tmp();
        let mut app = App::new(dir.clone());
        app.sync.rect = Rect::new(30, 0, 6, 1);
        app.list_rect = Rect::new(0, 2, 20, 20);
        app.preview.rect = Rect::new(20, 2, 60, 20);
        app.sel.pressed_button = Some(PressedButton::Sync);

        let redraw = input::process_mouse(
            &mut app,
            mouse_at(MouseEventKind::Up(MouseButton::Left), 0, 23),
        );

        assert!(redraw, "Up while pressed still requests redraw");
        assert_eq!(app.sel.pressed_button, None, "pressed cleared by Up");
        assert!(app.sync.pending.is_none(), "sync must NOT fire when Up is off-button");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mouse_click_on_list_row_selects_entry() {
        let dir = tmp();
        fs::write(dir.join("a.txt"), "").unwrap();
        fs::write(dir.join("b.txt"), "").unwrap();
        fs::write(dir.join("c.txt"), "").unwrap();
        let mut app = App::new(dir.clone());
        // Render so rects are populated.
        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let list_rect = app.list_rect;
        assert!(list_rect.height >= 3, "precondition: list_rect covers rows");

        // Click row 2 inside the list.
        let row = list_rect.y + 2;
        input::process_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), list_rect.x + 2, row),
        );

        assert_eq!(app.state.selected(), Some(2), "third row must be selected");
        fs::remove_dir_all(&dir).unwrap();
    }

    // The list now renders only its visible window and writes the scroll offset
    // back into `state`; a click far down the list must still map to the right
    // entry through that offset.
    #[test]
    fn large_list_click_maps_through_scroll_offset() {
        let dir = tmp();
        for i in 0..100 {
            fs::write(dir.join(format!("f{i:03}.txt")), "").unwrap();
        }
        let mut app = App::new(dir.clone());
        let mut term = test_terminal();
        for _ in 0..60 {
            app.apply(Action::Down);
        }
        term.draw(|f| draw(f, &mut app)).unwrap();

        let sel = app.state.selected().unwrap();
        let off = app.state.offset();
        let h = app.list_rect.height as usize;
        assert!(off > 0, "a far-down selection must scroll the window (offset={off})");
        assert!(off <= sel && sel < off + h, "selected {sel} must be in window at offset {off}");

        // Click the top visible row → selects the first windowed entry (`off`).
        let list_rect = app.list_rect;
        input::process_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), list_rect.x + 2, list_rect.y),
        );
        assert_eq!(app.state.selected(), Some(off), "click maps row→entry through the offset");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mouse_click_on_directory_toggles_expansion() {
        let dir = tmp();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/inside.txt"), "").unwrap();
        fs::write(dir.join("z.txt"), "").unwrap();
        let mut app = App::new(dir.clone());
        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();

        let sub_idx = app.entries.iter().position(|e| e.name == "sub").unwrap();
        assert!(!app.entries[sub_idx].expanded, "precondition: collapsed");

        let sv = app.staged_visual_len();
        let row_in_list = sub_idx + sv;
        let list_rect = app.list_rect;
        let row = list_rect.y + (row_in_list - app.state.offset()) as u16;
        input::process_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), list_rect.x + 2, row),
        );
        assert_eq!(app.state.selected(), Some(row_in_list), "row must be selected");
        assert!(app.entries[sub_idx].expanded, "dir must expand on click");

        term.draw(|f| draw(f, &mut app)).unwrap();
        input::process_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), list_rect.x + 2, row),
        );
        assert!(!app.entries[sub_idx].expanded, "dir must collapse on second click");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mouse_scroll_down_on_preview_advances_scroll() {
        let dir = tmp();
        let long: String = (0..200).map(|i| format!("line {i}\n")).collect();
        fs::write(dir.join("long.txt"), &long).unwrap();
        let mut app = App::new(dir.clone());
        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let before = app.preview.scroll;

        let px = app.preview.rect.x + 2;
        let py = app.preview.rect.y + 2;
        input::process_mouse(&mut app, mouse_at(MouseEventKind::ScrollDown, px, py));

        assert!(app.preview.scroll >= before + 1,
            "ScrollDown on preview must advance scroll (before={before}, after={})",
            app.preview.scroll);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mouse_click_on_hunk_button_sets_pressed_stage() {
        let dir = tmp();
        git_init(&dir);
        let orig: String = (0..30).map(|i| format!("line {i}\n")).collect();
        git_commit_file(&dir, "a.rs", &orig);
        let modified: String = (0..30).map(|i| if i == 5 {
            "line 5 CHANGED\n".to_string()
        } else {
            format!("line {i}\n")
        }).collect();
        fs::write(dir.join("a.rs"), &modified).unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        let idx = unstaged_idx(&app, "a.rs");
        app.state.select(Some(idx));
        app.update_preview_auto();
        assert!(app.preview.diff_mode, "precondition: diff mode");

        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        assert!(!app.hunk_button_rects.is_empty(),
            "precondition: hunk buttons rendered");
        let btn = app.hunk_button_rects[0].stage_rect;
        let (cx, cy) = (btn.x + btn.width / 2, btn.y);

        input::process_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), cx, cy),
        );

        assert_eq!(app.sel.pressed_button, Some(PressedButton::Stage(0)),
            "Stage hunk button press must set PressedButton::Stage(0)");
        fs::remove_dir_all(&dir).unwrap();
    }

    // ── Global search UI rendering tests ─────────────────────────

    /// Collect all cells whose style bg equals `C_SEARCH_HL_BG`, as visible
    /// contiguous strings per row. One line with two matches returns two
    /// separate strings. Adjacent non-highlight gaps split runs.
    fn collect_search_highlights(
        term: &Terminal<ratatui::backend::TestBackend>,
    ) -> Vec<String> {
        let buf = term.backend().buffer();
        let mut out = Vec::new();
        for y in 0..buf.area().height {
            let mut run = String::new();
            for x in 0..buf.area().width {
                let cell = &buf[(x, y)];
                let is_hl = cell.style().bg == Some(C_SEARCH_HL_BG);
                if is_hl {
                    run.push_str(cell.symbol());
                } else if !run.is_empty() {
                    out.push(std::mem::take(&mut run));
                }
            }
            if !run.is_empty() {
                out.push(run);
            }
        }
        out
    }

    /// Drive the search state to a known configuration without relying on
    /// the debouncer / worker thread. Used by pure UI render tests.
    fn seed_search(app: &mut App, query: &str, results: Vec<search::SearchHit>) {
        app.search.active = true;
        app.search.query = query.to_owned();
        app.search.cursor = query.len();
        app.search.set_results(results);
        app.search.truncated = false;
        app.search.selected = 0;
        app.search.scroll = 0;
        app.search.running = false;
        app.search.cwd_at_spawn = Some(app.cwd.clone());
    }

    #[test]
    fn overlay_folder_hit_highlights_basename_not_prefix() {
        let dir = tmp();
        fs::create_dir_all(dir.join("src/ui/search")).unwrap();
        let mut app = App::new(dir.clone());
        seed_search(
            &mut app, "search",
            vec![search::SearchHit::Folder {
                rel_path: "src/ui/search".into(),
                match_range: (0, 6), // basename-relative
            }],
        );
        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let runs = collect_search_highlights(&term);
        // Highlight must cover exactly "search" — the BASENAME — not "src/ui".
        assert_eq!(runs, vec!["search"],
            "folder hit highlight must cover the matched basename, got {:?}", runs);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overlay_line_hit_highlights_all_matches_on_line() {
        let dir = tmp();
        fs::write(dir.join("a.txt"), "foo bar foo baz foo\n").unwrap();
        let mut app = App::new(dir.clone());
        seed_search(
            &mut app, "foo",
            vec![search::SearchHit::Line {
                text_offset: 0,
                rel_path: "a.txt".into(),
                line_no: 1,
                text: "foo bar foo baz foo".into(),
                match_ranges: vec![(0, 3), (8, 11), (16, 19)],
            }],
        );
        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let runs = collect_search_highlights(&term);
        assert_eq!(runs, vec!["foo", "foo", "foo"],
            "overlay must highlight all three 'foo' matches on the line, got {:?}", runs);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_persistent_highlights_cover_all_line_matches() {
        let dir = tmp();
        fs::write(dir.join("repeat.txt"), "foo foo foo\n").unwrap();
        let mut app = App::new(dir.clone());
        // After closing the search overlay, persistent highlights are driven
        // by `has_persistent_results` — needs query + results + cwd match.
        app.search.query = "foo".into();
        app.search.cwd_at_spawn = Some(app.cwd.clone());
        app.search.set_results(vec![search::SearchHit::Line {
            text_offset: 0,
            rel_path: "repeat.txt".into(),
            line_no: 1,
            text: "foo foo foo".into(),
            match_ranges: vec![(0, 3), (4, 7), (8, 11)],
        }]);
        // Select the file so preview renders it.
        let idx = app.entries.iter().position(|e| e.name == "repeat.txt").unwrap();
        app.state.select(Some(idx));
        app.update_preview_auto();

        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let runs = collect_search_highlights(&term);
        // Each of the three 'foo' occurrences gets its own highlighted run.
        assert_eq!(runs, vec!["foo", "foo", "foo"],
            "preview persistent highlight must cover every match on the line, got {:?}", runs);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overlay_long_line_match_shifts_into_view() {
        let dir = tmp();
        // Build a line where the match sits far past the right edge of an
        // 80-col overlay. The rendered row should shift so the match becomes
        // visible, introducing an ellipsis prefix.
        let prefix = "a".repeat(200);
        let needle = "NEEDLE";
        let line_text = format!("{prefix}{needle}");
        let match_start = prefix.len();
        let match_end = match_start + needle.len();
        fs::write(dir.join("long.txt"), &line_text).unwrap();

        let mut app = App::new(dir.clone());
        seed_search(
            &mut app, needle,
            vec![search::SearchHit::Line {
                text_offset: 0,
                rel_path: "long.txt".into(),
                line_no: 1,
                text: line_text.clone(),
                match_ranges: vec![(match_start, match_end)],
            }],
        );
        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let runs = collect_search_highlights(&term);
        assert_eq!(runs, vec!["NEEDLE"],
            "overlay should shift long lines so the match is visible, got {:?}", runs);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overlay_line_hit_preserves_highlight_starting_in_whitespace() {
        // A match that begins inside the leading whitespace MUST still render.
        // Historically `saturating_sub` after trim_start could crush the range.
        let dir = tmp();
        let raw = "    hello";
        fs::write(dir.join("w.txt"), raw).unwrap();
        let mut app = App::new(dir.clone());
        seed_search(
            &mut app, "  ",
            vec![search::SearchHit::Line {
                text_offset: 0,
                rel_path: "w.txt".into(),
                line_no: 1,
                text: raw.into(),
                match_ranges: vec![(0, 2)], // matches the first two spaces
            }],
        );
        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let runs = collect_search_highlights(&term);
        assert_eq!(runs, vec!["  "],
            "highlight that starts in leading whitespace must survive, got {:?}", runs);
        fs::remove_dir_all(&dir).unwrap();
    }

    // -- git mode --

    /// Pump the event-loop dance: begin a commit load, run it inline, finish.
    fn git_mode_sync_load(app: &mut App) {
        app.enter_git_mode();
        if app.git_mode.pending_spawn {
            let root = app.git.repo_root.clone().unwrap();
            let tx = app.git_mode.begin_load();
            let commits = git::load_commits(&root, git_mode::GIT_MODE_COMMIT_LIMIT);
            tx.send(commits).unwrap();
            assert!(app.git_mode.try_finish_load());
            app.git_mode_refresh_preview();
        }
    }

    /// Drive one queued commit file-list load through the same begin/send/drain
    /// handoff as the event loop, but run the worker body inline for determinism.
    fn git_mode_sync_file_load(app: &mut App) {
        let (oid, tx) = app
            .git_mode
            .begin_file_load()
            .expect("an expansion must queue a file-list load");
        let root = app.git.repo_root.clone().unwrap();
        let repo = git2::Repository::open(root).unwrap();
        let files = git::load_commit_files(&repo, oid);
        tx.send((oid, files)).unwrap();
        assert!(app.git_mode.try_finish_load());
    }

    /// Drive one queued working-header preview through its generation-tagged
    /// worker handoff, running the worker body inline for determinism.
    fn git_mode_sync_working_preview(app: &mut App) {
        let (staged, generation, tx) = app
            .git_mode
            .begin_working_preview()
            .expect("a working-header refresh must queue a combined diff");
        let root = app.git.repo_root.clone().unwrap();
        let repo = git2::Repository::open(root).unwrap();
        let side = if staged {
            git::WorkingSide::Staged
        } else {
            git::WorkingSide::Unstaged
        };
        let result = git::load_working_full_diff(&repo, side);
        tx.send((generation, staged, result)).unwrap();
        assert!(app.try_finish_git_mode_working_preview());
    }

    #[test]
    fn git_mode_loads_commits_and_selects_first() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\n");
        git_commit_file(&dir, "b.rs", "two\n");

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        git_mode_sync_load(&mut app);

        assert!(app.git_mode.active);
        // Two real commits + the initial empty commit = 3.
        assert_eq!(app.git_mode.commits.len(), 3);
        assert_eq!(app.git_mode.state.selected(), Some(0));
        // Newest commit sits at the top — b.rs was added last.
        assert!(
            app.git_mode.commits[0].subject == "c"
                || app.git_mode.commits[0].subject.starts_with('c'),
            "unexpected head subject: {}",
            app.git_mode.commits[0].subject
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_initial_focus_skips_working_nodes() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\n");
        // Dirty the tree both ways → a staged and an unstaged pseudo-node sit
        // above the real commits on entry.
        fs::write(dir.join("a.rs"), "two\n").unwrap();
        git_run(&dir, &["add", "a.rs"]);
        fs::write(dir.join("b.rs"), "fresh\n").unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        git_mode_sync_load(&mut app);

        // The working nodes are present (and topmost)...
        assert!(app.git_mode.staged.is_some() && app.git_mode.unstaged.is_some());
        assert!(matches!(
            app.git_mode.rows.first(),
            Some(git_mode::GitRow::Working { .. })
        ));
        // ...but initial focus is on the first real commit, never a working node.
        assert!(
            matches!(
                app.git_mode.current_row(),
                Some(git_mode::GitRow::Commit { .. })
            ),
            "entry focus must land on the first commit, not the uncommitted-changes nodes"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_working_toggle_does_not_invalidate_unchanged_preview() {
        let dir = tmp();
        fs::write(dir.join("f"), "").unwrap();
        let mut app = App::new(dir.clone());
        app.git_mode.active = true;
        app.git_mode.unstaged = crate::git_mode::WorkingNode::rebuilt(
            (0..150)
                .map(|i| crate::git::log::CommitFile {
                    rel_path: format!("src/file-{i}.rs"),
                    status: GitFileStatus::Modified,
                    added: 1,
                    removed: 1,
                })
                .collect(),
            None,
        );
        app.git_mode.rebuild_rows();
        let header = app.git_mode.working_header_index(false).unwrap();
        app.git_mode.state.select(Some(header));

        // Stand in for the combined working diff already displayed on the
        // right. Expansion must only rebuild the left-side row tree: marking
        // this dirty makes the next event-loop iteration synchronously rebuild
        // the combined 150-file diff even though its selection did not change.
        app.git_mode.preview_dirty = false;
        app.git_mode_toggle();

        assert!(app.git_mode.unstaged.as_ref().unwrap().expanded);
        assert_eq!(app.git_mode.state.selected(), Some(header));
        assert!(
            !app.git_mode.preview_dirty,
            "expanding an unchanged working header must reuse its displayed diff"
        );
        assert_eq!(
            app.git_mode
                .rows
                .iter()
                .filter(|row| matches!(row, git_mode::GitRow::WorkingFile { .. }))
                .count(),
            151,
            "all files plus their shared src directory must still be expanded"
        );

        app.git_mode_toggle();
        assert!(!app.git_mode.unstaged.as_ref().unwrap().expanded);
        assert!(!app.git_mode.preview_dirty);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_working_header_preview_is_queued_not_built_on_flush() {
        let dir = tmp();
        fs::write(dir.join("f"), "").unwrap();
        let mut app = App::new(dir.clone());
        app.git_mode.active = true;
        app.git_mode.unstaged = crate::git_mode::WorkingNode::rebuilt(
            (0..150)
                .map(|i| crate::git::log::CommitFile {
                    rel_path: format!("src/file-{i}.rs"),
                    status: GitFileStatus::Modified,
                    added: 1,
                    removed: 1,
                })
                .collect(),
            None,
        );
        app.git_mode.rebuild_rows();
        let header = app.git_mode.working_header_index(false).unwrap();
        app.git_mode.state.select(Some(header));

        app.git_mode_refresh_preview();

        assert!(
            app.git_mode.working_preview_pending(),
            "flush must leave the combined diff queued for an off-thread worker"
        );
        assert!(app.git_mode.loading, "queued preview must drive the header spinner");
        assert_eq!(app.preview.placeholder, Some("(loading diff…)"));
        assert!(
            app.preview.diff.view.is_empty(),
            "no DiffLoadResult may be applied during the UI-thread flush"
        );
        let (staged, _, _) = app
            .git_mode
            .begin_working_preview()
            .expect("request must remain spawnable after the placeholder draw");
        assert!(!staged);
        app.git_mode.cancel_working_preview();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_working_preview_rejects_stale_delivery_and_applies_fresh() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "staged.rs", "one\n");
        fs::write(dir.join("staged.rs"), "two\n").unwrap();
        git_run(&dir, &["add", "staged.rs"]);
        fs::write(dir.join("unstaged.rs"), "fresh\n").unwrap();

        let mut app = App::new(dir.clone());
        app.load_git_status();
        app.enter_git_mode();
        let unstaged_header = app.git_mode.working_header_index(false).unwrap();
        let staged_header = app.git_mode.working_header_index(true).unwrap();
        app.git_mode.state.select(Some(unstaged_header));
        app.git_mode_refresh_preview();
        let (staged, generation, tx) = app.git_mode.begin_working_preview().unwrap();
        assert!(!staged);
        let repo = git2::Repository::open(&dir).unwrap();
        let result = git::load_working_full_diff(&repo, git::WorkingSide::Unstaged);

        // Both gates are stale: the generation is wrong and selection moved to
        // the other side's header. The delivered result must not reach Preview.
        app.git_mode.state.select(Some(staged_header));
        tx.send((generation.wrapping_add(1), staged, result.clone()))
            .unwrap();
        assert!(app.try_finish_git_mode_working_preview());
        assert!(
            app.preview.diff.view.is_empty(),
            "stale working result must not splice into the current preview"
        );

        app.git_mode.state.select(Some(unstaged_header));
        app.git_mode_refresh_preview();
        let (fresh_side, fresh_generation, fresh_tx) =
            app.git_mode.begin_working_preview().unwrap();
        fresh_tx
            .send((fresh_generation, fresh_side, result))
            .unwrap();
        assert!(app.try_finish_git_mode_working_preview());
        assert!(
            app.preview.diff.view.iter().any(|line| matches!(
                line.kind,
                crate::git::diff::DiffLineKind::FileHeader
            )),
            "current generation on the selected side must apply normally"
        );
        assert_eq!(app.preview.placeholder, None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_expand_commit_loads_files_asynchronously_and_preserves_selection() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "src/a.rs", "one\n");
        git_commit_file(&dir, "src/b.rs", "two\n");

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        git_mode_sync_load(&mut app);

        let target_oid = app.git_mode.commits[0].oid;
        let selected_oid = app.git_mode.commits[1].oid;
        let before = app.git_mode.rows.len();
        let started = std::time::Instant::now();
        app.git_mode_toggle(); // state flip only; no libgit2 diff callbacks
        assert!(
            started.elapsed() < std::time::Duration::from_millis(50),
            "expansion must return immediately without loading commit files"
        );
        assert!(app.git_mode.expanded[0]);
        assert!(app.git_mode.files_cache[0].is_none());
        assert_eq!(
            app.git_mode.rows.len(),
            before,
            "no file rows appear before the async result lands"
        );
        assert!(app.git_mode.loading, "expansion must show the header spinner");
        let mut term = test_terminal();
        let snapshot = render_snapshot(&mut term, &mut app);
        assert!(
            snapshot.contains("loading log"),
            "the git-mode header must expose the visible loading state"
        );

        // Start the queued load, then move selection to a later commit. Inserting
        // target rows shifts indexes, so only RowIdentity-based reselect keeps it.
        let (load_oid, tx) = app.git_mode.begin_file_load().unwrap();
        assert_eq!(load_oid, target_oid);
        let selected_header = app.git_mode.commit_header_index(1).unwrap();
        app.git_mode.state.select(Some(selected_header));
        let repo = git2::Repository::open(&dir).unwrap();
        let files = git::load_commit_files(&repo, load_oid);
        tx.send((load_oid, files)).unwrap();
        assert!(app.git_mode.try_finish_load());
        assert!(!app.git_mode.loading);
        let current_oid = match app.git_mode.current_row() {
            Some(git_mode::GitRow::Commit { ci }) => app.git_mode.commits[*ci].oid,
            _ => panic!("selection must remain on the later commit header"),
        };
        assert_eq!(current_oid, selected_oid);

        let has_file = app.git_mode.rows.iter().any(|row| {
            matches!(row, git_mode::GitRow::File { ci: 0, entry } if !entry.is_dir && entry.rel_path.ends_with("b.rs"))
        });
        assert!(has_file, "arrival must splice b.rs under the expanded commit");

        // Cached semantics: collapse and re-expand without another request.
        let target_header = app.git_mode.commit_header_index(0).unwrap();
        app.git_mode.state.select(Some(target_header));
        app.git_mode_toggle();
        app.git_mode_toggle();
        assert!(!app.git_mode.loading);
        assert!(app.git_mode.files_cache[0].is_some());
        assert!(app.git_mode.rows.iter().any(
            |row| matches!(row, git_mode::GitRow::File { ci: 0, .. })
        ));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_collapse_during_file_load_clears_loading() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\n");
        let mut app = App::new(dir.clone());
        app.load_git_status();
        git_mode_sync_load(&mut app);

        app.git_mode_toggle();
        let (oid, tx) = app.git_mode.begin_file_load().unwrap();
        assert!(app.git_mode.loading);
        app.git_mode_toggle(); // collapse the same commit before delivery

        assert!(!app.git_mode.loading);
        assert!(app.git_mode.files_cache[0].is_none());
        assert!(
            tx.send((
                oid,
                vec![crate::git::log::CommitFile {
                    rel_path: "stale.rs".to_owned(),
                    status: GitFileStatus::Modified,
                    added: 1,
                    removed: 1,
                }],
            ))
            .is_ok(),
            "cancelled workers retain their slot until delivery"
        );
        assert!(app.git_mode.try_finish_load());
        assert!(app.git_mode.files_cache[0].is_none());
        assert!(app.git_mode.rows.iter().all(
            |row| !matches!(row, git_mode::GitRow::File { ci: 0, .. })
        ));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_exit_restores_normal_preview() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\n");

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        git_mode_sync_load(&mut app);
        assert!(app.git_mode.active);

        app.exit_git_mode();
        assert!(!app.git_mode.active);
        // Preview state should be clean (no leftover commit diff).
        assert!(app.preview.diff.view.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_file_selection_loads_single_file_diff() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\ntwo\nthree\n");
        // Change the file in a new commit so the file diff has multiple hunks.
        git_commit_file(&dir, "a.rs", "ONE\ntwo\nTHREE\nfour\n");

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        assert!(!app.preview.diff_mode, "the main browser shows a clean file");
        git_mode_sync_load(&mut app);

        // HEAD is the commit that modified a.rs — expand it.
        app.git_mode_toggle();
        git_mode_sync_file_load(&mut app);
        // Move selection to the file row.
        let file_idx = app.git_mode.rows.iter().position(|r| {
            matches!(r, git_mode::GitRow::File { entry, .. } if !entry.is_dir)
        });
        assert!(file_idx.is_some(), "should have a file row after expansion");
        app.git_mode.state.select(file_idx);
        app.git_mode_refresh_preview();

        // Right pane should now hold a diff for that file, scrolled near the
        // first hunk.
        assert!(!app.preview.diff.view.is_empty(), "diff view must populate");
        let [first, second] = app.preview.diff.hunk_starts[..] else {
            panic!("expected two hunks");
        };
        assert_eq!(app.preview.scroll, first.saturating_sub(1));

        let next = crossterm::event::KeyEvent::new(KeyCode::Char('n'), NONE);
        let previous = crossterm::event::KeyEvent::new(KeyCode::Char('N'), SHIFT);
        input::process_key(&mut app, next);
        assert_eq!(app.preview.scroll, second - 1);
        input::process_key(&mut app, previous);
        assert_eq!(app.preview.scroll, first.saturating_sub(1));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_commit_diff_shows_only_hunks() {
        let dir = tmp();
        git_init(&dir);
        // 50-line file: lines "line 01", "line 02", ..., "line 50".
        let original: String = (1..=50)
            .map(|i| format!("line {:02}\n", i))
            .collect();
        git_commit_file(&dir, "f.txt", &original);
        // Change only line 25.
        let modified: String = (1..=50)
            .map(|i| {
                if i == 25 {
                    "line 25 EDITED\n".to_owned()
                } else {
                    format!("line {:02}\n", i)
                }
            })
            .collect();
        git_commit_file(&dir, "f.txt", &modified);

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        git_mode_sync_load(&mut app);
        // HEAD (the edit commit) is auto-selected at index 0. Stay on the
        // commit row so the preview reflects the combined commit diff.
        app.git_mode_refresh_preview();

        let view = &app.preview.diff.view;
        // Hunks-only: tight view, not the whole 50-line file.
        assert!(
            view.len() < 20,
            "expected hunks-only combined view (< 20 rows), got {}",
            view.len()
        );
        // At least one add + one remove for the edited line.
        assert!(
            view.iter().any(|l| l.kind == crate::git::DiffLineKind::Added),
            "expected an Added line"
        );
        assert!(
            view.iter().any(|l| l.kind == crate::git::DiffLineKind::Removed),
            "expected a Removed line"
        );
        // At least one HunkHeader to mark the hunk.
        assert!(
            view.iter().any(|l| l.kind == crate::git::DiffLineKind::HunkHeader),
            "expected a HunkHeader"
        );
        // Far-away unchanged lines must NOT appear in the view.
        let rendered: String = view
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.text()))
            .collect();
        assert!(
            !rendered.contains("line 01"),
            "far-away line 01 should not appear in hunk-only view; view was:\n{}",
            rendered
        );
        assert!(
            !rendered.contains("line 50"),
            "far-away line 50 should not appear in hunk-only view; view was:\n{}",
            rendered
        );
        // The edited line must appear.
        assert!(
            rendered.contains("line 25 EDITED"),
            "edited content must appear in view; view was:\n{}",
            rendered
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_single_file_diff_shows_whole_file() {
        let dir = tmp();
        git_init(&dir);
        let original: String = (1..=50).map(|i| format!("line {:02}\n", i)).collect();
        git_commit_file(&dir, "f.txt", &original);
        let modified: String = (1..=50)
            .map(|i| {
                if i == 25 {
                    "line 25 EDITED\n".to_owned()
                } else {
                    format!("line {:02}\n", i)
                }
            })
            .collect();
        git_commit_file(&dir, "f.txt", &modified);

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        git_mode_sync_load(&mut app);
        // Expand HEAD, pick the file row — this is the single-file focus path.
        app.git_mode_toggle();
        git_mode_sync_file_load(&mut app);
        let file_idx = app.git_mode.rows.iter().position(|r| {
            matches!(r, git_mode::GitRow::File { entry, .. } if !entry.is_dir)
        });
        app.git_mode.state.select(file_idx);
        app.git_mode_refresh_preview();

        let view = &app.preview.diff.view;
        assert!(
            view.len() >= 50,
            "single-file focus should show whole 50-line file, got {}",
            view.len()
        );
        assert!(
            view.iter().any(|l| l.kind == crate::git::DiffLineKind::HunkHeader),
            "whole-file view must still mark the hunk with a HunkHeader"
        );
        let rendered: String = view
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.text()))
            .collect();
        for marker in ["line 01", "line 50", "line 25 EDITED"] {
            assert!(
                rendered.contains(marker),
                "whole-file view must contain {marker}; view was:\n{rendered}"
            );
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    // A commit's combined diff (every file's diff back-to-back in one view) must
    // syntax-highlight each file in its own language, lazily and per file — the
    // old single shared highlighter held no content here, so the combined view
    // rendered with no syntax colors at all.
    #[test]
    fn git_mode_combined_diff_highlights_each_file_per_language() {
        let dir = tmp();
        git_init(&dir);
        // Baseline: two files in different languages.
        git_commit_file(&dir, "a.rs", "fn old() {}\n");
        git_commit_file(&dir, "b.py", "def old():\n    pass\n");
        // One commit that edits BOTH → the combined diff has two file segments.
        fs::write(dir.join("a.rs"), "fn renamed() { let x = 1; }\n").unwrap();
        fs::write(dir.join("b.py"), "def renamed():\n    return 2\n").unwrap();
        git_run(&dir, &["add", "a.rs", "b.py"]);
        git_run(&dir, &["commit", "-m", "edit both", "-q"]);

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        git_mode_sync_load(&mut app);
        // HEAD (the two-file edit) is auto-selected → combined commit diff.
        app.git_mode_refresh_preview();

        // One highlight segment per file, ordered and non-overlapping in the view.
        let segs = &app.preview.diff.segs;
        assert_eq!(segs.len(), 2, "combined diff should have one segment per file");
        assert!(segs[0].name.ends_with("a.rs"), "first segment is a.rs, got {}", segs[0].name);
        assert!(segs[1].name.ends_with("b.py"), "second segment is b.py, got {}", segs[1].name);
        assert!(segs[0].view_end <= segs[1].view_start, "segments must not overlap");
        // Lazy: nothing is highlighted until a file scrolls on screen.
        assert!(!segs[0].hl_inited && !segs[1].hl_inited, "segments start un-highlighted");

        // Drive highlighting the way the event loop does, across the whole view.
        let total = app.preview.diff.view.len();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        app.preview.diff.advance_visible_highlights(0, total, deadline, || true);

        // Both files are now highlighted in their own language (new side populated).
        for s in &app.preview.diff.segs {
            assert!(s.hl_inited, "segment {} must be inited after the pass", s.name);
            assert!(!s.hl_new.is_empty(), "segment {} new side must be highlighted", s.name);
        }

        // A changed (Added) row maps back to the right file's highlighter.
        let view = app.preview.diff.view.clone();
        let added_idx = view
            .iter()
            .position(|l| l.kind == crate::git::DiffLineKind::Added)
            .expect("combined diff has an added line");
        let new_lineno = view[added_idx].new_lineno.expect("added row carries a new line number");
        let seg = app
            .preview
            .diff
            .seg_for_view(added_idx)
            .expect("added row has an owning segment");
        assert!(
            seg.hl_new.get(new_lineno - 1).is_some_and(|spans| !spans.is_empty()),
            "the added line's highlight resolves through its file segment"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_enter_on_file_exits_and_selects() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "src/a.rs", "one\ntwo\n");
        git_commit_file(&dir, "src/a.rs", "one\nTWO\n");
        fs::write(dir.join("src/0.rs"), "first file\n").unwrap();
        fs::create_dir_all(dir.join("elsewhere/src")).unwrap();
        fs::write(dir.join("elsewhere/src/a.rs"), "unrelated\n").unwrap();

        for (cwd, expected) in [
            (dir.clone(), "src/a.rs"),
            (dir.join("src"), "a.rs"),
            (dir.join("elsewhere"), "src"),
        ] {
            let mut app = App::new(cwd.clone());
            app.load_git_status();
            git_mode_sync_load(&mut app);
            app.git_mode_toggle();
            git_mode_sync_file_load(&mut app);
            let file = app.git_mode.rows.iter().position(|row| {
                matches!(row, git_mode::GitRow::File { entry, .. } if entry.rel_path == "src/a.rs")
            }).expect("expanded commit contains src/a.rs");
            app.git_mode.state.select(Some(file));

            let enter = crossterm::event::KeyEvent::new(KeyCode::Enter, NONE);
            input::process_key(&mut app, enter);
            assert!(!app.git_mode.active, "Enter must return to the file browser");
            assert_eq!(app.selected_entry().unwrap().path, Path::new(expected), "cwd {cwd:?}");
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Commit `content` to `rel` with a custom multi-paragraph message.
    fn git_commit_file_with_message(dir: &std::path::Path, rel: &str, content: &str, msgs: &[&str]) {
        let abs = dir.join(rel);
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&abs, content).unwrap();
        let mut cmd = std::process::Command::new("git");
        cmd.arg("add").arg(rel).current_dir(dir);
        assert!(cmd.status().map_or(false, |s| s.success()), "git add failed");
        let mut cmd = std::process::Command::new("git");
        cmd.arg("commit").arg("-q").current_dir(dir);
        for m in msgs {
            cmd.arg("-m").arg(m);
        }
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        assert!(cmd.status().map_or(false, |s| s.success()), "git commit failed");
    }

    #[test]
    fn git_mode_inner_header_collapses_long_message_with_toggle() {
        let dir = tmp();
        git_init(&dir);
        let subject = "Refactor search: dedupe preview overlay and drop redundant state";
        let body_para1 = "The previous implementation kept two copies of the highlight ranges — one for the overlay row and one for the preview pane — which drifted out of sync whenever the user toggled match-case mid-search.";
        let body_para2 = "This change unifies them behind a single SearchHit vector and collapses the overlay/preview rendering paths.";
        git_commit_file_with_message(&dir, "a.rs", "x\n", &[subject, body_para1, body_para2]);

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        git_mode_sync_load(&mut app);

        let mut term = test_terminal();

        // ── Default: collapsed ──────────────────────────────────────
        let snap = render_snapshot(&mut term, &mut app);
        assert!(snap.contains("Refactor"),
            "subject must be present in collapsed state, got:\n{snap}");
        // A "Show more" toggle must render with a count of hidden lines.
        assert!(snap.contains("Show") && snap.contains("more"),
            "collapsed header must show a [ Show N more ] button, got:\n{snap}");
        // Words from paragraph 2 must NOT be visible yet (below the fold).
        assert!(!snap.contains("unifies"),
            "paragraph 2 must be hidden behind the toggle, got:\n{snap}");
        // And the button rect was registered for clicks.
        assert!(app.git_mode.header_button_rect.is_some(),
            "header button rect must be set while collapsible");

        // ── Toggle → expanded ──────────────────────────────────────
        app.git_mode_toggle_message();
        let snap = render_snapshot(&mut term, &mut app);
        assert!(snap.contains("unifies"),
            "paragraph 2 must be visible after expanding, got:\n{snap}");
        assert!(snap.contains("Show") && snap.contains("less"),
            "expanded header must offer a [ Show less ] button, got:\n{snap}");

        // ── Toggle again → collapsed ───────────────────────────────
        app.git_mode_toggle_message();
        let snap = render_snapshot(&mut term, &mut app);
        assert!(!snap.contains("unifies"),
            "paragraph 2 must be hidden again after second toggle, got:\n{snap}");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_inner_header_no_button_for_short_message() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "short\n"); // message is just "c"

        let mut app = App::new(dir.clone());
        git_mode_sync_load(&mut app);

        let mut term = test_terminal();
        let _ = render_snapshot(&mut term, &mut app);

        assert!(app.git_mode.header_button_rect.is_none(),
            "no button should render for a short message");
    }

    #[test]
    fn git_mode_inner_header_shows_author_subject_and_email() {
        let dir = tmp();
        git_init(&dir);
        // git_init() configures user "t <t@t.t>" — use that identity.
        git_commit_file(&dir, "a.rs", "one\ntwo\n");

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        git_mode_sync_load(&mut app);

        let mut term = test_terminal();
        let snap = render_snapshot(&mut term, &mut app);

        assert!(snap.contains("t@t.t"), "inner header must show author email, got:\n{snap}");
        assert!(snap.contains('c'), "inner header must show commit subject, got:\n{snap}");
        let short = &app.git_mode.commits[0].short;
        assert!(snap.contains(short.as_str()),
            "inner header must show short hash {short}, got:\n{snap}");

        // Header row ordering: hash → relative-time → author. Find the inner
        // header identity row by the email — it's the only row carrying it
        // (the commit-list metadata row shows the author *name*, no email), so
        // this picks the right row whether the layout is side-by-side or
        // stacked. Confirm the three tokens appear left-to-right in order.
        let row = snap
            .lines()
            .find(|l| l.contains("t@t.t"))
            .expect("inner header identity row must contain the author email");
        let hash_pos = row.find(short.as_str())
            .expect("identity row must contain the short hash");
        // git_commit_file() just made the commit → relative time is "0s".
        let time_pos = row[hash_pos..].find("0s")
            .map(|p| hash_pos + p)
            .expect("relative time 0s must appear after hash");
        let author_pos = row[time_pos..].find("t@t.t")
            .map(|p| time_pos + p)
            .expect("author email must appear after time");
        assert!(hash_pos < time_pos && time_pos < author_pos,
            "identity row order must be hash → time → author, got row:\n{row}");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_stacks_at_every_width() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\n");
        git_commit_file(&dir, "b.rs", "two\n");

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        git_mode_sync_load(&mut app);

        for width in [60, 89, 90, 120, 200] {
            let mut term = Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            assert_eq!(app.git_mode.list_rect.x, 0);
            assert_eq!(app.git_mode.list_rect.width, width, "list spans full width");
            assert_eq!(app.git_mode.list_rect.height, 8, "list is capped at eight rows");
            assert_eq!(app.preview.rect.x, 0);
            assert_eq!(app.preview.rect.width, width, "diff spans full width");
            assert!(
                app.preview.rect.y > app.git_mode.list_rect.y + app.git_mode.list_rect.height,
                "diff sits below the list and separator at width {width}",
            );
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_shift_g_toggles_in_and_out() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\n");

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        // Directly exercise the input path that Shift+G takes.
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let ev = KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT);
        input::process_key(&mut app, ev);
        assert!(app.git_mode.active, "Shift+G must enter git mode");

        input::process_key(&mut app, ev);
        assert!(!app.git_mode.active, "Shift+G must exit git mode when active");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_mode_header_sync_click_starts_sync() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\n");

        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        git_mode_sync_load(&mut app);
        // Force a non-zero ahead/behind so the sync button renders clickable.
        app.git.branch = Some("main".into());
        app.git.ahead_behind = Some((1, 0));

        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();

        assert!(app.git_mode.active, "sanity: still in git mode");
        assert!(
            app.sync.rect.width > 0,
            "git-mode header must populate sync.rect when ahead > 0"
        );

        let cx = app.sync.rect.x + app.sync.rect.width / 2;
        let cy = app.sync.rect.y;
        input::process_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), cx, cy),
        );
        assert_eq!(
            app.sel.pressed_button,
            Some(PressedButton::Sync),
            "Down on sync in git mode must set pressed_button = Sync"
        );
        input::process_mouse(
            &mut app,
            mouse_at(MouseEventKind::Up(MouseButton::Left), cx, cy),
        );
        assert_eq!(app.sel.pressed_button, None, "Up must clear pressed_button");
        assert!(
            app.sync.pending.is_some(),
            "Up on sync button in git mode must fire Action::GitSync (sync.pending = true)"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    // ── Branch switcher (modal picker) ──────────────────────────

    /// Repo with `main` (checked out) + `feature/picker`.
    fn two_branch_app() -> (PathBuf, App) {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\n");
        git_run(&dir, &["branch", "feature/picker"]);
        let mut app = App::new(dir.clone());
        app.load_git_status(); // synchronous baseline (App::new's scan is async since wave 2)
        (dir, app)
    }

    #[test]
    fn branch_picker_opens_on_b_and_enter_arms_switch() {
        use crossterm::event::KeyEvent;
        let (dir, mut app) = two_branch_app();

        input::process_key(&mut app, KeyEvent::new(KeyCode::Char('b'), NONE));
        assert!(app.picker.open, "b must open the branch picker");
        let labels: Vec<&str> = app.picker.filtered.iter()
            .map(|&i| app.picker.items[i].label.as_str()).collect();
        assert!(labels.contains(&"main") && labels.contains(&"feature/picker"),
            "picker must list local branches, got {labels:?}");
        let current = app.picker.items.iter().find(|it| it.marked).unwrap();
        assert_eq!(current.label, "main", "checked-out branch must be marked");
        // Initial selection skips the current branch.
        let sel = app.picker.selected_item().unwrap();
        assert_eq!(sel.label, "feature/picker");

        // While the picker is open, q must filter, not quit.
        assert!(!input::process_key(&mut app, KeyEvent::new(KeyCode::Char('q'), NONE)),
            "q inside the picker must not quit");
        assert_eq!(app.picker.query, "q");
        input::process_key(&mut app, KeyEvent::new(KeyCode::Backspace, NONE));

        input::process_key(&mut app, KeyEvent::new(KeyCode::Enter, NONE));
        assert!(!app.picker.open, "Enter must close the picker");
        let original_root = app.git.repo_root.take().unwrap();
        app.go_to_parent();
        assert_eq!(app.switch.pending, Some((original_root, "feature/picker".into())),
            "Enter must arm the background switch");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn branch_picker_esc_cancels_and_current_branch_is_noop() {
        use crossterm::event::KeyEvent;
        let (dir, mut app) = two_branch_app();

        // Esc cancels without arming a switch.
        app.open_branch_picker();
        input::process_key(&mut app, KeyEvent::new(KeyCode::Esc, NONE));
        assert!(!app.picker.open);
        assert!(app.switch.pending.is_none(), "Esc must not arm a switch");

        // Filter down to the current branch and accept: no-op close.
        app.open_branch_picker();
        for ch in "main".chars() {
            input::process_key(&mut app, KeyEvent::new(KeyCode::Char(ch), NONE));
        }
        assert_eq!(app.picker.filtered.len(), 1);
        input::process_key(&mut app, KeyEvent::new(KeyCode::Enter, NONE));
        assert!(!app.picker.open);
        assert!(app.switch.pending.is_none(),
            "accepting the already-checked-out branch must not arm a switch");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn branch_picker_mouse_row_click_and_outside_click() {
        let (dir, mut app) = two_branch_app();

        // Draw once so picker.rect / list_rect are real.
        app.open_branch_picker();
        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let lr = app.picker.list_rect;
        assert!(lr.width > 0 && lr.height > 0, "draw must set list_rect");

        // Press-effect on a row: Down marks it pressed, Up on the same row accepts.
        let (cx, cy) = (lr.x + 2, lr.y); // row 0
        input::process_mouse(&mut app, mouse_at(MouseEventKind::Down(MouseButton::Left), cx, cy));
        assert_eq!(app.sel.pressed_button, Some(PressedButton::PickerRow(0)));
        input::process_mouse(&mut app, mouse_at(MouseEventKind::Up(MouseButton::Left), cx, cy));
        assert!(!app.picker.open, "click on a row must accept it");
        // Row 0 is one of the two branches; accepting either closes, and a
        // non-current one arms the switch.
        let row0_is_current = app.switch.pending.is_none();

        // Click outside the modal cancels.
        app.switch.pending = None;
        app.open_branch_picker();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let r = app.picker.rect;
        input::process_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), r.x.saturating_sub(2), r.y.saturating_sub(2)),
        );
        assert!(!app.picker.open, "click outside the modal must cancel");
        assert!(app.switch.pending.is_none());
        let _ = row0_is_current;

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn branch_picker_renders_in_modal_frame() {
        let (dir, mut app) = two_branch_app();
        app.open_branch_picker();
        let mut term = test_terminal();
        let snap = render_snapshot(&mut term, &mut app);
        assert!(snap.contains("feature/picker"), "picker must list branches");
        assert!(snap.contains("\u{276f}"), "picker must show the query prompt");
        assert!(snap.contains("\u{2713}"), "current branch must carry a ✓ mark");
        assert!(snap.contains("╭") && snap.contains("╯"),
            "picker must render inside the standardized modal frame");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn run_git_switch_switches_and_reports_refusal() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "a.rs", "one\n");
        git_run(&dir, &["branch", "feature/picker"]);

        assert!(git::run_git_switch(&dir, "feature/picker").is_ok());
        let repo = git2::Repository::open(&dir).unwrap();
        assert_eq!(GitState::from_repo(&repo).branch.as_deref(), Some("feature/picker"));

        // A refused switch (unknown branch) surfaces a "Switch failed" message.
        let err = git::run_git_switch(&dir, "no-such-branch").unwrap_err();
        assert!(err.starts_with("Switch failed:"), "got: {err}");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn run_git_switch_preserves_edits_when_branch_disappears() {
        let dir = tmp();
        git_init(&dir);
        git_commit_file(&dir, "topic", "committed\n");
        git_run(&dir, &["branch", "topic"]);
        git_run(&dir, &["branch", "-d", "topic"]);
        fs::write(dir.join("topic"), "unsaved in Git\n").unwrap();

        assert!(git::run_git_switch(&dir, "topic").is_err());
        assert_eq!(fs::read_to_string(dir.join("topic")).unwrap(), "unsaved in Git\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn header_branch_click_opens_picker() {
        let (dir, mut app) = two_branch_app();

        // Draw once so the header writes the branch hit-rect.
        let mut term = test_terminal();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let br = app.switch.rect;
        assert!(br.width > 0, "header must expose a clickable branch rect");

        let (cx, cy) = (br.x + 1, br.y);
        input::process_mouse(&mut app, mouse_at(MouseEventKind::Down(MouseButton::Left), cx, cy));
        assert_eq!(app.sel.pressed_button, Some(PressedButton::Branch),
            "Down on the branch name must set pressed_button = Branch");
        input::process_mouse(&mut app, mouse_at(MouseEventKind::Up(MouseButton::Left), cx, cy));
        assert!(app.picker.open, "Up on the branch name must open the picker");

        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod regression_tests;
