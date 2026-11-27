//! Facts about changes from the work clone: fetches the heads it lacks, then
//! reads each change's commits and diff, or takes them from the cache.

use anyhow::Result;

use crate::model::Item;
use crate::repo::{Facts, WorkClone};
use crate::store::Store;

pub struct Gathered {
    /// One per change whose head is in the work clone, in the order given.
    pub facts: Vec<Facts>,
    /// Changes whose head could not be fetched, e.g. a deleted fork.
    pub unfetched: Vec<u64>,
    /// Changes whose head is not the one the snapshot recorded: pushed to
    /// since. Their facts describe the newer head.
    pub moved: Vec<u64>,
}

/// The local ref a change's head is fetched to.
fn head_ref(number: u64) -> String {
    format!("refs/pull/{number}")
}

/// Gathers facts for `changes` compared with `rev`, a commit in the work
/// clone. Heads are fetched from `url` only when the work clone doesn't
/// already have the one the snapshot recorded, so a second run with an
/// unchanged snapshot needs no network. Facts come from `store`'s cache when
/// it has them for the same head and `rev`; the rest are read from git, in
/// parallel, and cached. `progress` hears about a fetch before it starts.
pub fn gather(
    work: &WorkClone,
    store: &mut Store,
    repo: &str,
    url: &str,
    rev: &str,
    changes: &[&Item],
    progress: impl Fn(usize),
) -> Result<Gathered> {
    fn recorded(item: &Item) -> Option<&str> {
        item.change.as_ref().map(|c| c.head_sha.as_str())
    }
    let heads = work.heads()?;
    let mut wanted = Vec::new();
    for item in changes {
        if heads.get(&item.number).map(String::as_str) != recorded(item) {
            wanted.push((
                format!("refs/pull/{}/head", item.number),
                head_ref(item.number),
            ));
        }
    }
    let heads = if wanted.is_empty() {
        heads
    } else {
        progress(wanted.len());
        work.fetch(url, &wanted)?;
        work.heads()?
    };
    let mut gathered = Gathered {
        facts: Vec::new(),
        unfetched: Vec::new(),
        moved: Vec::new(),
    };
    // (position in `facts`, number, head) of each cache miss.
    let mut misses = Vec::new();
    for item in changes {
        let Some(head) = heads.get(&item.number).cloned() else {
            gathered.unfetched.push(item.number);
            continue;
        };
        if Some(head.as_str()) != recorded(item) {
            gathered.moved.push(item.number);
        }
        match store.facts(repo, item.number, &head, rev)? {
            Some(facts) => gathered.facts.push(facts),
            None => {
                misses.push((gathered.facts.len(), item.number, head));
                gathered.facts.push(Facts::default());
            }
        }
    }
    let read = read_all(work, rev, &misses)?;
    store.save_facts(repo, rev, &read)?;
    for ((at, _, _), facts) in misses.iter().zip(read) {
        gathered.facts[*at] = facts;
    }
    Ok(gathered)
}

/// Reads facts for each `(_, number, head)` from git, on a few threads.
fn read_all(work: &WorkClone, rev: &str, wanted: &[(usize, u64, String)]) -> Result<Vec<Facts>> {
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(8);
    let chunk = wanted.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let workers: Vec<_> = wanted
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    part.iter()
                        .map(|(_, number, head)| work.facts(*number, head, rev))
                        .collect::<Result<Vec<_>>>()
                })
            })
            .collect();
        let mut all = Vec::with_capacity(wanted.len());
        for worker in workers {
            let part = worker
                .join()
                .map_err(|_| anyhow::anyhow!("a facts reader panicked"))??;
            all.extend(part);
        }
        Ok(all)
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::Path;

    use super::*;
    use crate::fixtures::Fixture;
    use crate::repo::testing::{commit, git, write};

    /// A pull request whose recorded head is `head`.
    fn pr(number: u64, head: &str) -> Item {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let fixture = Fixture::load(&root.join("tests/fixtures/huggingface-candle.json")).unwrap();
        let mut item = fixture.item(3664).unwrap().clone();
        item.number = number;
        item.change.as_mut().unwrap().head_sha = head.to_string();
        item
    }

    #[test]
    fn heads_are_fetched_once_and_facts_are_cached() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        git(&source, &["init", "-q", "-b", "main"]);
        write(&source, "a.rs", "fn a() {}\n");
        let main = commit(&source, "base");
        write(&source, "b.rs", "fn b() {}\n");
        let one = commit(&source, "one");
        git(&source, &["update-ref", "refs/pull/1/head", &one]);
        let url = source.to_str().unwrap();
        let work = WorkClone::open(&dir.path().join("work.git"), &source).unwrap();
        let mut store = Store::in_memory().unwrap();

        let fetches = Cell::new(0);
        let count = |n: usize| fetches.set(fetches.get() + n);
        // #2's head is not on the source, as when a fork is deleted.
        let items = [pr(1, &one), pr(2, &one)];
        let changes: Vec<&Item> = items.iter().collect();
        let first = gather(&work, &mut store, "o/n", url, &main, &changes, count).unwrap();
        assert_eq!(fetches.get(), 2);
        assert_eq!(first.unfetched, [2]);
        assert!(first.moved.is_empty());
        assert_eq!(first.facts.len(), 1);
        assert_eq!(first.facts[0].head, one);
        assert_eq!(first.facts[0].commits.len(), 1);

        // Nothing new: #1 is neither fetched nor read from git again. A
        // planted cache row shows the facts came from the store.
        let mut planted = first.facts[0].clone();
        planted.base = "planted".into();
        store.save_facts("o/n", &main, &[planted.clone()]).unwrap();
        let only_one = [&items[0]];
        let again = gather(&work, &mut store, "o/n", url, &main, &only_one, count).unwrap();
        assert_eq!(fetches.get(), 2);
        assert_eq!(again.facts, [planted]);

        // The source moved on after the snapshot recorded `one`.
        write(&source, "c.rs", "fn c() {}\n");
        let two = commit(&source, "two");
        git(&source, &["update-ref", "refs/pull/1/head", &two]);
        let stale = [pr(1, "0000000000000000000000000000000000000000")];
        let stale: Vec<&Item> = stale.iter().collect();
        let moved = gather(&work, &mut store, "o/n", url, &main, &stale, count).unwrap();
        assert_eq!(fetches.get(), 3);
        assert_eq!(moved.moved, [1]);
        assert_eq!(moved.facts[0].head, two);
        assert_eq!(moved.facts[0].commits.len(), 2);
    }
}
