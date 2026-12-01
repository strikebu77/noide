use std::cell::RefCell;
use std::path::Path;

use git2::{DiffOptions, Oid, Repository};

use crate::git::diff::{
    binary_line, binary_placeholder, image_diff_result, make_diff_line, make_file_header,
    make_single_span, push_image_block, word_diff_spans_until, DiffImage, DiffLineKind, DiffLoadResult,
    DiffSegment, DiffViewLine, ImgSide, ImgSizing, DIFF_CONTEXT_LINES, DIFF_MAX_BYTES,
    DIFF_TIMEOUT, DIFF_TOO_LARGE, diff_skip_reason, placeholder_diff_result, placeholder_line,
};
use crate::git::GitFileStatus;

/// How `build_readonly_diff` renders a blob pair.
/// - `HunksOnly` keeps only the changed regions with ±3 lines of context and
///   inserts a `HunkSpacer` + `HunkHeader` between them — used for the
///   combined commit diff so touching many files doesn't flood the pane.
/// - `FullFile` emits every line of the file, with a `HunkHeader` banner at
///   each Unchanged→changed transition — used for single-file focus.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DiffMode {
    HunksOnly,
    FullFile,
}

#[derive(Clone)]
pub struct Commit {
    pub oid: Oid,
    pub short: String,
    pub subject: String,
    /// Everything after the subject paragraph; may be empty.
    pub body: String,
    pub author: String,
    pub email: String,
    pub relative: String,
}

#[derive(Clone)]
pub struct CommitFile {
    pub rel_path: String,
    pub status: GitFileStatus,
    pub added: usize,
    pub removed: usize,
}

/// Load up to `max` commits starting at HEAD. Cheap — just walks refs and
/// peeks at the commit objects; never diffs commit content (file lists and
/// diffs are loaded lazily on demand). Runs on a background thread, so it
/// opens its own repo handle.
pub fn load_commits(repo_root: &Path, max: usize) -> Vec<Commit> {
    let repo = match Repository::open(repo_root) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    let mut walk = match repo.revwalk() {
        Ok(w) => w,
        Err(_) => return Vec::new(),
    };
    if walk.push_head().is_err() {
        return Vec::new();
    }
    let _ = walk.set_sorting(git2::Sort::TIME | git2::Sort::TOPOLOGICAL);

    let now = chrono_now();
    let mut out = Vec::with_capacity(max);
    for oid in walk.flatten().take(max) {
        let c = match repo.find_commit(oid) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let summary = c.summary().ok().flatten().unwrap_or("").to_owned();
        let body = c.body().ok().flatten().unwrap_or("").to_owned();
        let sig = c.author();
        let author = sig.name().unwrap_or("").to_owned();
        let email = sig.email().unwrap_or("").to_owned();
        let ts = c.time().seconds();
        let rel = relative_time(now, ts);
        let short_hash = format!("{}", oid);
        let short = short_hash.chars().take(7).collect();

        out.push(Commit {
            oid,
            short,
            subject: summary,
            body,
            author,
            email,
            relative: rel,
        });
    }
    out
}

/// Commit tree + first-parent tree, the two sides every per-commit diff uses.
fn commit_trees<'r>(
    repo: &'r Repository,
    oid: Oid,
) -> Option<(git2::Tree<'r>, Option<git2::Tree<'r>>)> {
    let c = repo.find_commit(oid).ok()?;
    let tree = c.tree().ok()?;
    let parent_tree = c.parent(0).ok().and_then(|p| p.tree().ok());
    Some((tree, parent_tree))
}

/// Enumerate files changed by this commit (vs its first parent). Returns
/// paths relative to the repo root, along with status + per-file diff stats.
pub fn load_commit_files(repo: &Repository, commit_oid: Oid) -> Vec<CommitFile> {
    let Some((tree, parent_tree)) = commit_trees(repo, commit_oid) else {
        return Vec::new();
    };

    let mut opts = DiffOptions::new();
    // Only +/- lines are counted; context lines would just burn callbacks.
    opts.context_lines(0);
    opts.max_size(DIFF_MAX_BYTES as i64);
    let diff = match repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), Some(&mut opts)) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    collect_diff_files(&diff)
}

/// Map a libgit2 delta status to our `GitFileStatus` vocabulary.
fn delta_to_status(status: git2::Delta) -> GitFileStatus {
    match status {
        git2::Delta::Added | git2::Delta::Copied => GitFileStatus::Added,
        git2::Delta::Untracked => GitFileStatus::Untracked,
        git2::Delta::Deleted => GitFileStatus::Deleted,
        _ => GitFileStatus::Modified,
    }
}

/// Flatten a libgit2 diff into one `CommitFile` per path (status + `+N/-M`
/// stats), sorted by path. Shared by the commit and working-tree file lists.
fn collect_diff_files(diff: &git2::Diff) -> Vec<CommitFile> {
    let files = RefCell::new(Vec::<CommitFile>::new());
    let pos = RefCell::new(std::collections::HashMap::<String, usize>::new());
    let _ = diff.foreach(
        &mut |delta, _progress| {
            let path = delta
                .new_file()
                .path()
                .or_else(|| delta.old_file().path())
                .and_then(|p| p.to_str())
                .unwrap_or("")
                .to_owned();
            if path.is_empty() {
                return true;
            }
            let status = delta_to_status(delta.status());
            let mut fs = files.borrow_mut();
            pos.borrow_mut().insert(path.clone(), fs.len());
            fs.push(CommitFile {
                rel_path: path,
                status,
                added: 0,
                removed: 0,
            });
            true
        },
        None,
        None,
        Some(&mut |delta, _hunk, line| {
            // Borrowed lookup — this closure runs once per diff line, so a
            // per-call String allocation would dominate large commits.
            let path = delta
                .new_file()
                .path()
                .or_else(|| delta.old_file().path())
                .and_then(|p| p.to_str());
            let Some(path) = path else { return true };
            let idx = pos.borrow().get(path).copied();
            if let Some(i) = idx {
                let mut fs = files.borrow_mut();
                if let Some(entry) = fs.get_mut(i) {
                    match line.origin() {
                        '+' => entry.added += 1,
                        '-' => entry.removed += 1,
                        _ => {}
                    }
                }
            }
            true
        }),
    );

    let mut out = files.into_inner();
    out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    out
}

/// Build a DiffLoadResult for a single file inside a commit (commit vs parent).
/// Read-only: no stage/discard hunk buttons are interleaved. `img_layout`
/// sizes image blocks to the pane (single-file diff).
pub fn load_commit_file_diff(
    repo: &Repository,
    commit_oid: Oid,
    rel_path: &str,
    img_layout: Option<crate::img::ImgLayout>,
) -> Option<DiffLoadResult> {
    let (tree, parent_tree) = commit_trees(repo, commit_oid)?;
    let path = Path::new(rel_path);

    let new_content = blob_content(repo, Some(&tree), path);
    let old_content = blob_content(repo, parent_tree.as_ref(), path);
    if crate::img::is_image_name(rel_path) {
        return Some(image_diff_result(
            old_content.into_img_side(),
            new_content.into_img_side(),
            img_layout,
        ));
    }
    if new_content.is_binary() || old_content.is_binary() {
        return Some(binary_placeholder(old_content.is_absent(), new_content.is_absent()));
    }
    if old_content.is_too_large() || new_content.is_too_large() {
        return Some(placeholder_diff_result(DIFF_TOO_LARGE));
    }
    build_readonly_diff(old_content.text(), new_content.text(), rel_path, DiffMode::FullFile)
}

/// Concatenate every file's diff in `commit_oid` into one view (read-only).
/// File boundaries are marked with a `FileHeader` line.
pub fn load_commit_full_diff(repo: &Repository, commit_oid: Oid) -> Option<DiffLoadResult> {
    let (tree, parent_tree) = commit_trees(repo, commit_oid)?;

    // Deltas only — no content callbacks. Each file's status comes free from
    // its delta; the header's `+N -M` stats are counted from the per-file diff
    // `build_combined_diff` already builds, so no extra line-counting pass
    // (`load_commit_files`) is needed here.
    let diff = repo
        .diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)
        .ok()?;
    let mut files: Vec<(String, GitFileStatus)> = diff
        .deltas()
        .filter_map(|d| {
            let path = d
                .new_file()
                .path()
                .or_else(|| d.old_file().path())
                .and_then(|p| p.to_str())
                .map(str::to_owned)?;
            Some((path, delta_to_status(d.status())))
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);

    build_combined_diff(&files, |rel_path| {
        let path = Path::new(rel_path);
        (
            blob_content(repo, parent_tree.as_ref(), path),
            blob_content(repo, Some(&tree), path),
        )
    })
}

/// Overall wall-clock budget for one combined multi-file diff build. Each
/// file's line diff is already bounded by [`DIFF_TIMEOUT`]; this bounds their
/// SUM, so a huge commit degrades to a truncation notice instead of stalling
/// the UI thread for files × worst case.
const COMBINED_DIFF_DEADLINE: std::time::Duration = std::time::Duration::from_millis(250);

/// Concatenate the per-file diffs of `files` into one read-only view, with a
/// `FileHeader` banner (status label + `+N -M` stats) before each.
/// `sides(rel_path)` yields the (old, new) blob contents for that file; a
/// binary either side renders an operation-aware notice. Shared by the commit
/// and working-tree combined diffs. The header's stats are counted from each
/// file's own diff (the green/red lines right below it), so they always match
/// what's shown — no separate libgit2 counting pass. Each file also yields a
/// [`DiffSegment`] over the rows it owns so the viewer can syntax-highlight it
/// in its own language, lazily, when it scrolls on screen.
fn build_combined_diff(
    files: &[(String, GitFileStatus)],
    mut sides: impl FnMut(&str) -> (BlobContent, BlobContent),
) -> Option<DiffLoadResult> {
    build_combined_diff_deadline(
        files,
        &mut sides,
        std::time::Instant::now() + COMBINED_DIFF_DEADLINE,
    )
}

/// [`build_combined_diff`] with an injectable deadline — tests pass an early
/// one to exercise the truncation path without slow content.
fn build_combined_diff_deadline(
    files: &[(String, GitFileStatus)],
    sides: &mut impl FnMut(&str) -> (BlobContent, BlobContent),
    deadline: std::time::Instant,
) -> Option<DiffLoadResult> {
    if files.is_empty() {
        return None;
    }
    let mut view: Vec<DiffViewLine> = Vec::new();
    let mut hunk_starts: Vec<usize> = Vec::new();
    let mut segments: Vec<DiffSegment> = Vec::new();
    let mut images: Vec<DiffImage> = Vec::new();
    let mut max_old = 0usize;
    let mut max_new = 0usize;

    // Per-file line diffs are each bounded by DIFF_TIMEOUT, but the loop head
    // re-checks the clock so the SUM stays bounded too. Truncation happens
    // between files, so every completed file's rows, hunks, and segment stay
    // consistent; the remaining files collapse into one notice row.
    const COMBINED_MAX_BYTES: usize = 32 * 1024 * 1024;
    const COMBINED_MAX_ROWS: usize = 50_000;
    let mut retained = 0usize;
    let mut truncated = false;
    for (rel_path, status) in files {
        if std::time::Instant::now() >= deadline {
            truncated = true;
            break;
        }
        let (old_content, new_content) = sides(rel_path);
        let source_bytes = old_content.retained_bytes() + new_content.retained_bytes() + rel_path.len();
        // Reserve header/image rows too; every completed file stays intact.
        if retained + source_bytes + 8192 > COMBINED_MAX_BYTES || view.len() + 64 > COMBINED_MAX_ROWS {
            truncated = true;
            break;
        }
        retained += source_bytes + 8192;
        if crate::img::is_image_name(rel_path) {
            // Image files get an inline old/new image block under their
            // header instead of a "Binary file" notice (no line stats).
            // No layout: combined blocks keep the fixed IMG_DIFF_ROWS so a
            // stack of files stays scannable past big images.
            view.push(make_file_header(rel_path, *status, 0, 0));
            push_image_block(
                &mut view,
                &mut images,
                old_content.into_img_side(),
                new_content.into_img_side(),
                None,
            );
            continue;
        }
        if new_content.is_binary() || old_content.is_binary() {
            // Binary has no line stats; the status label + notice carry the meaning.
            view.push(make_file_header(rel_path, *status, 0, 0));
            view.push(binary_line(old_content.is_absent(), new_content.is_absent()));
            continue;
        }

        if old_content.is_too_large() || new_content.is_too_large() {
            view.push(make_file_header(rel_path, *status, 0, 0));
            view.push(placeholder_line(DIFF_TOO_LARGE));
            continue;
        }
        match build_diff_view(old_content.text(), new_content.text(), DiffMode::HunksOnly, deadline) {
            Some((file_view, file_hunk_starts, file_max_old, file_max_new)) => {
                let bytes = crate::git::diff::view_retained_bytes(&file_view)
                    + file_hunk_starts.capacity() * std::mem::size_of::<usize>();
                if retained + bytes > COMBINED_MAX_BYTES || view.len() + file_view.len() + 1 > COMBINED_MAX_ROWS {
                    truncated = true;
                    break;
                }
                retained += bytes;
                let (added, removed) = count_changes(&file_view);
                view.push(make_file_header(rel_path, *status, added, removed));
                // This file's content rows occupy [seg_start, seg_end). Its own
                // full text becomes a highlight segment over that range, so each
                // file in the combined view is highlighted in its own language —
                // lazily, only when it scrolls into the viewport.
                let seg_start = view.len();
                for start in file_hunk_starts {
                    hunk_starts.push(seg_start + start);
                }
                max_old = max_old.max(file_max_old);
                max_new = max_new.max(file_max_new);
                view.extend(file_view);
                let seg_end = view.len();
                segments.push(DiffSegment::new(
                    rel_path.clone(),
                    old_content.text(),
                    new_content.text(),
                    seg_start,
                    seg_end,
                ));
            }
            // No textual change (e.g. mode-only) — still show the header.
            None => view.push(make_file_header(rel_path, *status, 0, 0)),
        }
    }

    if truncated {
        // A FileHeader banner with no status label (Clean) and no stats
        // (0/0) — the notice text is the whole banner. It belongs to no
        // highlight segment, like the per-file headers above it.
        view.push(make_file_header(
            "(diff truncated — select a file for full detail)",
            GitFileStatus::Clean,
            0,
            0,
        ));
    }

    if view.is_empty() {
        return None;
    }

    Some(DiffLoadResult {
        view: view.into(),
        hunk_starts: hunk_starts.into(),
        hunks: Default::default(),
        segments,
        images,
        img_sizing: ImgSizing::Fixed,
        max_old_lineno: max_old,
        max_new_lineno: max_new,
    })
}

// ── Working-tree pseudo-commits (uncommitted changes) ────────────────────
// Two synthetic "commits" at the top of the log mirroring the main view's
// staged/unstaged split:
//   Staged   — HEAD → index   (what `git commit` would record)
//   Unstaged — index → workdir (not-yet-staged edits + untracked, as additions)
// A partially-staged file appears in both, each side showing only its portion.
// The combined diff is rebuilt from the working tree on each refresh.

/// Which half of the uncommitted changes a working node represents.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WorkingSide {
    Staged,
    Unstaged,
}

/// HEAD's tree, or None on an unborn branch (no commits yet → every staged
/// file counts as newly added).
fn head_tree(repo: &Repository) -> Option<git2::Tree<'_>> {
    repo.head().ok()?.peel_to_tree().ok()
}

pub(super) fn working_diff<'a>(
    repo: &'a Repository,
    side: WorkingSide,
    mut opts: DiffOptions,
) -> Result<git2::Diff<'a>, git2::Error> {
    opts.context_lines(0).max_size(DIFF_MAX_BYTES as i64);
    match side {
        WorkingSide::Staged => {
            repo.diff_tree_to_index(head_tree(repo).as_ref(), None, Some(&mut opts))
        }
        WorkingSide::Unstaged => repo.diff_index_to_workdir(None, Some(&mut opts)),
    }
}

/// Enumerate the changed files on one side of the uncommitted split, one row
/// per path with status and `+N/-M` stats. The working-tree analogue of
/// [`load_commit_files`].
pub fn load_working_files(repo: &Repository, side: WorkingSide) -> Vec<CommitFile> {
    let mut opts = DiffOptions::new();
    if side == WorkingSide::Unstaged {
        opts.include_untracked(true).recurse_untracked_dirs(true);
    }
    match working_diff(repo, side, opts) {
        Ok(d) => collect_diff_files(&d),
        Err(_) => Vec::new(),
    }
}

/// Combined read-only diff of one side's changes, one `FileHeader`-banner
/// block per file. The analogue of [`load_commit_full_diff`].
pub fn load_working_full_diff(repo: &Repository, side: WorkingSide) -> Option<DiffLoadResult> {
    let files: Vec<(String, GitFileStatus)> = load_working_files(repo, side)
        .into_iter()
        .map(|f| (f.rel_path, f.status))
        .collect();
    let head = head_tree(repo);
    build_combined_diff(&files, |rel_path| working_sides(repo, side, head.as_ref(), rel_path))
}

/// The (old, new) blob contents a file's diff compares on the given side:
/// staged is HEAD → index, unstaged is index → working tree.
fn working_sides(
    repo: &Repository,
    side: WorkingSide,
    head: Option<&git2::Tree>,
    rel_path: &str,
) -> (BlobContent, BlobContent) {
    match side {
        WorkingSide::Staged => (
            blob_content(repo, head, Path::new(rel_path)),
            index_content(repo, rel_path),
        ),
        WorkingSide::Unstaged => (
            index_content(repo, rel_path),
            workdir_content(repo, rel_path),
        ),
    }
}

/// Index (staging area) side of a diff: the blob recorded for `rel_path` at
/// stage 0. Absent when the path isn't in the index; Binary like any blob.
fn index_content(repo: &Repository, rel_path: &str) -> BlobContent {
    let Ok(index) = repo.index() else {
        return BlobContent::Absent;
    };
    let Some(entry) = index.get_path(Path::new(rel_path), 0) else {
        return BlobContent::Absent;
    };
    classify_loaded(super::read_blob_bytes(repo, entry.id, crate::img::is_image_name(rel_path)), rel_path)
}

/// Working-directory side of an uncommitted diff: the file's current bytes on
/// disk. Absent when the file was deleted; Binary on a NUL in the first 8 KB
/// (the same heuristic libgit2 uses for blobs).
fn workdir_content(repo: &Repository, rel_path: &str) -> BlobContent {
    let Some(root) = repo.workdir() else {
        return BlobContent::Absent;
    };
    let path = root.join(rel_path);
    let bytes = match crate::git::read_workdir_bytes(&path, crate::img::is_image_name(rel_path)) {
        Ok(b) => b,
        Err(_) => return BlobContent::Absent,
    };
    classify_loaded(bytes, rel_path)
}

/// Blob text for one side of a diff. Binary blobs (NUL in the first 8 KB,
/// libgit2's heuristic) are flagged instead of decoded so multi-megabyte
/// assets never reach the line differ. For image-named paths the loaders
/// return `Binary(Some(raw bytes))` — never `Text` — so the inline image
/// preview gets the exact encoded bytes (a lossy UTF-8 round-trip would
/// corrupt them); `Binary(None)` on an image path means "past
/// [`crate::img::IMG_MAX_BYTES`], present but not carried".
enum BlobContent {
    Absent,
    Binary(Option<Vec<u8>>),
    Text(String),
    TooLarge,
}

impl BlobContent {
    fn is_too_large(&self) -> bool { matches!(self, Self::TooLarge) }

    fn retained_bytes(&self) -> usize {
        match self {
            Self::Text(s) => s.capacity(),
            Self::Binary(Some(b)) => b.capacity(),
            _ => 0,
        }
    }

    fn is_binary(&self) -> bool {
        matches!(self, Self::Binary(_))
    }

    /// No content on this side of the diff — the file doesn't exist here. Used
    /// to tell an added (old absent) from a deleted (new absent) binary apart.
    fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    fn text(&self) -> &str {
        match self {
            Self::Text(s) => s,
            _ => "",
        }
    }

    /// Consume the blob into one side of an inline image block. `Text` can
    /// only be reached for an image-named path when the loader predates the
    /// image rule (it can't today) — mapped to bytes anyway for honesty.
    fn into_img_side(self) -> ImgSide {
        match self {
            Self::Absent => ImgSide::Absent,
            Self::Binary(Some(bytes)) => ImgSide::Bytes(bytes),
            Self::Binary(None) | Self::TooLarge => ImgSide::TooLarge,
            Self::Text(s) => ImgSide::Bytes(s.into_bytes()),
        }
    }
}

fn classify_loaded(data: super::DiffBytes, name: &str) -> BlobContent {
    match data {
        super::DiffBytes::Absent => BlobContent::Absent,
        super::DiffBytes::Binary => BlobContent::Binary(None),
        super::DiffBytes::TooLarge => BlobContent::TooLarge,
        super::DiffBytes::Bytes(bytes) => classify_side(name, bytes),
    }
}

/// Shared byte→BlobContent classification for all three side loaders: image
/// paths always carry raw bytes (bounded), everything else keeps the NUL
/// heuristic and lossy text conversion. Owned-bytes flavor (workdir reads) —
/// valid UTF-8 text moves the buffer without a copy.
fn classify_side(rel_name: &str, bytes: Vec<u8>) -> BlobContent {
    if crate::img::is_image_name(rel_name) {
        return if bytes.len() as u64 <= crate::img::IMG_MAX_BYTES {
            BlobContent::Binary(Some(bytes))
        } else {
            BlobContent::Binary(None)
        };
    }
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return BlobContent::Binary(None);
    }
    if bytes.len() > DIFF_MAX_BYTES { return BlobContent::TooLarge; }
    BlobContent::Text(
        String::from_utf8(bytes)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
    )
}

fn blob_content(repo: &Repository, tree: Option<&git2::Tree>, path: &Path) -> BlobContent {
    let Some(tree) = tree else { return BlobContent::Absent };
    let Ok(te) = tree.get_path(path) else { return BlobContent::Absent };
    let name = path.to_str().unwrap_or("");
    classify_loaded(super::read_blob_bytes(repo, te.id(), crate::img::is_image_name(name)), name)
}

/// Count the added/removed lines in a built diff view — the green/red lines
/// that will render right under the file's header, so the header's `+N -M`
/// matches them exactly.
fn count_changes(view: &[DiffViewLine]) -> (usize, usize) {
    let mut added = 0;
    let mut removed = 0;
    for line in view {
        // The lineno guard skips rows that merely borrow Added/Removed
        // coloring without being source lines (image block labels).
        match line.kind {
            DiffLineKind::Added if line.new_lineno.is_some() => added += 1,
            DiffLineKind::Removed if line.old_lineno.is_some() => removed += 1,
            _ => {}
        }
    }
    (added, removed)
}

/// Build a single-file read-only [`DiffLoadResult`] (no hunk buttons). The
/// whole view is one highlight [`DiffSegment`] carrying the file's full text.
pub(super) fn build_readonly_diff(
    old_content: &str,
    new_content: &str,
    rel_path: &str,
    mode: DiffMode,
) -> Option<DiffLoadResult> {
    if diff_skip_reason(old_content.as_bytes(), new_content.as_bytes()).is_some() {
        return Some(placeholder_diff_result(DIFF_TOO_LARGE));
    }
    let (view, hunk_starts, max_old, max_new) = build_diff_view(old_content, new_content, mode,
        std::time::Instant::now() + DIFF_TIMEOUT)?;
    let view_rows = view.len();
    Some(DiffLoadResult {
        view: view.into(),
        hunk_starts: hunk_starts.into(),
        hunks: Default::default(),
        segments: vec![DiffSegment::new(
            rel_path.to_owned(),
            old_content,
            new_content,
            0,
            view_rows,
        )],
        images: Vec::new(),
        img_sizing: ImgSizing::Fixed,
        max_old_lineno: max_old,
        max_new_lineno: max_new,
    })
}

/// Build the diff rows for a pair of blobs — the shared core of the single-file
/// and combined builders. No `DiffLoadResult` wrapping and no content retained;
/// returns `(view, hunk_starts, max_old_lineno, max_new_lineno)`, or None when
/// there is no textual change. See [`DiffMode`] for what each mode emits.
fn build_diff_view(
    old_content: &str,
    new_content: &str,
    mode: DiffMode,
    deadline: std::time::Instant,
) -> Option<(Vec<DiffViewLine>, Vec<usize>, usize, usize)> {
    if diff_skip_reason(old_content.as_bytes(), new_content.as_bytes()).is_some() {
        return Some((vec![placeholder_line(DIFF_TOO_LARGE)], Vec::new(), 0, 0));
    }
    let deadline = deadline.min(std::time::Instant::now() + DIFF_TIMEOUT);
    let old_lines: Vec<&[u8]> = old_content.as_bytes().split_inclusive(|&b| b == b'\n').collect();
    let new_lines: Vec<&[u8]> = new_content.as_bytes().split_inclusive(|&b| b == b'\n').collect();
    let ops = super::diff::whitespace_diff_ops(&old_lines, &new_lines, deadline);
    let mut view: Vec<DiffViewLine> = Vec::new();
    let mut hunk_starts: Vec<usize> = Vec::new();
    let mut old_ln: usize = 0;
    let mut new_ln: usize = 0;

    match mode {
        DiffMode::HunksOnly => {
            let groups = similar::group_diff_ops(ops.clone(), DIFF_CONTEXT_LINES);
            let total_hunks = groups.len();
            for (hi, group) in groups.iter().enumerate() {
                if hi > 0 {
                    view.push(DiffViewLine {
                        kind: DiffLineKind::HunkSpacer,
                        old_lineno: None,
                        new_lineno: None,
                        spans: Vec::new(),
                        file_status: None,
                    });
                }
                push_hunk_header(&mut view, &mut hunk_starts, hi, total_hunks);
                if let Some(first) = group.first() {
                    old_ln = first.old_range().start;
                    new_ln = first.new_range().start;
                }
                for op in group {
                    process_op(&old_lines, &new_lines, op, &mut view, &mut old_ln, &mut new_ln, deadline);
                }
            }
        }
        DiffMode::FullFile => {
            let ops = &ops;
            let total_hunks = count_hunks(ops);
            let mut hi = 0usize;
            let mut prev_unchanged = true;
            for op in ops {
                if op.tag() != similar::DiffTag::Equal && prev_unchanged {
                    push_hunk_header(&mut view, &mut hunk_starts, hi, total_hunks);
                    hi += 1;
                }
                process_op(&old_lines, &new_lines, op, &mut view, &mut old_ln, &mut new_ln, deadline);
                prev_unchanged = op.tag() == similar::DiffTag::Equal;
            }
        }
    }

    if view.is_empty() {
        return None;
    }

    Some((view, hunk_starts, old_ln, new_ln))
}

fn push_hunk_header(
    view: &mut Vec<DiffViewLine>,
    hunk_starts: &mut Vec<usize>,
    hi: usize,
    total: usize,
) {
    hunk_starts.push(view.len());
    view.push(DiffViewLine {
        kind: DiffLineKind::HunkHeader,
        old_lineno: Some(hi),
        new_lineno: Some(total),
        spans: Vec::new(),
        file_status: None,
    });
}

/// Count Unchanged→changed transitions (plus 1 if the first op is already a
/// change) — i.e. how many hunks the full-file renderer will emit.
fn count_hunks(ops: &[similar::DiffOp]) -> usize {
    let mut total = 0usize;
    let mut prev_unchanged = true;
    for op in ops {
        if op.tag() != similar::DiffTag::Equal && prev_unchanged {
            total += 1;
        }
        prev_unchanged = op.tag() == similar::DiffTag::Equal;
    }
    total
}

fn process_op(
    old_source: &[&[u8]],
    new_source: &[&[u8]],
    op: &similar::DiffOp,
    view: &mut Vec<DiffViewLine>,
    old_ln: &mut usize,
    new_ln: &mut usize,
    deadline: std::time::Instant,
) {
    use similar::ChangeTag;
    match op.tag() {
        similar::DiffTag::Equal => {
            for line in &new_source[op.new_range()] {
                *old_ln += 1;
                *new_ln += 1;
                let text = String::from_utf8_lossy(line);
                view.push(make_diff_line(
                    DiffLineKind::Unchanged,
                    Some(*old_ln),
                    Some(*new_ln),
                    make_single_span(&text, false),
                ));
            }
        }
        similar::DiffTag::Replace => {
            let mut old_lines = Vec::new();
            let mut new_lines = Vec::new();
            for change in op.iter_changes(old_source, new_source) {
                match change.tag() {
                    ChangeTag::Delete => old_lines.push(String::from_utf8_lossy(change.value()).into_owned()),
                    ChangeTag::Insert => new_lines.push(String::from_utf8_lossy(change.value()).into_owned()),
                    _ => {}
                }
            }
            let pairs = old_lines.len().min(new_lines.len());
            let skip_word_diff = old_lines.len() > 200 || new_lines.len() > 200;
            for i in 0..pairs {
                let old_text = old_lines[i].trim_end_matches('\n');
                let new_text = new_lines[i].trim_end_matches('\n');
                let (old_spans, new_spans) = if skip_word_diff {
                    (
                        make_single_span(old_text, true),
                        make_single_span(new_text, true),
                    )
                } else {
                    word_diff_spans_until(old_text, new_text, deadline)
                };
                *old_ln += 1;
                view.push(make_diff_line(
                    DiffLineKind::Removed,
                    Some(*old_ln),
                    None,
                    old_spans,
                ));
                *new_ln += 1;
                view.push(make_diff_line(
                    DiffLineKind::Added,
                    None,
                    Some(*new_ln),
                    new_spans,
                ));
            }
            for line in &old_lines[pairs..] {
                *old_ln += 1;
                view.push(make_diff_line(
                    DiffLineKind::Removed,
                    Some(*old_ln),
                    None,
                    make_single_span(line, true),
                ));
            }
            for line in &new_lines[pairs..] {
                *new_ln += 1;
                view.push(make_diff_line(
                    DiffLineKind::Added,
                    None,
                    Some(*new_ln),
                    make_single_span(line, true),
                ));
            }
        }
        similar::DiffTag::Delete => {
            for value in op.iter_changes(old_source, new_source) {
                *old_ln += 1;
                let text = String::from_utf8_lossy(value.value());
                view.push(make_diff_line(
                    DiffLineKind::Removed,
                    Some(*old_ln),
                    None,
                    make_single_span(&text, true),
                ));
            }
        }
        similar::DiffTag::Insert => {
            for value in op.iter_changes(old_source, new_source) {
                *new_ln += 1;
                let text = String::from_utf8_lossy(value.value());
                view.push(make_diff_line(
                    DiffLineKind::Added,
                    None,
                    Some(*new_ln),
                    make_single_span(&text, true),
                ));
            }
        }
    }
}

pub(crate) fn chrono_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// "3m", "2h", "4d", "5mo", "2y".
pub(crate) fn relative_time(now: i64, then: i64) -> String {
    let delta = (now - then).max(0);
    if delta < 60 {
        format!("{}s", delta)
    } else if delta < 3600 {
        format!("{}m", delta / 60)
    } else if delta < 86400 {
        format!("{}h", delta / 3600)
    } else if delta < 86400 * 30 {
        format!("{}d", delta / 86400)
    } else if delta < 86400 * 365 {
        format!("{}mo", delta / (86400 * 30))
    } else {
        format!("{}y", delta / (86400 * 365))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn many_files(n: usize) -> Vec<(String, GitFileStatus)> {
        (0..n)
            .map(|i| (format!("f{i:03}.txt"), GitFileStatus::Modified))
            .collect()
    }

    #[test]
    fn readonly_whitespace_diffs_keep_original_text_and_line_numbers() {
        let old = "before();\nold();\nafter();\n";
        let formatted = "  before ();\nold ();\n\tafter ();\n";
        let full = build_readonly_diff(old, formatted, "a.rs", DiffMode::FullFile).unwrap();
        assert!(full.hunk_starts.is_empty());
        assert_eq!(full.view[0].spans[0].text(), "  before ();");
        assert!(build_readonly_diff(old, formatted, "a.rs", DiffMode::HunksOnly).is_none());
        for mode in [DiffMode::FullFile, DiffMode::HunksOnly] {
            let changed = formatted.replace("old ()", "new ()");
            let result = build_readonly_diff(old, &changed, "a.rs", mode).unwrap();
            assert_eq!(result.hunk_starts.len(), 1);
            let changes: Vec<_> = result.view.iter().filter(|l|
                matches!(l.kind, DiffLineKind::Added | DiffLineKind::Removed)).collect();
            assert_eq!(changes.len(), 2);
            assert_eq!(changes[0].old_lineno, Some(2));
            assert_eq!(changes[1].new_lineno, Some(2));
            assert_eq!(changes[1].spans.iter().map(|s| s.text()).collect::<String>(), "new ();");
        }
    }

    #[test]
    fn readonly_diffs_guard_size_and_line_count_before_building_rows() {
        for content in ["x".repeat(DIFF_MAX_BYTES + 1), "\n".repeat(100_000)] {
            let result = build_readonly_diff("", &content, "file.txt", DiffMode::FullFile).unwrap();
            assert_eq!(result.view.len(), 1);
            assert!(result.hunk_starts.is_empty() && result.segments.is_empty());
        }
    }

    #[test]
    fn combined_diff_memory_budget_stops_between_files() {
        let files: Vec<_> = (0..20).map(|i| (format!("{i}.png"), GitFileStatus::Added)).collect();
        let result = build_combined_diff_deadline(&files, &mut |_| (
            BlobContent::Absent, BlobContent::Binary(Some(vec![1; 4 * 1024 * 1024]))
        ), std::time::Instant::now() + std::time::Duration::from_secs(10)).unwrap();
        assert!(result.retained_bytes() <= 32 * 1024 * 1024);
        assert!(result.view.last().unwrap().spans[0].text().contains("diff truncated"));
        assert!(!result.images.is_empty() && result.images.len() < files.len());
        assert!(result.images.iter().all(|img| img.view_start + img.rows as usize <= result.view.len()));
    }

    #[test]
    fn combined_diff_truncates_when_deadline_already_expired() {
        let files = many_files(200);
        let start = std::time::Instant::now();
        let result = build_combined_diff_deadline(
            &files,
            &mut |_| {
                (
                    BlobContent::Text("a\nb\nc\n".into()),
                    BlobContent::Text("a\nX\nc\n".into()),
                )
            },
            std::time::Instant::now(), // already expired
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "expired deadline must skip the per-file diffs, took {:?}",
            start.elapsed()
        );
        let result = result.unwrap();
        assert_eq!(result.view.len(), 1, "only the notice row should exist");
        assert_eq!(result.view[0].kind, DiffLineKind::FileHeader);
        assert!(result.view[0].spans[0].text().contains("diff truncated"));
        assert!(result.segments.is_empty());
        assert!(result.hunk_starts.is_empty());
    }

    #[test]
    fn combined_diff_truncation_row_is_last_and_completed_files_stay_consistent() {
        let files = many_files(200);
        let result = build_combined_diff_deadline(
            &files,
            &mut |p: &str| {
                // File 1 completes essentially instantly. File 2 deliberately
                // crosses the deadline, so the next loop-head check truncates
                // between complete files regardless of machine load.
                if p == "f001.txt" {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                (
                    BlobContent::Text("old\n".into()),
                    BlobContent::Text("new\n".into()),
                )
            },
            std::time::Instant::now() + std::time::Duration::from_millis(20),
        )
        .unwrap();

        let truncation_row = result.view.len() - 1;
        let last = &result.view[truncation_row];
        assert_eq!(last.kind, DiffLineKind::FileHeader);
        assert!(last.spans[0].text().contains("diff truncated"));

        // Both files finish atomically before the next loop-head deadline
        // check; everything after them is represented by the final notice.
        assert_eq!(result.segments.len(), 2);
        assert_eq!(result.segments[0].name, "f000.txt");
        assert_eq!(result.segments[1].name, "f001.txt");
        let file_headers = result
            .view
            .iter()
            .filter(|line| line.kind == DiffLineKind::FileHeader)
            .count();
        assert_eq!(file_headers, result.segments.len() + 1);

        // Completed-file rows, segments, and hunk starts must describe the same
        // prefix and never include the truncation row.
        for segment in &result.segments {
            assert!(segment.view_start < segment.view_end);
            assert!(segment.view_end <= truncation_row);
        }
        for &hunk in result.hunk_starts.iter() {
            assert!(hunk < truncation_row);
            assert!(
                result
                    .segments
                    .iter()
                    .any(|segment| hunk >= segment.view_start && hunk < segment.view_end)
            );
        }
    }
}
