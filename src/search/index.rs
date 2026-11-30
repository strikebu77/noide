use std::sync::OnceLock;

// Charge the paths and reserve space for every entry's content filter. If
// the directory listing exceeds the budget, the live walker finishes the search.
const MAX_INDEX_BYTES: usize = 32 * 1024 * 1024;
const FILTER_BITS: usize = 2048;

/// A set of hashed, ASCII-folded three-byte substrings. An absent bit rules
/// out a file in either case mode. A collision only costs an extra file read.
#[derive(Default)]
pub(super) struct Trigrams([u64; FILTER_BITS / 64]);

fn trigram_bits(bytes: &[u8]) -> impl Iterator<Item = usize> + '_ {
    bytes.windows(3).map(|s| {
        let key = u32::from_be_bytes([
            0,
            s[0].to_ascii_lowercase(),
            s[1].to_ascii_lowercase(),
            s[2].to_ascii_lowercase(),
        ]);
        (key.wrapping_mul(0x9e37_79b1) >> (32 - FILTER_BITS.ilog2())) as usize
    })
}

impl Trigrams {
    pub(super) fn from_bytes(bytes: &[u8]) -> Self {
        let mut filter = Self::default();
        for bit in trigram_bits(bytes) {
            filter.0[bit / 64] |= 1 << (bit % 64);
        }
        filter
    }

    pub(super) fn query(needle: &[u8]) -> Vec<usize> {
        // Any subset is a valid rejection test. Bound the per-file cost for
        // long pasted queries. One- and two-byte queries pass every text file.
        trigram_bits(needle).take(32).collect()
    }

    fn may_contain(&self, bits: &[usize]) -> bool {
        bits.iter()
            .all(|&bit| self.0[bit / 64] & (1 << (bit % 64)) != 0)
    }
}

pub(super) enum Kind {
    Folder,
    File,
    Special,
}

pub(super) type FileFilter = OnceLock<Option<Box<Trigrams>>>;

pub(super) struct Entry {
    pub(super) path: Box<str>,
    pub(super) kind: Kind,
    // Uninitialized files still need a scan. None is a known ineligible
    // file (oversize, binary or invalid UTF-8). Read failures are retried.
    pub(super) filter: FileFilter,
}

impl Entry {
    pub(super) fn new(path: String, kind: Kind) -> Self {
        Self {
            path: path.into_boxed_str(),
            kind,
            filter: OnceLock::new(),
        }
    }

    pub(super) fn is_candidate(&self, bits: &[usize]) -> bool {
        matches!(self.kind, Kind::File)
            && match self.filter.get() {
                None => true,
                Some(filter) => filter.as_ref().is_some_and(|f| f.may_contain(bits)),
            }
    }
}

#[derive(Default)]
pub(super) struct Index {
    pub(super) entries: Vec<Entry>,
    bytes: usize,
}

impl Index {
    pub(super) fn append(&mut self, batch: &mut Vec<Entry>) -> bool {
        for entry in batch.iter() {
            // Charge for Vec capacity growth, the owned path and one filter.
            self.bytes += 2 * size_of::<Entry>() + entry.path.len() + size_of::<Trigrams>();
        }
        if self.bytes > MAX_INDEX_BYTES {
            return false;
        }
        self.entries.append(batch);
        true
    }
}
