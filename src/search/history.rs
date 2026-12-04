use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use git2::{Commit, Oid, Repository};

use super::{History, MAX_RESULT_BYTES, SearchHit, SearchShared, Worker};
use crate::git::log::{chrono_now, relative_time};

const INDEX_BYTES: usize = 48 * 1024 * 1024;
const BATCH_SIZE: usize = 128;

struct Summary {
    oid: Oid,
    subject: Box<str>,
    author: Box<str>,
    time: i64,
}

/// One indexing worker per app. A new HEAD cancels the previous build.
/// Changing the query only cancels its reader, so the next query can use
/// the same cached titles and follow the same in-progress build.
#[derive(Default)]
pub(super) struct Loader {
    worker: Option<Sender<(History, Arc<Index>)>>,
    index: Option<Arc<Index>>,
}

impl Loader {
    pub(super) fn clear(&mut self) {
        if let Some(index) = self.index.take() {
            index.cancel.store(true, Ordering::Relaxed);
            index.ready.notify_all();
        }
    }

    pub(super) fn start(&mut self, history: &History) -> Arc<Index> {
        self.index
            .get_or_insert_with(|| {
                let worker = self.worker.get_or_insert_with(|| {
                    let (tx, rx) = mpsc::channel::<(History, Arc<Index>)>();
                    std::thread::spawn(move || {
                        for (history, index) in rx {
                            index.build(&history, INDEX_BYTES);
                        }
                    });
                    tx
                });
                let index = Arc::new(Index::default());
                if worker.send((history.clone(), index.clone())).is_err() {
                    index.finish(Some(Cursor {
                        head: history.head,
                        skip: 0,
                    }));
                }
                index
            })
            .clone()
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.clear();
    }
}

#[derive(Default)]
pub(super) struct Index {
    progress: Mutex<Progress>,
    ready: Condvar,
    cancel: AtomicBool,
}

#[derive(Default)]
struct Progress {
    batches: Vec<Arc<[Summary]>>,
    // At the byte limit or after a read error, resume at the first uncached commit.
    continuation: Option<Cursor>,
    finished: bool,
}

enum Batch {
    Cached(Arc<[Summary]>),
    Continue(Cursor),
    Done,
}

impl Index {
    fn publish(&self, batch: &mut Vec<Summary>) {
        if !batch.is_empty() {
            self.progress
                .lock()
                .unwrap()
                .batches
                .push(std::mem::take(batch).into());
            self.ready.notify_all();
        }
    }

    fn finish(&self, continuation: Option<Cursor>) {
        let mut progress = self.progress.lock().unwrap();
        progress.continuation = continuation;
        progress.finished = true;
        self.ready.notify_all();
    }

    fn build(&self, history: &History, mut remaining: usize) {
        let start = Cursor {
            head: history.head,
            skip: 0,
        };
        if self.cancel.load(Ordering::Relaxed) {
            self.finish(None);
            return;
        }
        let Ok(repo) = Repository::open(&history.root) else {
            self.finish(Some(start));
            return;
        };
        let mut batch = Vec::new();
        let mut publish_at = 1;
        let continuation = walk(
            &repo,
            start,
            || self.cancel.load(Ordering::Relaxed),
            |commit| {
                let Some(subject) = subject(commit) else {
                    return true;
                };
                let author = commit.author();
                let author = author.name().unwrap_or("").trim();
                let bytes = size_of::<Summary>() + subject.len() + author.len() + 1;
                let Some(left) = remaining.checked_sub(bytes) else {
                    return false;
                };
                remaining = left;
                batch.push(Summary {
                    oid: commit.id(),
                    subject: subject.into(),
                    author: author.into(),
                    time: commit.time().seconds(),
                });
                if batch.len() == publish_at {
                    self.publish(&mut batch);
                    publish_at = BATCH_SIZE;
                }
                true
            },
        );
        self.publish(&mut batch);
        self.finish(continuation);
    }

    fn batch(&self, n: usize, search: &SearchShared<'_>) -> Batch {
        let mut progress = self.progress.lock().unwrap();
        while !search.should_stop() && !self.cancel.load(Ordering::Relaxed) {
            if let Some(batch) = progress.batches.get(n) {
                return Batch::Cached(batch.clone());
            }
            if progress.finished {
                return progress.continuation.map_or(Batch::Done, Batch::Continue);
            }
            // The producer wakes readers on each batch. The timeout also lets
            // a cancelled query leave while its replacement keeps indexing.
            progress = self
                .ready
                .wait_timeout(progress, Duration::from_millis(8))
                .unwrap()
                .0;
        }
        Batch::Done
    }
}

pub(super) fn scan(history: &History, index: &Index, search: &SearchShared<'_>) {
    let matcher = Worker::new(search);
    let now = chrono_now();
    let emit = |oid, subject: &str, author: &str, time, start| {
        if subject.len() + author.len() > MAX_RESULT_BYTES {
            search.mark_truncated();
            return true;
        }
        search.emit(SearchHit::Commit {
            oid,
            subject: subject.to_owned(),
            author: author.to_owned(),
            relative: relative_time(now, time),
            match_range: (start, start + matcher.needle_len()),
        })
    };
    for n in 0.. {
        match index.batch(n, search) {
            Batch::Cached(batch) => {
                for entry in batch.iter() {
                    if let Some(start) = matcher.next_match(entry.subject.as_bytes(), 0)
                        && !emit(entry.oid, &entry.subject, &entry.author, entry.time, start)
                    {
                        return;
                    }
                }
            }
            Batch::Continue(at) => {
                if let Ok(repo) = Repository::open(&history.root) {
                    walk(
                        &repo,
                        at,
                        || search.should_stop(),
                        |commit| {
                            let Some(subject) = subject(commit) else {
                                return true;
                            };
                            let Some(start) = matcher.next_match(subject.as_bytes(), 0) else {
                                return true;
                            };
                            let author = commit.author();
                            emit(
                                commit.id(),
                                subject,
                                author.name().unwrap_or("").trim(),
                                commit.time().seconds(),
                                start,
                            )
                        },
                    );
                }
                return;
            }
            Batch::Done => return,
        }
    }
}

fn subject<'a>(commit: &'a Commit<'_>) -> Option<&'a str> {
    commit
        .summary()
        .ok()
        .flatten()
        .filter(|title| !title.is_empty())
}

#[derive(Clone, Copy)]
struct Cursor {
    head: Oid,
    skip: usize,
}

fn walk(
    repo: &Repository,
    mut at: Cursor,
    stop: impl Fn() -> bool,
    mut visit: impl FnMut(&Commit<'_>) -> bool,
) -> Option<Cursor> {
    // A linear prefix needs one object lookup per commit and no graph walk.
    while at.skip == 0 && !stop() {
        let Ok(commit) = repo.find_commit(at.head) else {
            return Some(at);
        };
        if commit.parent_count() > 1 {
            break;
        }
        if !visit(&commit) {
            return Some(at);
        }
        at.head = commit.parent_id(0).ok()?;
    }
    if stop() {
        return None;
    }

    // Default revwalk ordering expands parents as it goes. Sorting would read
    // the whole reachable graph before yielding even the first merge result.
    let Ok(mut walk) = repo.revwalk() else {
        return Some(at);
    };
    if walk.push(at.head).is_err() {
        return Some(at);
    }
    for (skip, oid) in walk.enumerate() {
        if stop() {
            break;
        }
        let Ok(oid) = oid else {
            return Some(Cursor {
                head: at.head,
                skip: skip.max(at.skip),
            });
        };
        if skip >= at.skip {
            let here = Cursor {
                head: at.head,
                skip,
            };
            let Ok(commit) = repo.find_commit(oid) else {
                return Some(here);
            };
            if !visit(&commit) {
                return Some(here);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDir;

    #[test]
    fn bounded_index_resumes_without_duplicates_on_linear_and_merged_history() {
        let dir = TestDir::with_initial_commit();
        let repo = Repository::open(&dir).unwrap();
        let base = repo.head().unwrap().peel_to_commit().unwrap();
        let sig = repo.signature().unwrap();
        let tree = base.tree().unwrap();
        let commit = |message, parents: &[&Commit<'_>]| {
            let oid = repo
                .commit(None, &sig, &sig, message, &tree, parents)
                .unwrap();
            repo.find_commit(oid).unwrap()
        };
        let left = commit("left", &[&base]);
        let right = commit("rght", &[&base]);
        let merge = commit("merg", &[&left, &right]);
        let older = commit("oldr", &[&merge]);
        let tip = commit("head", &[&older]);
        repo.set_head_detached(tip.id()).unwrap();
        let history = History::read(&repo).unwrap();

        let mut expected = Vec::new();
        walk(
            &repo,
            Cursor {
                head: tip.id(),
                skip: 0,
            },
            || false,
            |commit| {
                expected.push(commit.id());
                true
            },
        );
        assert_eq!(&expected[..3], &[tip.id(), older.id(), merge.id()]);
        assert_eq!(expected.len(), 6);
        assert!(expected.contains(&left.id()) && expected.contains(&right.id()));

        let row_bytes = size_of::<Summary>() + 4 + sig.name().unwrap().len() + 1;
        for cached in [1, 3] {
            let index = Index::default();
            index.build(&history, cached * row_bytes);
            let progress = index.progress.into_inner().unwrap();
            let mut ids: Vec<_> = progress
                .batches
                .iter()
                .flat_map(|batch| batch.iter())
                .map(|row| row.oid)
                .collect();
            assert_eq!(ids.len(), cached);
            let at = progress.continuation.expect("index limit reached");
            walk(
                &repo,
                at,
                || false,
                |commit| {
                    ids.push(commit.id());
                    true
                },
            );
            assert_eq!(ids, expected);
        }
    }
}
