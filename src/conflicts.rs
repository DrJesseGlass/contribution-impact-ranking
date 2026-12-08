//! Conflicts between open changes, as `git merge-tree` finds them: the
//! changes that don't merge cleanly onto the revision, and the pairs that
//! each do but not together. Whichever of such a pair merges first, the
//! other has to be rebased, so a change many others conflict with is worth
//! reviewing early: merging it settles what they share.
//!
//! Each change is merged onto the revision, and each pair of those that
//! merge cleanly and change a file in common there is merged together, with
//! the revision as their base. The files are those each changes merged
//! onto the revision, not on its own base: a file the revision renamed
//! since one change branched is at its new path. A change isn't merged
//! with one it is stacked on: with the revision as their base, it would
//! conflict with its base wherever it edits the lines the base adds, which
//! merging the base first settles. Two that share commits otherwise, as two
//! stacked on one base do, are merged each with its history, as a merge of
//! the revision and its head: the commits they share are then in their
//! merge base, so only their own work can conflict. The results are cached
//! in the snapshot by revision and heads, so only a new revision or head is
//! merged again.

use std::collections::{BTreeSet, HashMap};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::local::parallel;
use crate::proposed;
use crate::repo::{Facts, Merges, WorkClone};
use crate::store::{Merge, Pair, Store};
use crate::workgraph;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflicts {
    /// Changes that don't merge cleanly onto the revision.
    pub with_rev: Vec<u64>,
    /// Pairs that each merge cleanly onto the revision but conflict when
    /// both do, by pair.
    pub pairs: Vec<Conflict>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    /// The two changes, lower number first.
    pub pair: (u64, u64),
    /// The files they conflict in.
    pub files: Vec<String>,
}

impl Conflicts {
    /// The changes `number` conflicts with, each with the files.
    pub fn of(&self, number: u64) -> impl Iterator<Item = (u64, &Conflict)> {
        self.pairs
            .iter()
            .filter_map(move |conflict| match conflict.pair {
                (a, b) if a == number => Some((b, conflict)),
                (a, b) if b == number => Some((a, conflict)),
                _ => None,
            })
    }
}

/// The conflicts among the changes `facts` describe, at their heads, onto
/// `rev`, a commit in `work`. Merges come from `store`'s cache where it has
/// them, and the rest are merged, in parallel, and cached.
pub fn find(
    work: &WorkClone,
    store: &mut Store,
    repo: &str,
    rev: &str,
    facts: &[&Facts],
) -> Result<Conflicts> {
    let merges = work.merges()?;
    let heads: HashMap<u64, &str> = facts.iter().map(|f| (f.number, f.head.as_str())).collect();

    // Each change onto the revision: the files it changes there, at the
    // paths the revision has them, or none when it conflicts with it.
    let cached = store.merges(repo, rev)?;
    let mut changed: HashMap<u64, Option<Vec<String>>> = HashMap::new();
    let mut misses: Vec<&Facts> = Vec::new();
    for f in facts {
        match cached.get(&f.number) {
            Some((_, head, files)) if *head == f.head => {
                changed.insert(f.number, files.clone());
            }
            _ => misses.push(f),
        }
    }
    let made = parallel(&misses, |f| {
        let Some(merged) = merges.onto(rev, &f.head)? else {
            return Ok(None);
        };
        let files = merges.changed(rev, &merged)?;
        Ok(Some((merged, files)))
    })?;
    let rows: Vec<Merge> = misses
        .iter()
        .zip(&made)
        .map(|(f, made)| (f.number, f.head.clone(), made.as_ref().map(|m| m.1.clone())))
        .collect();
    store.save_merges(repo, rev, &kept(&rows))?;
    // Each change merged onto the revision, as a commit on it.
    let mut onto: HashMap<u64, String> = HashMap::new();
    for ((number, _, files), made) in rows.into_iter().zip(made) {
        changed.insert(number, files);
        onto.extend(made.map(|(merged, _)| (number, merged)));
    }
    let clean = |changed: &HashMap<u64, Option<Vec<String>>>, n: &u64| changed[n].is_some();

    // Each pair of those that merge cleanly and change a file in common.
    let cleanly: Vec<(&Facts, &[String])> = facts
        .iter()
        .filter_map(|f| Some((*f, changed[&f.number].as_deref()?)))
        .collect();
    // Each with whether it shares commits.
    let candidates = workgraph::sharing_files(&cleanly);
    let candidates = (candidates.apart.into_iter().map(|pair| (pair, false)))
        .chain(candidates.sharing.into_iter().map(|pair| (pair, true)));
    let cached = store.pairs(repo, rev)?;
    let mut pairs = Vec::new();
    let mut misses = Vec::new();
    for ((a, b), shared) in candidates {
        match cached.get(&(a, b)) {
            Some(((_, a_head), (_, b_head), files))
                if a_head == heads[&a] && b_head == heads[&b] =>
            {
                pairs.extend(files.clone().map(|files| Conflict {
                    pair: (a, b),
                    files,
                }));
            }
            _ => misses.push(((a, b), shared)),
        }
    }
    // Changes whose merge was cached are merged again for their pairs: the
    // merges' objects aren't kept. One the cache wrongly says merges
    // cleanly (written by another git, say) is corrected. A change in a
    // pair that shares commits is merged with its history too.
    let again: Vec<(u64, bool)> = misses
        .iter()
        .flat_map(|&((a, b), shared)| [(a, shared), (b, shared)])
        .filter(|(n, shared)| *shared || !onto.contains_key(n))
        .collect::<BTreeSet<(u64, bool)>>()
        .into_iter()
        .collect();
    // By path: on the value, `into` would be `Into::into`.
    let made = parallel(&again, |&(n, shared)| match shared {
        true => Merges::into(&merges, rev, heads[&n]),
        false => merges.onto(rev, heads[&n]),
    })?;
    // Each change merged with its history, as a merge commit of the
    // revision and its head.
    let mut into: HashMap<u64, String> = HashMap::new();
    let mut wrong: BTreeSet<u64> = BTreeSet::new();
    for ((n, shared), merged) in again.into_iter().zip(made) {
        match merged {
            Some(merged) if shared => {
                into.insert(n, merged);
            }
            Some(merged) => {
                onto.insert(n, merged);
            }
            None => {
                changed.insert(n, None);
                wrong.insert(n);
            }
        }
    }
    let wrong: Vec<Merge> = wrong
        .into_iter()
        .map(|n| (n, heads[&n].to_string(), None))
        .collect();
    store.save_merges(repo, rev, &kept(&wrong))?;
    let made = |shared: bool| if shared { &into } else { &onto };
    misses
        .retain(|&((a, b), shared)| made(shared).contains_key(&a) && made(shared).contains_key(&b));
    let merged = parallel(&misses, |&((a, b), shared)| {
        merges.conflicts(&made(shared)[&a], &made(shared)[&b])
    })?;
    let rows: Vec<Pair> = misses
        .iter()
        .zip(&merged)
        .map(|(&((a, b), _), files)| {
            (
                (a, heads[&a].to_string()),
                (b, heads[&b].to_string()),
                files.clone(),
            )
        })
        .collect();
    let pairs_kept: Vec<Pair> = rows
        .iter()
        .filter(|((a, _), (b, _), _)| ![*a, *b].contains(&proposed::NUMBER))
        .cloned()
        .collect();
    store.save_pairs(repo, rev, &pairs_kept)?;
    for ((pair, _), files) in misses.into_iter().zip(merged) {
        pairs.extend(files.map(|files| Conflict { pair, files }));
    }
    // A pair with a change that turned out not to merge cleanly is no
    // conflict between the two.
    pairs.retain(|conflict| clean(&changed, &conflict.pair.0) && clean(&changed, &conflict.pair.1));
    pairs.sort_by_key(|conflict| conflict.pair);
    let mut with_rev: Vec<u64> = facts
        .iter()
        .map(|f| f.number)
        .filter(|n| !clean(&changed, n))
        .collect();
    with_rev.sort_unstable();
    Ok(Conflicts { with_rev, pairs })
}

/// Of `merges`, those to keep in the cache: not a branch checked as the
/// pull request it would be, which isn't one.
fn kept(merges: &[Merge]) -> Vec<Merge> {
    merges
        .iter()
        .filter(|(number, _, _)| *number != proposed::NUMBER)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::testing::{commit, git, write};

    fn all(facts: &[Facts]) -> Vec<&Facts> {
        facts.iter().collect()
    }

    /// Twelve lines, with the ones in `edit` changed.
    fn lines(edit: &[(usize, &str)]) -> String {
        (1..=12)
            .map(|n| {
                let line = edit.iter().find(|(at, _)| *at == n).map_or("", |e| e.1);
                format!("line {n}{line}\n")
            })
            .collect()
    }

    #[test]
    fn changes_are_compared_by_the_files_they_change_on_the_revision() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "old.txt", &lines(&[]));
        let base = commit(&root, "base");
        // #1 edits old.txt; main then renames it, and #2, after, edits the
        // same line of new.txt.
        git(&root, &["checkout", "-q", "-b", "one", &base]);
        write(&root, "old.txt", &lines(&[(2, " one")]));
        let one = commit(&root, "one");
        git(&root, &["checkout", "-q", "main"]);
        git(&root, &["mv", "old.txt", "new.txt"]);
        let main = commit(&root, "rename");
        git(&root, &["checkout", "-q", "-b", "two", &main]);
        write(&root, "new.txt", &lines(&[(2, " two")]));
        let two = commit(&root, "two");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts = [
            work.facts(1, &one, &main).unwrap().unwrap(),
            work.facts(2, &two, &main).unwrap().unwrap(),
        ];
        // Each from its own base, they change no path in common.
        assert_eq!(facts[0].files[0].path, "old.txt");
        assert_eq!(facts[1].files[0].path, "new.txt");
        let mut store = Store::in_memory().unwrap();
        let found = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(
            found.pairs,
            [Conflict {
                pair: (1, 2),
                files: vec!["new.txt".to_string()]
            }]
        );
        // From the cache too.
        let again = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(again, found);
    }

    #[test]
    fn a_branch_checked_as_a_pull_request_is_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "b.txt", &lines(&[]));
        let main = commit(&root, "base");
        let branch = |name: &str| {
            git(&root, &["checkout", "-q", "-B", name, &main]);
            write(&root, "b.txt", &lines(&[(2, name)]));
            commit(&root, name)
        };
        let heads = [branch("zero"), branch("one")];
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts = [
            work.facts(proposed::NUMBER, &heads[0], &main)
                .unwrap()
                .unwrap(),
            work.facts(1, &heads[1], &main).unwrap().unwrap(),
        ];
        let mut store = Store::in_memory().unwrap();
        let found = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(found.pairs.len(), 1);
        assert_eq!(found.pairs[0].pair, (0, 1));
        // #1's merge is kept; the branch's, and the pair with it, aren't.
        let merges = store.merges("o/n", &main).unwrap();
        assert_eq!(merges.keys().copied().collect::<Vec<u64>>(), [1]);
        assert!(store.pairs("o/n", &main).unwrap().is_empty());
    }

    #[test]
    fn a_change_wrongly_cached_as_merging_cleanly_conflicts_with_none() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "b.txt", &lines(&[]));
        let base = commit(&root, "base");
        let branch = |name: &str, at: usize| {
            git(&root, &["checkout", "-q", "-B", name, &base]);
            write(&root, "b.txt", &lines(&[(at, name)]));
            commit(&root, name)
        };
        let heads = [branch("one", 2), branch("two", 6), branch("three", 10)];
        git(&root, &["checkout", "-q", "main"]);
        write(&root, "b.txt", &lines(&[(6, " main")]));
        let main = commit(&root, "main");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts: Vec<Facts> = (1..=3)
            .map(|n| {
                work.facts(n, &heads[n as usize - 1], &main)
                    .unwrap()
                    .unwrap()
            })
            .collect();
        // #2 conflicts with main, but the cache says it merges cleanly,
        // and that it conflicts with #1; its pair with #3 isn't cached.
        let mut store = Store::in_memory().unwrap();
        store
            .save_merges(
                "o/n",
                &main,
                &[(2, heads[1].clone(), Some(vec!["b.txt".into()]))],
            )
            .unwrap();
        store
            .save_pairs(
                "o/n",
                &main,
                &[(
                    (1, heads[0].clone()),
                    (2, heads[1].clone()),
                    Some(vec!["cached".to_string()]),
                )],
            )
            .unwrap();
        let found = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(found.with_rev, [2]);
        assert!(found.pairs.is_empty(), "{:?}", found.pairs);
    }

    #[test]
    fn changes_that_share_commits_conflict_only_in_their_own_work() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "a.txt", &lines(&[]));
        write(&root, "b.txt", &lines(&[]));
        let base = commit(&root, "base");
        let branch = |name: &str, from: &str, path: &str, edit: &[(usize, &str)]| {
            git(&root, &["checkout", "-q", "-B", name, from]);
            write(&root, path, &lines(edit));
            commit(&root, name)
        };
        // #2, #3 and #4 are stacked on #1: #2 and #3 change line 6 each
        // their way, and #4 changes #1's line again.
        let one = branch("one", &base, "a.txt", &[(2, " one")]);
        let two = branch("two", &one, "a.txt", &[(2, " one"), (6, " two")]);
        let three = branch("three", &one, "a.txt", &[(2, " one"), (6, " three")]);
        let four = branch("four", &one, "a.txt", &[(2, " one four")]);
        // #5 and #6 are built on a commit that is no change of its own.
        let shared = branch("shared", &base, "b.txt", &[(2, " shared")]);
        let five = branch("five", &shared, "b.txt", &[(2, " shared"), (6, " five")]);
        let six = branch("six", &shared, "b.txt", &[(2, " shared"), (6, " six")]);
        // Main moves on after.
        git(&root, &["checkout", "-q", "main"]);
        write(&root, "c.txt", "main\n");
        let main = commit(&root, "main");

        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let heads = [
            (1, &one),
            (2, &two),
            (3, &three),
            (4, &four),
            (5, &five),
            (6, &six),
        ];
        let facts: Vec<Facts> = heads
            .iter()
            .map(|(n, head)| work.facts(*n, head, &main).unwrap().unwrap())
            .collect();
        let mut store = Store::in_memory().unwrap();
        let found = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        // Onto the revision alone, #4 would conflict with #2 and #3, which
        // hold #1's line as it was.
        assert_eq!(
            found,
            Conflicts {
                with_rev: vec![],
                pairs: vec![
                    Conflict {
                        pair: (2, 3),
                        files: vec!["a.txt".to_string()]
                    },
                    Conflict {
                        pair: (5, 6),
                        files: vec!["b.txt".to_string()]
                    },
                ],
            }
        );
        // A change isn't merged with the one it is stacked on.
        let pairs = store.pairs("o/n", &main).unwrap();
        let mut merged: Vec<(u64, u64)> = pairs.keys().copied().collect();
        merged.sort_unstable();
        assert_eq!(merged, [(2, 3), (2, 4), (3, 4), (5, 6)]);
        let again = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(again, found);
    }

    #[test]
    fn pairs_that_merge_onto_the_revision_but_not_together_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "a.txt", &lines(&[]));
        write(&root, "b.txt", &lines(&[]));
        let base = commit(&root, "base");
        let branch = |name: &str, edits: &[(&str, &str)]| {
            git(&root, &["checkout", "-q", "-B", name, &base]);
            for (path, content) in edits {
                write(&root, path, content);
            }
            commit(&root, name)
        };
        let one = branch("one", &[("a.txt", &lines(&[(2, " one")]))]);
        let two = branch("two", &[("a.txt", &lines(&[(2, " two")]))]);
        // Changes a.txt too, but apart from the others.
        let three = branch(
            "three",
            &[
                ("a.txt", &lines(&[(11, " three")])),
                ("b.txt", &lines(&[(2, " three")])),
            ],
        );
        // Changes what main changes after.
        let four = branch("four", &[("b.txt", &lines(&[(6, " four")]))]);
        // Stacked on #1, and changing its line again.
        git(&root, &["checkout", "-q", "-B", "five", &one]);
        write(&root, "a.txt", &lines(&[(2, " five")]));
        let five = commit(&root, "five");
        git(&root, &["checkout", "-q", "main"]);
        write(&root, "b.txt", &lines(&[(6, " main")]));
        let main = commit(&root, "main");

        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let heads = [(1, &one), (2, &two), (3, &three), (4, &four), (5, &five)];
        let facts: Vec<Facts> = heads
            .iter()
            .map(|(n, head)| work.facts(*n, head, &main).unwrap().unwrap())
            .collect();
        let mut store = Store::in_memory().unwrap();
        let found = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        // #1 and #2 change the same line; #5 does too, but shares #1's
        // commit, so it isn't compared with #1; with #2 it conflicts.
        let a = vec!["a.txt".to_string()];
        assert_eq!(
            found,
            Conflicts {
                with_rev: vec![4],
                pairs: vec![
                    Conflict {
                        pair: (1, 2),
                        files: a.clone()
                    },
                    Conflict {
                        pair: (2, 5),
                        files: a.clone()
                    },
                ],
            }
        );
        let of_two: Vec<u64> = found.of(2).map(|(other, _)| other).collect();
        assert_eq!(of_two, [1, 5]);
        // Each pair that shares a file was merged and cached, conflicting
        // or not; #4 merged with nothing.
        let pairs = store.pairs("o/n", &main).unwrap();
        let mut merged: Vec<(u64, u64)> = pairs.keys().copied().collect();
        merged.sort_unstable();
        assert_eq!(merged, [(1, 2), (1, 3), (2, 3), (2, 5), (3, 5)]);
        assert!(store.merges("o/n", &main).unwrap()[&4].2.is_none());

        // A second run takes them from the cache: what it says is believed.
        store
            .save_pairs(
                "o/n",
                &main,
                &[(
                    (1, one.clone()),
                    (3, three.clone()),
                    Some(vec!["cached".to_string()]),
                )],
            )
            .unwrap();
        let again = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert!(
            again
                .pairs
                .iter()
                .any(|c| c.pair == (1, 3) && c.files == ["cached"])
        );

        // A new head is merged again, with the trees of those it pairs with
        // made anew: #3 now changes line 2 as well.
        git(&root, &["checkout", "-q", "three"]);
        write(&root, "a.txt", &lines(&[(2, " three"), (11, " three")]));
        let moved = commit(&root, "three again");
        // And #4 no longer changes what main did, so it merges cleanly.
        let four_again = branch("four", &[("b.txt", &lines(&[(9, " four")]))]);
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let mut facts = facts;
        facts[2] = work.facts(3, &moved, &main).unwrap().unwrap();
        facts[3] = work.facts(4, &four_again, &main).unwrap().unwrap();
        let after = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert!(after.with_rev.is_empty());
        let pairs: Vec<(u64, u64)> = after.pairs.iter().map(|c| c.pair).collect();
        assert_eq!(pairs, [(1, 2), (1, 3), (2, 3), (2, 5), (3, 5)]);
        assert!(after.pairs.iter().all(|c| c.files == a));
        // #4 was merged with #3, which changes b.txt too, apart from it.
        assert!(store.pairs("o/n", &main).unwrap()[&(3, 4)].2.is_none());

        // A cache that says a change merges cleanly when it doesn't is
        // corrected when the change is merged again for a pair: #4 at its
        // first head, cached as clean, with no pairs cached.
        facts[3] = work.facts(4, &four, &main).unwrap().unwrap();
        store.save_pairs("o/n", "elsewhere", &[]).unwrap();
        store
            .save_merges(
                "o/n",
                &main,
                &[(4, four.clone(), Some(vec!["b.txt".into()]))],
            )
            .unwrap();
        let corrected = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(corrected.with_rev, [4]);
        assert!(corrected.of(4).next().is_none());
        assert!(store.merges("o/n", &main).unwrap()[&4].2.is_none());
    }
}
