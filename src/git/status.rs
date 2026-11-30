use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::git::diff::DIFF_MAX_BYTES;
use crate::git::log::{load_working_files, CommitFile, WorkingSide};
use crate::git::GitFileStatus;

/// A request for the persistent background status worker.
pub struct StatusRequest {
    pub cwd: PathBuf,
    pub include_working: bool,
}

/// Long-lived status scanner. The spawned thread owns its repository handle
/// exclusively and reuses it until the discovery cwd changes.
pub struct StatusWorker;

impl StatusWorker {
    pub fn start(
        reply_tx: std::sync::mpsc::Sender<GitStatusResult>,
    ) -> std::sync::mpsc::Sender<StatusRequest> {
        let (request_tx, request_rx) = std::sync::mpsc::channel::<StatusRequest>();
        std::thread::spawn(move || {
            let mut repo_cache: Option<(PathBuf, git2::Repository)> = None;
            for request in request_rx {
                let rediscover = repo_cache
                    .as_ref()
                    .is_none_or(|(discovery_cwd, _)| *discovery_cwd != request.cwd);
                if rediscover {
                    match git2::Repository::discover(&request.cwd) {
                        Ok(repo) => repo_cache = Some((request.cwd.clone(), repo)),
                        Err(_) => {
                            if reply_tx
                                .send(GitStatusResult::empty(request.cwd))
                                .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                    }
                }

                let Some((_, repo)) = repo_cache.as_ref() else {
                    continue;
                };
                let result =
                    scan_status_with_repo(repo, request.cwd, request.include_working);
                if reply_tx.send(result).is_err() {
                    break;
                }
            }
        });
        request_tx
    }
}

#[derive(Clone, Default)]
pub struct GitState {
    pub branch: Option<String>,
    pub ahead_behind: Option<(usize, usize)>,
    pub repo_root: Option<PathBuf>,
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

    fn read(repo: &git2::Repository, tracking_counts: bool) -> Self {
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
        if repo.head_detached().unwrap_or(false) {
            state.branch = head.target().map(|oid| {
                let hex = oid.to_string();
                format!("@{}", &hex[..7])
            });
            return state;
        }
        state.branch = head.shorthand().ok().map(str::to_owned);

        if tracking_counts && let (Some(local_oid), Some(branch)) = (head.target(), state.branch.as_deref()) {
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
    /// cwd-relative dirs whose whole status histogram is `Ignored` AND which are
    /// themselves gitignored — precomputed here (needs the repo) so the apply
    /// step is a pure map lookup with no repo handle.
    pub ignored_dirs: HashSet<String>,
    /// Repo-relative paths reported by libgit2 as collapsed wholly-untracked
    /// directories. Paths are normalized without the trailing slash.
    pub untracked_dirs: HashSet<String>,
    pub unstaged_stats: HashMap<String, (usize, usize)>,
    pub staged_files: Vec<(String, GitFileStatus, Option<(usize, usize)>)>,
    /// Git mode's staged/unstaged pseudo-commit file lists, computed only when
    /// requested (git mode active at scan time). The same two walks produce the
    /// per-file `+N -M` stat maps (see `scan_status_with_repo`), and riding
    /// along here keeps those walks off the UI thread for every refresh.
    pub working: Option<(Vec<CommitFile>, Vec<CommitFile>)>,
}

impl GitStatusResult {
    fn empty(cwd: PathBuf) -> Self {
        GitStatusResult {
            cwd,
            git: GitState::default(),
            rel_prefix: String::new(),
            cwd_ignored: false,
            status_map: HashMap::new(),
            dir_counts: HashMap::new(),
            ignored_dirs: HashSet::new(),
            untracked_dirs: HashSet::new(),
            unstaged_stats: HashMap::new(),
            staged_files: Vec::new(),
            working: None,
        }
    }
}


/// The scan proper, against an existing repo handle. All the perf guards from
/// the old synchronous `load_git_status` live here verbatim: the workdir walk is
/// pathspec-scoped to the cwd subtree when below the repo root, the stat diffs
/// use `context_lines(0)` + `max_size(DIFF_MAX_BYTES)`, and the unstaged stat
/// pass is skipped entirely when nothing has unstaged content changes. When
/// git mode's working lists are loaded (`include_working`), the per-file stat
/// maps are derived from those same two walks instead of re-running them.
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
    if include_working {
        result.working = Some((
            load_working_files(repo, WorkingSide::Staged),
            load_working_files(repo, WorkingSide::Unstaged),
        ));
    }
    // The browser's Git maps use UTF-8 keys. Never scope them to a lossy
    // alias, or fall back to the entire repository for a different worktree.
    let Some(rel_prefix) = result.cwd.strip_prefix(&repo_root).ok().and_then(Path::to_str) else {
        return result;
    };
    let rel_prefix = rel_prefix.to_owned();
    result.rel_prefix = rel_prefix.clone();

    // An ignore rule can match a directory that already has tracked files.
    // Include clean index entries in this scoped walk so the browser can
    // distinguish them from unlisted, ignored files.
    result.cwd_ignored = !rel_prefix.is_empty()
        && repo.status_should_ignore(Path::new(&rel_prefix)).unwrap_or(false);
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .include_unmodified(result.cwd_ignored)
        .recurse_untracked_dirs(false)
        .include_ignored(true);
    // Pathspec-scope the workdir walk to the cwd subtree when browsing below the
    // repo root (everything displayed is scoped there anyway).
    if !rel_prefix.is_empty() {
        opts.disable_pathspec_match(true).pathspec(&rel_prefix);
    }

    // cwd-relative prefix shared by every stats path below.
    let prefix_with_slash = if rel_prefix.is_empty() {
        String::new()
    } else {
        format!("{}/", rel_prefix)
    };

    // Git mode's uncommitted pseudo-nodes ride along on this scan so their
    // tree→index / index→workdir walks never run on the UI thread for the
    // high-frequency (watch / fetch / focus / sync) refresh paths. Computed
    // before the early returns below so an ignored cwd still refreshes them.
    //
    // These are the same walks the per-file stat passes at the bottom of this
    // function would run (context_lines(0) + max_size; the unstaged one adds
    // untracked enumeration), so when they run, the `+N -M` stat maps are
    // derived from their results instead of re-walking the index and workdir.
    // Untracked deltas are the one visible difference: the standalone stats
    // diff does not set include_untracked, so untracked files never carry
    // stats there — skip them in the derivation to stay bit-identical.
    let mut unstaged_stats_from_working: Option<HashMap<String, (usize, usize)>> = None;
    let mut staged_stats_from_working: HashMap<String, (usize, usize)> = HashMap::new();
    if let Some((staged_wf, unstaged_wf)) = &result.working {
        let mut unstaged_stats: HashMap<String, (usize, usize)> = HashMap::new();
        for f in unstaged_wf {
            if f.status == GitFileStatus::Untracked {
                continue;
            }
            let rel = if prefix_with_slash.is_empty() {
                f.rel_path.as_str()
            } else if let Some(rest) = f.rel_path.strip_prefix(&prefix_with_slash) {
                rest
            } else {
                continue;
            };
            let stat = unstaged_stats.entry(rel.to_owned()).or_insert((0, 0));
            stat.0 += f.added;
            stat.1 += f.removed;
        }
        for f in staged_wf {
            let rel = if prefix_with_slash.is_empty() {
                f.rel_path.as_str()
            } else if let Some(rest) = f.rel_path.strip_prefix(&prefix_with_slash) {
                rest
            } else {
                continue;
            };
            let stat = staged_stats_from_working.entry(rel.to_owned()).or_insert((0, 0));
            stat.0 += f.added;
            stat.1 += f.removed;
        }
        unstaged_stats_from_working = Some(unstaged_stats);
    }

    let statuses = match repo.statuses(Some(&mut opts)) {
        Ok(s) => s,
        Err(_) => return result,
    };

    let mut status_map: HashMap<String, GitFileStatus> = HashMap::new();
    let mut staged_map: HashMap<String, GitFileStatus> = HashMap::new();
    let mut untracked_dirs: HashSet<String> = HashSet::new();
    for entry in statuses.iter() {
        let path = match entry.path() {
            Ok(p) => p.to_owned(),
            Err(_) => continue,
        };
        let s = entry.status();

        // Staged (index-vs-HEAD) statuses. A typechange (file ↔ symlink) is
        // content-wise a modification.
        let index_gs = if s.contains(git2::Status::INDEX_NEW) {
            Some(GitFileStatus::Added)
        } else if s.contains(git2::Status::INDEX_MODIFIED)
            || s.contains(git2::Status::INDEX_TYPECHANGE)
        {
            Some(GitFileStatus::Modified)
        } else if s.contains(git2::Status::INDEX_DELETED) {
            Some(GitFileStatus::Deleted)
        } else {
            None
        };
        if let Some(igs) = index_gs {
            staged_map.insert(path.clone(), igs);
        }

        // Unstaged (workdir-vs-index) statuses.
        let gs = if s.contains(git2::Status::CONFLICTED) {
            GitFileStatus::Conflicted
        } else if s.contains(git2::Status::WT_DELETED) {
            GitFileStatus::Deleted
        } else if s.contains(git2::Status::WT_MODIFIED)
            || s.contains(git2::Status::WT_TYPECHANGE)
        {
            GitFileStatus::Modified
        } else if s.contains(git2::Status::WT_NEW) {
            GitFileStatus::Untracked
        } else if s.contains(git2::Status::IGNORED) {
            GitFileStatus::Ignored
        } else if result.cwd_ignored {
            GitFileStatus::Clean
        } else {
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

    // Bucket every status path into each of its cwd-relative ancestor dirs.
    let mut dir_counts: HashMap<String, HashMap<GitFileStatus, usize>> = HashMap::new();
    for (path, gs) in &status_map {
        let after = if rel_prefix.is_empty() {
            path.as_str()
        } else if let Some(rest) = path.strip_prefix(&prefix_with_slash) {
            rest
        } else {
            continue;
        };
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
            if repo
                .status_should_ignore(Path::new(&ignore_path))
                .unwrap_or(false)
            {
                ignored_dirs.insert(dir_rel.clone());
            }
        }
    }

    // Per-file unstaged diff stats (index vs workdir), keyed cwd-relative.
    // Derived from the working-lists walk when that ran (same options plus
    // untracked enumeration — its untracked deltas are skipped, so counts
    // match this standalone pass bit for bit); otherwise computed here, and
    // skipped entirely when nothing has unstaged content changes.
    let needs_unstaged_stats = status_map.values().any(|gs| {
        matches!(
            gs,
            GitFileStatus::Modified | GitFileStatus::Deleted | GitFileStatus::Conflicted
        )
    });
    let mut unstaged_stats: HashMap<String, (usize, usize)> = HashMap::new();
    if let Some(from_working) = unstaged_stats_from_working {
        unstaged_stats = from_working;
    } else if needs_unstaged_stats {
        let mut diff_opts = git2::DiffOptions::new();
        diff_opts.context_lines(0);
        diff_opts.max_size(DIFF_MAX_BYTES as i64);
        // At the repo root no pathspec at all beats "*": it skips a per-path
        // fnmatch in libgit2's walk while matching exactly the same set.
        if !rel_prefix.is_empty() {
            diff_opts.disable_pathspec_match(true).pathspec(&rel_prefix);
        }
        if let Ok(diff) = repo.diff_index_to_workdir(None, Some(&mut diff_opts)) {
            let _ = diff.foreach(
                &mut |_delta, _progress| true,
                None,
                None,
                Some(&mut |delta, _hunk, line| {
                    let path = delta.new_file().path().and_then(|p| p.to_str()).unwrap_or("");
                    let fname = if prefix_with_slash.is_empty() {
                        path.to_owned()
                    } else if let Some(rest) = path.strip_prefix(&prefix_with_slash) {
                        rest.to_owned()
                    } else {
                        return true;
                    };
                    let stat = unstaged_stats.entry(fname).or_insert((0, 0));
                    match line.origin() {
                        '+' => stat.0 += 1,
                        '-' => stat.1 += 1,
                        _ => {}
                    }
                    true
                }),
            );
        }
    }

    // Staged section (cwd-relative), with HEAD-vs-index stats merged in.
    let mut staged_files: Vec<(String, GitFileStatus, Option<(usize, usize)>)> = staged_map
        .iter()
        .filter_map(|(path, &gs)| {
            let rel = if prefix_with_slash.is_empty() {
                path.as_str()
            } else if let Some(rest) = path.strip_prefix(&prefix_with_slash) {
                rest
            } else {
                return None;
            };
            Some((rel.to_owned(), gs, None))
        })
        .collect();
    if !staged_files.is_empty() {
        // With git mode active the staged walk already ran for the working
        // list — reuse its per-path counts instead of re-walking tree→index.
        let file_stats: HashMap<String, (usize, usize)> = if include_working {
            staged_stats_from_working
        } else {
            let mut file_stats: HashMap<String, (usize, usize)> = HashMap::new();
            let mut diff_opts = git2::DiffOptions::new();
            diff_opts.context_lines(0);
            diff_opts.max_size(DIFF_MAX_BYTES as i64);
            if !rel_prefix.is_empty() {
                diff_opts.disable_pathspec_match(true).pathspec(&rel_prefix);
            }
            let head_tree = repo.head().ok().and_then(|h| h.peel_to_tree().ok());
            if let Ok(diff) =
                repo.diff_tree_to_index(head_tree.as_ref(), None, Some(&mut diff_opts))
            {
                let _ = diff.foreach(
                    &mut |_delta, _progress| true,
                    None,
                    None,
                    Some(&mut |delta, _hunk, line| {
                        let path = delta.new_file().path().and_then(|p| p.to_str()).unwrap_or("");
                        let fname = if prefix_with_slash.is_empty() {
                            path.to_owned()
                        } else if let Some(rest) = path.strip_prefix(&prefix_with_slash) {
                            rest.to_owned()
                        } else {
                            return true;
                        };
                        let stat = file_stats.entry(fname).or_insert((0, 0));
                        match line.origin() {
                            '+' => stat.0 += 1,
                            '-' => stat.1 += 1,
                            _ => {}
                        }
                        true
                    }),
                );
            }
            file_stats
        };
        for item in &mut staged_files {
            if let Some(stat) = file_stats.get(&item.0) {
                item.2 = Some(*stat);
            }
        }
    }

    result.status_map = status_map;
    result.dir_counts = dir_counts;
    result.ignored_dirs = ignored_dirs;
    result.untracked_dirs = untracked_dirs;
    result.unstaged_stats = unstaged_stats;
    result.staged_files = staged_files;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unborn_branch_shows_its_name_before_the_first_commit() {
        let root = tmp_repo("unborn");
        git(&root, &["symbolic-ref", "HEAD", "refs/heads/new-project"]);
        let repo = git2::Repository::open(&root).unwrap();
        let state = GitState::from_repo(&repo);
        assert_eq!(state.branch.as_deref(), Some("new-project"));
        assert!(state.ahead_behind.is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn status_scope_handles_literal_wildcards_in_directory_names() {
        let root = tmp_repo("literal_scope");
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
        std::fs::remove_dir_all(root).unwrap();
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn commit_all(dir: &Path, msg: &str) {
        git(dir, &["add", "-A"]);
        git(
            dir,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                msg,
            ],
        );
    }

    fn write(dir: &Path, rel: &str, content: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn tmp_repo(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("noide_status_{}_{}", label, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]);
        commit_all(&root, "init");
        // libgit2 reports the workdir through resolved symlinks (macOS serves
        // temp dirs under /private/var while env::temp_dir() says /var), so
        // the scanned cwd must be canonical or `rel_prefix` silently computes
        // empty and prefix scoping never engages.
        std::fs::canonicalize(&root).unwrap()
    }

    fn worker_scan(
        tx: &std::sync::mpsc::Sender<StatusRequest>,
        rx: &std::sync::mpsc::Receiver<GitStatusResult>,
        cwd: PathBuf,
        include_working: bool,
    ) -> GitStatusResult {
        tx.send(StatusRequest {
            cwd,
            include_working,
        })
        .unwrap();
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("status worker did not reply")
    }

    #[test]
    fn status_worker_round_trip_includes_working_payload() {
        let root = tmp_repo("worker_roundtrip");
        write(&root, "tracked.txt", "old\n");
        commit_all(&root, "base");
        write(&root, "tracked.txt", "new\n");
        write(&root, "fresh.txt", "fresh\n");

        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let request_tx = StatusWorker::start(reply_tx);
        let result = worker_scan(&request_tx, &reply_rx, root.clone(), true);

        assert_eq!(result.cwd, root);
        let (_, unstaged) = result
            .working
            .expect("include_working must carry the working lists");
        assert!(unstaged.iter().any(|f| {
            f.rel_path == "tracked.txt" && f.status == GitFileStatus::Modified
        }));
        assert!(unstaged.iter().any(|f| {
            f.rel_path == "fresh.txt" && f.status == GitFileStatus::Untracked
        }));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn status_worker_rediscovers_when_cwd_changes() {
        let first = tmp_repo("worker_first");
        let second = tmp_repo("worker_second");
        write(&first, "first.txt", "old\n");
        commit_all(&first, "base");
        write(&first, "first.txt", "new\n");
        write(&second, "second.txt", "old\n");
        commit_all(&second, "base");
        write(&second, "second.txt", "new\n");

        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let request_tx = StatusWorker::start(reply_tx);
        let first_result = worker_scan(&request_tx, &reply_rx, first.clone(), false);
        let second_result = worker_scan(&request_tx, &reply_rx, second.clone(), false);

        assert_eq!(first_result.git.repo_root.as_deref(), Some(first.as_path()));
        assert!(first_result.status_map.contains_key("first.txt"));
        assert!(!first_result.status_map.contains_key("second.txt"));
        assert_eq!(second_result.git.repo_root.as_deref(), Some(second.as_path()));
        assert!(second_result.status_map.contains_key("second.txt"));
        assert!(!second_result.status_map.contains_key("first.txt"));

        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
    }

    #[test]
    fn status_worker_survives_non_repo_request() {
        let non_repo = std::env::temp_dir().join(format!(
            "noide_status_worker_non_repo_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&non_repo);
        std::fs::create_dir_all(&non_repo).unwrap();

        let valid = tmp_repo("worker_after_non_repo");
        write(&valid, "changed.txt", "old\n");
        commit_all(&valid, "base");
        write(&valid, "changed.txt", "new\n");

        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let request_tx = StatusWorker::start(reply_tx);
        let empty = worker_scan(&request_tx, &reply_rx, non_repo.clone(), false);
        assert_eq!(empty.cwd, non_repo);
        assert!(empty.git.repo_root.is_none());
        assert!(empty.status_map.is_empty());

        let valid_result = worker_scan(&request_tx, &reply_rx, valid.clone(), false);
        assert_eq!(valid_result.git.repo_root.as_deref(), Some(valid.as_path()));
        assert_eq!(
            valid_result.status_map.get("changed.txt"),
            Some(&GitFileStatus::Modified)
        );

        let _ = std::fs::remove_dir_all(&non_repo);
        let _ = std::fs::remove_dir_all(&valid);
    }

    #[test]
    fn collapsed_untracked_directory_is_one_status_entry() {
        let root = tmp_repo("collapsed_untracked");
        for i in 0..100 {
            write(&root, &format!("newdir/file{i:03}.txt"), "untracked\n");
        }

        let repo = git2::Repository::discover(&root).unwrap();
        let result = scan_status_with_repo(&repo, root.clone(), false);
        let untracked: Vec<&str> = result
            .status_map
            .iter()
            .filter_map(|(path, status)| {
                (*status == GitFileStatus::Untracked).then_some(path.as_str())
            })
            .collect();

        assert_eq!(untracked, vec!["newdir"]);
        assert_eq!(result.untracked_dirs, HashSet::from(["newdir".to_owned()]));
        assert_eq!(
            result.dir_counts.get("newdir").and_then(|c| c.get(&GitFileStatus::Untracked)),
            Some(&1)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn collapsed_untracked_child_keeps_mixed_directory_summary_counts() {
        let root = tmp_repo("mixed_untracked");
        write(&root, "mixed/tracked.txt", "old\n");
        commit_all(&root, "base");
        write(&root, "mixed/tracked.txt", "new\n");
        write(&root, "mixed/newdir/fresh.txt", "fresh\n");

        let repo = git2::Repository::discover(&root).unwrap();
        let result = scan_status_with_repo(&repo, root.clone(), false);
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

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The include_working stat maps must equal the standalone (two-walk)
    /// maps for every path the UI can look up. Deleted files carry stats on
    /// both paths (libgit2 populates `new_file().path()` even for deletion
    /// deltas); untracked files carry stats on neither.
    #[test]
    fn working_scan_stats_equal_standalone_stats() {
        let root = tmp_repo("g4");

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
        let with_working = scan_status_with_repo(&repo, root.clone(), true);
        let plain = scan_status_with_repo(&repo, root.clone(), false);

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

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Below the repo root the stat maps must stay scoped to the cwd subtree.
    #[test]
    fn working_scan_stats_respect_prefix_scoping() {
        let root = tmp_repo("g4scope");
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

        let _ = std::fs::remove_dir_all(&root);
    }
}
