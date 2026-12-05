//! Conflicts between open changes, as `git merge-tree` finds them: the
//! changes that don't merge cleanly onto the revision, and the pairs that
//! each do but not together. Whichever of such a pair merges first, the
//! other has to be rebased, so a change many others conflict with is worth
//! reviewing early: merging it settles what they share.
//!
//! Each change is merged onto the revision, and each pair of those that
//! merge cleanly and change a file in common is merged together, with the
//! revision as their base. Pairs that share commits (stacks, copies) aren't
//! merged, since their shared commits merge cleanly. The results are cached
//! in the snapshot by revision and heads, so only a new revision or head
//! is merged again.

use std::collections::{BTreeSet, HashMap};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::local::parallel;
use crate::repo::{Facts, WorkClone};
use crate::store::{Pair, Store};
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

    // Each change onto the revision.
    let cached = store.merges(repo, rev)?;
    let mut clean: HashMap<u64, bool> = HashMap::new();
    let mut misses: Vec<&Facts> = Vec::new();
    for f in facts {
        match cached.get(&f.number) {
            Some((head, merged)) if *head == f.head => {
                clean.insert(f.number, *merged);
            }
            _ => misses.push(f),
        }
    }
    let made = parallel(&misses, |f| merges.onto(rev, &f.head))?;
    let rows: Vec<(u64, &str, bool)> = misses
        .iter()
        .zip(&made)
        .map(|(f, merged)| (f.number, f.head.as_str(), merged.is_some()))
        .collect();
    store.save_merges(repo, rev, &rows)?;
    // Each change merged onto the revision, as a commit on it.
    let mut onto: HashMap<u64, String> = HashMap::new();
    for (f, merged) in misses.iter().zip(made) {
        clean.insert(f.number, merged.is_some());
        onto.extend(merged.map(|merged| (f.number, merged)));
    }

    // Each pair of those that merge cleanly and change a file in common.
    let cleanly: Vec<&Facts> = facts.iter().copied().filter(|f| clean[&f.number]).collect();
    let cached = store.pairs(repo, rev)?;
    let mut pairs = Vec::new();
    let mut misses = Vec::new();
    for (a, b) in workgraph::sharing_files(&cleanly) {
        match cached.get(&(a, b)) {
            Some(((_, a_head), (_, b_head), files))
                if a_head == heads[&a] && b_head == heads[&b] =>
            {
                pairs.extend(files.clone().map(|files| Conflict {
                    pair: (a, b),
                    files,
                }));
            }
            _ => misses.push((a, b)),
        }
    }
    // Changes whose merge was cached are merged again for their pairs: the
    // merges' objects aren't kept. One the cache wrongly says merges
    // cleanly (written by another git, say) is corrected.
    let again: Vec<u64> = misses
        .iter()
        .flat_map(|&(a, b)| [a, b])
        .filter(|n| !onto.contains_key(n))
        .collect::<BTreeSet<u64>>()
        .into_iter()
        .collect();
    let made = parallel(&again, |n| merges.onto(rev, heads[n]))?;
    let mut wrong = Vec::new();
    for (n, merged) in again.into_iter().zip(made) {
        match merged {
            Some(merged) => {
                onto.insert(n, merged);
            }
            None => {
                clean.insert(n, false);
                wrong.push((n, heads[&n], false));
            }
        }
    }
    store.save_merges(repo, rev, &wrong)?;
    misses.retain(|(a, b)| onto.contains_key(a) && onto.contains_key(b));
    let merged = parallel(&misses, |(a, b)| merges.conflicts(&onto[a], &onto[b]))?;
    let rows: Vec<Pair> = misses
        .iter()
        .zip(&merged)
        .map(|(&(a, b), files)| {
            (
                (a, heads[&a].to_string()),
                (b, heads[&b].to_string()),
                files.clone(),
            )
        })
        .collect();
    store.save_pairs(repo, rev, &rows)?;
    for (pair, files) in misses.into_iter().zip(merged) {
        pairs.extend(files.map(|files| Conflict { pair, files }));
    }
    // A pair with a change that turned out not to merge cleanly is no
    // conflict between the two.
    pairs.retain(|conflict| clean[&conflict.pair.0] && clean[&conflict.pair.1]);
    pairs.sort_by_key(|conflict| conflict.pair);
    let mut with_rev: Vec<u64> = facts
        .iter()
        .map(|f| f.number)
        .filter(|n| !clean[n])
        .collect();
    with_rev.sort_unstable();
    Ok(Conflicts { with_rev, pairs })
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
            .save_merges("o/n", &main, &[(2, heads[1].as_str(), true)])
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
        assert!(!store.merges("o/n", &main).unwrap()[&4].1);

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
            .save_merges("o/n", &main, &[(4, four.as_str(), true)])
            .unwrap();
        let corrected = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(corrected.with_rev, [4]);
        assert!(corrected.of(4).next().is_none());
        assert!(!store.merges("o/n", &main).unwrap()[&4].1);
    }
}
