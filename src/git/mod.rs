pub mod autofetch;
pub mod branches;
pub mod cache;
pub mod diff;
pub mod log;
pub mod ops;
pub mod status;
pub mod sync;

/// Raw diff input, classified before copying blobs or reading whole files.
#[derive(PartialEq, Eq)]
pub(crate) enum DiffBytes {
    Absent,
    Bytes(Vec<u8>),
    Symlink(Vec<u8>),
    Binary,
    TooLarge,
}

impl DiffBytes {
    fn retained_bytes(&self) -> usize {
        match self { Self::Bytes(b) | Self::Symlink(b) => b.capacity(), _ => 0 }
    }

    fn placeholder(&self, new: &Self, size_message: &str) -> Option<diff::DiffViewLine> {
        match (self, new) {
            (Self::Binary, _) | (_, Self::Binary) => Some(diff::binary_line(self.is_absent(), new.is_absent())),
            (Self::TooLarge, _) | (_, Self::TooLarge) => Some(diff::placeholder_line(size_message)),
            _ => None,
        }
    }

    pub(crate) fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }
    pub(crate) fn bytes(&self) -> &[u8] {
        match self {
            Self::Bytes(b) | Self::Symlink(b) => b,
            _ => &[],
        }
    }
    pub(crate) fn into_image(self) -> diff::ImgSide {
        match self {
            Self::Absent => diff::ImgSide::Absent,
            Self::Bytes(b) | Self::Symlink(b) => diff::ImgSide::Bytes(b),
            _ => diff::ImgSide::TooLarge,
        }
    }
}

fn diff_byte_limit(image: bool) -> usize {
    if image {
        crate::img::IMG_MAX_BYTES as usize
    } else {
        diff::DIFF_MAX_BYTES
    }
}

pub(crate) fn read_blob_bytes(repo: &git2::Repository, oid: git2::Oid, image: bool) -> DiffBytes {
    // ODB headers give the uncompressed size without materializing the blob.
    let Ok((len, kind)) = repo.odb().and_then(|db| db.read_header(oid)) else {
        return DiffBytes::Absent;
    };
    if kind != git2::ObjectType::Blob {
        return DiffBytes::Absent;
    }
    if len > diff_byte_limit(image) {
        return DiffBytes::TooLarge;
    }
    let Ok(blob) = repo.find_blob(oid) else {
        return DiffBytes::Absent;
    };
    if !image
        && blob
            .content()
            .iter()
            .take(crate::BINARY_CHECK_BYTES)
            .any(|&b| b == 0)
    {
        return DiffBytes::Binary;
    }
    DiffBytes::Bytes(blob.content().to_vec())
}

/// Git stores symlink targets, never referent bytes. Both metadata and the
/// read itself are bounded, including a file that grows after fstat.
pub(crate) fn read_workdir_bytes(
    path: &std::path::Path,
    image: bool,
) -> std::io::Result<DiffBytes> {
    use std::io::Read;
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.is_symlink() {
        return Ok(DiffBytes::Symlink(
            std::fs::read_link(path)?
                .as_os_str()
                .as_encoded_bytes()
                .to_vec(),
        ));
    }
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "not a regular file",
        ));
    }
    let mut file = crate::util::open_nonblocking(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "not a regular file",
        ));
    }
    let limit = diff_byte_limit(image);
    let mut bytes = Vec::new();
    if !image {
        (&mut file)
            .take(crate::BINARY_CHECK_BYTES as u64)
            .read_to_end(&mut bytes)?;
        if bytes.contains(&0) {
            return Ok(DiffBytes::Binary);
        }
    }
    if metadata.len() > limit as u64 {
        return Ok(DiffBytes::TooLarge);
    }
    let remaining = (limit + 1).saturating_sub(bytes.len());
    file.take(remaining as u64).read_to_end(&mut bytes)?;
    Ok(if bytes.len() > limit {
        DiffBytes::TooLarge
    } else {
        DiffBytes::Bytes(bytes)
    })
}

pub use branches::{BranchInfo, list_branches, run_git_switch};
pub use diff::{DiffLineKind, DiffViewLine, HunkPatch};
pub use log::{
    Commit, WorkingSide, load_commit_file_diff, load_commit_files, load_commit_full_diff,

};
#[cfg(test)]
pub use log::load_working_full_diff;
pub use status::{GitState, GitStatusResult, scan_status_with_repo};
pub use sync::{SyncMode, SyncResult};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum GitFileStatus {
    #[default]
    Clean,
    Modified,
    Added,
    Deleted,
    Untracked,
    Ignored,
    Conflicted,
}

impl GitFileStatus {
    pub fn char(self) -> char {
        match self {
            Self::Clean => ' ',
            Self::Modified => 'M',
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Untracked => '?',
            Self::Ignored => '!',
            Self::Conflicted => 'C',
        }
    }
}
