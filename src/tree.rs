use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::git::GitFileStatus;

#[derive(Clone, Default)]
pub struct Entry {
    pub name: String,
    /// Path relative to cwd, e.g. "subdir/file.txt" for nested entries.
    pub rel_path: String,
    /// Lossless filesystem identity; rel_path and name are display text only.
    pub path: PathBuf,
    pub is_dir: bool,
    pub depth: usize,
    pub expanded: bool,
    /// Emptiness probe for the "empty" tag: Some(0) = empty dir, Some(1) =
    /// has children (never a full count). None = not probed yet — filled
    /// lazily for on-screen rows by `draw_list`, so listing a directory never
    /// pays one opendir per subdirectory up front.
    pub item_count: Option<u8>,
    /// Unstaged `+N −M` line counts. u32 halves the field (Entry is moved and
    /// memmoved on every splice/drain); a real diff never approaches 4 billion
    /// changed lines, and values are clamped at the u32 bound when the scan's
    /// usize counts are copied in.
    pub diff_stat: Option<(u32, u32)>,
    pub git_status: GitFileStatus,
    pub git_dir_summary: Option<String>,
}

/// Saturating usize → u32 for stored diff counts: a real diff never reaches
/// 4 billion changed lines, so clamping (never panicking) is lossless in
/// practice and keeps `Entry` small.
pub(crate) fn clamp_u32(v: usize) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

impl Entry {
    pub(crate) fn new(path: PathBuf, is_dir: bool, depth: usize) -> Self {
        Self {
            name: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            rel_path: path.to_string_lossy().into_owned(),
            path,
            is_dir,
            depth,
            ..Self::default()
        }
    }

    pub(crate) fn summarize(
        &mut self,
        counts: &HashMap<GitFileStatus, usize>,
        display: &[GitFileStatus],
        priority: &[GitFileStatus],
    ) {
        let parts: Vec<_> =
            display.iter().filter_map(|s| counts.get(s).map(|n| format!("{n}{}", s.char()))).collect();
        self.git_dir_summary = (!parts.is_empty()).then(|| format!("[{}]", parts.join(" ")));
        // A deletion contributes to the count but never crosses out its parent.
        self.git_status = priority.iter().copied().find(|s| counts.contains_key(s)).unwrap_or_default();
    }

    pub fn can_diff(&self) -> bool {
        !self.is_dir
            && matches!(
                self.git_status,
                GitFileStatus::Modified
                    | GitFileStatus::Added
                    | GitFileStatus::Untracked
                    | GitFileStatus::Conflicted
                    | GitFileStatus::Deleted
            )
    }

    pub fn can_discard(&self) -> bool {
        !self.is_dir
            && matches!(
                self.git_status,
                GitFileStatus::Modified | GitFileStatus::Deleted | GitFileStatus::Conflicted
            )
    }
}

pub fn read_dir_entries(dir: &Path, parent: impl AsRef<Path>, depth: usize) -> std::io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for child in fs::read_dir(dir)?.flatten() {
        // Only symlinks need a second stat to determine the target's kind.
        let is_dir = match child.file_type() {
            Ok(kind) if !kind.is_symlink() => kind.is_dir(),
            _ => child.path().is_dir(),
        };
        entries.push(Entry::new(parent.as_ref().join(child.file_name()), is_dir, depth));
    }
    entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));
    Ok(entries)
}

pub fn collapse_tree(entries: &mut Vec<Entry>, idx: usize) {
    if !entries[idx].is_dir || !entries[idx].expanded {
        return;
    }
    let parent_depth = entries[idx].depth;
    let remove_start = idx + 1;
    let remove_end = entries[remove_start..]
        .iter()
        .position(|e| e.depth <= parent_depth)
        .map(|p| remove_start + p)
        .unwrap_or(entries.len());
    entries.drain(remove_start..remove_end);
    entries[idx].expanded = false;
}

pub(crate) type StagedFile = (String, GitFileStatus, Option<(usize, usize)>);

pub(crate) fn staged_tree(
    files: &[StagedFile],
    parent: &str,
    depth: usize,
    expanded: impl Fn(&str) -> bool,
) -> Vec<Entry> {
    build_changed_tree(
        files.iter().map(|(path, status, stat)| (path.as_str(), *status, *stat)),
        parent,
        depth,
        expanded,
    )
}

/// Index visible directories once, then flatten their sorted children in tree order.
/// Every file contributes to its ancestors' counts, including collapsed directories.
pub(crate) fn build_changed_tree<'a>(
    files: impl Iterator<Item = (&'a str, GitFileStatus, Option<(usize, usize)>)>,
    root: &str,
    depth: usize,
    expanded: impl Fn(&str) -> bool,
) -> Vec<Entry> {
    use GitFileStatus::{Modified, Added, Deleted};
    let prefix = if root.is_empty() { String::new() } else { format!("{root}/") };
    let mut children: HashMap<&str, Vec<Entry>> = HashMap::new();
    let mut counts: HashMap<&str, HashMap<GitFileStatus, usize>> = HashMap::new();
    'files: for (path, status, stat) in files {
        let Some(mut tail) = path.strip_prefix(&prefix) else { continue };
        let mut parent = root;
        let mut level = depth;
        while let Some((_, rest)) = tail.split_once('/') {
            let dir = &path[..path.len() - rest.len() - 1];
            let counts = counts.entry(dir).or_default();
            let open = expanded(dir);
            if counts.is_empty() {
                let row =
                    Entry { item_count: Some(1), expanded: open, ..Entry::new(dir.into(), true, level) };
                children.entry(parent).or_default().push(row);
            }
            *counts.entry(status).or_default() += 1;
            if !open {
                continue 'files;
            }
            parent = dir;
            tail = rest;
            level += 1;
        }
        let row = Entry {
            diff_stat: stat.map(|(a, b)| (clamp_u32(a), clamp_u32(b))),
            git_status: status,
            ..Entry::new(path.into(), false, level)
        };
        children.entry(parent).or_default().push(row);
    }
    for siblings in children.values_mut() {
        for dir in siblings.iter_mut().filter(|e| e.is_dir) {
            dir.summarize(&counts[dir.rel_path.as_str()], &[Modified, Added, Deleted], &[Modified, Added]);
        }
        siblings.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));
    }
    let mut pending = children.remove(root).unwrap_or_default();
    pending.reverse();
    let mut result = Vec::new();
    while let Some(entry) = pending.pop() {
        if entry.expanded
            && let Some(siblings) = children.remove(entry.rel_path.as_str())
        {
            pending.extend(siblings.into_iter().rev());
        }
        result.push(entry);
    }
    result
}
