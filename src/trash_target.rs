use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    created: Option<std::time::SystemTime>,
}

#[cfg(unix)]
fn identify(path: &Path) -> io::Result<(Identity, Metadata)> {
    let meta = fs::symlink_metadata(path)?;
    Ok((
        Identity {
            device: meta.dev(),
            inode: meta.ino(),
            created: meta.created().ok(),
        },
        meta,
    ))
}

#[cfg(windows)]
type Identity = same_file::Handle;

#[cfg(windows)]
fn identify(path: &Path) -> io::Result<(Identity, Metadata)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    // Pin the volume/file ID, including for directories and the link itself.
    let file = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    Ok((Identity::from_file(file)?, meta))
}

#[derive(PartialEq, Eq)]
pub(crate) struct TrashTarget {
    pub(crate) rel_path: PathBuf,
    physical_path: PathBuf,
    parent: Identity,
    entry: Identity,
    kind: fs::FileType,
    #[cfg(unix)]
    change_time: (i64, i64),
}

impl TrashTarget {
    pub(crate) fn capture(cwd: &Path, rel_path: &Path) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid selection");
        if !rel_path
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(invalid());
        }
        let name = rel_path.file_name().ok_or_else(invalid)?;
        // Resolve ancestors once. Trash must move the selected link, including a
        // dangling link, rather than canonicalizing through the final component.
        let parent_path = cwd
            .join(rel_path.parent().ok_or_else(invalid)?)
            .canonicalize()?;
        let (parent, _) = identify(&parent_path)?;
        let physical_path = parent_path.join(name);
        let (entry, meta) = identify(&physical_path)?;
        Ok(Self {
            rel_path: rel_path.to_owned(),
            physical_path,
            parent,
            entry,
            kind: meta.file_type(),
            #[cfg(unix)]
            change_time: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    pub(crate) fn is_dir(&self) -> bool {
        self.kind.is_dir()
    }

    pub(crate) fn verified_path(&self, cwd: &Path) -> Option<&Path> {
        let current = Self::capture(cwd, &self.rel_path).ok()?;
        (current == *self).then_some(&self.physical_path)
    }
}
