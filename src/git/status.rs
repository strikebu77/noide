pub(crate) mod paths;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use crate::git::log::{load_working_files, working_diff, CommitFile, WorkingSide};
use crate::git::GitFileStatus;

/// Git paths use forward slashes even when filesystem events use Windows separators.
pub(crate) fn git_path(path: &Path) -> Option<std::borrow::Cow<'_, str>> {
    let text = path.to_str()?;
    #[cfg(windows)]
    if text.contains('\\') { return Some(text.replace('\\', "/").into()); }
    Some(text.into())
}

/// A request for the persistent background status worker.
pub struct StatusRequest {
    pub cwd: PathBuf,
    pub include_working: bool,
    /// Literal worktree-relative paths. None requests a full scoped scan.
    pub paths: Option<Vec<String>>,
    /// Include current HEAD-to-index deltas in addition to the known paths.
    pub index_changed: bool,
    pub clean_revision: Option<paths::IndexRevision>,
}

pub enum StatusReply {
    Full(GitStatusResult),
    Files { cwd: PathBuf, files: Vec<paths::FileChange>, index_changed: bool },
    Retry,
}

/// Long-lived status scanner. The spawned thread owns its repository handle
/// exclusively. Path scans reuse it, while full scans rediscover the repository
/// to pick up initialization, removal, or a replaced gitfile.
pub struct StatusWorker {
    pub requests: mpsc::Sender<StatusRequest>,
    pub replies: mpsc::Receiver<StatusReply>,
}

impl StatusWorker {
    pub fn start(wake: crate::wake::Wake) -> Self {
        let (requests, rx) = mpsc::channel::<StatusRequest>();
        let (tx, replies) = mpsc::channel();
        std::thread::spawn(move || {
            let mut cached: Option<(PathBuf, git2::Repository)> = None;
            for mut request in rx {
                if request.paths.is_none() || cached.as_ref().is_none_or(|(cwd, _)| *cwd != request.cwd) {
                    cached = git2::Repository::discover(&request.cwd).ok()
                        .map(|repo| (request.cwd.clone(), repo));
                }
                let result = match &cached {
                    Some((_, repo)) => read_consistent_status(repo, || {
                        match request.paths.as_mut().and_then(|p| {
                            if request.index_changed { paths::add_staged_paths(repo, p)?; }
                            paths::read(repo, p, request.clean_revision)
                        }) {
                            Some(files) => StatusReply::Files { cwd: request.cwd, files, index_changed: request.index_changed },
                            None => StatusReply::Full(scan_status_with_repo(repo, request.cwd, request.include_working)),
                        }
                    }),
                    None => StatusReply::Full(GitStatusResult::empty(request.cwd)),
                };
                if tx.send(result).is_err() { break; }
                wake.notify();
            }
        });
        Self { requests, replies }
    }
}

fn read_consistent_status(repo: &git2::Repository, scan: impl FnOnce() -> StatusReply) -> StatusReply {
    let before = paths::ScanRevision::read(repo);
    let reply = scan();
    // A file moved between index and worktree comparisons can disappear
    // from both sides of a mixed snapshot.
    if before == paths::ScanRevision::read(repo) { reply } else { StatusReply::Retry }
}

#[derive(Clone, Default)]
pub struct GitState {
    pub branch: Option<String>,
    pub ahead_behind: Option<(usize, usize)>,
    pub repo_root: Option<PathBuf>,
    /// Recent rows from the background scan, ready for the first log open.
    pub first_commits: Vec<super::log::Commit>,
    /// In-progress repository operation badge ("MERGING", "REBASING 2/5",
    /// "CHERRY-PICKING", "REVERTING", "BISECTING", "AM"). None when clean.
    pub op: Option<String>,
    pub stash_count: usize,
}

impl GitState {
    /// Metadata needed for navigation and the header while status loads.
    pub fn for_directory(repo: &git2::Repository) -> Self {
        Self::read(repo, false)
    }

    /// Read branch name, ahead/behind counts, workdir root, in-progress
    /// operation state, and stash count from a libgit2 repository handle.
    /// Falls back to `origin/<branch>` when no explicit upstream is
    /// configured. A detached HEAD renders as `@<shorthash>` with no
    /// ahead/behind (syncing a detached HEAD is meaningless).
    pub fn from_repo(repo: &git2::Repository) -> Self {
        Self::read(repo, true)
    }

    fn read(repo: &git2::Repository, full: bool) -> Self {
        let mut state = GitState {
            repo_root: repo.workdir().map(|p| p.to_path_buf()),
            op: op_badge(repo),
            stash_count: repo.reflog("refs/stash").map(|r| r.len()).unwrap_or(0),
            ..GitState::default()
        };

        let head = match repo.head() {
            Ok(head) => head,
            Err(err) if err.code() == git2::ErrorCode::UnbornBranch => {
                state.branch = repo.find_reference("HEAD").ok().and_then(|head| {
                    let target = head.symbolic_target().ok().flatten()?;
                    target.strip_prefix("refs/heads/").map(str::to_owned)
                });
                return state;
            }
            Err(_) => return state,
        };
        if full && let Ok(tip) = head.peel_to_commit() {
            state.first_commits = super::log::first_screen(tip);
        }
        if repo.head_detached().unwrap_or(false) {
            state.branch = head.target().map(|oid| {
                let hex = oid.to_string();
                format!("@{}", &hex[..7])
            });
            return state;
        }
        state.branch = head.shorthand().ok().map(str::to_owned);

        if full && let (Some(local_oid), Some(branch)) = (head.target(), state.branch.as_deref()) {
            let tracking_ref = if super::sync::configured_upstream(repo, branch).is_some() {
                repo.branch_upstream_name(head.name().unwrap_or("")).ok()
                    .and_then(|name| name.as_str().ok().map(str::to_owned))
            } else {
                Some(format!("refs/remotes/origin/{branch}"))
            };
            let remote_oid = tracking_ref.and_then(|name| repo.refname_to_id(&name).ok());

            if let Some(remote_oid) = remote_oid {
                if let Ok(ab) = repo.graph_ahead_behind(local_oid, remote_oid) {
                    state.ahead_behind = Some(ab);
                }
            }
        }

        state
    }
}

/// Map `repo.state()` to the conventional ALL-CAPS badge used by starship /
/// git-prompt.sh; rebase badges carry a `cur/total` step counter read from the
/// sequencer files in the git dir.
fn op_badge(repo: &git2::Repository) -> Option<String> {
    use git2::RepositoryState as S;
    match repo.state() {
        S::Clean => None,
        S::Merge => Some("MERGING".into()),
        S::Revert | S::RevertSequence => Some("REVERTING".into()),
        S::CherryPick | S::CherryPickSequence => Some("CHERRY-PICKING".into()),
        S::Bisect => Some("BISECTING".into()),
        S::Rebase | S::RebaseInteractive | S::RebaseMerge => {
            Some(match rebase_progress(repo.path()) {
                Some((cur, total)) => format!("REBASING {cur}/{total}"),
                None => "REBASING".into(),
            })
        }
        S::ApplyMailbox | S::ApplyMailboxOrRebase => Some("AM".into()),
    }
}

/// `(current, total)` rebase step, from `rebase-merge/msgnum` + `end`
/// (merge/interactive backend) or `rebase-apply/next` + `last` (am backend).
fn rebase_progress(git_dir: &Path) -> Option<(usize, usize)> {
    let read_num = |rel: &str| -> Option<usize> {
        std::fs::read_to_string(git_dir.join(rel))
            .ok()?
            .trim()
            .parse()
            .ok()
    };
    read_num("rebase-merge/msgnum")
        .zip(read_num("rebase-merge/end"))
        .or_else(|| read_num("rebase-apply/next").zip(read_num("rebase-apply/last")))
}

/// Everything the git status scan produces, as plain data (no `git2` handles)
/// so the O(repo-size) `repo.statuses()` walk + ahead/behind + stat diffs can
/// run on a background thread and be applied on the main thread. Maps are keyed
/// as the apply step (`App::apply_git_status`) expects: `status_map` by
/// repo-relative path (raw libgit2 paths), everything else by cwd-relative path.
#[derive(Default)]
pub struct GitStatusResult {
    /// The cwd this scan was computed for. `App::try_finish_git_status` drops
    /// the result if the user changed directory while it was in flight — a
    /// stale scan must never paint the new directory's entries.
    pub cwd: PathBuf,
    pub git: GitState,
    pub rel_prefix: String,
    /// Untracked entries inherit the ignore rule on the current directory.
    pub cwd_ignored: bool,
    pub status_map: HashMap<String, GitFileStatus>,
    pub dir_counts: HashMap<String, HashMap<GitFileStatus, usize>>,
    /// Cwd-relative ignored directories with no tracked descendants. Their
    /// children can inherit the badge without an index lookup.
    pub ignored_dirs: HashSet<String>,
    /// Repo-relative paths reported by libgit2 as collapsed wholly-untracked
    /// directories. Paths are normalized without the trailing slash.
    pub untracked_dirs: HashSet<String>,
    pub unstaged_stats: HashMap<String, (usize, usize)>,
    pub staged_files: Vec<crate::tree::StagedFile>,
    /// Complete repository-wide file lists for the log. A browser scan at the
    /// worktree root can supply these from its existing stats walks when all
    /// untracked files were reported individually.
    pub working: Option<(Vec<CommitFile>, Vec<CommitFile>)>,
    pub working_index: Option<std::sync::Arc<paths::WorkingIndex>>,
}

impl GitStatusResult {
    fn empty(cwd: PathBuf) -> Self {
        Self { cwd, ..Default::default() }
    }
}


/// Count added and removed lines by cwd-relative path. Reuse the log's
/// working file list when available. Standalone diffs omit untracked files.
fn file_stats(
    repo: &git2::Repository,
    side: WorkingSide,
    prefix: &str,
    working: Option<&[CommitFile]>,
) -> HashMap<String, (usize, usize)> {
    let mut stats = HashMap::new();
    let mut add = |path: &str, added, removed| {
        if let Some(rel) = path.strip_prefix(prefix) {
            let counts = stats.entry(rel.to_owned()).or_insert((0, 0));
            counts.0 += added;
            counts.1 += removed;
        }
    };
    if let Some(files) = working {
        for file in files {
            if side != WorkingSide::Unstaged || file.status != GitFileStatus::Untracked {
                add(&file.rel_path, file.added, file.removed);
            }
        }
    } else {
        let mut opts = git2::DiffOptions::new();
        if let Some(dir) = prefix.strip_suffix('/') {
            opts.disable_pathspec_match(true).pathspec(dir);
        }
        if let Ok(diff) = working_diff(repo, side, opts) {
            super::log::for_each_diff_file(&diff, |path, _, counts| {
                if let Some((added, removed)) = counts {
                    add(&path, added, removed);
                }
            });
        }
    }
    stats
}

/// Scan the current directory and optionally load the log's working file lists.
pub fn scan_status_with_repo(
    repo: &git2::Repository,
    cwd: PathBuf,
    include_working: bool,
) -> GitStatusResult {
    let git = GitState::from_repo(repo);
    let Some(repo_root) = git.repo_root.clone() else {
        // Bare repo / no workdir — nothing to decorate.
        return GitStatusResult::empty(cwd);
    };
    let mut result = GitStatusResult::empty(cwd);
    result.git = git;
    let before = paths::IndexRevision::read(repo);
    let load_working = || (
        load_working_files(repo, WorkingSide::Staged),
        load_working_files(repo, WorkingSide::Unstaged),
    );
    // The browser's Git maps use UTF-8 keys. Never scope them to a lossy
    // alias, or fall back to the entire repository for a different worktree.
    let Some(relative) = result.cwd.strip_prefix(&repo_root).ok().and_then(git_path) else {
        result.working = include_working.then(load_working);
        return result;
    };
    let rel_prefix = relative.as_ref();
    let mut can_seed_log = rel_prefix.is_empty();
    result.rel_prefix = rel_prefix.to_owned();

    // An ignore rule can match a directory that already has tracked files.
    // Include clean index entries in this scoped walk so the browser can
    // distinguish them from unlisted, ignored files.
    result.cwd_ignored = !rel_prefix.is_empty()
        && repo.status_should_ignore(Path::new(rel_prefix)).unwrap_or(false);
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .include_unmodified(result.cwd_ignored)
        .recurse_untracked_dirs(false)
        .include_ignored(true);
    // Pathspec-scope the workdir walk to the cwd subtree when browsing below the
    // repo root (everything displayed is scoped there anyway).
    if !rel_prefix.is_empty() {
        opts.disable_pathspec_match(true).pathspec(rel_prefix);
    }

    // cwd-relative prefix shared by every stats path below.
    let prefix_with_slash = if rel_prefix.is_empty() {
        String::new()
    } else {
        format!("{}/", rel_prefix)
    };

    let statuses = match repo.statuses(Some(&mut opts)) {
        Ok(s) => s,
        Err(_) => {
            result.working = include_working.then(load_working);
            return result;
        }
    };

    let mut status_map: HashMap<String, GitFileStatus> = HashMap::new();
    let mut staged_map: HashMap<String, GitFileStatus> = HashMap::new();
    let mut untracked_dirs: HashSet<String> = HashSet::new();
    // Status can combine deltas for conflicts, renames and type changes.
    // Let the log's full diff walks enumerate both sides in those cases.
    let ordinary = git2::Status::INDEX_NEW | git2::Status::INDEX_MODIFIED | git2::Status::INDEX_DELETED
        | git2::Status::WT_NEW | git2::Status::WT_MODIFIED | git2::Status::WT_DELETED | git2::Status::IGNORED;
    for entry in statuses.iter() {
        let path = match entry.path() {
            Ok(p) => p.to_owned(),
            Err(_) => {
                can_seed_log = false;
                continue;
            }
        };
        let s = entry.status();
        can_seed_log &= ordinary.contains(s);

        // Staged (index-vs-HEAD) statuses. A typechange (file ↔ symlink) is
        // content-wise a modification.
        if let Some(igs) = paths::index_status(s) {
            staged_map.insert(path.clone(), igs);
        }
        let Some(gs) = paths::workdir_status(s).or(result.cwd_ignored.then_some(GitFileStatus::Clean)) else {
            continue;
        };
        let status_path = if gs == GitFileStatus::Untracked && path.ends_with('/') {
            let normalized = path.trim_end_matches('/').to_owned();
            if !normalized.is_empty() {
                untracked_dirs.insert(normalized.clone());
            }
            normalized
        } else {
            path
        };
        status_map.insert(status_path, gs);
    }
    drop(statuses);

    // At the worktree root, ordinary status entries already enumerate both
    // working groups. Do separate diff walks only if that list is incomplete.
    can_seed_log &= untracked_dirs.is_empty();
    if include_working && !can_seed_log {
        result.working = Some(load_working());
    }

    // Bucket every status path into each of its cwd-relative ancestor dirs.
    let mut dir_counts: HashMap<String, HashMap<GitFileStatus, usize>> = HashMap::new();
    for (path, gs) in &status_map {
        let Some(after) = path.strip_prefix(&prefix_with_slash) else { continue };
        let mut pos = 0;
        while let Some(slash) = after[pos..].find('/') {
            let dir_rel = &after[..pos + slash];
            *dir_counts
                .entry(dir_rel.to_owned())
                .or_default()
                .entry(*gs)
                .or_default() += 1;
            pos += slash + 1;
        }
        // With untracked recursion disabled libgit2 reports a wholly-untracked
        // directory as `dir/`. Its normalized status path has no slash of its
        // own, so explicitly count the directory itself; the loop above already
        // counted every parent. This matches the ancestors an enumerated child
        // such as `dir/file` would have contributed.
        if *gs == GitFileStatus::Untracked && untracked_dirs.contains(path) && !after.is_empty() {
            *dir_counts
                .entry(after.to_owned())
                .or_default()
                .entry(*gs)
                .or_default() += 1;
        }
    }

    // Precompute the per-dir `status_should_ignore` check (the only reason the
    // apply step would otherwise need a repo handle): an all-ignored dir is
    // painted Ignored only if it is itself in .gitignore.
    let mut ignored_dirs: HashSet<String> = HashSet::new();
    for (dir_rel, counts) in &dir_counts {
        let all_ignored = counts.len() == 1 && counts.contains_key(&GitFileStatus::Ignored);
        if all_ignored {
            let ignore_path = if rel_prefix.is_empty() {
                dir_rel.clone()
            } else {
                format!("{}/{}", rel_prefix, dir_rel)
            };
            // A matching directory can contain tracked clean files. Only a
            // wholly ignored directory may pass its badge to every child.
            if repo.status_should_ignore(Path::new(&ignore_path)).unwrap_or(false)
                && repo.index().is_ok_and(|idx| idx.find_prefix(format!("{ignore_path}/")).is_err())
            {
                ignored_dirs.insert(dir_rel.clone());
            }
        }
    }

    let needs_unstaged_stats = status_map.values().any(|gs| {
        matches!(
            gs,
            GitFileStatus::Modified | GitFileStatus::Deleted | GitFileStatus::Conflicted
        )
    });
    if result.working.is_some() || needs_unstaged_stats {
        result.unstaged_stats = file_stats(
            repo, WorkingSide::Unstaged, &prefix_with_slash,
            result.working.as_ref().map(|(_, files)| files.as_slice()),
        );
    }

    let mut staged_files: Vec<_> = staged_map.into_iter()
        .filter_map(|(path, status)| {
            Some((path.strip_prefix(&prefix_with_slash)?.to_owned(), status, None))
        })
        .collect();
    if !staged_files.is_empty() {
        let stats = file_stats(
            repo, WorkingSide::Staged, &prefix_with_slash,
            result.working.as_ref().map(|(files, _)| files.as_slice()),
        );
        for (path, _, counts) in &mut staged_files {
            *counts = stats.get(path).copied();
        }
    }

    if can_seed_log {
        let mut staged: Vec<_> = staged_files.iter().map(|(path, status, counts)| {
            CommitFile::new(path.clone(), *status, *counts)
        }).collect();
        let mut unstaged: Vec<_> = status_map.iter().filter(|(_, status)| **status != GitFileStatus::Ignored)
            .map(|(path, status)| {
                CommitFile::new(path.clone(), *status, result.unstaged_stats.get(path).copied())
            }).collect();
        staged.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        unstaged.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        result.working = Some((staged, unstaged));
    }
    result.status_map = status_map;
    result.dir_counts = dir_counts;
    result.ignored_dirs = ignored_dirs;
    result.untracked_dirs = untracked_dirs;
    result.staged_files = staged_files;
    result.working_index = result.working.as_ref().and_then(|(s,u)| paths::WorkingIndex::capture(repo, s, u, before))
        .map(std::sync::Arc::new);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestDir, git};

    #[test]
    fn a_file_staged_between_working_side_reads_does_not_publish_empty_groups() {
        let root = TestDir::git();
        write(&root, "probe.txt", "before\n");
        commit_all(&root, "base");
        write(&root, "probe.txt", "after\n");
        let repo = git2::Repository::open(&root).unwrap();
        let result = read_consistent_status(&repo, || {
            let staged = load_working_files(&repo, WorkingSide::Staged);
            git(&root, &["add", "probe.txt"]);
            let unstaged = load_working_files(&repo, WorkingSide::Unstaged);
            assert!(staged.is_empty() && unstaged.is_empty());
            let mut mixed = GitStatusResult::empty(root.to_path_buf());
            mixed.working = Some((staged, unstaged));
            StatusReply::Full(mixed)
        });
        assert!(matches!(result, StatusReply::Retry));
        assert_eq!(load_working_files(&repo, WorkingSide::Staged).len(), 1);
    }

    #[test]
    fn unborn_branch_shows_its_name_before_the_first_commit() {
        let root = TestDir::git();
        git(&root, &["symbolic-ref", "HEAD", "refs/heads/new-project"]);
        let repo = git2::Repository::open(&root).unwrap();
        let state = GitState::from_repo(&repo);
        assert_eq!(state.branch.as_deref(), Some("new-project"));
        assert!(state.ahead_behind.is_none());
    }

    #[test]
    fn status_scope_handles_literal_wildcards_in_directory_names() {
        let root = TestDir::with_initial_commit();
        for path in ["[id]/a.rs", "[id]/nested/b.rs", "i/other.rs"] {
            write(&root, path, "old\n");
        }
        commit_all(&root, "base");
        for path in ["[id]/a.rs", "[id]/nested/b.rs", "i/other.rs"] {
            write(&root, path, "new\n");
        }
        git(&root, &["--literal-pathspecs", "add", "[id]/nested/b.rs"]);
        let repo = git2::Repository::open(&root).unwrap();
        let result = scan_status_with_repo(&repo, root.join("[id]"), false);
        assert_eq!(result.status_map.get("[id]/a.rs"), Some(&GitFileStatus::Modified));
        assert!(!result.status_map.contains_key("i/other.rs"));
        assert_eq!(result.unstaged_stats.get("a.rs"), Some(&(1, 1)));
        assert_eq!(result.staged_files.len(), 1);
        assert_eq!(result.staged_files[0].0, "nested/b.rs");
        assert_eq!(result.staged_files[0].2, Some((1, 1)));
    }

    fn commit_all(dir: &Path, msg: &str) {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "--allow-empty", "-qm", msg]);
    }

    fn write(dir: &Path, rel: &str, content: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn worker_scan(
        worker: &StatusWorker,
        cwd: PathBuf,
        include_working: bool,
    ) -> GitStatusResult {
        worker.requests.send(StatusRequest { cwd, include_working, paths: None, index_changed: false, clean_revision: None }).unwrap();
        match worker.replies.recv_timeout(std::time::Duration::from_secs(5)).expect("status worker did not reply") {
            StatusReply::Full(result) => result,
            _ => panic!("expected full status"),
        }
    }

    #[test]
    fn status_worker_round_trip_includes_working_payload() {
        let root = TestDir::with_initial_commit();
        write(&root, "tracked.txt", "old\n");
        commit_all(&root, "base");
        write(&root, "tracked.txt", "new\n");
        write(&root, "fresh.txt", "fresh\n");

        let worker = StatusWorker::start(Default::default());
        let result = worker_scan(&worker, root.to_path_buf(), true);

        assert_eq!(result.cwd, *root);
        let (_, unstaged) = result
            .working
            .expect("include_working must carry the working lists");
        assert!(unstaged.iter().any(|f| {
            f.rel_path == "tracked.txt" && f.status == GitFileStatus::Modified
        }));
        assert!(unstaged.iter().any(|f| {
            f.rel_path == "fresh.txt" && f.status == GitFileStatus::Untracked
        }));
    }

    #[test]
    fn status_worker_rediscovers_when_cwd_changes() {
        let first = TestDir::with_initial_commit();
        let second = TestDir::with_initial_commit();
        write(&first, "first.txt", "old\n");
        commit_all(&first, "base");
        write(&first, "first.txt", "new\n");
        write(&second, "second.txt", "old\n");
        commit_all(&second, "base");
        write(&second, "second.txt", "new\n");

        let worker = StatusWorker::start(Default::default());
        let first_result = worker_scan(&worker, first.to_path_buf(), false);
        let second_result = worker_scan(&worker, second.to_path_buf(), false);

        assert_eq!(first_result.git.repo_root.as_deref(), Some(&*first));
        assert!(first_result.status_map.contains_key("first.txt"));
        assert!(!first_result.status_map.contains_key("second.txt"));
        assert_eq!(second_result.git.repo_root.as_deref(), Some(&*second));
        assert!(second_result.status_map.contains_key("second.txt"));
        assert!(!second_result.status_map.contains_key("first.txt"));

    }

    #[test]
    fn status_worker_survives_non_repo_request() {
        let non_repo = TestDir::new();
        let valid = TestDir::with_initial_commit();
        write(&valid, "changed.txt", "old\n");
        commit_all(&valid, "base");
        write(&valid, "changed.txt", "new\n");

        let worker = StatusWorker::start(Default::default());
        let empty = worker_scan(&worker, non_repo.to_path_buf(), false);
        assert_eq!(empty.cwd, *non_repo);
        assert!(empty.git.repo_root.is_none());
        assert!(empty.status_map.is_empty());

        let valid_result = worker_scan(&worker, valid.to_path_buf(), false);
        assert_eq!(valid_result.git.repo_root.as_deref(), Some(&*valid));
        assert_eq!(
            valid_result.status_map.get("changed.txt"),
            Some(&GitFileStatus::Modified)
        );

    }

    #[test]
    fn collapsed_untracked_directory_is_one_status_entry() {
        let root = TestDir::with_initial_commit();
        for i in 0..100 {
            write(&root, &format!("newdir/file{i:03}.txt"), "untracked\n");
        }

        let repo = git2::Repository::discover(&root).unwrap();
        let result = scan_status_with_repo(&repo, root.to_path_buf(), false);
        let untracked: Vec<&str> = result
            .status_map
            .iter()
            .filter_map(|(path, status)| {
                (*status == GitFileStatus::Untracked).then_some(path.as_str())
            })
            .collect();

        assert_eq!(untracked, vec!["newdir"]);
        assert!(result.working.is_none(), "the collapsed directory needs a full file listing");
        assert_eq!(result.untracked_dirs, HashSet::from(["newdir".to_owned()]));
        assert_eq!(
            result.dir_counts.get("newdir").and_then(|c| c.get(&GitFileStatus::Untracked)),
            Some(&1)
        );
    }

    #[test]
    fn collapsed_untracked_child_keeps_mixed_directory_summary_counts() {
        let root = TestDir::with_initial_commit();
        write(&root, "mixed/tracked.txt", "old\n");
        commit_all(&root, "base");
        write(&root, "mixed/tracked.txt", "new\n");
        write(&root, "mixed/newdir/fresh.txt", "fresh\n");

        let repo = git2::Repository::discover(&root).unwrap();
        let result = scan_status_with_repo(&repo, root.to_path_buf(), false);
        let mixed = result.dir_counts.get("mixed").expect("mixed dir counts");

        assert_eq!(mixed.get(&GitFileStatus::Modified), Some(&1));
        assert_eq!(mixed.get(&GitFileStatus::Untracked), Some(&1));
        assert_eq!(
            result
                .dir_counts
                .get("mixed/newdir")
                .and_then(|c| c.get(&GitFileStatus::Untracked)),
            Some(&1)
        );
    }

    /// The include_working stat maps must equal the standalone (two-walk)
    /// maps for every path the UI can look up. Deleted files carry stats on
    /// both paths (libgit2 populates `new_file().path()` even for deletion
    /// deltas); untracked files carry stats on neither.
    #[test]
    fn working_scan_stats_equal_standalone_stats() {
        let root = TestDir::with_initial_commit();

        write(&root, "a.txt", "l1\nl2\nl3\n");
        write(&root, "d.txt", "d1\nd2\n");
        write(&root, "z.txt", "z1\nz2\n");
        commit_all(&root, "base");

        // Unstaged modification (+2/-1), unstaged deletion, untracked file.
        write(&root, "a.txt", "l1\nX\nl3\nY\n");
        std::fs::remove_file(root.join("z.txt")).unwrap();
        write(&root, "new.txt", "untracked\n");
        // Staged modification (+2/-1, workdir == index) and staged addition.
        write(&root, "d.txt", "D1\nD2\nd2\n");
        git(&root, &["add", "d.txt"]);
        write(&root, "c.txt", "c1\nc2\nc3\nc4\n");
        git(&root, &["add", "c.txt"]);

        let repo = git2::Repository::discover(&root).unwrap();
        let with_working = scan_status_with_repo(&repo, root.to_path_buf(), true);
        let plain = scan_status_with_repo(&repo, root.to_path_buf(), false);
        assert_eq!(plain.working, with_working.working);

        let derived = with_working.unstaged_stats.clone();
        let standalone: HashMap<String, (usize, usize)> = plain
            .unstaged_stats
            .iter()
            .filter(|(k, _)| !k.is_empty())
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        assert_eq!(derived, standalone);
        assert_eq!(derived.get("a.txt"), Some(&(2, 1)));
        // Deletion stats ride both paths (removed lines); untracked never.
        assert_eq!(derived.get("z.txt"), Some(&(0, 2)));
        assert!(!derived.contains_key("new.txt"));

        // Staged stats ride in staged_files, identical on both paths.
        let mut staged_w = with_working.staged_files.clone();
        let mut staged_p = plain.staged_files.clone();
        staged_w.sort_by(|a, b| a.0.cmp(&b.0));
        staged_p.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(staged_w, staged_p);
        assert_eq!(
            staged_w,
            vec![
                ("c.txt".to_string(), GitFileStatus::Added, Some((4, 0))),
                ("d.txt".to_string(), GitFileStatus::Modified, Some((2, 1))),
            ]
        );

        // The working lists themselves still carry the excluded entries.
        let (staged_list, unstaged_list) = with_working.working.clone().unwrap();
        assert!(
            staged_list
                .iter()
                .any(|f| f.rel_path == "c.txt" && f.status == GitFileStatus::Added)
        );
        assert!(
            unstaged_list
                .iter()
                .any(|f| f.rel_path == "new.txt" && f.status == GitFileStatus::Untracked)
        );
        assert!(
            unstaged_list
                .iter()
                .any(|f| f.rel_path == "z.txt" && f.status == GitFileStatus::Deleted)
        );
    }

    /// Below the repo root the stat maps must stay scoped to the cwd subtree.
    #[test]
    fn working_scan_stats_respect_prefix_scoping() {
        let root = TestDir::with_initial_commit();
        write(&root, "sub/e.txt", "e1\ne2\n");
        write(&root, "sub2/f.txt", "f1\nf2\n");
        commit_all(&root, "base");

        write(&root, "sub/e.txt", "E1\ne2\n"); // unstaged +1/-1, in scope
        write(&root, "sub2/f.txt", "F1\nf2\n"); // unstaged +1/-1, out of scope
        write(&root, "sub/g.txt", "g1\ng2\ng3\n"); // staged addition, in scope
        write(&root, "sub2/h.txt", "h1\n"); // staged addition, out of scope
        git(&root, &["add", "sub/g.txt", "sub2/h.txt"]);

        let repo = git2::Repository::discover(&root).unwrap();
        let sub = root.join("sub");
        let with_working = scan_status_with_repo(&repo, sub.clone(), true);
        let plain = scan_status_with_repo(&repo, sub, false);
        assert!(plain.working.is_none(), "a subtree cannot supply a repo-wide listing");

        let derived = with_working.unstaged_stats.clone();
        let standalone: HashMap<String, (usize, usize)> = plain
            .unstaged_stats
            .iter()
            .filter(|(k, _)| !k.is_empty())
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        assert_eq!(derived, standalone);
        assert_eq!(derived, HashMap::from([("e.txt".to_string(), (1, 1))]));

        let mut staged_w = with_working.staged_files.clone();
        staged_w.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            staged_w,
            vec![("g.txt".to_string(), GitFileStatus::Added, Some((3, 0)))]
        );
    }
}
