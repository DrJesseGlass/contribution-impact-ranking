//! Facts about changes from the work clone: fetches the heads it lacks, then
//! reads each change's commits and diff, or takes them from the cache.
//!
//! A change is compared with the branch it lands on: the one it targets, or
//! for one that targets another open change's branch, the branch that one
//! lands on. Most land on the revision's branch, and are compared with the
//! revision; one that lands on another, such as a release line, is compared
//! with that branch's tip, fetched each run, and with the changes that land
//! there too. A closed change merges into nothing, and is compared with the
//! revision.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;

use crate::conflicts::{self, Conflicts};
use crate::model::{Change, Item, ItemState};
use crate::proposed;
use crate::repo::{Facts, Moved, WorkClone};
use crate::store::Store;

#[derive(Default)]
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
    /// Changes whose head shares no history with the branch they land on.
    pub unrelated: Vec<u64>,
    /// Each change that lands on a branch other than the revision's, with
    /// the branch (see [`landing`]).
    pub landing: BTreeMap<u64, String>,
    /// Each such branch, with the commit its changes are compared with: its
    /// tip, or none when it couldn't be fetched, and then they have no
    /// facts.
    pub branches: BTreeMap<String, Option<String>>,
    /// The revision's branch, when open changes target others but none
    /// lands on it: most likely not the repository's default branch.
    pub stray_default: Option<String>,
    /// Conflicts among the open changes with facts, at the heads they
    /// describe: a closed change, reported or not, conflicts with none. A
    /// change that lands on another branch is merged onto it, and with
    /// the changes that land there too.
    pub conflicts: Conflicts,
    /// Why conflicts couldn't be found, e.g. a git too old: then there are
    /// none among the changes compared with the revision.
    pub conflicts_error: Option<String>,
    /// Each other branch whose changes' conflicts couldn't be found, with
    /// why: they have none.
    pub branch_conflicts_errors: BTreeMap<String, String>,
    /// What this run read from git or merged, rather than took from the
    /// cache.
    pub work: Work,
}

/// What a run read from git or merged, rather than took from the cache.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Work {
    /// Changes whose facts were read.
    pub read: usize,
    /// Changes whose facts, read when the branch they land on was at an
    /// earlier commit, still held (see [`carry`]).
    pub carried: usize,
    /// Merges made, of changes and of pairs.
    pub merged: conflicts::Merged,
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

    /// The branch `number` lands on, when it isn't the revision's.
    pub fn branch(&self, number: u64) -> Option<&str> {
        self.landing.get(&number).map(String::as_str)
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
pub fn head_ref(number: u64) -> String {
    format!("refs/pull/{number}")
}

/// The local ref a branch other than the revision's is fetched to: one
/// name under `refs/branches/`, each `/` written `%2F` (and `%` `%25`), as
/// git can't keep `release` beside `release/v1`, and a branch's copy
/// outlives the branch.
pub fn branch_ref(branch: &str) -> String {
    let name = branch.replace('%', "%25").replace('/', "%2F");
    format!("refs/branches/{name}")
}

/// Both errors, or the one there is.
fn either(first: Option<String>, then: Option<String>) -> Option<String> {
    match (first, then) {
        (Some(first), Some(then)) if first != then => Some(format!("{first}; then {then}")),
        (first, then) => first.or(then),
    }
}

/// The branch each open change of `changes` lands on, when it isn't
/// `default`, the revision's: the one it targets, or for one that targets the branch of
/// another open change in `repo`, a stack, the branch that one lands on;
/// of two open changes from one branch, the first. A change that targets
/// `default` lands on it, even when an open change merges `default` into
/// another branch. One that targets a branch an open change merges
/// elsewhere, such as a release line merged back into `default`, lands
/// where that change does, as a stack does: nothing in the snapshot tells
/// a branch that stays from one made for a pull request. A branch checked
/// as a pull request is compared with the revision, and so is one stacked
/// on it.
pub fn landing(changes: &[&Item], repo: &str, default: &str) -> BTreeMap<u64, String> {
    let of: HashMap<u64, &Change> = changes
        .iter()
        .filter_map(|item| Some((item.number, item.change.as_ref()?)))
        .collect();
    // Each open change's head branch in `repo`; of two with one, the first.
    let mut heads: HashMap<&str, u64> = HashMap::new();
    for item in changes {
        if let Some(change) = &item.change
            && item.state == ItemState::Open
            && change.head_repo.as_deref() == Some(repo)
        {
            let first = heads.entry(change.head_ref.as_str()).or_insert(item.number);
            *first = (*first).min(item.number);
        }
    }
    let mut landing = BTreeMap::new();
    for item in changes {
        let Some(first) = item.change.as_ref() else {
            continue;
        };
        // A branch checked as a pull request is compared with the revision,
        // as is a closed change.
        if item.state != ItemState::Open || item.number == proposed::NUMBER {
            continue;
        }
        let mut change = first;
        let mut seen = HashSet::from([item.number]);
        while change.base_ref != default {
            match heads.get(change.base_ref.as_str()) {
                // Its `base_ref` is the revision as given.
                Some(&proposed::NUMBER) => break,
                Some(&base) if seen.insert(base) => change = of[&base],
                // Back at a change already passed: changes based on each
                // other's branches land each on the one it targets, not
                // where the loop closes, which may be its own.
                Some(_) => {
                    landing.insert(item.number, first.base_ref.clone());
                    break;
                }
                None => {
                    landing.insert(item.number, change.base_ref.clone());
                    break;
                }
            }
        }
    }
    landing
}

/// Whether every open change lands on another branch than the revision's.
fn stray(changes: &[&Item], landing: &BTreeMap<u64, String>) -> bool {
    let mut open = changes
        .iter()
        .filter(|item| item.state == ItemState::Open && item.number != proposed::NUMBER)
        .filter(|item| item.change.is_some())
        .peekable();
    open.peek().is_some() && open.all(|item| landing.contains_key(&item.number))
}

/// Whether git may be given `branch` as part of a refspec: a name GitHub
/// would give, not one that reads as an option or another ref.
fn fetchable(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with(['-', '/'])
        && !branch.ends_with(['/', '.'])
        && !branch.contains("..")
        && !branch.contains("@{")
        && !branch
            .chars()
            .any(|c| c.is_control() || " ~^:?*[\\".contains(c))
}

/// Each branch's tip, or none.
type Tips = BTreeMap<String, Option<String>>;

/// The tip of each branch in `landing`, fetched from `url` each run: a
/// branch moves on without its changes, and the snapshot records nothing
/// of it, so an older copy would compare them with an older tip. A branch
/// that can't be fetched has none.
fn tips(
    work: &WorkClone,
    url: &str,
    landing: &BTreeMap<u64, String>,
) -> Result<(Tips, Option<String>)> {
    let branches: BTreeSet<&str> = landing.values().map(String::as_str).collect();
    let wanted: Vec<(String, String)> = branches
        .iter()
        .filter(|branch| fetchable(branch))
        .map(|branch| (format!("refs/heads/{branch}"), branch_ref(branch)))
        .collect();
    let fetched = work.fetch(url, &wanted);
    let mut tips = Tips::new();
    for branch in branches {
        let failed = fetched.failed.contains(&format!("refs/heads/{branch}"));
        let tip = match fetchable(branch) && !failed {
            true => work.commit_of(&branch_ref(branch))?,
            false => None,
        };
        tips.insert(branch.to_string(), tip);
    }
    Ok((tips, fetched.error))
}

/// Gathers facts for `changes`, each compared with the branch it lands on
/// (see [`landing`]): with `rev`, a commit in the work clone, for those
/// that land on `default`, the branch it is, and with the tip of another
/// branch for the rest. Facts describe the head the snapshot recorded
/// whenever the work clone has that commit, so they agree with the
/// snapshot's file lists. Only changes whose recorded head is missing are
/// fetched from `url`, so a second run with an unchanged snapshot needs no
/// network for them, unless a head was pushed over or can't be fetched;
/// the tips of other branches open changes land on are fetched each run
/// (see [`tips`]). Facts come from `store`'s cache when it has them for
/// the same head, compared with the same commit, or with an earlier one
/// of the same branch where they still hold (see [`carry`]); the rest are
/// read from git, in parallel, and cached. `progress` hears about a fetch
/// before it starts.
#[allow(clippy::too_many_arguments)]
pub fn gather(
    work: &WorkClone,
    store: &mut Store,
    repo: &str,
    url: &str,
    rev: &str,
    default: &str,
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
    let landing = landing(changes, repo, default);
    let (branches, branch_error) = tips(work, url, &landing)?;
    // The commit each change is compared with, or none.
    let base = |number: u64| match landing.get(&number) {
        Some(branch) => branches[branch].as_deref(),
        None => Some(rev),
    };

    let mut gathered = Gathered {
        fetch_error: either(fetch_error, branch_error),
        stray_default: stray(changes, &landing).then(|| default.to_string()),
        landing: landing.clone(),
        branches: branches.clone(),
        ..Default::default()
    };
    // (number, head, commit compared with) of each change whose facts are
    // not cached.
    let mut misses = Vec::new();
    // Facts compared with another commit, with it and this run's.
    let mut earlier = Vec::new();
    for item in changes {
        // Its branch couldn't be fetched: the warnings say so.
        let Some(base) = base(item.number) else {
            continue;
        };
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
        match store.facts(repo, item.number, &head)? {
            Some((at, facts)) if at == base => gathered.facts.push(facts),
            Some((at, facts)) => earlier.push((at, base.to_string(), facts)),
            None => misses.push((item.number, head, base.to_string())),
        }
    }
    let (carried, again) = carry(work, earlier)?;
    gathered.work.carried = carried.len();
    let mut now: BTreeMap<&str, Vec<Facts>> = BTreeMap::new();
    for (base, facts) in &carried {
        now.entry(base).or_default().push(facts.clone());
    }
    for (base, facts) in now {
        store.save_facts(repo, base, &facts)?;
    }
    gathered
        .facts
        .extend(carried.into_iter().map(|(_, facts)| facts));
    misses.extend(again);
    gathered.work.read = misses.len();
    let read = read_all(work, &misses)?;
    // A branch checked as the pull request it would be isn't one: its
    // facts aren't kept.
    let mut found: BTreeMap<&str, Vec<Facts>> = BTreeMap::new();
    for ((number, _, base), facts) in misses.iter().zip(&read) {
        if let Some(facts) = facts
            && *number != proposed::NUMBER
        {
            found.entry(base).or_default().push(facts.clone());
        }
    }
    for (base, facts) in found {
        store.save_facts(repo, base, &facts)?;
    }
    for ((number, _, _), facts) in misses.iter().zip(read) {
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
    let open: HashSet<u64> = changes
        .iter()
        .filter(|item| item.state == ItemState::Open)
        .map(|item| item.number)
        .collect();
    // The open changes with facts, by the branch they land on: none for
    // the revision's.
    let mut compared: BTreeMap<Option<&str>, Vec<&Facts>> = BTreeMap::new();
    for f in gathered.facts.iter().filter(|f| open.contains(&f.number)) {
        let branch = gathered.landing.get(&f.number).map(String::as_str);
        compared.entry(branch).or_default().push(f);
    }
    // Changes that land on different branches never merge into one, so
    // each is merged only with those that land on its own.
    // A branch's conflicts that can't be found cost only that branch's:
    // without them the report still says the rest.
    for (branch, facts) in &compared {
        let onto = match branch {
            None => rev,
            Some(branch) => branches[*branch].as_deref().unwrap_or(rev),
        };
        let found = conflicts::find_counting(work, store, repo, onto, facts);
        match (found, branch) {
            (Ok((part, merged)), _) => {
                gathered.conflicts.with_rev.extend(part.with_rev);
                gathered.conflicts.pairs.extend(part.pairs);
                gathered.work.merged.changes += merged.changes;
                gathered.work.merged.pairs += merged.pairs;
                gathered.work.merged.share_a_file += merged.share_a_file;
                gathered.work.merged.lines_apart += merged.lines_apart;
            }
            (Err(err), None) => gathered.conflicts_error = Some(format!("{err:#}")),
            (Err(err), Some(branch)) => {
                let why = format!("{err:#}");
                gathered
                    .branch_conflicts_errors
                    .insert(branch.to_string(), why);
            }
        }
    }
    gathered.conflicts.with_rev.sort_unstable();
    gathered.conflicts.pairs.sort_by_key(|c| c.pair);
    Ok(gathered)
}

/// Of facts compared with an earlier commit, each `(earlier, now, facts)`,
/// those that hold when compared with `now`, each with it; and the rest,
/// to be read again, each as `(number, head, now)`. Facts hold when `now`
/// is `earlier` with commits added, none of them the change's own, so
/// that their merge base is the same, and none of them changing a file
/// the facts read at the revision (see [`Facts::read_at_revision`]): the
/// rest of the facts come from the base and head alone.
#[allow(clippy::type_complexity)]
fn carry(
    work: &WorkClone,
    earlier: Vec<(String, String, Facts)>,
) -> Result<(Vec<(String, Facts)>, Vec<(u64, String, String)>)> {
    let mut moves: HashMap<(String, String), Option<Moved>> = HashMap::new();
    let mut carried = Vec::new();
    let mut again = Vec::new();
    for (at, now, facts) in earlier {
        let moved = match moves.entry((at, now.clone())) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let (at, now) = entry.key();
                let moved = work.moved(at, now)?;
                entry.insert(moved)
            }
        };
        let holds = moved.as_ref().is_some_and(|moved| {
            !facts.commits.iter().any(|c| moved.commits.contains(&c.sha))
                && !facts
                    .read_at_revision()
                    .any(|path| moved.paths.contains(path))
        });
        if holds {
            carried.push((now, facts));
        } else {
            again.push((facts.number, facts.head.clone(), now));
        }
    }
    Ok((carried, again))
}

/// Reads facts for each `(number, head, commit)` from git, compared with
/// the commit, on a few threads. `None` for a head sharing no history with
/// it.
fn read_all(work: &WorkClone, wanted: &[(u64, String, String)]) -> Result<Vec<Option<Facts>>> {
    parallel(wanted, |(number, head, base)| {
        work.facts(*number, head, base)
    })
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
        // Every worker is joined before an error is returned: the scope
        // would panic on a worker left running that then panics, and lose
        // the error.
        let parts: Vec<Result<Vec<R>>> = workers
            .into_iter()
            .map(|worker| {
                worker.join().unwrap_or_else(|panic| {
                    Err(anyhow::anyhow!("a worker panicked: {}", said(&*panic)))
                })
            })
            .collect();
        let mut all = Vec::with_capacity(items.len());
        for part in parts {
            all.extend(part?);
        }
        Ok(all)
    })
}

/// What a panic said, when it said it in text.
fn said(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeSet;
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
    fn parallel_returns_the_first_error_after_every_worker_ends() {
        // The first item fails and the last panics, in another worker.
        let items: Vec<u32> = (0..16).collect();
        let run = |fail: bool| {
            parallel(&items, |&n| match n {
                0 if fail => anyhow::bail!("item 0 failed"),
                15 => panic!("item 15 panicked"),
                n => Ok(n),
            })
        };
        assert_eq!(run(true).unwrap_err().to_string(), "item 0 failed");
        let err = run(false).unwrap_err().to_string();
        assert_eq!(err, "a worker panicked: item 15 panicked");
    }

    /// #`number`, open, from branch `head` of `head_repo` into `base`.
    fn based(number: u64, head_repo: &str, head: &str, base: &str) -> Item {
        let mut item = pr(number, ABSENT);
        let change = item.change.as_mut().unwrap();
        change.head_repo = Some(head_repo.to_string());
        change.head_ref = head.to_string();
        change.base_ref = base.to_string();
        item
    }

    #[test]
    fn a_change_lands_on_its_base_or_where_the_change_it_is_based_on_does() {
        let mut items = vec![
            based(1, "o/n", "fix", "main"),
            // A release line, and a stack on it: #3 is based on #2's
            // branch, #4 on #3's.
            based(2, "o/n", "backport", "release"),
            based(3, "o/n", "more", "backport"),
            based(4, "o/n", "most", "more"),
            // A stack on main.
            based(5, "o/n", "next", "fix"),
            // A fork's branch of the name is not this repository's.
            based(6, "f/n", "feature", "main"),
            based(7, "o/n", "on-feature", "feature"),
            // An open change merges main elsewhere: a change based on main
            // still lands on it.
            based(8, "o/n", "main", "release"),
            based(9, "o/n", "to-main", "main"),
            // Each based on the other's branch: each lands on the one it
            // targets, and so is compared with the other, not itself.
            based(10, "o/n", "ten", "eleven"),
            based(11, "o/n", "eleven", "ten"),
            // A closed change on a release line merges into nothing.
            based(20, "o/n", "old-backport", "release"),
            // Based on a closed change's branch.
            based(12, "o/n", "closed", "main"),
            based(13, "o/n", "on-closed", "closed"),
            // Two open changes from one branch: one based on it follows
            // the first.
            based(14, "o/n", "shared", "main"),
            based(15, "o/n", "shared", "release"),
            based(16, "o/n", "on-shared", "shared"),
            // A release line merged back into main: a change based on it
            // lands on main, as one stacked on it does.
            based(17, "o/n", "line", "main"),
            based(18, "o/n", "on-line", "line"),
            based(proposed::NUMBER, "o/n", "branch", "upstream/main"),
            // Stacked on the branch checked: compared with the revision,
            // as it is.
            based(19, "o/n", "on-branch", "branch"),
        ];
        for item in items
            .iter_mut()
            .filter(|item| [12, 20].contains(&item.number))
        {
            item.state = ItemState::Closed;
        }
        let changes: Vec<&Item> = items.iter().collect();
        let landing = landing(&changes, "o/n", "main");
        let expected: BTreeMap<u64, String> = [
            (2, "release"),
            (3, "release"),
            (4, "release"),
            (7, "feature"),
            (8, "release"),
            (10, "eleven"),
            (11, "ten"),
            (13, "closed"),
            (15, "release"),
        ]
        .into_iter()
        .map(|(n, branch)| (n, branch.to_string()))
        .collect();
        assert_eq!(landing, expected);
    }

    #[test]
    fn a_branch_is_kept_under_one_name() {
        assert_eq!(branch_ref("release"), "refs/branches/release");
        assert_eq!(branch_ref("release/v1"), "refs/branches/release%2Fv1");
        assert_ne!(branch_ref("a%2Fb"), branch_ref("a/b"));
    }

    #[test]
    fn both_fetch_errors_are_kept() {
        let some = |text: &str| Some(text.to_string());
        assert_eq!(either(some("a"), some("b")), some("a; then b"));
        assert_eq!(either(some("a"), some("a")), some("a"));
        assert_eq!(either(None, some("b")), some("b"));
        assert_eq!(either(some("a"), None), some("a"));
        assert_eq!(either(None, None), None);
    }

    #[test]
    fn a_revision_branch_no_change_lands_on_is_strange() {
        let mut items = vec![
            based(1, "o/n", "fix", "master"),
            based(2, "o/n", "more", "master"),
        ];
        let changes: Vec<&Item> = items.iter().collect();
        assert!(stray(&changes, &landing(&changes, "o/n", "main")));
        assert!(!stray(&changes, &landing(&changes, "o/n", "master")));
        // One open change on main is enough, and a closed one isn't.
        items.push(based(3, "o/n", "old", "main"));
        items[2].state = ItemState::Closed;
        let changes: Vec<&Item> = items.iter().collect();
        assert!(stray(&changes, &landing(&changes, "o/n", "main")));
        items[2].state = ItemState::Open;
        let changes: Vec<&Item> = items.iter().collect();
        assert!(!stray(&changes, &landing(&changes, "o/n", "main")));
        // Nothing open is nothing strange.
        assert!(!stray(&[], &BTreeMap::new()));
    }

    #[test]
    fn only_a_branch_name_github_would_give_is_fetched() {
        for name in [
            "release",
            "releases/v4.7.0",
            "joachim/issue11342",
            "a-b_c.d",
        ] {
            assert!(fetchable(name), "{name}");
        }
        for name in [
            "", "-x", "/x", "x/", "x.", "a..b", "a:b", "a b", "a~1", "a^", "a@{1}", "a*",
        ] {
            assert!(!fetchable(name), "{name}");
        }
    }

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
            ..Default::default()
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
        // The user's clone has main only: cloned as from GitHub, not by
        // copying every object, #1's head's too, which the work clone
        // would then borrow.
        let local = dir.path().join("local");
        let out = std::process::Command::new("git")
            .args(["clone", "-q", "--no-local"])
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
        gather(
            &setup.work,
            store,
            "o/n",
            url,
            &setup.main,
            "main",
            &changes,
            count,
        )
        .unwrap()
    }

    #[test]
    fn facts_carry_over_to_a_later_revision_where_they_still_hold() {
        let s = setup();
        // #2 adds a manifest, whose dependencies are compared with the
        // revision's.
        git(&s.github, &["checkout", "-q", "--detach", &s.main]);
        write(&s.github, "Cargo.toml", "[dependencies]\nx = \"1\"\n");
        let two = commit(&s.github, "two");
        git(&s.github, &["update-ref", "refs/pull/2/head", &two]);
        git(&s.github, &["checkout", "-q", "main"]);
        let local = s.github.with_file_name("local");
        let url = s.github.to_str().unwrap().to_string();
        let items = [pr(1, &s.one), pr(2, &two)];
        let changes: Vec<&Item> = items.iter().collect();
        let mut store = Store::in_memory().unwrap();
        // Main moves to what `act` makes, and the user's clone with it;
        // the facts gathered must be those git says, having read `read`
        // and carried `carried`.
        let step = |store: &mut Store, act: &dyn Fn() -> String, read: usize, carried: usize| {
            git(&s.github, &["checkout", "-q", "main"]);
            let main = act();
            git(&local, &["fetch", "-q", "origin"]);
            let work = WorkClone::open(s.work.path(), &local).unwrap();
            let gathered =
                gather(&work, store, "o/n", &url, &main, "main", &changes, |_| {}).unwrap();
            for (n, head) in [(1, &s.one), (2, &two)] {
                let fresh = work.facts(n, head, &main).unwrap().unwrap();
                assert_eq!(gathered.facts(n), Some(&fresh), "#{n}");
            }
            assert_eq!((gathered.work.read, gathered.work.carried), (read, carried));
            main
        };
        let main = |path: &str, text: &str| {
            write(&s.github, path, text);
            commit(&s.github, "main moves")
        };
        step(&mut store, &|| s.main.clone(), 2, 0);
        // A commit of neither, in a file neither reads at the revision.
        step(&mut store, &|| main("u.rs", "fn u() {}\n"), 0, 2);
        // The manifest #2 changes: its bumps are compared with it.
        step(
            &mut store,
            &|| main("Cargo.toml", "[dependencies]\nx = \"2\"\n"),
            1,
            1,
        );
        // #1 merged: its merge base is its head now.
        step(
            &mut store,
            &|| {
                git(
                    &s.github,
                    &["merge", "-q", "--no-ff", "-m", "merge #1", &s.one],
                );
                git(&s.github, &["rev-parse", "HEAD"])
            },
            1,
            1,
        );
        assert!(
            store
                .facts("o/n", 1, &s.one)
                .unwrap()
                .unwrap()
                .1
                .commits
                .is_empty()
        );
        // Main rewritten: what it was is no ancestor of it.
        step(
            &mut store,
            &|| {
                git(&s.github, &["reset", "-q", "--hard", &s.main]);
                main("v.rs", "fn v() {}\n")
            },
            2,
            0,
        );
    }

    #[test]
    fn a_change_on_another_branch_is_compared_with_it_and_with_its_changes() {
        let s = setup();
        // GitHub's release branch has a commit main lacks.
        git(&s.github, &["checkout", "-q", "-b", "release", &s.main]);
        write(&s.github, "r.rs", "fn r() {}\n");
        let release = commit(&s.github, "release");
        let change = |number: u64, from: &str, path: &str, text: &str| {
            git(&s.github, &["checkout", "-q", "--detach", from]);
            write(&s.github, path, text);
            let head = commit(&s.github, &format!("#{number}"));
            let pull = format!("refs/pull/{number}/head");
            git(&s.github, &["update-ref", &pull, &head]);
            head
        };
        // #4 and #5 change r.rs each their way on it; #6 makes #4's change
        // on main, which lacks r.rs; #7, from main, adds another r.rs and
        // targets release.
        let four = change(4, &release, "r.rs", "fn four() {}\n");
        let five = change(5, &release, "r.rs", "fn five() {}\n");
        let six = change(6, &s.main, "r.rs", "fn four() {}\n");
        let seven = change(7, &s.main, "r.rs", "fn seven() {}\n");
        git(&s.github, &["checkout", "-q", "main"]);
        let on_release = |number: u64, head: &str, base: &str| {
            let mut item = pr(number, head);
            let change = item.change.as_mut().unwrap();
            change.base_ref = "release".into();
            change.base_sha = base.to_string();
            item
        };
        let items = |base: &str| {
            vec![
                pr(1, &s.one),
                on_release(4, &four, base),
                on_release(5, &five, base),
                pr(6, &six),
                on_release(7, &seven, base),
            ]
        };
        let mut store = Store::in_memory().unwrap();
        let fetches = Cell::new(0);
        let gathered = run(&s, &mut store, &items(&release), &fetches);
        let on: Vec<u64> = gathered.landing.keys().copied().collect();
        assert_eq!(on, [4, 5, 7]);
        assert_eq!(gathered.branch(4), Some("release"));
        assert_eq!(
            gathered.branches["release"].as_deref(),
            Some(release.as_str())
        );
        // Its own commit only: from main, it would have release's too.
        assert_eq!(gathered.facts(4).unwrap().commits.len(), 1);
        assert_eq!(gathered.facts(6).unwrap().commits.len(), 1);
        // #4 and #6 make one change, but on different branches.
        let pairs: Vec<(u64, u64)> = gathered.conflicts.pairs.iter().map(|c| c.pair).collect();
        assert_eq!(pairs, [(4, 5)]);
        // #7 merges onto main, but not onto release.
        assert_eq!(gathered.conflicts.with_rev, [7]);
        assert_eq!(gathered.fetch_error, None);
        // Facts are cached with the commit compared with, and merges onto
        // release beside those onto main.
        let at = |store: &Store| store.facts("o/n", 4, &four).unwrap().map(|(at, _)| at);
        assert_eq!(at(&store), Some(release.clone()));
        let merged: BTreeSet<u64> = store.merges("o/n").unwrap().into_keys().collect();
        assert_eq!(merged, BTreeSet::from([1, 4, 5, 6, 7]));
        assert_eq!(gathered.work.read, 5);
        assert_eq!(gathered.work.merged.changes, 5);

        // Release moves on, and no change on it does, so the snapshot records
        // nothing of it: each run fetches it, and compares them with its tip.
        git(&s.github, &["checkout", "-q", "release"]);
        write(&s.github, "s.rs", "fn s() {}\n");
        let moved = commit(&s.github, "release again");
        git(&s.github, &["checkout", "-q", "main"]);
        let fetched = run(&s, &mut store, &items(&release), &fetches);
        assert_eq!(fetched.fetch_error, None);
        assert_eq!(fetched.branches["release"].as_deref(), Some(moved.as_str()));
        assert_eq!(fetched.facts.len(), 5);
        // Release's new commit is none of theirs and touches none of their
        // files: their facts are carried over to it, and nothing is merged
        // again. #4 and #5 still share r.rs, their lines touching.
        assert_eq!(at(&store), Some(moved.clone()));
        let carried = Work {
            read: 0,
            carried: 3,
            merged: conflicts::Merged {
                share_a_file: 1,
                ..conflicts::Merged::default()
            },
        };
        assert_eq!(fetched.work, carried);
        assert_eq!(fetched.stray_default, None);

        // Without the network, an older copy isn't used: those on release
        // have no facts.
        let absent = s.github.with_file_name("absent");
        let offline = |items: &[Item], store: &mut Store| {
            let changes: Vec<&Item> = items.iter().collect();
            let url = absent.to_str().unwrap();
            gather(
                &s.work,
                store,
                "o/n",
                url,
                &s.main,
                "main",
                &changes,
                |_| {},
            )
            .unwrap()
        };
        let stale = offline(&items(&release), &mut store);
        assert!(stale.fetch_error.is_some());
        assert_eq!(stale.branches["release"], None);
        let with: Vec<u64> = stale.facts.iter().map(|f| f.number).collect();
        assert_eq!(with, [1, 6]);
        let warnings = crate::report::warnings(&stale, "main");
        assert!(
            warnings.contains(
                &"could not fetch release, which #4, #5, #7 land on; they have no stacks or \
                  machines"
                    .to_string()
            ),
            "{warnings:?}"
        );
        // With none on main, main may not be the repository's branch.
        let only = offline(&items(&release)[1..3], &mut store);
        assert_eq!(only.stray_default.as_deref(), Some("main"));
    }

    #[test]
    fn a_branch_whose_conflicts_cant_be_found_leaves_the_rest() {
        let s = setup();
        git(&s.github, &["checkout", "-q", "-b", "release", &s.main]);
        write(&s.github, "r.rs", "fn r() {}\n");
        let release = commit(&s.github, "release");
        // #3 lands on release with a head sharing no history with it,
        // whose facts the cache has anyway, so merging it fails.
        git(&s.github, &["checkout", "-q", "--orphan", "lonely"]);
        write(&s.github, "z.rs", "fn z() {}\n");
        let lonely = commit(&s.github, "lonely");
        git(&s.github, &["update-ref", "refs/pull/3/head", &lonely]);
        // #2 adds b.rs too, on main, where #1 adds another.
        git(&s.github, &["checkout", "-q", "--detach", &s.main]);
        write(&s.github, "b.rs", "fn b2() {}\n");
        let two = commit(&s.github, "two");
        git(&s.github, &["update-ref", "refs/pull/2/head", &two]);
        git(&s.github, &["checkout", "-q", "main"]);
        let mut store = Store::in_memory().unwrap();
        let cached = Facts {
            number: 3,
            head: lonely.clone(),
            ..Default::default()
        };
        store.save_facts("o/n", &release, &[cached]).unwrap();
        let mut three = pr(3, &lonely);
        three.change.as_mut().unwrap().base_ref = "release".into();
        let fetches = Cell::new(0);
        let gathered = run(
            &s,
            &mut store,
            &[pr(1, &s.one), pr(2, &two), three],
            &fetches,
        );
        assert_eq!(gathered.branch(3), Some("release"));
        let pairs: Vec<(u64, u64)> = gathered.conflicts.pairs.iter().map(|c| c.pair).collect();
        assert_eq!(pairs, [(1, 2)]);
        assert_eq!(gathered.conflicts_error, None);
        let error = &gathered.branch_conflicts_errors["release"];
        assert!(error.contains("git merge-tree"), "{error}");
    }

    #[test]
    fn only_open_changes_conflict() {
        let s = setup();
        // #2 adds b.rs too, but another one.
        git(&s.github, &["checkout", "-q", "--detach", &s.main]);
        write(&s.github, "b.rs", "fn b2() {}\n");
        let two = commit(&s.github, "two");
        git(&s.github, &["update-ref", "refs/pull/2/head", &two]);
        git(&s.github, &["checkout", "-q", "main"]);
        let mut store = Store::in_memory().unwrap();
        let fetches = Cell::new(0);
        let mut items = vec![pr(1, &s.one), pr(2, &two)];
        let open = run(&s, &mut store, &items, &fetches);
        let pairs: Vec<(u64, u64)> = open.conflicts.pairs.iter().map(|c| c.pair).collect();
        assert_eq!(pairs, [(1, 2)]);
        assert_eq!(open.conflicts.pairs[0].files, ["b.rs"]);
        // Closed, #2 is still gathered, as a reported change is, but
        // conflicts with nothing, and #1 with nothing either.
        items[1].state = ItemState::Closed;
        let closed = run(&s, &mut store, &items, &fetches);
        assert_eq!(closed.facts.len(), 2);
        assert_eq!(closed.conflicts, Conflicts::default());
        assert_eq!(closed.conflicts_error, None);
    }

    #[test]
    fn conflicts_that_cant_be_found_leave_the_rest() {
        let s = setup();
        // A head with no history in common with main, whose facts the
        // cache has anyway, so merging it fails.
        git(&s.github, &["checkout", "-q", "--orphan", "lonely"]);
        write(&s.github, "z.rs", "fn z() {}\n");
        let lonely = commit(&s.github, "lonely");
        git(&s.github, &["update-ref", "refs/pull/3/head", &lonely]);
        git(&s.github, &["checkout", "-q", "main"]);
        let mut store = Store::in_memory().unwrap();
        let cached = Facts {
            number: 3,
            head: lonely.clone(),
            ..Default::default()
        };
        store.save_facts("o/n", &s.main, &[cached]).unwrap();
        let fetches = Cell::new(0);
        let gathered = run(&s, &mut store, &[pr(1, &s.one), pr(3, &lonely)], &fetches);
        assert_eq!(gathered.facts.len(), 2);
        assert_eq!(gathered.conflicts, Conflicts::default());
        let error = gathered.conflicts_error.unwrap();
        assert!(error.contains("git merge-tree"), "{error}");
    }

    #[test]
    fn a_branch_checked_as_a_pull_request_has_its_facts_read_not_cached() {
        let s = setup();
        let mut store = Store::in_memory().unwrap();
        let fetches = Cell::new(0);
        run(&s, &mut store, &[pr(1, &s.one)], &fetches);
        // The branch's head is in the work clone already.
        let gathered = run(&s, &mut store, &[pr(proposed::NUMBER, &s.one)], &fetches);
        assert_eq!(fetches.get(), 1);
        assert_eq!(gathered.facts.len(), 1);
        assert_eq!(gathered.facts[0].number, proposed::NUMBER);
        let cached = store.facts("o/n", proposed::NUMBER, &s.one).unwrap();
        assert_eq!(cached, None);
        assert!(store.facts("o/n", 1, &s.one).unwrap().is_some());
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
            "main",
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
