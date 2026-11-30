use std::path::Path;
use std::process::Command;

/// Run `git <args>` and return trimmed stdout, or None on any failure.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Version derived from git: `git describe` once tags exist
/// (e.g. "v0.2.0-3-gabc1234-dirty"), otherwise
/// "<cargo-version>+<commit-count>.<short-hash>[.dirty]".
fn git_version() -> Option<String> {
    if let Some(desc) = git(&["describe", "--tags", "--exclude", "nightly", "--dirty"]) {
        return Some(desc);
    }
    let count = git(&["rev-list", "--count", "HEAD"])?;
    let hash = git(&["rev-parse", "--short", "HEAD"])?;
    let mut v = format!("{}+{count}.{hash}", env!("CARGO_PKG_VERSION"));
    // -uno: untracked files don't count as dirty (matches `git describe --dirty`)
    if git(&["status", "--porcelain", "-uno"]).is_some() {
        v.push_str(".dirty");
    }
    Some(v)
}

fn main() {
    let version = if Path::new(".git").exists() {
        // Re-run when HEAD moves (commit, branch switch) so the embedded
        // version cannot go stale between builds.
        println!("cargo:rerun-if-changed=.git/HEAD");
        println!("cargo:rerun-if-changed=.git/refs");
        git_version()
    } else {
        // An extracted source package may sit inside an unrelated checkout.
        None
    };
    let version = version.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    println!("cargo:rustc-env=NOIDE_VERSION={version}");
}
