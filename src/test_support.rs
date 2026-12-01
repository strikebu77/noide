use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) struct TestDir(pub PathBuf);

impl TestDir {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // Git and filesystem notifications both use the physical path on macOS.
        let parent = std::env::temp_dir().canonicalize().unwrap();
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("noide-test-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create {}: {e}", path.display()),
            }
        }
    }

    pub fn git() -> Self {
        let dir = Self::new();
        git(&dir, &["init", "-q"]);
        git(&dir, &["config", "user.email", "t@t.t"]);
        git(&dir, &["config", "user.name", "t"]);
        git(&dir, &["config", "core.hooksPath", "/dev/null"]);
        dir
    }

    pub fn with_initial_commit() -> Self {
        let dir = Self::git();
        git(&dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(&dir, &["commit", "--allow-empty", "-qm", "init"]);
        dir
    }

    pub fn app(&self) -> crate::App {
        crate::App::new(self.to_path_buf())
    }

    pub fn app_with_status(&self) -> crate::App {
        let mut app = self.app();
        app.load_git_status();
        app
    }
}

impl Deref for TestDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        self
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
            && !std::thread::panicking()
        {
            panic!("remove {}: {e}", self.display());
        }
    }
}

#[track_caller]
pub(crate) fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = std::process::Command::new("git").current_dir(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}
