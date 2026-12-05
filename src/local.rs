//! Facts about changes from the work clone: fetches the heads it lacks, then
//! reads each change's commits and diff, or takes them from the cache.

use std::collections::{HashMap, HashSet};

use anyhow::Result;

use crate::conflicts::{self, Conflicts};
use crate::model::Item;
use crate::repo::{Facts, WorkClone};
use crate::store::Store;

pub struct Gathered {
    /// One per change that has a head in the work clone sharing history
    /// with the revision, in the order given.
    pub facts: Vec<Facts>,
    /// Changes whose head could not be fetched, e.g. a deleted fork.
    pub unfetched: Vec<u64>,
    /// Why fetching stopped early, e.g. no network. Every head it didn't
    /// get is in `unfetched`.
    pub fetch_error: Option<String>,
    /// Changes whose recorded head is gone from the source: GitHub has a
    /// newer one, which their facts describe instead.
    pub moved: Vec<u64>,
    /// Changes whose head shares no history with the revision.
    pub unrelated: Vec<u64>,
    /// Conflicts among the changes with facts, at the heads they describe.
    pub conflicts: Conflicts,
}

impl Gathered {
    /// The facts for `number`.
    pub fn facts(&self, number: u64) -> Option<&Facts> {
        self.facts.iter().find(|f| f.number == number)
    }

    /// The facts for `number` if they describe the head the snapshot lists:
    /// none for a moved head. What is built from the snapshot's file list,
    /// reach and the scores, takes only these, so renames, test modules and
    /// a stack's own commits come from the same revision as the files.
    pub fn current(&self, number: u64) -> Option<&Facts> {
        self.facts(number).filter(|_| !self.moved.contains(&number))
    }

    /// Changes with a Rust file that doesn't parse, whose items there
    /// can't be compared.
    pub fn unparsed(&self) -> Vec<u64> {
        let unparsed = |facts: &&Facts| facts.files.iter().any(|file| file.unparsed);
        self.facts
            .iter()
            .filter(unparsed)
            .map(|f| f.number)
            .collect()
    }
}

/// The local ref a change's head is fetched to.
fn head_ref(number: u64) -> String {
    format!("refs/pull/{number}")
}

/// Gathers facts for `changes` compared with `rev`, a commit in the work
/// clone. Facts describe the head the snapshot recorded whenever the work
/// clone has that commit, so they agree with the snapshot's file lists.
/// Only changes whose recorded head is missing are fetched from `url`, so a
/// second run with an unchanged snapshot needs no network, unless a head
/// was pushed over or can't be fetched. Facts come from `store`'s cache
/// when it has them for the same head and `rev`; the rest are read from
/// git, in parallel, and cached. `progress` hears about a fetch before it
/// starts.
pub fn gather(
    work: &WorkClone,
    store: &mut Store,
    repo: &str,
    url: &str,
    rev: &str,
    changes: &[&Item],
    progress: impl Fn(usize),
) -> Result<Gathered> {
    fn recorded(item: &Item) -> &str {
        item.change.as_ref().map_or("", |c| c.head_sha.as_str())
    }
    let all: Vec<&str> = changes.iter().map(|item| recorded(item)).collect();
    let mut present = work.present(&all)?;
    let wanted: Vec<(String, String)> = changes
        .iter()
        .filter(|item| !present.contains(recorded(item)))
        .map(|item| {
            (
                format!("refs/pull/{}/head", item.number),
                head_ref(item.number),
            )
        })
        .collect();
    let mut failed = HashSet::new();
    let mut fetch_error = None;
    if !wanted.is_empty() {
        progress(wanted.len());
        let fetched = work.fetch(url, &wanted);
        failed.extend(fetched.failed);
        fetch_error = fetched.error;
        present = work.present(&all)?;
    }
    let heads = work.heads()?;

    let mut gathered = Gathered {
        facts: Vec::new(),
        unfetched: Vec::new(),
        fetch_error,
        moved: Vec::new(),
        unrelated: Vec::new(),
        conflicts: Conflicts::default(),
    };
    // (number, head) of each change whose facts are not cached.
    let mut misses = Vec::new();
    for item in changes {
        let head = if present.contains(recorded(item)) {
            recorded(item).to_string()
        } else if failed.contains(&format!("refs/pull/{}/head", item.number)) {
            // An older head left from an earlier run is not used.
            gathered.unfetched.push(item.number);
            continue;
        } else if let Some(head) = heads.get(&item.number) {
            gathered.moved.push(item.number);
            head.clone()
        } else {
            gathered.unfetched.push(item.number);
            continue;
        };
        match store.facts(repo, item.number, &head, rev)? {
            Some(facts) => gathered.facts.push(facts),
            None => misses.push((item.number, head)),
        }
    }
    let read = read_all(work, rev, &misses)?;
    let found: Vec<Facts> = read.iter().flatten().cloned().collect();
    store.save_facts(repo, rev, &found)?;
    for ((number, _), facts) in misses.iter().zip(read) {
        match facts {
            Some(facts) => gathered.facts.push(facts),
            None => gathered.unrelated.push(*number),
        }
    }
    // Back in the order given.
    let order: HashMap<u64, usize> = changes
        .iter()
        .enumerate()
        .map(|(i, item)| (item.number, i))
        .collect();
    gathered
        .facts
        .sort_by_key(|f| order.get(&f.number).copied());
    gathered.conflicts = conflicts::find(work, store, repo, rev, &gathered.facts)?;
    Ok(gathered)
}

/// Reads facts for each `(number, head)` from git, on a few threads. `None`
/// for a head sharing no history with `rev`.
fn read_all(work: &WorkClone, rev: &str, wanted: &[(u64, String)]) -> Result<Vec<Option<Facts>>> {
    parallel(wanted, |(number, head)| work.facts(*number, head, rev))
}

/// `f` of each of `items`, in order, on up to 8 threads.
pub(crate) fn parallel<T: Sync, R: Send>(
    items: &[T],
    f: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(8);
    let chunk = items.len().div_ceil(threads);
    let f = &f;
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(chunk)
            .map(|part| scope.spawn(move || part.iter().map(f).collect::<Result<Vec<_>>>()))
            .collect();
        let mut all = Vec::with_capacity(items.len());
        for worker in workers {
            let part = worker
                .join()
                .map_err(|_| anyhow::anyhow!("a worker panicked"))??;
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

    const ABSENT: &str = "0000000000000000000000000000000000000000";

    #[test]
    fn changes_with_a_file_that_does_not_parse_are_listed() {
        let facts = |number: u64, unparsed: bool| Facts {
            number,
            files: vec![crate::repo::FileFacts {
                path: "src/lib.rs".into(),
                unparsed,
                ..Default::default()
            }],
            ..Default::default()
        };
        let gathered = Gathered {
            facts: vec![facts(1, false), facts(2, true)],
            unfetched: Vec::new(),
            fetch_error: None,
            moved: Vec::new(),
            unrelated: Vec::new(),
            conflicts: Conflicts::default(),
        };
        assert_eq!(gathered.unparsed(), [2]);
    }

    struct Setup {
        _dir: tempfile::TempDir,
        /// Stands in for GitHub: pull request heads live only under
        /// refs/pull/.
        github: std::path::PathBuf,
        work: WorkClone,
        main: String,
        /// #1's head, on no branch.
        one: String,
    }

    fn setup() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let github = dir.path().join("github");
        std::fs::create_dir_all(&github).unwrap();
        git(&github, &["init", "-q", "-b", "main"]);
        write(&github, "a.rs", "fn a() {}\n");
        let main = commit(&github, "base");
        git(&github, &["checkout", "-q", "--detach"]);
        write(&github, "b.rs", "fn b() {}\n");
        let one = commit(&github, "one");
        git(&github, &["update-ref", "refs/pull/1/head", &one]);
        git(&github, &["checkout", "-q", "main"]);
        // The user's clone has main only.
        let local = dir.path().join("local");
        let out = std::process::Command::new("git")
            .args(["clone", "-q"])
            .arg(&github)
            .arg(&local)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(out.success());
        let work = WorkClone::open(&dir.path().join("work.git"), &local).unwrap();
        Setup {
            _dir: dir,
            github,
            work,
            main,
            one,
        }
    }

    /// Commits on top of #1's head and publishes it as #1's new head.
    fn push_to_one(setup: &Setup) -> String {
        git(&setup.github, &["checkout", "-q", "--detach", &setup.one]);
        write(&setup.github, "c.rs", "fn c() {}\n");
        let two = commit(&setup.github, "two");
        git(&setup.github, &["update-ref", "refs/pull/1/head", &two]);
        git(&setup.github, &["checkout", "-q", "main"]);
        two
    }

    fn run(setup: &Setup, store: &mut Store, items: &[Item], fetches: &Cell<usize>) -> Gathered {
        let url = setup.github.to_str().unwrap();
        let changes: Vec<&Item> = items.iter().collect();
        let count = |n: usize| fetches.set(fetches.get() + n);
        gather(&setup.work, store, "o/n", url, &setup.main, &changes, count).unwrap()
    }

    #[test]
    fn heads_are_fetched_once_and_facts_are_cached() {
        let s = setup();
        let mut store = Store::in_memory().unwrap();
        let fetches = Cell::new(0);
        // #2's head is not on the source, as when a fork is deleted.
        let first = run(&s, &mut store, &[pr(1, &s.one), pr(2, ABSENT)], &fetches);
        assert_eq!(fetches.get(), 2);
        assert_eq!(first.unfetched, [2]);
        assert!(first.moved.is_empty() && first.fetch_error.is_none());
        assert_eq!(first.facts.len(), 1);
        assert_eq!(first.facts[0].head, s.one);
        assert_eq!(first.facts[0].commits.len(), 1);

        // Nothing new: #1 is neither fetched nor read from git again. A
        // planted cache row shows the facts came from the store.
        let mut planted = first.facts[0].clone();
        planted.base = "planted".into();
        store
            .save_facts("o/n", &s.main, &[planted.clone()])
            .unwrap();
        let again = run(&s, &mut store, &[pr(1, &s.one)], &fetches);
        assert_eq!(fetches.get(), 2);
        assert_eq!(again.facts, [planted]);
    }

    #[test]
    fn the_recorded_head_is_used_while_the_work_clone_has_it() {
        let s = setup();
        let mut store = Store::in_memory().unwrap();
        let fetches = Cell::new(0);
        run(&s, &mut store, &[pr(1, &s.one)], &fetches);
        // GitHub moves on, but the snapshot still records `one`: no fetch,
        // and facts that agree with the snapshot.
        let two = push_to_one(&s);
        let same = run(&s, &mut store, &[pr(1, &s.one)], &fetches);
        assert_eq!(fetches.get(), 1);
        assert_eq!(same.facts[0].head, s.one);
        assert!(same.moved.is_empty());

        // A recorded head the source no longer has: the fetched one stands
        // in, and is reported.
        let moved = run(&s, &mut store, &[pr(1, ABSENT)], &fetches);
        assert_eq!(fetches.get(), 2);
        assert_eq!(moved.moved, [1]);
        assert_eq!(moved.facts[0].head, two);
        assert_eq!(moved.facts[0].commits.len(), 2);
        // Stacks and machines use the new head; reach and the scores keep
        // to the snapshot.
        assert!(moved.facts(1).is_some() && moved.current(1).is_none());
        assert!(same.current(1).is_some());
    }

    #[test]
    fn a_failed_fetch_never_falls_back_to_an_old_head() {
        let s = setup();
        let mut store = Store::in_memory().unwrap();
        let fetches = Cell::new(0);
        run(&s, &mut store, &[pr(1, &s.one)], &fetches);
        // The work clone keeps refs/pull/1 at `one`; GitHub loses #1.
        git(&s.github, &["update-ref", "-d", "refs/pull/1/head"]);
        let gone = run(&s, &mut store, &[pr(1, ABSENT)], &fetches);
        assert_eq!(gone.unfetched, [1]);
        assert!(gone.moved.is_empty() && gone.facts.is_empty());
    }

    #[test]
    fn no_network_is_one_error_not_a_failure() {
        let s = setup();
        let mut store = Store::in_memory().unwrap();
        run(&s, &mut store, &[pr(1, &s.one)], &Cell::new(0));
        let changes = [pr(1, &s.one), pr(2, ABSENT)];
        let changes: Vec<&Item> = changes.iter().collect();
        let absent = s.github.with_file_name("absent");
        let gathered = gather(
            &s.work,
            &mut store,
            "o/n",
            absent.to_str().unwrap(),
            &s.main,
            &changes,
            |_| {},
        )
        .unwrap();
        // `one` was fetched before, so only #2 needed the network.
        assert_eq!(gathered.facts.len(), 1);
        assert_eq!(gathered.unfetched, [2]);
        assert!(gathered.fetch_error.is_some());
    }

    #[test]
    fn a_head_with_unrelated_history_is_reported_not_fatal() {
        let s = setup();
        git(&s.github, &["checkout", "-q", "--orphan", "other"]);
        write(&s.github, "z.rs", "fn z() {}\n");
        let orphan = commit(&s.github, "orphan");
        git(&s.github, &["update-ref", "refs/pull/3/head", &orphan]);
        let mut store = Store::in_memory().unwrap();
        let fetches = Cell::new(0);
        let gathered = run(&s, &mut store, &[pr(3, &orphan), pr(1, &s.one)], &fetches);
        assert_eq!(gathered.unrelated, [3]);
        assert_eq!(gathered.facts.len(), 1);
        assert_eq!(gathered.facts[0].number, 1);
    }
}
