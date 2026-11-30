use std::io::Write;
use std::path::Path;

use crate::action::Action;
use crate::App;

pub fn apply_patch(app: &App, hunk_idx: usize, extra_args: &[&str]) -> bool {
    if app.git_mutation_busy() { return false; }
    let patch = match app.preview.diff.hunks.get(hunk_idx) {
        Some(h) => if extra_args.contains(&"--reverse") { &h.reverse_patch } else { &h.patch },
        None => return false,
    };
    let repo_root = match &app.git.repo_root {
        Some(r) => r,
        None => return false,
    };
    let mut args = vec!["apply", "--whitespace=nowarn"];
    args.extend(extra_args.iter().copied().filter(|&arg| arg != "--reverse"));
    std::process::Command::new("git")
        .args(&args)
        .current_dir(repo_root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .and_then(|mut child| {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(patch);
            }
            child.wait()
        })
        .map_or(false, |s| s.success())
}

pub fn apply_hunk_action(app: &mut App, action: Action) {
    let was_staged = app.in_staged_section();
    let rel_path = app.selected_entry().map(|e| e.path.clone());
    let success = match action {
        Action::StageHunk(idx) => apply_patch(app, idx, &["--cached"]),
        Action::DiscardHunk(idx) => {
            if was_staged {
                // Check both targets before changing either. An overlapping
                // unstaged edit must not silently turn discard into unstage.
                // Separate applies preserve unrelated workdir changes, unlike
                // --index, which requires the whole file to match the index.
                apply_patch(app, idx, &["--cached", "--reverse", "--check"])
                    && apply_patch(app, idx, &["--reverse", "--check"])
                    && apply_patch(app, idx, &["--cached", "--reverse"])
                    && apply_patch(app, idx, &["--reverse"])
            } else {
                apply_patch(app, idx, &["--reverse"])
            }
        }
        Action::UnstageHunk(idx) => apply_patch(app, idx, &["--cached", "--reverse"]),
        _ => return,
    };
    if !success {
        // The usual cause is a stale hunk (the file changed since the diff was
        // built). Surface the failure — the AGENTS.md error-dialog invariant —
        // and fall through to the same refresh as success so the diff re-syncs
        // to what's actually on disk / in the index.
        app.dialog.error = Some("git apply failed — the file may have changed on disk".into());
    }
    app.load_git_status();

    if let Some(ref rel) = rel_path {
        app.reselect_after_git_op(rel, was_staged);
    }

    app.refresh_preview();
}

pub fn run_git_on_file(app: &mut App, args: &[&str], rel_path: &Path, reselect_to_staged: bool) -> bool {
    if app.git_mutation_busy() { return false; }
    let repo_root = match &app.git.repo_root {
        Some(r) => r.clone(),
        None => return false,
    };
    let abs_path = app.cwd.join(rel_path);
    let output = std::process::Command::new("git")
        .arg("--literal-pathspecs")
        .args(args)
        .arg(&abs_path)
        .current_dir(&repo_root)
        .stdout(std::process::Stdio::null())
        .output();
    let success = matches!(&output, Ok(o) if o.status.success());
    if success {
        app.load_git_status();
        app.reselect_after_git_op(rel_path, reselect_to_staged);
        app.update_preview_auto();
    } else {
        // Surface the failure (AGENTS.md error-dialog invariant) with the
        // first stderr line — a silently ignored stage/discard reads as a
        // no-op and leaves the user guessing.
        let detail: String = output
            .ok()
            .map(|o| {
                String::from_utf8_lossy(&o.stderr)
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .chars()
                    .take(60)
                    .collect()
            })
            .unwrap_or_default();
        app.dialog.error = Some(if detail.is_empty() {
            format!("git {} failed", args[0])
        } else {
            format!("git {} failed: {detail}", args[0])
        });
    }
    success
}

pub fn stage_file(app: &mut App) -> bool {
    let rel = match app.selected_entry() {
        Some(e) => e.path.clone(),
        None => return false,
    };
    run_git_on_file(app, &["add", "--"], &rel, true)
}

pub fn unstage_file(app: &mut App) -> bool {
    let rel = match app.selected_entry() {
        Some(e) => e.path.clone(),
        None => return false,
    };
    run_git_on_file(app, &["reset", "HEAD", "--"], &rel, false)
}

pub fn discard_file(app: &mut App, rel_path: &Path, was_staged: bool) {
    if was_staged {
        run_git_on_file(app, &["checkout", "HEAD", "--"], rel_path, false);
    } else {
        run_git_on_file(app, &["checkout", "--"], rel_path, false);
    }
}

pub fn delete_entry(app: &mut App, target: &crate::trash_target::TrashTarget) {
    if app.git_mutation_busy() { return; }
    let Some(path) = target.verified_path(&app.cwd) else {
        app.dialog.error = Some("The item or its parent changed. Review it before moving it to Trash.".into());
        return;
    };
    match trash::delete(path) {
        Ok(()) => app.reload_dir(),
        Err(e) => {
            // A silent failed delete looks like the app ignored the keypress.
            let detail: String = e.to_string().chars().take(60).collect();
            app.dialog.error = Some(format!("Move to Trash failed: {detail}"));
        }
    }
}
