use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SyncRequest {
    pub root: PathBuf,
    pub branch: String,
    pub ahead: usize,
    pub behind: usize,
}

impl SyncRequest {
    pub fn run(&self, mode: SyncMode) -> SyncResult {
        run_git_sync(self.root.clone(), self.branch.clone(), self.ahead, self.behind, mode)
    }
}

pub struct SyncResult {
    pub error: Option<String>,
    pub pulled: bool,
    /// The failure (if any) looked like a credentials problem — a locked SSH
    /// key, a bad password, an unverified host key — rather than a network or
    /// merge error. The caller turns this into an actionable dialog whose
    /// "unlock" path retries in `SyncMode::Interactive`.
    pub auth_failed: bool,
}

/// How a sync runs.
///
/// `Background` runs on a worker thread under the live TUI, so it must never
/// touch the terminal: ssh is forced into batch mode (a passphrase-protected
/// key fails fast instead of opening `/dev/tty` and corrupting the UI) and the
/// failure is captured + classified. `Interactive` is the opposite — the TUI
/// has been suspended and the real terminal handed over, so git/ssh prompt the
/// user for the passphrase/password natively (the same handoff used for `$EDITOR`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SyncMode {
    Background,
    Interactive,
}

/// Force git/ssh fully non-interactive for background use.
///
/// `GIT_TERMINAL_PROMPT=0` alone is not enough: it suppresses git's own HTTPS
/// prompt, but ssh reads a key passphrase straight from `/dev/tty`, bypassing a
/// null stdin. Two ssh-side guards close the rest:
///
///   - `BatchMode=yes` makes ssh fail immediately instead of prompting for a
///     passphrase-protected private key.
///   - `SSH_ASKPASS_REQUIRE=force` + `SSH_ASKPASS=<false>` redirect every
///     *remaining* prompt to a no-op askpass program instead of `/dev/tty`.
///     This is the piece `BatchMode` misses: a FIDO/U2F **security key**
///     (`id_ed25519_sk`) still prompts `Enter PIN for ED25519-SK key …:`
///     straight to `/dev/tty` under BatchMode, corrupting the TUI on every
///     60 s auto-fetch. `SSH_ASKPASS_REQUIRE=force` makes ssh use askpass even
///     with a tty present (so it never opens `/dev/tty`), and pointing
///     `SSH_ASKPASS` at `false` makes that askpass exit non-zero → ssh gets no
///     PIN → auth fails fast into the fetch backoff, untouched terminal. (If
///     the path somehow doesn't exist, the exec fails the same way — still no
///     `/dev/tty`.) Only background paths call this, so the interactive-retry
///     handoff still lets the user enter the PIN + touch the key natively.
///
/// An existing `GIT_SSH_COMMAND` (a user's custom ssh wrapper) is preserved — we
/// only append the batch options.
pub(crate) fn harden_noninteractive(cmd: &mut Command) {
    let base = std::env::var("GIT_SSH_COMMAND").unwrap_or_else(|_| "ssh".to_string());
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "GIT_SSH_COMMAND",
            format!("{base} -o BatchMode=yes -o ConnectTimeout=10"),
        )
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("SSH_ASKPASS", ASKPASS_NOOP);
}

/// No-op askpass: a program that exits non-zero so ssh treats every prompt
/// (passphrase, security-key PIN) as cancelled without reading `/dev/tty`.
/// `/usr/bin/false` exists on macOS and Linux; on the rare system it doesn't,
/// the failed exec produces the same "no input, no tty" outcome.
const ASKPASS_NOOP: &str = "/usr/bin/false";

/// Refresh the current branch's configured remote (git defaults to origin
/// without an upstream). Do not write FETCH_HEAD or prompt under the TUI.
pub(crate) fn run_git_fetch(repo: &super::autofetch::AutoFetchRepo) -> bool {
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir").arg(&repo.git_dir)
        .arg("--work-tree").arg(&repo.worktree)
        .args(["fetch", "--no-write-fetch-head"])
        .current_dir(&repo.worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    harden_noninteractive(&mut cmd);
    cmd.status().is_ok_and(|s| s.success())
}

/// True if `stderr` from a failed pull/push reads as a credentials/auth failure
/// (so an interactive retry where the user can type a passphrase/password would
/// help) rather than a network or merge error.
pub(crate) fn is_auth_error(stderr: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "Permission denied (publickey",
        "Permission denied, please try again",
        "Authentication failed",
        "could not read Username",
        "could not read Password",
        "Host key verification failed",
        "sign_and_send_pubkey",
        "no such identity",
    ];
    NEEDLES.iter().any(|n| stderr.contains(n))
}

pub(super) fn configured_upstream(repo: &git2::Repository, branch: &str) -> Option<(String, String)> {
    let config = repo.config().ok()?;
    let remote = config.get_string(&format!("branch.{branch}.remote")).ok()?;
    let target = config.get_string(&format!("branch.{branch}.merge")).ok()?;
    Some((remote, target))
}

/// Pull (if behind), then push (if ahead). Runs on a background thread in
/// `Background` mode; on the main thread with the TUI suspended in `Interactive`.
pub fn run_git_sync(
    repo_root: PathBuf,
    branch: String,
    ahead: usize,
    behind: usize,
    mode: SyncMode,
) -> SyncResult {
    // Match the upstream used by GitState's ahead/behind counts. A local
    // branch can track a differently named branch on any remote.
    let upstream = git2::Repository::open(&repo_root).ok()
        .and_then(|repo| configured_upstream(&repo, &branch));
    let (remote, target) = upstream.unwrap_or_else(|| {
        ("origin".into(), format!("refs/heads/{branch}"))
    });
    /// Returns `Some((message, auth_failed))` on failure, `None` on success.
    fn run_step(
        repo_root: &Path,
        args: &[&str],
        label: &str,
        mode: SyncMode,
    ) -> Option<(String, bool)> {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(repo_root);
        match mode {
            SyncMode::Background => {
                harden_noninteractive(&mut cmd);
                // Capture stderr to classify the failure; null stdin so nothing
                // can read from the terminal even if BatchMode were bypassed.
                cmd.stdin(Stdio::null());
                match cmd.output() {
                    Ok(o) if o.status.success() => None,
                    Ok(o) => {
                        let s = String::from_utf8_lossy(&o.stderr);
                        let auth = is_auth_error(&s);
                        let line =
                            s.lines().find(|l| !l.trim().is_empty()).unwrap_or("Unknown error");
                        let msg = format!("{label} failed: {}", line.chars().take(60).collect::<String>());
                        Some((msg, auth))
                    }
                    Err(e) => Some((format!("{label} failed: {e}"), false)),
                }
            }
            SyncMode::Interactive => {
                // TUI is suspended: inherit the real terminal so git/ssh prompt
                // for the passphrase/password natively. The output (incl. any
                // prompt) is on screen, so there is nothing to capture/classify.
                match cmd.status() {
                    Ok(s) if s.success() => None,
                    Ok(_) => Some((format!("{label} failed"), false)),
                    Err(e) => Some((format!("{label} failed: {e}"), false)),
                }
            }
        }
    }

    let expected_head = format!("refs/heads/{branch}");
    let on_expected_branch = git2::Repository::open(&repo_root)
        .is_ok_and(|repo| repo.head().is_ok_and(|head| head.name_bytes() == expected_head.as_bytes()));
    if !on_expected_branch {
        return SyncResult {
            error: Some("Sync cancelled: the checked-out branch changed".into()),
            pulled: false,
            auth_failed: false,
        };
    }
    let pulled = behind > 0;
    if pulled {
        if let Some((err, auth_failed)) =
            run_step(&repo_root, &["pull", "--", &remote, &target], "Pull", mode)
        {
            return SyncResult { error: Some(err), pulled, auth_failed };
        }
    }
    if ahead > 0 {
        let refspec = format!("refs/heads/{branch}:{target}");
        if let Some((err, auth_failed)) =
            run_step(&repo_root, &["push", "--", &remote, &refspec], "Push", mode)
        {
            return SyncResult { error: Some(err), pulled, auth_failed };
        }
    }
    SyncResult { error: None, pulled, auth_failed: false }
}
