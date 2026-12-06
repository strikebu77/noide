use std::collections::{HashSet, VecDeque};
use std::path::Path;

use git2::{DiffOptions, Oid, Repository};

use crate::git::diff::{
    image_diff_result, make_file_header,
    push_image_block, DiffMode, DiffRows, DiffImage, DiffLineKind, DiffLineSources, DiffLoadResult,
    DiffSegment, DiffViewLine, ImgSizing, DIFF_MAX_BYTES,
    DIFF_TIMEOUT, DIFF_TOO_LARGE, diff_skip_reason, placeholder_diff_result,
};
use crate::git::{DiffBytes, GitFileStatus};

pub(crate) const SHORT_COMMIT_HASH_LEN: usize = 7;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitFile {
    pub rel_path: String,
    pub status: GitFileStatus,
    pub added: usize,
    pub removed: usize,
}

impl CommitFile {
    pub(crate) fn new(rel_path: String, status: GitFileStatus, counts: Option<(usize, usize)>) -> Self {
        let (added, removed) = counts.unwrap_or_default();
        Self { rel_path, status, added, removed }
    }
}

/// Look for the ancestor where all sides of a merge rejoin. Limit the probe
/// so a long-lived side branch can fall back to the ordinary sorted walk.
fn merge_boundary(repo: &Repository, tip: Oid, budget: usize) -> Option<Oid> {
    let mut pending = VecDeque::from([tip]);
    let mut seen = HashSet::from([tip]);
    while let Some(oid) = pending.pop_front() {
        let commit = repo.find_commit(oid).ok()?;
        if commit.parent_count() == 0 {
            return None;
        }
        for parent in commit.parent_ids() {
            if seen.insert(parent) {
                if seen.len() > budget {
                    return None;
                }
                pending.push_back(parent);
            }
        }
        // Every visited commit has a parent. With just one unexplored
        // parent left, every path through this DAG leads to it. All the
        // visited commits therefore precede it in topological order.
        if pending.len() == 1 {
            return pending.pop_front();
        }
    }
    None
}

impl Commit {
    pub(crate) fn from_git(c: &git2::Commit, now: i64) -> Self {
        let oid = c.id();
        let sig = c.author();
        Self {
            oid,
            short: oid.to_string()[..SHORT_COMMIT_HASH_LEN].to_owned(),
            subject: c.summary().ok().flatten().unwrap_or("").to_owned(),
            body: c.body().ok().flatten().unwrap_or("").to_owned(),
            author: sig.name().unwrap_or("").to_owned(),
            email: sig.email().unwrap_or("").to_owned(),
            relative: relative_time(now, c.time().seconds()),
        }
    }
}

// Stream a small batch first so the latest diff can open before the full page.
pub(crate) const FIRST_SCREEN_COMMITS: usize = 4;

/// These rows have a known topological order without walking any branches.
/// A merge is included as the last row until the history worker orders its parents.
pub(super) fn first_screen(mut head: git2::Commit<'_>) -> Vec<Commit> {
    let now = chrono_now();
    let mut rows = Vec::with_capacity(FIRST_SCREEN_COMMITS);
    loop {
        rows.push(Commit::from_git(&head, now));
        if rows.len() == FIRST_SCREEN_COMMITS || head.parent_count() != 1 { break; }
        let Ok(parent) = head.parent(0) else { break };
        head = parent;
    }
    rows
}

/// Read the first page from one snapshot of HEAD. On a linear stretch there
/// is only one possible next commit. At a merge, let libgit2 order the
/// branches by topology and time, including ties and skewed timestamps.
pub(crate) fn visit_commits(repo_root: &Path, max: usize, mut visit: impl FnMut(Commit)) {
    let Ok(repo) = Repository::open(repo_root) else { return };
    let Ok(head) = repo.head().and_then(|r| r.peel_to_commit()) else { return };
    let mut next = head.id();
    let now = chrono_now();
    let mut remaining = max;
    while remaining > 0 {
        let Ok(commit) = repo.find_commit(next) else { break };
        if commit.parent_count() <= 1 || remaining == 1 {
            visit(Commit::from_git(&commit, now));
            remaining -= 1;
            let Ok(parent) = commit.parent_id(0) else { break };
            next = parent;
            continue;
        }

        let base = merge_boundary(&repo, next, max.saturating_mul(2));
        let Ok(mut walk) = repo.revwalk() else { break };
        if walk.set_sorting(git2::Sort::TIME | git2::Sort::TOPOLOGICAL).is_err()
            || walk.push(next).is_err()
        {
            break;
        }
        if let Some(base) = base && walk.hide(base).is_err() {
            break;
        }
        for result in walk.take(remaining) {
            let Ok(oid) = result else { return };
            if let Ok(c) = repo.find_commit(oid) {
                visit(Commit::from_git(&c, now));
                remaining -= 1;
            }
        }
        let Some(base) = base else { break };
        next = base;
    }
}

/// Commit tree + first-parent tree, the two sides every per-commit diff uses.
fn commit_trees<'r>(
    repo: &'r Repository,
    oid: Oid,
) -> Option<(git2::Tree<'r>, Option<(Oid, git2::Tree<'r>)>)> {
    let c = repo.find_commit(oid).ok()?;
    let tree = c.tree().ok()?;
    let parent = c.parent(0).ok().and_then(|p| p.tree().ok().map(|tree| (p.id(), tree)));
    Some((tree, parent))
}

/// libgit2's tree diff visits the contents of identical directories. A small
/// root can cheaply tell it which paths to visit for both hunks and file stats.
fn scope_to_changed_roots(opts: &mut DiffOptions, old: &git2::Tree, new: &git2::Tree) {
    // Bound both the extra root lookups and libgit2's pathspec list.
    if old.len().max(new.len()) > 64 { return; }
    let mut paths = Vec::new();
    let mut skipped_dir = false;
    for entry in new.iter() {
        let unchanged = old.get_name_bytes(entry.name_bytes()).is_some_and(|before| {
            before.id() == entry.id() && before.filemode_raw() == entry.filemode_raw()
        });
        if unchanged {
            skipped_dir |= entry.kind() == Some(git2::ObjectType::Tree);
        } else {
            paths.push(entry.name_bytes().to_vec());
        }
    }
    if !skipped_dir { return; }
    for entry in old.iter() {
        if new.get_name_bytes(entry.name_bytes()).is_none() {
            paths.push(entry.name_bytes().to_vec());
        }
    }
    // libgit2 can still parse directory and gitlink names as patterns.
    // Keep its unrestricted walk for such names.
    if paths.iter().flatten().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(b)) {
        opts.disable_pathspec_match(true);
        for path in paths { opts.pathspec(path); }
    }
}

fn commit_diff<'r>(
    repo: &'r Repository, parent: Option<&git2::Tree>, tree: &git2::Tree, mut opts: DiffOptions,
) -> Option<git2::Diff<'r>> {
    if let Some(old) = parent {
        if old.id() == tree.id() { return None; }
        scope_to_changed_roots(&mut opts, old, tree);
    }
    repo.diff_tree_to_tree(parent, Some(tree), Some(&mut opts)).ok()
}

/// Enumerate files changed by this commit (vs its first parent). Returns
/// paths relative to the repo root, along with status + per-file diff stats.
pub fn load_commit_files(repo: &Repository, commit_oid: Oid) -> Vec<CommitFile> {
    let Some((tree, parent)) = commit_trees(repo, commit_oid) else {
        return Vec::new();
    };

    let mut opts = DiffOptions::new();
    // Only +/- lines are counted; context lines would just burn callbacks.
    opts.context_lines(0);
    opts.max_size(DIFF_MAX_BYTES as i64);
    commit_diff(repo, parent.as_ref().map(|(_, tree)| tree), &tree, opts)
        .map(|diff| collect_diff_files(&diff)).unwrap_or_default()
}

/// Map a libgit2 delta status to our `GitFileStatus` vocabulary.
fn delta_to_status(status: git2::Delta) -> GitFileStatus {
    match status {
        git2::Delta::Added | git2::Delta::Copied => GitFileStatus::Added,
        git2::Delta::Untracked => GitFileStatus::Untracked,
        git2::Delta::Deleted => GitFileStatus::Deleted,
        git2::Delta::Conflicted => GitFileStatus::Conflicted,
        _ => GitFileStatus::Modified,
    }
}

/// libgit2 visits a file before any of its lines. Count them in place so a
/// large diff needs neither a materialized patch nor a path lookup per line.
pub(super) fn for_each_diff_file(
    diff: &git2::Diff,
    mut visit: impl FnMut(String, git2::Delta, Option<(usize, usize)>),
) {
    let mut previous = None;
    let counts = std::cell::Cell::new(None);
    let mut finish = |file: Option<(String, git2::Delta)>| {
        if let Some((path, status)) = file {
            visit(path, status, counts.take());
        }
    };
    let _ = diff.foreach(
        &mut |delta, _| {
            let path = delta
                .new_file()
                .path()
                .or_else(|| delta.old_file().path())
                .and_then(Path::to_str)
                .unwrap_or_default();
            finish(previous.replace((path.to_owned(), delta.status())));
            true
        },
        None,
        None,
        Some(&mut |_, _, line| {
            let (added, removed) = counts.get().unwrap_or_default();
            counts.set(Some((
                added + usize::from(line.origin() == '+'),
                removed + usize::from(line.origin() == '-'),
            )));
            true
        }),
    );
    finish(previous);
}

fn collect_diff_files(diff: &git2::Diff) -> Vec<CommitFile> {
    let mut files = Vec::new();
    for_each_diff_file(diff, |rel_path, status, counts| {
        if !rel_path.is_empty() {
            files.push(CommitFile::new(rel_path, delta_to_status(status), counts));
        }
    });
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    files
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
    let (tree, parent) = commit_trees(repo, commit_oid)?;
    let path = Path::new(rel_path);

    let new_content = blob_content(repo, Some(&tree), path);
    let old_content = blob_content(repo, parent.as_ref().map(|(_, tree)| tree), path);
    if crate::img::is_image_name(rel_path) {
        return Some(image_diff_result(old_content.into_image(), new_content.into_image(), img_layout));
    }
    if let Some(line) = old_content.placeholder(&new_content, DIFF_TOO_LARGE) {
        return Some(super::diff::single_line_result(line));
    }
    let result = build_readonly_diff(&String::from_utf8_lossy(old_content.bytes()),
        &String::from_utf8_lossy(new_content.bytes()), path, DiffMode::FullFile)?;
    Some(result.with_line_sources(DiffLineSources::Commit {
        parent: parent.map(|(oid, _)| oid), commit: commit_oid,
    }))
}

/// Concatenate every file's diff in `commit_oid` into one view (read-only).
/// File boundaries are marked with a `FileHeader` line.
pub fn load_commit_full_diff(repo: &Repository, commit_oid: Oid) -> Option<DiffLoadResult> {
    let (tree, parent) = commit_trees(repo, commit_oid)?;
    let (parent_oid, parent_tree) = parent.as_ref().map(|(oid, tree)| (*oid, tree)).unzip();

    // Deltas only — no content callbacks. Each file's status comes free from
    // its delta; the header's `+N -M` stats are counted from the per-file diff
    // `build_combined_diff` already builds, so no extra line-counting pass
    // (`load_commit_files`) is needed here.
    let diff = commit_diff(repo, parent_tree, &tree, DiffOptions::new())?;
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

    build_combined_diff(files.iter().map(|(p, s)| (p.as_str(), *s)), |rel_path| {
        let path = Path::new(rel_path);
        (
            blob_content(repo, parent_tree, path),
            blob_content(repo, Some(&tree), path),
            DiffLineSources::Commit { parent: parent_oid, commit: commit_oid },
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
/// `sides(rel_path)` yields the old and new contents and line sources for that file; a
/// binary either side renders an operation-aware notice. Shared by the commit
/// and working-tree combined diffs. The header's stats are counted from each
/// file's own diff (the green/red lines right below it), so they always match
/// what's shown — no separate libgit2 counting pass. Each file also yields a
/// [`DiffSegment`] over the rows it owns so the viewer can syntax-highlight it
/// in its own language, lazily, when it scrolls on screen.
fn build_combined_diff<'a>(
    files: impl ExactSizeIterator<Item = (&'a str, GitFileStatus)>,
    mut sides: impl FnMut(&str) -> (DiffBytes, DiffBytes, DiffLineSources),
) -> Option<DiffLoadResult> {
    build_combined_diff_deadline(
        files,
        &mut sides,
        std::time::Instant::now() + COMBINED_DIFF_DEADLINE,
        std::time::Instant::now,
    )
}

/// The clock is injectable so tests can expire the budget between files.
fn build_combined_diff_deadline<'a>(
    files: impl ExactSizeIterator<Item = (&'a str, GitFileStatus)>,
    sides: &mut impl FnMut(&str) -> (DiffBytes, DiffBytes, DiffLineSources),
    deadline: std::time::Instant,
    mut now: impl FnMut() -> std::time::Instant,
) -> Option<DiffLoadResult> {
    if files.len() == 0 {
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
        if now() >= deadline {
            truncated = true;
            break;
        }
        let (old_content, new_content, line_sources) = sides(rel_path);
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
            view.push(make_file_header(rel_path, status, 0, 0));
            push_image_block(
                &mut view,
                &mut images,
                old_content.into_image(),
                new_content.into_image(),
                None,
            );
            continue;
        }
        if let Some(line) = old_content.placeholder(&new_content, DIFF_TOO_LARGE) {
            view.push(make_file_header(rel_path, status, 0, 0));
            view.push(line);
            continue;
        }
        let old = String::from_utf8_lossy(old_content.bytes());
        let new = String::from_utf8_lossy(new_content.bytes());
        // Lossy conversion may expand invalid UTF-8 beyond the raw input size.
        retained += old.len().saturating_sub(old_content.bytes().len())
            + new.len().saturating_sub(new_content.bytes().len());
        let rows = if diff_skip_reason(old.as_bytes(), new.as_bytes()).is_some() {
            Some(DiffRows::placeholder(DIFF_TOO_LARGE))
        } else {
            DiffRows::build(old.as_bytes(), new.as_bytes(), DiffMode::HunksOnly,
                deadline.min(std::time::Instant::now() + DIFF_TIMEOUT))
        };
        match rows {
            Some(rows) => {
                let bytes = crate::git::diff::view_retained_bytes(&rows.view)
                    + rows.hunk_starts.capacity() * std::mem::size_of::<usize>();
                if retained + bytes > COMBINED_MAX_BYTES || view.len() + rows.view.len() + 1 > COMBINED_MAX_ROWS {
                    truncated = true;
                    break;
                }
                retained += bytes;
                let (added, removed) = count_changes(&rows.view);
                view.push(make_file_header(rel_path, status, added, removed));
                // This file's content rows occupy [seg_start, seg_end). Its own
                // full text becomes a highlight segment over that range, so each
                // file in the combined view is highlighted in its own language —
                // lazily, only when it scrolls into the viewport.
                let seg_start = view.len();
                for start in rows.hunk_starts {
                    hunk_starts.push(seg_start + start);
                }
                max_old = max_old.max(rows.max_old);
                max_new = max_new.max(rows.max_new);
                view.extend(rows.view);
                let seg_end = view.len();
                let mut segment = DiffSegment::new(
                    Path::new(rel_path),
                    &old,
                    &new,
                    seg_start,
                    seg_end,
                );
                segment.line_sources = line_sources;
                segments.push(segment);
            }
            // No textual change (e.g. mode-only) — still show the header.
            None => view.push(make_file_header(rel_path, status, 0, 0)),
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

    let file_headers = view.iter().enumerate()
        .filter_map(|(i, row)| (row.kind == DiffLineKind::FileHeader).then_some(i))
        .collect();
    Some(DiffLoadResult {
        view: view.into(),
        file_headers,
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
        Ok(d) => {
            let mut files = collect_diff_files(&d);
            if side == WorkingSide::Staged {
                files.retain(|file| file.status != GitFileStatus::Conflicted);
            }
            files
        }
        Err(_) => Vec::new(),
    }
}

/// Combined read-only diff of one side's changes, one `FileHeader`-banner
/// block per file. The analogue of [`load_commit_full_diff`].
#[cfg(test)]
pub fn load_working_full_diff(repo: &Repository, side: WorkingSide) -> Option<DiffLoadResult> {
    load_working_diff_files(repo, side, &load_working_files(repo, side), None)
}

/// The working node already has a complete list. Reuse blob IDs only while
/// the on-disk index matches, and read the worktree side afresh on every load.
pub(crate) fn load_working_diff_files(
    repo: &Repository, side: WorkingSide, files: &[CommitFile], cached: Option<&super::status::paths::WorkingIndex>,
) -> Option<DiffLoadResult> {
    let head = if side == WorkingSide::Staged { head_tree(repo) } else { None };
    let cached = cached.filter(|i| i.current());
    let index = if cached.is_none() { Some(repo.index().ok()?) } else { None };
    build_combined_diff(files.iter().map(|f| (f.rel_path.as_str(), f.status)), |path| {
        let oid = match cached {
            Some(i) => i.blobs.get(path).copied(),
            None => index.as_ref().and_then(|i| i.get_path(Path::new(path), 0)).map(|e| e.id),
        };
        let indexed = super::diff::read_optional_blob(repo, oid, crate::img::is_image_name(path));
        match side {
            WorkingSide::Staged => (
                blob_content(repo, head.as_ref(), Path::new(path)), indexed, DiffLineSources::None,
            ),
            WorkingSide::Unstaged => {
                let workdir = workdir_content(repo, path);
                let sources = if matches!(workdir, DiffBytes::Bytes(_)) {
                    DiffLineSources::Worktree
                } else {
                    DiffLineSources::None
                };
                (indexed, workdir, sources)
            }
        }
    })
}

fn workdir_content(repo: &Repository, path: &str) -> DiffBytes {
    repo.workdir().and_then(|root| {
        super::read_workdir_bytes(&root.join(path), crate::img::is_image_name(path)).ok()
    }).unwrap_or(DiffBytes::Absent)
}

fn blob_content(repo: &Repository, tree: Option<&git2::Tree>, path: &Path) -> DiffBytes {
    let oid = tree.and_then(|tree| tree.get_path(path).ok()).map(|e| e.id());
    super::diff::read_optional_blob(repo, oid, crate::img::is_image_name(path.to_str().unwrap_or("")))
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
    rel_path: &Path,
    mode: DiffMode,
) -> Option<DiffLoadResult> {
    if diff_skip_reason(old_content.as_bytes(), new_content.as_bytes()).is_some() {
        return Some(placeholder_diff_result(DIFF_TOO_LARGE));
    }
    let rows = DiffRows::build(old_content.as_bytes(), new_content.as_bytes(), mode,
        std::time::Instant::now() + DIFF_TIMEOUT)?;
    Some(rows.into_file(rel_path, old_content, new_content))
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
    use crate::test_support::TestDir;
    use std::time::{Duration, Instant};

    fn load_commits(root: &Path, max: usize) -> Vec<Commit> {
        let mut commits = Vec::new();
        visit_commits(root, max, |c| commits.push(c));
        commits
    }

    #[test]
    fn scoped_commit_diffs_match_unrestricted_tree_diffs() {
        let dir = TestDir::new();
        let repo = Repository::init(&dir).unwrap();
        let blob = repo.blob(b"content\n").unwrap();
        let tree = |entries: &[(&str, Oid, i32)]| {
            let mut builder = repo.treebuilder(None).unwrap();
            for &(name, id, mode) in entries { builder.insert(name, id, mode).unwrap(); }
            repo.find_tree(builder.write().unwrap()).unwrap()
        };
        let nested = tree(&[("a", blob, 0o100644)]);
        let changed = tree(&[("b", blob, 0o100644)]);
        for dirname in ["src", "!src[*]"] {
            let old = tree(&[("stable", nested.id(), 0o040000), (dirname, nested.id(), 0o040000),
                ("deleted", blob, 0o100644), ("script", blob, 0o100644), ("swap", blob, 0o100644)]);
            let new = tree(&[("stable", nested.id(), 0o040000), (dirname, changed.id(), 0o040000),
                ("added", blob, 0o100644), ("script", blob, 0o100755), ("swap", nested.id(), 0o040000)]);
            for (from, to) in [(&old, &new), (&new, &old)] {
                let expected = repo.diff_tree_to_tree(Some(from), Some(to), None).unwrap();
                let actual = commit_diff(&repo, Some(from), to, DiffOptions::new()).unwrap();
                assert_eq!(collect_diff_files(&actual), collect_diff_files(&expected));
            }
            assert!(commit_diff(&repo, Some(&new), &new, DiffOptions::new()).is_none());
        }
    }

    #[test]
    fn history_pages_match_the_full_topological_walk() {
        let dir = TestDir::new();
        let repo = Repository::init(&dir).unwrap();
        let tree = repo.find_tree(repo.treebuilder(None).unwrap().write().unwrap()).unwrap();
        let commit = |subject: &str, time: i64, parents: &[Oid]| {
            let sig = git2::Signature::new("Test", "t@example.org", &git2::Time::new(time, 0)).unwrap();
            let parents: Vec<_> = parents.iter().map(|&id| repo.find_commit(id).unwrap()).collect();
            repo.commit(None, &sig, &sig, subject, &tree, &parents.iter().collect::<Vec<_>>()).unwrap()
        };
        assert!(load_commits(&dir, 500).is_empty()); // unborn HEAD
        let root = commit("root", 100, &[]);
        let base = commit("base", 90, &[root]);
        let left = commit("left", 60, &[base]);
        let right = commit("right", 60, &[base]); // tie and clock skew
        let merge = commit("merge", 20, &[left, right]);
        let next = commit("next", 10, &[merge]);
        let crossing = commit("crossing merge", 60, &[right, left]);
        let rejoined = commit("rejoin", 30, &[next, crossing]);
        let other_root = commit("independent", 200, &[]);
        let unrelated = commit("join histories", 50, &[other_root, next]);

        assert_eq!(merge_boundary(&repo, merge, 10), Some(base));
        assert_eq!(merge_boundary(&repo, merge, 2), None);
        assert_eq!(merge_boundary(&repo, unrelated, 20), None);
        for tip in [base, merge, next, rejoined, unrelated] {
            repo.set_head_detached(tip).unwrap();
            let mut walk = repo.revwalk().unwrap();
            walk.set_sorting(git2::Sort::TIME | git2::Sort::TOPOLOGICAL).unwrap();
            walk.push(tip).unwrap();
            let expected: Vec<_> = walk.collect::<Result<_, _>>().unwrap();
            let first = first_screen(repo.find_commit(tip).unwrap());
            assert_eq!(first.iter().map(|c| c.oid).collect::<Vec<_>>(), expected[..first.len()]);
            for limit in 0..=expected.len() + 1 {
                let page = load_commits(&dir, limit);
                let actual: Vec<_> = page.iter().map(|c| c.oid).collect();
                assert_eq!(actual, expected[..limit.min(expected.len())], "tip={tip}, limit={limit}");
            }
        }

        repo.set_head_detached(next).unwrap();
        std::fs::write(repo.path().join("shallow"), format!("{base}\n")).unwrap();
        let shallow = load_commits(&dir, 500);
        assert_eq!(shallow.len(), 5);
        assert_eq!(shallow.last().unwrap().oid, base);
    }

    fn many_files(n: usize) -> Vec<(String, GitFileStatus)> {
        (0..n)
            .map(|i| (format!("f{i:03}.txt"), GitFileStatus::Modified))
            .collect()
    }

    #[test]
    fn readonly_whitespace_diffs_keep_original_text_and_line_numbers() {
        let old = "before();\nold();\nafter();\n";
        let formatted = "  before ();\nold ();\n\tafter ();\n";
        let path = Path::new("a.rs");
        let full = build_readonly_diff(old, formatted, path, DiffMode::FullFile).unwrap();
        assert!(full.hunk_starts.is_empty());
        assert_eq!(full.view[0].spans[0].text(), "  before ();");
        assert!(build_readonly_diff(old, formatted, path, DiffMode::HunksOnly).is_none());
        for mode in [DiffMode::FullFile, DiffMode::HunksOnly] {
            let changed = formatted.replace("old ()", "new ()");
            let result = build_readonly_diff(old, &changed, path, mode).unwrap();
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
            let result = build_readonly_diff("", &content, Path::new("file.txt"), DiffMode::FullFile).unwrap();
            assert_eq!(result.view.len(), 1);
            assert!(result.hunk_starts.is_empty() && result.segments.is_empty());
        }
    }

    #[test]
    fn combined_diff_memory_budget_stops_between_files() {
        let files: Vec<_> = (0..20).map(|i| (format!("{i}.png"), GitFileStatus::Added)).collect();
        let result = build_combined_diff_deadline(files.iter().map(|(p, s)| (p.as_str(), *s)), &mut |_| (
            DiffBytes::Absent, DiffBytes::Bytes(vec![1; 4 * 1024 * 1024]), DiffLineSources::None,
        ), Instant::now() + Duration::from_secs(10), Instant::now).unwrap();
        assert!(result.retained_bytes() <= 32 * 1024 * 1024);
        assert!(result.view.last().unwrap().spans[0].text().contains("diff truncated"));
        assert!(!result.images.is_empty() && result.images.len() < files.len());
        assert!(result.images.iter().all(|img| img.view_start + img.rows as usize <= result.view.len()));
    }

    #[test]
    fn combined_diff_truncates_when_deadline_already_expired() {
        let files = many_files(200);
        let deadline = Instant::now();
        let result = build_combined_diff_deadline(
            files.iter().map(|(p, s)| (p.as_str(), *s)),
            &mut |_| panic!("expired deadline must skip the per-file diffs"),
            deadline,
            || deadline,
        ).unwrap();
        assert_eq!(result.view.len(), 1, "only the notice row should exist");
        assert_eq!(result.view[0].kind, DiffLineKind::FileHeader);
        assert!(result.view[0].spans[0].text().contains("diff truncated"));
        assert!(result.segments.is_empty());
        assert!(result.hunk_starts.is_empty());
    }

    #[test]
    fn combined_diff_truncation_row_is_last_and_completed_files_stay_consistent() {
        let files = many_files(3);
        let start = Instant::now();
        let deadline = start + Duration::from_secs(10);
        let mut clock = [start, start, deadline].into_iter();
        let result = build_combined_diff_deadline(
            files.iter().map(|(p, s)| (p.as_str(), *s)),
            &mut |p| {
                assert_ne!(p, "f002.txt", "the expired budget must skip the next file");
                (
                    DiffBytes::Bytes("old\n".into()),
                    DiffBytes::Bytes("new\n".into()),
                    DiffLineSources::None,
                )
            },
            deadline,
            || clock.next().unwrap(),
        )
        .unwrap();

        let truncation_row = result.view.len() - 1;
        let last = &result.view[truncation_row];
        assert_eq!(last.kind, DiffLineKind::FileHeader);
        assert!(last.spans[0].text().contains("diff truncated"));

        // Both files finish atomically before the next loop-head deadline
        // check; everything after them is represented by the final notice.
        assert_eq!(result.segments.len(), 2);
        assert_eq!(result.segments[0].path.as_ref(), Path::new("f000.txt"));
        assert_eq!(result.segments[1].path.as_ref(), Path::new("f001.txt"));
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
