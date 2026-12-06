use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::git::{DiffBytes, GitFileStatus};
use crate::tree::Entry;
use crate::BINARY_CHECK_BYTES;

/// Lines of unchanged context kept around each hunk, matching `git diff -U3`.
pub(crate) const DIFF_CONTEXT_LINES: usize = 3;

/// Above this many bytes on either side, the line-by-line diff is replaced by a
/// placeholder. A full-file diff view is built one styled row per line, so the
/// cost is O(file size): a multi-megabyte file (a lockfile, a generated bundle)
/// would otherwise block the UI thread for hundreds of ms on every navigation
/// or refresh. libgit2's `DiffOptions::max_size` uses the same cap for the
/// per-file +/- stat passes.
pub(crate) const DIFF_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Bound row allocations even for megabytes of empty/one-byte lines.
pub(crate) const DIFF_MAX_LINES: usize = 20_000;
pub(crate) const DIFF_TOO_LARGE: &str = "(diff too large — press e to open in your editor)";
const WORKTREE_DIFF_TOO_LARGE: &str = "(diff too large — press d for file view)";

/// Shared wall-clock budget for line diffing and all word comparisons in a file. `similar` degrades to a coarser but
/// still-valid diff once the deadline passes, so a heavily-rewritten large file
/// can't pin the UI thread in O(N·D) edit-distance work.
pub(crate) const DIFF_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum DiffLineKind {
    Unchanged,
    Added,
    Removed,
    HunkSpacer,
    HunkHeader,
    HunkButtons,
    HunkFooter,
    /// Banner for a per-file section inside a multi-file diff (e.g. a commit's
    /// full combined diff). `spans` holds the relative path.
    FileHeader,
    /// One reserved row of an inline image block (an image file's diff shows
    /// the actual image instead of a "Binary file" notice). `old_lineno` is
    /// overloaded with the index into [`DiffLoadResult::images`], `new_lineno`
    /// with the row's position inside that block — the FileHeader overloading
    /// precedent. The renderer draws the decoded image over these rows.
    Image,
}

#[derive(Clone, PartialEq)]
pub struct InlineSpan {
    text: String,
    pub emphasized: bool,
    /// Each byte occupies one column, at any pane width.
    ascii_without_tabs: bool,
}

impl InlineSpan {
    pub(crate) fn new(text: String, emphasized: bool) -> Self {
        let ascii_without_tabs =
            text.is_ascii() && memchr::memchr(b'\t', text.as_bytes()).is_none();
        Self { text, emphasized, ascii_without_tabs }
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn is_ascii_without_tabs(&self) -> bool {
        self.ascii_without_tabs
    }
}

#[derive(Clone, PartialEq)]
pub struct HunkPatch {
    pub patch: Vec<u8>,
    /// Inverse change with new-side context, applied without `git apply -R`.
    pub reverse_patch: Vec<u8>,
}

#[derive(Clone, PartialEq)]
pub struct DiffViewLine {
    pub kind: DiffLineKind,
    pub old_lineno: Option<usize>,
    pub new_lineno: Option<usize>,
    pub spans: Vec<InlineSpan>,
    /// Set only on [`DiffLineKind::FileHeader`] lines: the file's git status,
    /// rendered as a colored `M/A/D` label next to the path. On a header line
    /// `old_lineno`/`new_lineno` are overloaded to carry the removed/added line
    /// counts for the `+N -M` stat (the header never reaches the line-number
    /// gutter, and `highlight_pending_for` skips it).
    pub file_status: Option<GitFileStatus>,
}

impl DiffViewLine {
    pub(crate) fn text(&self) -> std::borrow::Cow<'_, str> {
        match self.spans.as_slice() {
            [] => "".into(),
            [span] => span.text().into(),
            spans => spans.iter().map(InlineSpan::text).collect::<String>().into(),
        }
    }
}

/// One file's slice of a diff view: each side's full text (for lazy, in-order
/// syntax highlighting) plus the `[view_start, view_end)` range of
/// [`DiffLoadResult::view`] rows it owns, so the renderer can map a row back to
/// the right file's highlighter. A single-file diff has exactly one segment
/// spanning the whole view; a combined commit diff has one per file — each
/// possibly a different language, which is why a single shared highlighter (the
/// old `content_old`/`content_new` pair) couldn't cover the combined view.
#[derive(Clone)]
pub struct DiffSegment {
    /// Path relative to the worktree root, also used for syntax detection.
    pub path: Arc<Path>,
    pub(crate) line_sources: DiffLineSources,
    pub content_old: Arc<str>,
    pub content_new: Arc<str>,
    pub source_keys: (u64, u64),
    pub view_start: usize,
    pub view_end: usize,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DiffLineSources {
    #[default]
    None,
    Worktree,
    Commit { parent: Option<git2::Oid>, commit: git2::Oid },
}

impl DiffSegment {
    /// Build a segment, dropping either side's content when it exceeds
    /// [`DIFF_MAX_BYTES`] so a giant blob in a combined commit diff can't bloat
    /// the diff cache or the highlight pass — that file simply renders without
    /// syntax colors. The cache and active highlighter share the retained text.
    pub fn new(
        path: &Path,
        content_old: &str,
        content_new: &str,
        view_start: usize,
        view_end: usize,
    ) -> Self {
        let cap = |s: &str| -> Arc<str> {
            if s.len() > DIFF_MAX_BYTES { Arc::default() } else { s.into() }
        };
        let content_old = cap(content_old);
        let content_new = cap(content_new);
        DiffSegment {
            path: path.into(),
            line_sources: DiffLineSources::None,
            source_keys: (
                crate::preview::content_key(content_old.as_bytes()),
                crate::preview::content_key(content_new.as_bytes()),
            ),
            content_old,
            content_new,
            view_start,
            view_end,
        }
    }
}

/// One image side embedded in a diff view: the raw encoded bytes plus the
/// `view` rows reserved for it. Decoding is lazy and asynchronous, so the
/// build only stashes bytes — see `DiffImgSlot` on the live `DiffState`.
#[derive(Clone)]
pub struct DiffImage {
    /// First of the [`crate::img::IMG_DIFF_ROWS`] reserved `Image` rows.
    pub view_start: usize,
    /// Reserved row count.
    pub rows: u16,
    /// Row of this side's label line — the decoder appends ` · W×H` to it.
    pub label_row: usize,
    /// Old (removed) side vs new (added) side.
    pub old_side: bool,
    /// Raw encoded image bytes (≤ [`crate::img::IMG_MAX_BYTES`]).
    pub bytes: Arc<[u8]>,
}

#[derive(Clone, Default)]
pub struct DiffLoadResult {
    // The preview and the navigation cache read the same rows and patches.
    pub view: Arc<[DiffViewLine]>,
    /// File header rows in display order, including sections without hunks.
    pub file_headers: Arc<[usize]>,
    /// First changed row for editable hunks, header row for read-only hunks.
    pub hunk_starts: Arc<[usize]>,
    pub hunks: Arc<[HunkPatch]>,
    /// Per-file highlight segments: one for a single-file diff, one per file
    /// for a combined commit diff. See [`DiffSegment`].
    pub segments: Vec<DiffSegment>,
    /// Inline image blocks (image files show pixels instead of a "Binary
    /// file" notice). Indexed by the `Image` rows' overloaded `old_lineno`.
    pub images: Vec<DiffImage>,
    /// How `images` rows were sized — drives the post-draw relayout check.
    pub(crate) img_sizing: ImgSizing,
    pub max_old_lineno: usize,
    pub max_new_lineno: usize,
}

pub(crate) fn view_retained_bytes(view: &[DiffViewLine]) -> usize {
    let mut n = std::mem::size_of_val(view);
    for line in view {
        n = n.saturating_add(line.spans.capacity() * std::mem::size_of::<InlineSpan>());
        for span in &line.spans { n = n.saturating_add(span.text.capacity()); }
    }
    n
}

impl DiffLoadResult {
    pub(super) fn with_line_sources(mut self, sources: DiffLineSources) -> Self {
        for segment in &mut self.segments {
            segment.line_sources = sources;
        }
        self
    }

    /// Charge each shared allocation in full, including Arc reference counts.
    pub(crate) fn retained_bytes(&self) -> usize {
        use std::mem::size_of;
        let mut n = size_of::<Self>()
            + view_retained_bytes(&self.view)
            + std::mem::size_of_val(&*self.file_headers)
            + std::mem::size_of_val(&*self.hunk_starts)
            + std::mem::size_of_val(&*self.hunks)
            + 4 * size_of::<[usize; 2]>()
            + self.segments.capacity() * size_of::<DiffSegment>()
            + self.images.capacity() * size_of::<DiffImage>();
        for hunk in self.hunks.iter() { n = n.saturating_add(hunk.patch.capacity() + hunk.reverse_patch.capacity()); }
        for seg in &self.segments {
            n = n.saturating_add(seg.path.as_os_str().len()).saturating_add(seg.content_old.len())
                .saturating_add(seg.content_new.len()).saturating_add(3 * size_of::<[usize; 2]>());
        }
        for img in &self.images { n = n.saturating_add(img.bytes.len() + 2 * size_of::<usize>()); }
        n
    }
}

/// How a result's image blocks were sized. `Fixed`: every block keeps
/// [`crate::img::IMG_DIFF_ROWS`] regardless of pane size — combined
/// many-file diffs, where a stack of files must stay scannable past big
/// images. `SizedFor(l)`: a single-file diff whose blocks fill the pane
/// geometry `l` (`None` = geometry unknown at build time — the first frame;
/// `App::relayout_images_if_needed` rebuilds once a draw establishes it).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum ImgSizing {
    #[default]
    Fixed,
    SizedFor(Option<crate::img::ImgLayout>),
}

pub fn make_diff_line(
    kind: DiffLineKind,
    old: Option<usize>,
    new: Option<usize>,
    spans: Vec<InlineSpan>,
) -> DiffViewLine {
    DiffViewLine { kind, old_lineno: old, new_lineno: new, spans, file_status: None }
}

/// Banner line for a per-file section inside a combined diff. Carries the file
/// `status` (rendered as a colored `M/A/D` label) and the `removed`/`added`
/// line counts (overloaded onto `old_lineno`/`new_lineno`) so the header can
/// show `+N -M` stats like the file list does.
pub fn make_file_header(
    path: &str,
    status: GitFileStatus,
    added: usize,
    removed: usize,
) -> DiffViewLine {
    DiffViewLine {
        kind: DiffLineKind::FileHeader,
        old_lineno: Some(removed),
        new_lineno: Some(added),
        spans: make_single_span(path, false),
        file_status: Some(status),
    }
}

pub fn make_single_span(text: &str, emphasized: bool) -> Vec<InlineSpan> {
    vec![InlineSpan::new(text.trim_end_matches('\n').to_owned(), emphasized)]
}

/// A one-line stand-in for a binary blob that names the operation, so the
/// viewer can tell an added/deleted/modified binary apart (no line diff can be
/// shown). Rendered as an Added (green) / Removed (red) / Unchanged (neutral)
/// line, mirroring the diff body's colors. `old_empty`/`new_empty` say which
/// side has no content: old-only-empty = added, new-only-empty = deleted.
pub(crate) fn binary_line(old_empty: bool, new_empty: bool) -> DiffViewLine {
    let (kind, text) = match (old_empty, new_empty) {
        (true, false) => (DiffLineKind::Added, "Binary file added"),
        (false, true) => (DiffLineKind::Removed, "Binary file deleted"),
        _ => (DiffLineKind::Unchanged, "Binary file modified"),
    };
    make_diff_line(kind, None, None, make_single_span(text, false))
}

/// Wrap a single stand-in line into a hunkless, content-free [`DiffLoadResult`]
/// — no hunks means no stage/discard buttons. Shared by the binary and
/// too-large placeholders so a new `DiffLoadResult` field lands in one place.
pub(super) fn single_line_result(line: DiffViewLine) -> DiffLoadResult {
    DiffLoadResult {
        view: Arc::new([line]),
        ..Default::default()
    }
}

/// One side of an image diff at build time.
pub(crate) enum ImgSide {
    /// The file doesn't exist on this side (added/deleted).
    Absent,
    /// Present but past [`crate::img::IMG_MAX_BYTES`] — labeled, not decoded.
    TooLarge,
    /// Present; raw encoded bytes to decode lazily.
    Bytes(Vec<u8>),
}

/// Append one side's image block to a diff view: a label row (empty until
/// the decode patches the source resolution `W×H` in; linenos deliberately
/// `None` so it never counts as a changed *line*), then the reserved
/// [`DiffLineKind::Image`] rows the renderer fills with the side's diff
/// background and draws pixels over — which side a block is (old/new) is
/// said by that removed/added tint over the whole block, not by label text.
/// With a `layout` (single-file diffs) the block reserves the full pane
/// height so the side presents like the plain file view — image fit and
/// centered by the renderer; without one (combined diffs, or geometry not
/// yet known) it keeps the fixed [`crate::img::IMG_DIFF_ROWS`].
fn push_image_side(
    view: &mut Vec<DiffViewLine>,
    images: &mut Vec<DiffImage>,
    side: ImgSide,
    old_side: bool,
    layout: Option<crate::img::ImgLayout>,
) {
    let kind = if old_side { DiffLineKind::Removed } else { DiffLineKind::Added };
    match side {
        ImgSide::Absent => {}
        ImgSide::TooLarge => {
            view.push(make_diff_line(
                kind,
                None,
                None,
                make_single_span("(image too large to preview)", false),
            ));
        }
        ImgSide::Bytes(bytes) => {
            let rows = layout.map_or(crate::img::IMG_DIFF_ROWS, |l| l.max_rows.max(1));
            let label_row = view.len();
            view.push(make_diff_line(kind, None, None, Vec::new()));
            let slot = images.len();
            let view_start = view.len();
            for row in 0..rows {
                view.push(make_diff_line(
                    DiffLineKind::Image,
                    Some(slot),
                    Some(row as usize),
                    Vec::new(),
                ));
            }
            images.push(DiffImage {
                view_start,
                rows,
                label_row,
                old_side,
                bytes: bytes.into(),
            });
        }
    }
}

/// Append a whole image-file diff block (old side above new side; an
/// added/deleted image shows only its one side). Shared by the single-file
/// and combined builders — `view`/`images` indices are absolute in the view
/// being built. `layout` sizes the blocks to the pane (single-file diffs);
/// `None` keeps the fixed rows (combined diffs).
pub(crate) fn push_image_block(
    view: &mut Vec<DiffViewLine>,
    images: &mut Vec<DiffImage>,
    old: ImgSide,
    new: ImgSide,
    layout: Option<crate::img::ImgLayout>,
) {
    push_image_side(view, images, old, true, layout);
    push_image_side(view, images, new, false, layout);
}

/// Whole-result wrapper for a single image file's diff (no hunks — Space/X
/// file-level staging still applies, driven by file status not hunks). The
/// blocks stretch to `layout` — the image's fitted height, up to the pane —
/// and the result records that geometry for the post-draw relayout check.
pub(crate) fn image_diff_result(
    old: ImgSide,
    new: ImgSide,
    layout: Option<crate::img::ImgLayout>,
) -> DiffLoadResult {
    let mut view = Vec::new();
    let mut images = Vec::new();
    push_image_block(&mut view, &mut images, old, new, layout);
    DiffLoadResult {
        view: view.into(),
        images,
        img_sizing: ImgSizing::SizedFor(layout),
        ..Default::default()
    }
}

/// Single-row diff result for a binary blob (see [`binary_line`]).
pub(crate) fn binary_placeholder(old_empty: bool, new_empty: bool) -> DiffLoadResult {
    single_line_result(binary_line(old_empty, new_empty))
}

/// A one-line stand-in view for content we deliberately don't diff — e.g. a
/// file past [`DIFF_MAX_BYTES`]. Renders as a single neutral context line.
pub(crate) fn placeholder_diff_result(msg: &str) -> DiffLoadResult {
    single_line_result(placeholder_line(msg))
}

pub(super) fn placeholder_line(msg: &str) -> DiffViewLine {
    make_diff_line(DiffLineKind::Unchanged, None, None, make_single_span(msg, false))
}

/// Why a blob pair should skip the line differ, if at all.
pub(crate) enum DiffSkip {
    /// A binary blob — shown as an operation-aware [`binary_line`].
    Binary,
    /// A blob pair past the byte or line limit.
    TooLarge,
}

/// Decide whether a blob pair should skip the line differ. The cheaper binary
/// heuristic (NUL in the first 8 KB, like libgit2) is checked before size, so a
/// huge binary still reads as "binary" rather than "too large".
pub(crate) fn diff_skip_reason(old: &[u8], new: &[u8]) -> Option<DiffSkip> {
    let is_binary = |s: &[u8]| s.iter().take(BINARY_CHECK_BYTES).any(|&b| b == 0);
    if is_binary(old) || is_binary(new) {
        return Some(DiffSkip::Binary);
    }
    if old.len().max(new.len()) > DIFF_MAX_BYTES || too_many_lines(old, new) {
        return Some(DiffSkip::TooLarge);
    }
    None
}

pub(crate) fn too_many_lines(old: &[u8], new: &[u8]) -> bool {
    // A nonempty unterminated last line also occupies one row.
    let lines = |s: &[u8]| memchr::memchr_iter(b'\n', s).take(DIFF_MAX_LINES + 1).count()
        + usize::from(!s.is_empty() && !s.ends_with(b"\n"));
    lines(old).saturating_add(lines(new)) > DIFF_MAX_LINES
}

#[cfg(test)]
pub fn word_diff_spans(old: &str, new: &str) -> (Vec<InlineSpan>, Vec<InlineSpan>) {
    word_diff_spans_until(old, new, Instant::now() + DIFF_TIMEOUT)
}

pub(crate) fn word_diff_spans_until(old: &str, new: &str, deadline: Instant) -> (Vec<InlineSpan>, Vec<InlineSpan>) {
    use similar::{ChangeTag, TextDiff};

    // Above this many bytes on either replaced line, word-level highlighting
    // is skipped for plain emphasized spans: a pair of very long "lines" (a
    // minified bundle, a generated table) has huge edit distance, and the
    // callers' >200-line guard bounds line count, not line length.
    const WORD_DIFF_MAX_LINE_BYTES: usize = 4 * 1024;
    if Instant::now() >= deadline || old.len() > WORD_DIFF_MAX_LINE_BYTES || new.len() > WORD_DIFF_MAX_LINE_BYTES {
        return (make_single_span(old, true), make_single_span(new, true));
    }

    // Deadline-bounded like the line differ: after the deadline `similar`
    // degrades to a coarser (still valid) span split instead of pinning the
    // UI thread in O(N·D) word-diff work.
    let diff = TextDiff::configure()
        .deadline(deadline)
        .diff_words(old, new);
    let mut old_spans = Vec::new();
    let mut new_spans = Vec::new();

    for change in diff.iter_all_changes() {
        let text = change.to_string_lossy().to_string();
        let tag = change.tag();
        let span = InlineSpan::new(text, tag != ChangeTag::Equal);
        match tag {
            ChangeTag::Equal => {
                old_spans.push(span.clone());
                new_spans.push(span);
            }
            ChangeTag::Delete => old_spans.push(span),
            ChangeTag::Insert => new_spans.push(span),
        }
    }

    (old_spans, new_spans)
}

/// Preserve CRLF and unterminated final lines in the bytes sent to git apply.
fn append_patch_line(patch: &mut Vec<u8>, prefix: u8, text: &[u8]) {
    patch.push(prefix);
    patch.extend_from_slice(text);
    if !text.ends_with(b"\n") {
        patch.extend_from_slice(b"\n\\ No newline at end of file\n");
    }
}

/// Git's patch headers use C-quoted paths; raw tabs/newlines delimit headers.
fn quote_patch_path(prefix: &str, path: &Path) -> String {
    use std::fmt::Write;
    let mut out = format!("\"{prefix}/");
    for &byte in path.as_os_str().as_encoded_bytes() {
        match byte {
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            b' '..=b'~' => out.push(byte as char),
            _ => { let _ = write!(out, "\\{byte:03o}"); }
        }
    }
    out.push('"');
    out
}

fn workdir_file_mode(repo: &git2::Repository, path: &Path) -> Option<u32> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if metadata.is_symlink() { return Some(0o120000); }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Git records the owner's execute bit in the index.
        if metadata.permissions().mode() & 0o100 != 0
            && repo.config().ok().and_then(|c| c.get_bool("core.filemode").ok()).unwrap_or(true)
        {
            return Some(0o100755);
        }
    }
    #[cfg(not(unix))]
    let _ = repo;
    Some(0o100644)
}

/// Compare lines without ASCII whitespace within a line. Keep line boundaries
/// (including a missing final newline) significant, and retain original bytes
/// separately for display, syntax highlighting, and patch application.
pub(crate) fn whitespace_diff_ops(
    old: &[&[u8]], new: &[&[u8]], deadline: Instant,
) -> Vec<similar::DiffOp> {
    use similar::{Algorithm, capture_diff_slices_deadline};

    if old.is_empty() || new.is_empty() {
        return capture_diff_slices_deadline(Algorithm::Myers, old, new, Some(deadline));
    }
    let keys = |lines: &[&[u8]]| -> Vec<Vec<u8>> {
        lines.iter().map(|line| {
            let mut key = Vec::with_capacity(line.len());
            key.extend(line.iter().copied().filter(|b| *b == b'\n' || !b.is_ascii_whitespace()));
            key
        }).collect()
    };
    let old = keys(old);
    let new = keys(new);
    // Small edits are already cheap in Myers. For bulk edits, first try to
    // match every common line in order, which establishes an exact LCS.
    const BULK_EDIT_LINES: usize = 64;
    if old.len().min(new.len()) >= BULK_EDIT_LINES && Instant::now() < deadline
        && old.iter().zip(&new).filter(|(a, b)| a != b).nth(BULK_EDIT_LINES - 1).is_some()
        && let Some(ops) = ordered_line_ops(&old, &new)
    {
        return ops;
    }
    capture_diff_slices_deadline(Algorithm::Myers, &old, &new, Some(deadline))
}

/// Lines present on only one side must be edits. If the remaining lines
/// match in sequence (including repeated lines), every match is forced.
/// Reordered lines or ambiguous duplicates go through the regular differ.
fn ordered_line_ops(old: &[Vec<u8>], new: &[Vec<u8>]) -> Option<Vec<similar::DiffOp>> {
    use similar::DiffOp;
    use std::collections::HashSet;

    let old_lines: HashSet<_> = old.iter().map(Vec::as_slice).collect();
    let common: HashSet<_> = new.iter().map(Vec::as_slice)
        .filter(|line| old_lines.contains(line)).collect();
    let mut ops = Vec::new();
    let (mut old_index, mut new_index) = (0, 0);
    while old_index < old.len() || new_index < new.len() {
        let left = &old[old_index..];
        let right = &new[new_index..];
        let len = left.iter().zip(right).take_while(|(a, b)| a == b).count();
        if len > 0 {
            ops.push(DiffOp::Equal { old_index, new_index, len });
            old_index += len;
            new_index += len;
            continue;
        }
        let old_len = left.iter().take_while(|line| !common.contains(line.as_slice())).count();
        let new_len = right.iter().take_while(|line| !common.contains(line.as_slice())).count();
        ops.push(match (old_len, new_len) {
            (0, 0) => return None,
            (0, _) => DiffOp::Insert { old_index, new_index, new_len },
            (_, 0) => DiffOp::Delete { old_index, old_len, new_index },
            _ => DiffOp::Replace { old_index, old_len, new_index, new_len },
        });
        old_index += old_len;
        new_index += new_len;
    }
    Some(ops)
}

#[derive(PartialEq, Eq)]
enum NewSide {
    Index(Option<git2::Oid>),
    Workdir(DiffBytes),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileDiffView {
    Browser,
    GitLog,
}

/// The view selects either actionable browser rows or read-only Git log rows.
/// Immutable Git blobs are identified by OID. Worktree bytes compare exactly,
/// including line endings and invalid UTF-8.
#[derive(PartialEq, Eq)]
pub(crate) struct TextDiffInput {
    view: FileDiffView,
    rel: PathBuf,
    old_oid: Option<git2::Oid>,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    new_side: NewSide,
    image_name: bool,
}

impl TextDiffInput {
    pub(super) fn retained_bytes(&self) -> usize {
        let workdir_bytes = match &self.new_side {
            NewSide::Workdir(bytes) => bytes.retained_bytes(),
            _ => 0,
        };
        std::mem::size_of::<Self>() + self.rel.capacity() + workdir_bytes
    }

    pub(super) fn same_file_and_side(&self, other: &Self) -> bool {
        self.view == other.view
            && self.rel == other.rel
            && std::mem::discriminant(&self.new_side) == std::mem::discriminant(&other.new_side)
    }
}

pub(crate) enum FullDiffInput {
    Text(TextDiffInput),
    Ready(DiffLoadResult),
}

pub(super) fn read_optional_blob(repo: &git2::Repository, oid: Option<git2::Oid>, image: bool) -> DiffBytes {
    oid.map_or(DiffBytes::Absent, |id| super::read_blob_bytes(repo, id, image))
}

impl FileDiffView {
    pub(crate) fn read(
        self,
        repo: &git2::Repository,
        cwd: &Path,
        entry: &Entry,
        staged: bool,
        layout: Option<crate::img::ImgLayout>,
    ) -> Option<FullDiffInput> {
        let abs_path = cwd.join(&entry.path);
        let rel = abs_path.strip_prefix(repo.workdir()?).ok()?;
        let image_name = crate::img::is_image_name(&entry.name);
        // The UI's Repository handle outlives external git add/reset commands.
        let index_entry = repo.index().and_then(|mut index| {
            index.read(false)?;
            Ok(index.get_path(rel, 0))
        });
        let index_entry = match index_entry {
            Ok(entry) => entry,
            Err(_) if self == Self::GitLog => None,
            Err(_) => return None,
        };
        let (index_oid, index_mode) = index_entry.map(|e| (e.id, e.mode)).unzip();
        let (old_oid, old_mode, new_side, new_mode) = if staged {
            let (head_oid, head_mode) = repo.head().ok()
                .and_then(|h| h.peel_to_tree().ok())
                .and_then(|tree| tree.get_path(rel).ok())
                .map(|e| (e.id(), e.filemode() as u32))
                .unzip();
            (head_oid, head_mode, NewSide::Index(index_oid), index_mode)
        } else {
            let data = if self == Self::Browser && entry.git_status == GitFileStatus::Deleted {
                DiffBytes::Absent
            } else {
                match super::read_workdir_bytes(&abs_path, image_name) {
                    Ok(data) => data,
                    Err(_) if self == Self::GitLog => DiffBytes::Absent,
                    Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                        return Some(FullDiffInput::Ready(placeholder_diff_result("(not a regular file)")));
                    }
                    Err(_) => return None,
                }
            };
            let mode = match self {
                Self::Browser => workdir_file_mode(repo, &abs_path),
                Self::GitLog => None,
            };
            (index_oid, index_mode, NewSide::Workdir(data), mode)
        };
        let symlink = old_mode == Some(0o120000) || new_mode == Some(0o120000);
        if image_name && (self == Self::GitLog || !symlink) {
            let old = read_optional_blob(repo, old_oid, true);
            let new = match new_side {
                NewSide::Index(oid) => read_optional_blob(repo, oid, true),
                NewSide::Workdir(data) => data,
            };
            return Some(FullDiffInput::Ready(image_diff_result(old.into_image(), new.into_image(), layout)));
        }
        Some(FullDiffInput::Text(TextDiffInput {
            view: self, rel: rel.to_owned(), old_oid, old_mode, new_mode, new_side, image_name,
        }))
    }
}

impl FullDiffInput {
    pub(crate) fn build(
        self,
        repo: &git2::Repository,
    ) -> Option<(DiffLoadResult, Option<TextDiffInput>)> {
        let input = match self {
            Self::Ready(diff) => return Some((diff, None)),
            Self::Text(input) => input,
        };
        let old = read_optional_blob(repo, input.old_oid, input.image_name);
        let index_blob;
        let new = match &input.new_side {
            NewSide::Index(oid) => {
                index_blob = read_optional_blob(repo, *oid, input.image_name);
                &index_blob
            }
            NewSide::Workdir(data) => data,
        };
        let diff = build_text_diff(&input, &old, new)?;
        let diff = if matches!(input.new_side, NewSide::Workdir(DiffBytes::Bytes(_))) {
            diff.with_line_sources(DiffLineSources::Worktree)
        } else {
            diff
        };
        // A missing object may become readable on the next refresh.
        let reusable = !(input.old_oid.is_some() && old.is_absent()
            || matches!(input.new_side, NewSide::Index(Some(_))) && new.is_absent());
        Some((diff, reusable.then_some(input)))
    }
}

fn build_text_diff(
    input: &TextDiffInput, old_data: &DiffBytes, new_data: &DiffBytes,
) -> Option<DiffLoadResult> {
    let old_absent = old_data.is_absent();
    let new_absent = new_data.is_absent();
    let too_large = match input.view {
        FileDiffView::Browser => WORKTREE_DIFF_TOO_LARGE,
        FileDiffView::GitLog => DIFF_TOO_LARGE,
    };

    if let Some(line) = old_data.placeholder(new_data, too_large) {
        return Some(single_line_result(line));
    }
    let old_bytes = old_data.bytes();
    let new_bytes = new_data.bytes();
    let rel = &input.rel;
    if input.view == FileDiffView::GitLog {
        return super::log::build_readonly_diff(
            &String::from_utf8_lossy(old_bytes),
            &String::from_utf8_lossy(new_bytes),
            rel,
            DiffMode::FullFile,
        );
    }

    // Bail to a placeholder before the differ touches a binary or huge file —
    // building a full-file diff view is O(file size), so a multi-megabyte blob
    // would freeze the UI thread on every navigation/refresh.
    if let Some(skip) = diff_skip_reason(old_bytes, new_bytes) {
        return Some(match skip {
            DiffSkip::Binary => {
                binary_placeholder(old_absent, new_absent)
            }
            DiffSkip::TooLarge => placeholder_diff_result(too_large),
        });
    }

    let empty_file_change = old_bytes.is_empty() && new_bytes.is_empty()
        && old_absent != new_absent
        && (!old_absent || input.old_oid.is_none())
        && (!new_absent || !matches!(input.new_side, NewSide::Index(Some(_))));
    let a_path = quote_patch_path("a", rel);
    let b_path = quote_patch_path("b", rel);
    let patch_header = |old_absent, new_absent, old_mode: Option<u32>, new_mode: Option<u32>| {
        let old_path = if old_absent { "/dev/null" } else { &a_path };
        let new_path = if new_absent { "/dev/null" } else { &b_path };
        let mut header = format!("diff --git {a_path} {b_path}\n");
        if old_absent {
            header.push_str(&format!("new file mode {:o}\n", new_mode.unwrap_or(0o100644)));
        } else if new_absent {
            header.push_str(&format!("deleted file mode {:o}\n", old_mode.unwrap_or(0o100644)));
        }
        // Git applies empty-file creation and removal from the mode header.
        // With no changed lines there is no unified hunk body.
        if !empty_file_change {
            header.push_str(&format!("--- {old_path}\n+++ {new_path}\n"));
        }
        header
    };
    let forward_header = patch_header(old_absent, new_absent, input.old_mode, input.new_mode);
    // Git versions that lose the mode when reversing a deletion still honor
    // an explicit new-file mode on the inverse patch.
    let reverse_header = patch_header(new_absent, old_absent, input.new_mode, input.old_mode);

    if empty_file_change {
        let mut rows = DiffRows::default();
        rows.chrome(DiffLineKind::HunkSpacer, None, None);
        rows.header(1, true);
        rows.view.push(placeholder_line(if old_absent { "(empty file added)" } else { "(empty file deleted)" }));
        rows.finish_hunk(forward_header.into_bytes(), reverse_header.into_bytes());
        return Some(rows.into_file(rel, "", ""));
    }

    let mode = DiffMode::Editable { forward_header, reverse_header };
    let rows = DiffRows::build(old_bytes, new_bytes, mode, Instant::now() + DIFF_TIMEOUT)?;
    Some(rows.into_file(rel, &String::from_utf8_lossy(old_bytes),
        &String::from_utf8_lossy(new_bytes)))
}


pub(super) enum DiffMode {
    HunksOnly,
    FullFile,
    Editable { forward_header: String, reverse_header: String },
}

#[derive(Default)]
pub(super) struct DiffRows {
    pub view: Vec<DiffViewLine>,
    pub hunk_starts: Vec<usize>,
    hunks: Vec<HunkPatch>,
    pub max_old: usize,
    pub max_new: usize,
}

impl DiffRows {
    pub(super) fn placeholder(message: &str) -> Self {
        Self { view: vec![placeholder_line(message)], ..Default::default() }
    }

    pub(super) fn into_file(self, path: &Path, old: &str, new: &str) -> DiffLoadResult {
        DiffLoadResult {
            segments: vec![DiffSegment::new(path, old, new, 0, self.view.len())],
            view: self.view.into(),
            hunk_starts: self.hunk_starts.into(),
            hunks: self.hunks.into(),
            max_old_lineno: self.max_old,
            max_new_lineno: self.max_new,
            ..Default::default()
        }
    }

    /// Callers check size and line limits before splitting either source.
    pub(super) fn build(old: &[u8], new: &[u8], mode: DiffMode, deadline: Instant) -> Option<Self> {
        let old: Vec<_> = old.split_inclusive(|&b| b == b'\n').collect();
        let new: Vec<_> = new.split_inclusive(|&b| b == b'\n').collect();
        let ops = whitespace_diff_ops(&old, &new, deadline);
        let mut rows = Self::default();

        if matches!(mode, DiffMode::HunksOnly) {
            let groups = similar::group_diff_ops(ops, DIFF_CONTEXT_LINES);
            for group in &groups {
                if !rows.view.is_empty() {
                    rows.chrome(DiffLineKind::HunkSpacer, None, None);
                }
                rows.header(groups.len(), false);
                if let Some(first) = group.first() {
                    rows.max_old = first.old_range().start;
                    rows.max_new = first.new_range().start;
                }
                rows.append_ops(&old, &new, group, deadline);
            }
        } else {
            let equal = |op: &similar::DiffOp| op.tag() == similar::DiffTag::Equal;
            let runs = ops.chunk_by(|a, b| equal(a) == equal(b));
            let total = runs.clone().filter(|run| !equal(&run[0])).count();
            let mut runs = runs.peekable();
            let mut context_before = 0;
            while let Some(run) = runs.next() {
                if equal(&run[0]) {
                    rows.append_ops(&old, &new, run, deadline);
                    context_before = context_lines(run);
                    continue;
                }
                let editable = matches!(mode, DiffMode::Editable { .. });
                if editable {
                    rows.chrome(DiffLineKind::HunkSpacer, None, None);
                }
                rows.header(total, editable);
                let (old_start, new_start) = (rows.max_old, rows.max_new);
                rows.append_ops(&old, &new, run, deadline);
                if let DiffMode::Editable { forward_header, reverse_header } = &mode {
                    let left = old_start..rows.max_old;
                    let right = new_start..rows.max_new;
                    let after = runs.peek().map_or(0, |next| context_lines(next));
                    let patch = unified_patch(
                        forward_header,
                        &old,
                        left.clone(),
                        &new,
                        right.clone(),
                        context_before,
                        after,
                    );
                    let reverse_patch =
                        unified_patch(reverse_header, &new, right, &old, left, context_before, after);
                    rows.finish_hunk(patch, reverse_patch);
                }
            }
        }
        (!rows.view.is_empty()).then_some(rows)
    }

    fn chrome(&mut self, kind: DiffLineKind, old: Option<usize>, new: Option<usize>) {
        self.view.push(make_diff_line(kind, old, new, Vec::new()));
    }

    fn header(&mut self, total: usize, editable: bool) {
        let index = self.hunk_starts.len();
        // Browser jumps land on the first change. Log jumps land on its header.
        self.hunk_starts.push(self.view.len() + usize::from(editable));
        self.chrome(DiffLineKind::HunkHeader, Some(index), Some(total));
    }

    fn finish_hunk(&mut self, patch: Vec<u8>, reverse_patch: Vec<u8>) {
        self.chrome(DiffLineKind::HunkButtons, Some(self.hunks.len()), None);
        self.chrome(DiffLineKind::HunkFooter, None, None);
        self.chrome(DiffLineKind::HunkSpacer, None, None);
        self.hunks.push(HunkPatch { patch, reverse_patch });
    }

    fn append_ops(&mut self, old: &[&[u8]], new: &[&[u8]], ops: &[similar::DiffOp], deadline: Instant) {
        use DiffLineKind::{Added, Removed, Unchanged};
        for op in ops {
            let left = op.old_range();
            let right = op.new_range();
            // The empty side of an insertion or deletion has no source line.
            // Count consumed lines to locate both sides of the patch.
            if op.tag() == similar::DiffTag::Equal {
                for j in right {
                    self.max_old += 1;
                    self.max_new += 1;
                    let spans = make_single_span(&String::from_utf8_lossy(new[j]), false);
                    self.view.push(make_diff_line(
                        Unchanged,
                        Some(self.max_old),
                        Some(self.max_new),
                        spans,
                    ));
                }
                continue;
            }
            let pairs = left.len().min(right.len());
            let compare_words = left.len().max(right.len()) <= 200;
            for (i, j) in left.clone().zip(right.clone()) {
                let a = String::from_utf8_lossy(old[i]);
                let b = String::from_utf8_lossy(new[j]);
                let (removed, added) = if compare_words {
                    word_diff_spans_until(a.trim_end_matches('\n'), b.trim_end_matches('\n'), deadline)
                } else {
                    (make_single_span(&a, true), make_single_span(&b, true))
                };
                self.max_old += 1;
                self.max_new += 1;
                self.view.push(make_diff_line(Removed, Some(self.max_old), None, removed));
                self.view.push(make_diff_line(Added, None, Some(self.max_new), added));
            }
            for i in left.skip(pairs) {
                self.max_old += 1;
                let spans = make_single_span(&String::from_utf8_lossy(old[i]), true);
                self.view.push(make_diff_line(Removed, Some(self.max_old), None, spans));
            }
            for j in right.skip(pairs) {
                self.max_new += 1;
                let spans = make_single_span(&String::from_utf8_lossy(new[j]), true);
                self.view.push(make_diff_line(Added, None, Some(self.max_new), spans));
            }
        }
    }
}

fn context_lines(equal_ops: &[similar::DiffOp]) -> usize {
    equal_ops.iter().map(|op| op.old_range().len()).sum::<usize>().min(DIFF_CONTEXT_LINES)
}

/// Unified patches use the original bytes of the side they will apply to.
/// This preserves whitespace in context, file modes, CRLF and missing final newlines.
fn unified_patch(
    header: &str,
    old: &[&[u8]],
    removed: std::ops::Range<usize>,
    new: &[&[u8]],
    added: std::ops::Range<usize>,
    before: usize,
    after: usize,
) -> Vec<u8> {
    let coordinates = |range: &std::ops::Range<usize>| {
        let count = before + range.len() + after;
        let start = if count == 0 { 0 } else { range.start - before + 1 };
        format!("{start},{count}")
    };
    let mut patch =
        format!("{header}@@ -{} +{} @@\n", coordinates(&removed), coordinates(&added)).into_bytes();
    for (prefix, lines) in [
        (b' ', &old[removed.start - before..removed.start]),
        (b'-', &old[removed.clone()]),
        (b'+', &new[added]),
        (b' ', &old[removed.end..removed.end + after]),
    ] {
        for line in lines {
            append_patch_line(&mut patch, prefix, line);
        }
    }
    patch
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletion_after_repeated_context_uses_the_consumed_line_numbers() {
        let mode = DiffMode::Editable { forward_header: String::new(), reverse_header: String::new() };
        let rows = DiffRows::build(b"a\nb\n", b"b\na\na\n", mode, Instant::now() + DIFF_TIMEOUT).unwrap();
        assert_eq!(rows.hunks.len(), 2);
        assert_eq!(rows.hunks[1].patch, b"@@ -1,2 +3,1 @@\n a\n-b\n");
        assert_eq!(rows.hunks[1].reverse_patch, b"@@ -3,1 +1,2 @@\n a\n+b\n");
    }

    #[test]
    fn ordered_edits_agree_with_myers_across_insertions_deletions_and_duplicates() {
        let mut sequences = vec![Vec::new()];
        for len in 1..=3 {
            for mut code in 0..3_usize.pow(len) {
                let lines = (0..len).map(|_| {
                    let line = vec![b'a' + (code % 3) as u8];
                    code /= 3;
                    line
                }).collect();
                sequences.push(lines);
            }
        }
        for old in &sequences {
            for new in &sequences {
                if let Some(ops) = ordered_line_ops(old, new) {
                    assert_eq!(ops, similar::capture_diff_slices(similar::Algorithm::Myers, old, new));
                }
            }
        }
        let a = vec![b'a'];
        let b = vec![b'b'];
        assert!(ordered_line_ops(&[a.clone(), b.clone()], &[b, a]).is_none());
    }

    #[test]
    fn expired_shared_deadline_skips_word_comparison() {
        let (old, new) = word_diff_spans_until("a b c", "a x c", Instant::now() - DIFF_TIMEOUT);
        assert_eq!(old.len(), 1);
        assert_eq!(new.len(), 1);
        assert!(old[0].emphasized && new[0].emphasized);
    }

    #[test]
    fn word_diff_spans_degrades_fast_on_oversized_lines() {
        // A minified-bundle-shaped pair: two huge single lines. The length
        // guard must short-circuit the word differ (an unbounded Myers walk
        // without it) and fall back to one emphasized span per side.
        let old = format!("{} OLD_TAIL", "x".repeat(512 * 1024));
        let new = format!("{} NEW_TAIL", "x".repeat(512 * 1024));
        let start = std::time::Instant::now();
        let (old_spans, new_spans) = word_diff_spans(&old, &new);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "word diff on oversized lines must short-circuit, took {:?}",
            start.elapsed()
        );
        assert_eq!(old_spans.len(), 1);
        assert_eq!(new_spans.len(), 1);
        assert!(old_spans[0].emphasized && new_spans[0].emphasized);
    }

    #[test]
    fn word_diff_spans_still_splits_normal_lines() {
        let (old_spans, new_spans) = word_diff_spans("alpha beta", "alpha gamma");
        assert!(old_spans.iter().any(|s| s.emphasized));
        assert!(new_spans.iter().any(|s| s.emphasized));
        assert!(old_spans.len() > 1 || new_spans.len() > 1);
    }
}
