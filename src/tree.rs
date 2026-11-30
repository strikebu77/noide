use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::git::GitFileStatus;

#[derive(Clone)]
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

pub fn read_dir_entries(dir_path: &Path, parent_rel: impl AsRef<Path>, depth: usize) -> Vec<Entry> {
    let mut entries = Vec::new();
    if let Ok(rd) = fs::read_dir(dir_path) {
        for e in rd.flatten() {
            // d_type from the readdir record is free; only symlinks need a
            // follow-the-link stat to learn what they point at.
            let is_dir = match e.file_type() {
                Ok(ft) if !ft.is_symlink() => ft.is_dir(),
                _ => fs::metadata(e.path()).map(|m| m.is_dir()).unwrap_or(false),
            };
            let name = e.file_name().to_string_lossy().into_owned();
            let path = parent_rel.as_ref().join(e.file_name());
            let rel_path = path.to_string_lossy().into_owned();
            // `item_count` (the "empty" tag) starts unprobed — draw_list fills
            // it in lazily for on-screen rows only. Probing here costs one
            // opendir per subdirectory, which on a directory with thousands of
            // children turns every reload into a syscall storm.
            entries.push(Entry {
                path,
                rel_path,
                name,
                is_dir,
                depth,
                expanded: false,
                item_count: None,
                diff_stat: None,
                git_status: GitFileStatus::Clean,
                git_dir_summary: None,
            });
        }
    }
    entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));
    entries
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

/// Get immediate children of `parent_rel` from the flat staged file list.
pub fn staged_dir_children(
    staged_files: &[(String, GitFileStatus, Option<(usize, usize)>)],
    parent_rel: &str,
    depth: usize,
) -> Vec<Entry> {
    let prefix = if parent_rel.is_empty() {
        String::new()
    } else {
        format!("{}/", parent_rel)
    };
    let mut dirs_seen: HashSet<String> = HashSet::new();
    let mut dir_counts: HashMap<String, HashMap<GitFileStatus, usize>> = HashMap::new();
    let mut entries = Vec::new();

    for (path, gs, diff_stat) in staged_files {
        let rest = if prefix.is_empty() {
            path.as_str()
        } else if let Some(r) = path.strip_prefix(&prefix) {
            r
        } else {
            continue;
        };

        if let Some(slash) = rest.find('/') {
            // Subdirectory
            let dir_name = &rest[..slash];
            let dir_rel = if parent_rel.is_empty() {
                dir_name.to_owned()
            } else {
                format!("{}/{}", parent_rel, dir_name)
            };
            *dir_counts
                .entry(dir_rel.clone())
                .or_default()
                .entry(*gs)
                .or_default() += 1;
            if !dirs_seen.contains(&dir_rel) {
                dirs_seen.insert(dir_rel.clone());
                entries.push(Entry {
                    name: dir_name.to_owned(),
                    path: PathBuf::from(&dir_rel),
                    rel_path: dir_rel,
                    is_dir: true,
                    depth,
                    expanded: false,
                    item_count: Some(1),
                    diff_stat: None,
                    git_status: GitFileStatus::Clean,
                    git_dir_summary: None,
                });
            }
        } else {
            // Direct child file
            entries.push(Entry {
                name: rest.to_owned(),
                path: PathBuf::from(path),
                rel_path: path.clone(),
                is_dir: false,
                depth,
                expanded: false,
                item_count: None,
                diff_stat: diff_stat.map(|(a, b)| (clamp_u32(a), clamp_u32(b))),
                git_status: *gs,
                git_dir_summary: None,
            });
        }
    }

    // Fill in dir summaries and status
    for entry in &mut entries {
        if entry.is_dir {
            if let Some(counts) = dir_counts.get(&entry.rel_path) {
                // Summary lists every change type, deletions included.
                let summary_order = [
                    GitFileStatus::Modified,
                    GitFileStatus::Added,
                    GitFileStatus::Deleted,
                ];
                let mut parts: Vec<String> = Vec::new();
                for gs in &summary_order {
                    if let Some(&n) = counts.get(gs) {
                        parts.push(format!("{n}{}", gs.char()));
                    }
                }
                if !parts.is_empty() {
                    entry.git_dir_summary = Some(format!("[{}]", parts.join(" ")));
                }
                // The folder's own badge/name color takes its worst *non-deleted*
                // child: a folder isn't itself deleted because a file inside it
                // is, and a red, struck-through folder name reads as if the whole
                // folder were gone. The `[..D]` summary still flags the deletion.
                for gs in [GitFileStatus::Modified, GitFileStatus::Added] {
                    if counts.contains_key(&gs) {
                        entry.git_status = gs;
                        break;
                    }
                }
            }
        }
    }

    entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));
    entries
}

/// Build staged tree with all directories expanded.
pub fn build_staged_tree(
    staged_files: &[(String, GitFileStatus, Option<(usize, usize)>)],
) -> Vec<Entry> {
    build_changed_tree(staged_files, 0, |_| true)
}

/// Index each directory once, sort siblings once, then flatten without splices.
pub(crate) fn build_changed_tree(
    files: &[(String, GitFileStatus, Option<(usize, usize)>)],
    depth: usize,
    expanded: impl Fn(&str) -> bool,
) -> Vec<Entry> {
    let mut children: HashMap<String, Vec<Entry>> = HashMap::new();
    let mut counts: HashMap<String, HashMap<GitFileStatus, usize>> = HashMap::new();
    for (path, status, stat) in files {
        let mut parent = String::new();
        let mut parts = path.split('/').peekable();
        let mut level = depth;
        while let Some(name) = parts.next() {
            let rel = if parent.is_empty() {
                name.to_owned()
            } else {
                format!("{parent}/{name}")
            };
            let is_dir = parts.peek().is_some();
            let first = if is_dir {
                let entry = counts.entry(rel.clone()).or_default();
                let first = entry.is_empty();
                *entry.entry(*status).or_default() += 1;
                first
            } else {
                true
            };
            if first {
                children.entry(parent).or_default().push(Entry {
                    name: name.to_owned(),
                    path: PathBuf::from(&rel),
                    rel_path: rel.clone(),
                    is_dir,
                    depth: level,
                    expanded: is_dir && expanded(&rel),
                    item_count: is_dir.then_some(1),
                    diff_stat: if is_dir {
                        None
                    } else {
                        stat.map(|(a, b)| (clamp_u32(a), clamp_u32(b)))
                    },
                    git_status: if is_dir {
                        GitFileStatus::Clean
                    } else {
                        *status
                    },
                    git_dir_summary: None,
                });
            }
            parent = rel;
            level += 1;
        }
    }
    for entries in children.values_mut() {
        for entry in entries.iter_mut().filter(|e| e.is_dir) {
            let counts = &counts[&entry.rel_path];
            let parts: Vec<_> = [
                GitFileStatus::Modified,
                GitFileStatus::Added,
                GitFileStatus::Deleted,
            ]
            .iter()
            .filter_map(|gs| counts.get(gs).map(|n| format!("{n}{}", gs.char())))
            .collect();
            if !parts.is_empty() {
                entry.git_dir_summary = Some(format!("[{}]", parts.join(" ")));
            }
            entry.git_status = [GitFileStatus::Modified, GitFileStatus::Added]
                .into_iter()
                .find(|gs| counts.contains_key(gs))
                .unwrap_or(GitFileStatus::Clean);
        }
        entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));
    }
    let mut pending = children.remove("").unwrap_or_default();
    pending.reverse();
    let mut result = Vec::with_capacity(files.len());
    while let Some(entry) = pending.pop() {
        if entry.expanded {
            pending.extend(
                children
                    .remove(&entry.rel_path)
                    .unwrap_or_default()
                    .into_iter()
                    .rev(),
            );
        }
        result.push(entry);
    }
    result
}
