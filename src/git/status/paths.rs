//! Refresh ordinary file edits without walking unrelated working-tree paths.
use super::{GitFileStatus as S, WorkingSide, working_diff};
use git2::{Repository, Status};
use std::path::Path;

pub(crate) const PATH_LIMIT: usize = 64;
pub(crate) const BLOB_LIMIT: usize = 4096;

/// When the index matched HEAD in a complete scan, this pair proves every
/// staged path is still clean without reopening large intermediate Git trees.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct IndexRevision {
    head: git2::Oid,
    checksum: [u8; 20],
}

impl IndexRevision {
    pub fn read(repo: &Repository) -> Option<Self> {
        Some(Self {
            head: repo.refname_to_id("HEAD").ok()?,
            checksum: WorkingIndex::version(repo.index().ok()?.path()?)?,
        })
    }
}

/// Identity of the inputs shared by both sides of a status scan. Include
/// metadata for repositories that omit the optional index checksum.
#[derive(PartialEq, Eq)]
pub(super) struct ScanRevision {
    head: Option<git2::Oid>,
    index: Option<(std::time::SystemTime, u64, Option<[u8; 20]>)>,
}

impl ScanRevision {
    pub fn read(repo: &Repository) -> Self {
        let index = || {
            let index = repo.index().ok()?;
            let file = std::fs::File::open(index.path()?).ok()?;
            let metadata = file.metadata().ok()?;
            Some((metadata.modified().ok()?, metadata.len(), WorkingIndex::checksum(file)))
        };
        Self { head: repo.refname_to_id("HEAD").ok(), index: index() }
    }
}

/// Changes to the index replace its trailing content checksum. Git may omit
/// the checksum (all zeroes); in that case previews open the current index.
#[derive(Clone)]
pub(crate) struct WorkingIndex {
    file: std::path::PathBuf,
    version: [u8; 20],
    pub blobs: std::collections::HashMap<String, git2::Oid>,
    pub clean_revision: Option<IndexRevision>,
}

impl WorkingIndex {
    fn version(path: &Path) -> Option<[u8; 20]> {
        Self::checksum(std::fs::File::open(path).ok()?)
    }

    fn checksum(mut file: std::fs::File) -> Option<[u8; 20]> {
        use std::io::{Read, Seek, SeekFrom};
        file.seek(SeekFrom::End(-20)).ok()?;
        let mut bytes = [0; 20];
        file.read_exact(&mut bytes).ok()?;
        (bytes != [0; 20]).then_some(bytes)
    }

    pub fn current(&self) -> bool {
        Self::version(&self.file) == Some(self.version)
    }

    pub fn capture(
        repo: &Repository,
        staged: &[super::CommitFile],
        unstaged: &[super::CommitFile],
        before: Option<IndexRevision>,
    ) -> Option<Self> {
        if staged.len() + unstaged.len() > BLOB_LIMIT {
            return None;
        }
        let mut index = repo.index().ok()?;
        let file = index.path()?.to_owned();
        let version = Self::version(&file)?;
        index.read(false).ok()?;
        let blobs = staged
            .iter()
            .chain(unstaged)
            .filter_map(|f| {
                index
                    .get_path(Path::new(&f.rel_path), 0)
                    .map(|e| (f.rel_path.clone(), e.id))
            })
            .collect();
        let clean_revision = before.filter(|r| {
            staged.is_empty() && version == r.checksum && repo.refname_to_id("HEAD").ok() == Some(r.head)
        });
        let result = Self {
            file,
            version,
            blobs,
            clean_revision,
        };
        result.current().then_some(result)
    }
}

pub(crate) struct FileChange {
    pub path: String,
    pub index_id: Option<git2::Oid>,
    pub unstaged: Option<S>,
    pub counts: Option<(usize, usize)>,
    pub staged: Option<(S, Option<(usize, usize)>)>,
}

pub(super) fn index_status(s: Status) -> Option<S> {
    if s.contains(Status::INDEX_NEW) {
        Some(S::Added)
    } else if s.intersects(Status::INDEX_MODIFIED | Status::INDEX_TYPECHANGE) {
        Some(S::Modified)
    } else if s.contains(Status::INDEX_DELETED) {
        Some(S::Deleted)
    } else {
        None
    }
}

pub(super) fn workdir_status(s: Status) -> Option<S> {
    if s.contains(Status::CONFLICTED) {
        Some(S::Conflicted)
    } else if s.contains(Status::WT_DELETED) {
        Some(S::Deleted)
    } else if s.intersects(Status::WT_MODIFIED | Status::WT_TYPECHANGE) {
        Some(S::Modified)
    } else if s.contains(Status::WT_NEW) {
        Some(S::Untracked)
    } else if s.contains(Status::IGNORED) {
        Some(S::Ignored)
    } else {
        None
    }
}

fn counts(repo: &Repository, side: WorkingSide, path: &str) -> Option<(usize, usize)> {
    let mut opts = git2::DiffOptions::new();
    opts.disable_pathspec_match(true).pathspec(path);
    let diff = working_diff(repo, side, opts).ok()?;
    let mut result = None;
    super::super::log::for_each_diff_file(&diff, |p, _, counts| {
        if p == path {
            result = counts;
        }
    });
    result
}

/// An external index write names no working-tree file. The index-to-HEAD
/// comparison enumerates staged paths without walking the filesystem.
pub(super) fn add_staged_paths(repo: &Repository, paths: &mut Vec<String>) -> Option<()> {
    let mut index = repo.index().ok()?;
    if WorkingIndex::version(index.path()?).is_none() {
        index.read(true).ok()?;
    }
    let diff = working_diff(repo, WorkingSide::Staged, git2::DiffOptions::new()).ok()?;
    for delta in diff.deltas() {
        for file in [delta.old_file(), delta.new_file()] {
            let path = file.path()?.to_str()?;
            if !paths.iter().any(|p| p == path) {
                if paths.len() == PATH_LIMIT {
                    return None;
                }
                paths.push(path.to_owned());
            }
        }
    }
    Some(())
}

/// For a small, ordinary tracked text file, compare the index blob directly.
/// A literal pathspec still makes libgit2 enumerate the directory's siblings.
/// Keep Git's full status/diff machinery for filters, index flags, mode changes
/// and anything staged. This shortcut never writes the index or object store.
#[cfg(unix)]
fn tracked_edit(
    repo: &Repository,
    tree_to_check: Option<&git2::Tree>,
    rel: &Path,
    entry: &git2::IndexEntry,
    metadata: &std::fs::Metadata,
) -> Option<FileChange> {
    use std::os::unix::fs::PermissionsExt;
    const SMALL_TEXT: usize = 256 * 1024;
    if !metadata.is_file()
        || metadata.len() > SMALL_TEXT as u64
        || entry.flags & !0x0fff != 0
        || entry.flags_extended != 0
        || entry.path != rel.as_os_str().as_encoded_bytes()
    {
        return None;
    }
    let mode = if metadata.permissions().mode() & 0o100 != 0 {
        0o100755
    } else {
        0o100644
    };
    if entry.mode != mode {
        return None;
    }
    if let Some(tree) = tree_to_check {
        let base = tree.get_path(rel).ok()?;
        if base.filemode() as u32 != mode || base.id() != entry.id {
            return None;
        }
    }
    let config = repo.config().ok()?;
    match config.get_bool("core.autocrlf") {
        Ok(false) => {}
        Err(e) if e.code() == git2::ErrorCode::NotFound => {}
        _ => return None,
    }
    for attr in [
        "text",
        "eol",
        "crlf",
        "filter",
        "ident",
        "working-tree-encoding",
        "diff",
    ] {
        if repo
            .get_attr_bytes(rel, attr, git2::AttrCheckFlags::FILE_THEN_INDEX)
            .ok()?
            .is_some()
        {
            return None;
        }
    }
    let (size, kind) = repo.odb().ok()?.read_header(entry.id).ok()?;
    if size > SMALL_TEXT || kind != git2::ObjectType::Blob {
        return None;
    }
    let blob = repo.find_blob(entry.id).ok()?;
    let (super::super::DiffBytes::Bytes(bytes) | super::super::DiffBytes::Symlink(bytes)) =
        super::super::read_workdir_bytes(&repo.workdir()?.join(rel), false).ok()?
    else {
        return None;
    };
    if bytes.len() > SMALL_TEXT {
        return None;
    }
    let changed = blob.content() != bytes;
    let counts = if changed {
        let mut opts = git2::DiffOptions::new();
        opts.context_lines(0);
        let patch =
            git2::Patch::from_blob_and_buffer(&blob, Some(rel), &bytes, Some(rel), Some(&mut opts)).ok()?;
        let (_, added, removed) = patch.line_stats().ok()?;
        (added != 0 || removed != 0).then_some((added, removed))
    } else {
        None
    };
    Some(FileChange {
        path: rel.to_str()?.to_owned(),
        index_id: Some(entry.id),
        unstaged: changed.then_some(S::Modified),
        counts,
        staged: None,
    })
}

/// A directory replacement, submodule or collapsed untracked subtree can
/// change entries beyond the named file. Let the ordinary status scan handle it.
pub(crate) fn read(
    repo: &Repository,
    paths: &[String],
    clean: Option<IndexRevision>,
) -> Option<Vec<FileChange>> {
    let root = repo.workdir()?;
    #[cfg(unix)]
    let verified = clean.filter(|r| Some(*r) == IndexRevision::read(repo));
    let mut index = repo.index().ok()?;
    index.read(false).ok()?;
    #[cfg(unix)]
    let tree = if verified.is_none() {
        repo.head().ok().and_then(|h| h.peel_to_tree().ok())
    } else {
        None
    };
    #[cfg(not(unix))]
    let _ = clean;
    let mut changes = Vec::with_capacity(paths.len());
    for path in paths {
        let rel = Path::new(path);
        let metadata = root.join(rel).symlink_metadata().ok();
        let entry = index.get_path(rel, 0);
        if entry.as_ref().is_some_and(|e| e.path != path.as_bytes()) {
            return None;
        }
        #[cfg(unix)]
        if (verified.is_some() || tree.is_some())
            && let (Some(entry), Some(meta)) = (&entry, &metadata)
            && let Some(change) = tracked_edit(repo, tree.as_ref(), rel, entry, meta)
        {
            changes.push(change);
            continue;
        }
        // On a larger batch a shared status/stat walk is cheaper than running
        // separate pathspec walks for every filtered, staged or special file.
        if paths.len() > 8 {
            return None;
        }
        if metadata.is_some_and(|m| !m.is_file() && !m.is_symlink())
            || index.find_prefix(format!("{path}/")).is_ok()
        {
            return None;
        }
        let parent = rel.parent()?.to_str()?;
        if !parent.is_empty() && index.find_prefix(format!("{parent}/")).is_err() {
            return None;
        }
        let s = match repo.status_file(rel) {
            Ok(s) => s,
            Err(e) if e.code() == git2::ErrorCode::NotFound => Status::empty(),
            Err(_) => return None,
        };
        if s.intersects(
            Status::CONFLICTED
                | Status::WT_RENAMED
                | Status::INDEX_RENAMED
                | Status::WT_TYPECHANGE
                | Status::INDEX_TYPECHANGE
                | Status::WT_UNREADABLE,
        ) {
            return None;
        }
        let unstaged = workdir_status(s);
        let counts = if matches!(unstaged, Some(S::Modified | S::Deleted)) {
            counts(repo, WorkingSide::Unstaged, path)
        } else {
            None
        };
        changes.push(FileChange {
            path: path.clone(),
            index_id: entry.map(|e| e.id),
            unstaged,
            counts,
            staged: index_status(s).map(|status| (status, self::counts(repo, WorkingSide::Staged, path))),
        });
    }
    #[cfg(unix)]
    if verified.is_some() && verified != IndexRevision::read(repo) {
        return None;
    }
    Some(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestDir, git};

    #[test]
    fn a_head_change_invalidates_the_clean_index_even_if_the_index_file_is_identical() {
        let root = TestDir::with_initial_commit();
        std::fs::write(root.join("a.txt"), "added\n").unwrap();
        git(&root, &["add", "a.txt"]);
        git(&root, &["commit", "-qm", "add file"]);
        let repo = Repository::open(&root).unwrap();
        let clean = IndexRevision::read(&repo).unwrap();
        git(&root, &["update-ref", "HEAD", "HEAD^"]);
        let changes = read(&repo, &["a.txt".into()], Some(clean)).unwrap();
        assert_eq!(changes[0].staged, Some((S::Added, Some((1, 0)))));
    }

    #[test]
    fn narrow_status_honors_index_flags_and_content_attributes() {
        let root = TestDir::git();
        std::fs::write(root.join(".gitattributes"), "*.txt text eol=lf\n").unwrap();
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "base"]);
        let repo = Repository::open(&root).unwrap();
        let paths = ["a.txt".to_owned()];
        std::fs::write(root.join("a.txt"), "a\r\n").unwrap();
        let scan = super::super::scan_status_with_repo(&repo, root.to_path_buf(), false);
        let file = &read(&repo, &paths, None).unwrap()[0];
        assert_eq!(file.unstaged, scan.status_map.get("a.txt").copied());
        assert_eq!(file.counts, scan.unstaged_stats.get("a.txt").copied());
        std::fs::write(root.join("a.txt"), "changed\r\n").unwrap();
        assert_eq!(read(&repo, &paths, None).unwrap()[0].counts, Some((1, 1)));
        git(&root, &["update-index", "--assume-unchanged", "a.txt"]);
        assert_eq!(read(&repo, &paths, None).unwrap()[0].unstaged, None);
    }

    #[test]
    fn cached_index_blobs_expire_after_an_external_git_add() {
        let root = TestDir::git();
        let path = "a.txt";
        std::fs::write(root.join(path), "one\n").unwrap();
        git(&root, &["add", path]);
        let repo = Repository::open(&root).unwrap();
        let files = [super::super::CommitFile::new(path.into(), S::Added, None)];
        let cache = WorkingIndex::capture(&repo, &files, &[], None).unwrap();
        assert!(cache.current());
        std::fs::write(root.join(path), "two\n").unwrap();
        git(&root, &["add", path]);
        assert!(!cache.current());
        let latest = WorkingIndex::capture(&repo, &files, &[], None).unwrap();
        assert_ne!(cache.blobs[path], latest.blobs[path]);
    }
}
