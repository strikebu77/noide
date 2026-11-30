use std::sync::Arc;

use super::diff::{DiffLoadResult, FullDiffInput, TextDiffInput};

const MAX_DIFFS: usize = 16;
const MAX_BYTES: usize = 64 * 1024 * 1024;

/// A missing path selects the combined commit diff.
pub(crate) type CommitDiffKey = (git2::Oid, Option<String>);

enum Key {
    Commit(CommitDiffKey),
    File(Arc<TextDiffInput>),
}

impl Key {
    fn replaces(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Commit(a), Self::Commit(b)) => a == b,
            (Self::File(a), Self::File(b)) => a.same_file_and_side(b),
            _ => false,
        }
    }

    fn retained_bytes(&self) -> usize {
        match self {
            Self::Commit((_, path)) => path.as_ref().map_or(0, String::capacity),
            Self::File(input) => input.retained_bytes() + std::mem::size_of::<[usize; 2]>(),
        }
    }
}

struct Entry {
    key: Key,
    result: DiffLoadResult,
    bytes: usize,
}

/// One memory budget for diffs across both browsers. Only the active preview
/// owns parser state, syntax colors, and interactive state.
#[derive(Default)]
pub(crate) struct DiffCache {
    entries: Vec<Entry>,
    bytes: usize,
}

impl DiffCache {
    pub(crate) fn load_file(
        &mut self,
        repo: &git2::Repository,
        input: FullDiffInput,
    ) -> Option<(DiffLoadResult, Option<Arc<TextDiffInput>>)> {
        if let FullDiffInput::Text(next) = &input
            && let Some(Entry {
                key: Key::File(saved),
                result,
                ..
            }) = self.find(|key| matches!(key, Key::File(saved) if saved.as_ref() == next))
        {
            return Some((result.clone(), Some(Arc::clone(saved))));
        }
        let (result, source) = input.build(repo)?;
        let source = source.map(Arc::new);
        if let Some(source) = &source {
            self.insert(
                Key::File(Arc::clone(source)),
                &result,
                MAX_DIFFS,
                MAX_BYTES,
            );
        }
        Some((result, source))
    }

    pub(crate) fn get_commit(&mut self, key: &CommitDiffKey) -> Option<DiffLoadResult> {
        self.find(|k| matches!(k, Key::Commit(saved) if saved == key))
            .map(|entry| entry.result.clone())
    }

    pub(crate) fn store_commit(&mut self, key: CommitDiffKey, result: &DiffLoadResult) {
        self.insert(Key::Commit(key), result, MAX_DIFFS, MAX_BYTES);
    }

    fn find(&mut self, matches: impl Fn(&Key) -> bool) -> Option<&Entry> {
        let i = self.entries.iter().position(|entry| matches(&entry.key))?;
        if i != 0 {
            self.entries[..=i].rotate_right(1);
        }
        self.entries.first()
    }

    fn insert(&mut self, key: Key, result: &DiffLoadResult, max_entries: usize, max_bytes: usize) {
        // Images have their own decode cache and can depend on pane geometry.
        if !result.images.is_empty() {
            return;
        }
        if let Some(i) = self
            .entries
            .iter()
            .position(|entry| key.replaces(&entry.key))
        {
            self.bytes -= self.entries.remove(i).bytes;
        }
        let bytes = result.retained_bytes() + key.retained_bytes() + std::mem::size_of::<Entry>();
        if bytes > max_bytes || max_entries == 0 {
            return;
        }
        while self.entries.len() >= max_entries || self.bytes > max_bytes - bytes {
            self.bytes -= self.entries.pop().unwrap().bytes;
        }
        self.entries.insert(
            0,
            Entry {
                key,
                result: result.clone(),
                bytes,
            },
        );
        self.bytes += bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::diff::{DiffImage, HunkPatch, InlineSpan, placeholder_diff_result};

    fn commit(byte: u8) -> CommitDiffKey {
        (git2::Oid::from_bytes(&[byte; 20]).unwrap(), None)
    }

    #[test]
    fn diff_cache_byte_cap_evicts_least_recently_used() {
        let mut cache = DiffCache::default();
        let result = placeholder_diff_result("file");
        let bytes = result.retained_bytes() + std::mem::size_of::<Entry>();
        cache.insert(Key::Commit(commit(1)), &result, MAX_DIFFS, bytes * 2);
        cache.insert(Key::Commit(commit(2)), &result, MAX_DIFFS, bytes * 2);
        let first = cache.get_commit(&commit(1)).unwrap();
        assert!(Arc::ptr_eq(&first.view, &result.view));
        cache.insert(Key::Commit(commit(3)), &result, MAX_DIFFS, bytes * 2);

        assert_eq!(cache.bytes, bytes * 2);
        assert_eq!(cache.entries.len(), 2);
        assert!(cache.get_commit(&commit(1)).is_some());
        assert!(cache.get_commit(&commit(2)).is_none());
        assert!(cache.get_commit(&commit(3)).is_some());
    }

    #[test]
    fn cache_counts_rows_spans_capacity_patches_and_images() {
        let mut result = placeholder_diff_result("x");
        result.view = vec![result.view[0].clone(); 100_000].into();
        let allocation = std::mem::size_of_val(&*result.view)
            + result
                .view
                .iter()
                .map(|l| l.spans.capacity() * size_of::<InlineSpan>())
                .sum::<usize>();
        assert!(result.retained_bytes() >= allocation);
        let mut cache = DiffCache::default();
        cache.insert(Key::Commit(commit(1)), &result, MAX_DIFFS, allocation - 1);
        assert!(cache.entries.is_empty());
        let before = result.retained_bytes();
        result.hunks = Arc::new([HunkPatch {
            patch: Vec::with_capacity(4096),
            reverse_patch: Vec::new(),
        }]);
        assert!(result.retained_bytes() >= before + 4096);
        let before = result.retained_bytes();
        result.images.push(DiffImage {
            view_start: 0,
            rows: 1,
            label_row: 0,
            old_side: false,
            bytes: vec![0u8; 8192].into(),
        });
        assert!(result.retained_bytes() >= before + 8192);
        cache.store_commit(commit(2), &result);
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn diff_cache_count_cap_still_holds() {
        let mut cache = DiffCache::default();
        let result = placeholder_diff_result("file");
        for byte in 0..=MAX_DIFFS as u8 {
            cache.store_commit(commit(byte), &result);
        }
        assert_eq!(cache.entries.len(), MAX_DIFFS);
        assert!(cache.get_commit(&commit(0)).is_none());
    }
}
