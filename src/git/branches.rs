use std::path::Path;
use std::process::{Command, Stdio};

use crate::git::log::{chrono_now, relative_time};

/// One local branch for the switcher picker.
pub struct BranchInfo {
    pub name: String,
    /// This is the currently checked-out branch (HEAD).
    pub is_head: bool,
    /// Relative age of the branch tip ("2h", "3d") — same vocabulary as the
    /// git-log commit rows.
    pub relative: String,
    /// Tip committer timestamp, for recency sorting.
    pub time: i64,
}

/// Enumerate local branches, most recently committed first (the
/// `git branch --sort=-committerdate` order every branch switcher uses).
/// Cheap: one refs walk + one commit peek per branch, no diffs.
pub fn list_branches(repo: &git2::Repository) -> Vec<BranchInfo> {
    let now = chrono_now();
    let mut out = Vec::new();
    let Ok(branches) = repo.branches(Some(git2::BranchType::Local)) else {
        return out;
    };
    for (branch, _) in branches.flatten() {
        let Ok(Some(name)) = branch.name() else { continue };
        let time = branch
            .get()
            .peel_to_commit()
            .map(|c| c.time().seconds())
            .unwrap_or(0);
        out.push(BranchInfo {
            name: name.to_owned(),
            is_head: branch.is_head(),
            relative: relative_time(now, time),
            time,
        });
    }
    out.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| a.name.cmp(&b.name)));
    out
}

/// Check out `branch`. Runs on a background thread (checkout rewrites the
/// worktree — O(changed files), seconds on a big switch), so it must never
/// touch the terminal: it's a purely local operation (no credentials), stdin
/// is nulled and output captured. Goes through the git CLI like the other
/// mutating ops (`ops.rs`) so hooks/config behave exactly as on the command
/// line; a refused switch (dirty-tree conflict, in-progress merge/rebase)
/// surfaces its first stderr line for the error dialog.
pub fn run_git_switch(repo_root: &Path, branch: &str) -> Result<(), String> {
    if branch.is_empty() || branch.starts_with('-') {
        return Err("Switch failed: invalid branch name".into());
    }
    let output = Command::new("git")
        .args(["switch", "--no-guess", "--", branch])
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output();
    match output {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stderr);
            let line = s
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("Unknown error");
            Err(format!(
                "Switch failed: {}",
                line.chars().take(60).collect::<String>()
            ))
        }
        Err(e) => Err(format!("Switch failed: {e}")),
    }
}
