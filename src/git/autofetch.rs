use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// One worktree and the Git directory that will actually be passed to Git.
#[derive(PartialEq, Eq)]
pub(crate) struct AutoFetchRepo {
    pub worktree: PathBuf,
    pub git_dir: PathBuf,
    config_key: String,
}

impl AutoFetchRepo {
    pub fn open(root: &Path) -> io::Result<Self> {
        let repo = git2::Repository::open(root).map_err(io::Error::other)?;
        let worktree = repo.workdir().ok_or_else(|| io::Error::other("Bare repository"))?.canonicalize()?;
        let git_dir = repo.path().canonicalize()?;
        // Base64 keeps native path bytes (including newlines) in one config subsection.
        let mut identity = format!("{}.{}",
            base64_simd::STANDARD.encode_to_string(worktree.as_os_str().as_encoded_bytes()),
            base64_simd::STANDARD.encode_to_string(git_dir.as_os_str().as_encoded_bytes()));
        #[cfg(unix)]
        {
            use std::fmt::Write;
            use std::os::unix::fs::MetadataExt;
            let metadata = fs::metadata(&git_dir)?;
            write!(identity, ".{}.{}", metadata.dev(), metadata.ino()).unwrap();
        }
        Ok(Self { worktree, git_dir, config_key: format!("repository.{identity}.autofetch") })
    }

    pub fn enabled(&self, settings: &Path) -> bool {
        git2::Config::open(settings)
            .and_then(|config| config.get_bool(&self.config_key))
            .unwrap_or(false)
    }

    pub fn set_enabled(&self, settings: &Path, enabled: bool) -> io::Result<()> {
        if Self::open(&self.worktree)? != *self {
            return Err(io::Error::other("The repository changed. Open auto-fetch settings again."));
        }
        fs::create_dir_all(settings.parent().ok_or_else(|| io::Error::other("Missing config directory"))?)?;
        git2::Config::open(settings)
            .and_then(|mut config| config.set_bool(&self.config_key, enabled))
            .map_err(io::Error::other)
    }

    pub fn approved(root: &Path, settings: &Path) -> Option<Self> {
        let repo = Self::open(root).ok()?;
        repo.enabled(settings).then_some(repo)
    }
}

pub(crate) fn settings_file() -> Option<PathBuf> {
    let absolute_env = |key| std::env::var_os(key).map(PathBuf::from).filter(|p| p.is_absolute());
    absolute_env("XDG_CONFIG_HOME")
        .or_else(|| absolute_env("HOME").map(|home| home.join(".config")))
        .or_else(|| absolute_env("APPDATA"))
        .map(|config| config.join("noide/auto-fetch.conf"))
}
