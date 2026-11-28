//! Edges between changes. So far: `stacked-on`, from shared commits, and
//! the series that stacks form.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::repo::{CommitFacts, Facts};

/// A change built on other open changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stack {
    pub number: u64,
    /// The changes it is directly stacked on, in number order. A base of a
    /// base is left out.
    pub bases: Vec<u64>,
    /// Its own commits: those found in none of its bases, direct or not.
    pub new_commits: usize,
    /// How many of those are merges.
    pub new_merges: usize,
    /// Lines added and deleted by its own non-merge commits.
    pub additions: u64,
    pub deletions: u64,
}

/// Finds every change stacked on another.
///
/// B is stacked on A when B holds A's commits, matched by SHA or by patch
/// id (so a rebased base still matches), and B has commits of its own. A
/// base keeps moving after a stack is cut: #3667 has 10 commits, and #3668
/// holds 8 of them. So B may miss some of A's commits, taken to be ones added
/// later, as long as it holds at least half and at least two: one shared
/// commit of two is as likely common history as a stack. Two changes that
/// each hold the other this way only share history, and neither is stacked.
pub fn stacks(facts: &[Facts]) -> Vec<Stack> {
    let sets: Vec<Commits> = facts.iter().map(Commits::new).collect();
    // Only changes sharing a commit or a patch id can be related.
    let mut holders: HashMap<&str, BTreeSet<usize>> = HashMap::new();
    for (i, set) in sets.iter().enumerate() {
        for key in set.shas.iter().chain(&set.patch_ids) {
            holders.entry(key.as_str()).or_default().insert(i);
        }
    }
    let mut on: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for (b, set) in sets.iter().enumerate() {
        let candidates: BTreeSet<usize> = set
            .shas
            .iter()
            .chain(&set.patch_ids)
            .flat_map(|key| holders[key.as_str()].iter().copied())
            .filter(|&a| a != b)
            .collect();
        for a in candidates {
            if contains(&sets[b], &sets[a]) && !contains(&sets[a], &sets[b]) {
                on.entry(b).or_default().insert(a);
            }
        }
    }

    on.iter()
        .map(|(&b, all_bases)| {
            // A base of another base is implied.
            let direct: Vec<u64> = all_bases
                .iter()
                .filter(|&&a| {
                    !all_bases
                        .iter()
                        .any(|&c| c != a && on.get(&c).is_some_and(|of_c| of_c.contains(&a)))
                })
                .map(|&a| facts[a].number)
                .collect();
            let own: Vec<&CommitFacts> = facts[b]
                .commits
                .iter()
                .filter(|commit| !all_bases.iter().any(|&a| sets[a].has(commit)))
                .collect();
            Stack {
                number: facts[b].number,
                bases: direct,
                new_commits: own.len(),
                new_merges: own.iter().filter(|commit| commit.merge).count(),
                additions: own.iter().map(|commit| commit.additions).sum(),
                deletions: own.iter().map(|commit| commit.deletions).sum(),
            }
        })
        .collect()
}

/// Series: groups of changes connected by stacking, each in number order,
/// ordered by their first change.
pub fn series(stacks: &[Stack]) -> Vec<Vec<u64>> {
    let mut parent: HashMap<u64, u64> = HashMap::new();
    fn root(parent: &mut HashMap<u64, u64>, x: u64) -> u64 {
        let p = *parent.entry(x).or_insert(x);
        if p == x {
            return x;
        }
        let r = root(parent, p);
        parent.insert(x, r);
        r
    }
    for stack in stacks {
        for &base in &stack.bases {
            let (a, b) = (root(&mut parent, stack.number), root(&mut parent, base));
            parent.insert(a, b);
        }
    }
    let members: Vec<u64> = parent.keys().copied().collect();
    let mut groups: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    for x in members {
        let r = root(&mut parent, x);
        groups.entry(r).or_default().insert(x);
    }
    let mut series: Vec<Vec<u64>> = groups
        .into_values()
        .map(|group| group.into_iter().collect())
        .collect();
    series.sort();
    series
}

/// A change's commits, for matching against another's.
struct Commits<'a> {
    commits: &'a [CommitFacts],
    shas: HashSet<String>,
    patch_ids: HashSet<String>,
}

impl<'a> Commits<'a> {
    fn new(facts: &'a Facts) -> Self {
        Self {
            commits: &facts.commits,
            shas: facts.commits.iter().map(|c| c.sha.clone()).collect(),
            patch_ids: facts
                .commits
                .iter()
                .filter_map(|c| c.patch_id.clone())
                .collect(),
        }
    }

    fn has(&self, commit: &CommitFacts) -> bool {
        self.shas.contains(&commit.sha)
            || commit
                .patch_id
                .as_ref()
                .is_some_and(|id| self.patch_ids.contains(id))
    }
}

/// Whether `outer` holds `inner`'s commits (all, or at least half and at
/// least two) and has some of its own.
fn contains(outer: &Commits, inner: &Commits) -> bool {
    let total = inner.commits.len();
    let held = inner.commits.iter().filter(|c| outer.has(c)).count();
    let holds = held > 0 && (held == total || (held >= 2 && held * 2 >= total));
    holds && outer.commits.iter().any(|c| !inner.has(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(sha: &str, patch_id: Option<&str>) -> CommitFacts {
        CommitFacts {
            sha: sha.into(),
            merge: patch_id.is_none(),
            patch_id: patch_id.map(String::from),
            additions: 10,
            deletions: 1,
        }
    }

    fn change(number: u64, commits: Vec<CommitFacts>) -> Facts {
        Facts {
            number,
            head: String::new(),
            base: String::new(),
            commits,
            files: Vec::new(),
        }
    }

    #[test]
    fn a_change_holding_most_of_another_is_stacked_on_it() {
        let facts = [
            change(1, vec![commit("a1", Some("p1")), commit("a2", Some("p2"))]),
            // Holds a1 by SHA and a2 rebased (same patch id), plus its own.
            change(
                2,
                vec![
                    commit("a1", Some("p1")),
                    commit("b2", Some("p2")),
                    commit("b3", Some("p3")),
                    commit("m", None),
                ],
            ),
            change(3, vec![commit("c1", Some("p9"))]),
        ];
        let stacks = stacks(&facts);
        assert_eq!(
            stacks,
            [Stack {
                number: 2,
                bases: vec![1],
                new_commits: 2,
                new_merges: 1,
                additions: 20,
                deletions: 2,
            }]
        );
        assert_eq!(series(&stacks), [vec![1, 2]]);
    }

    #[test]
    fn a_base_that_moved_on_still_counts_if_most_is_held() {
        // The base gained a3 after the stack was cut; the stack has more
        // work of its own than the base has commits it lacks.
        let base = change(
            1,
            vec![
                commit("a1", Some("p1")),
                commit("a2", Some("p2")),
                commit("a3", Some("p3")),
            ],
        );
        let head = change(
            2,
            vec![
                commit("a1", Some("p1")),
                commit("a2", Some("p2")),
                commit("b1", Some("q1")),
                commit("b2", Some("q2")),
                commit("b3", Some("q3")),
            ],
        );
        let found = stacks(&[base.clone(), head]);
        assert_eq!(found[0].bases, [1]);
        assert_eq!(found[0].new_commits, 3);
        // With as little work of its own as the base gained, each holds
        // most of the other, and neither is called a stack.
        let even = change(
            2,
            vec![
                commit("a1", Some("p1")),
                commit("a2", Some("p2")),
                commit("b1", Some("q1")),
            ],
        );
        assert!(stacks(&[base, even]).is_empty());
    }

    #[test]
    fn one_shared_commit_of_two_is_not_enough() {
        // Both build on an unmerged commit `s`; neither holds the other's
        // work.
        let a = change(
            1,
            vec![
                commit("s", Some("ps")),
                commit("a1", Some("p1")),
                commit("a2", Some("p2")),
            ],
        );
        let b = change(2, vec![commit("s", Some("ps")), commit("b1", Some("q1"))]);
        assert!(stacks(&[a, b]).is_empty());
        // A one-commit base, held whole, is a stack.
        let c = change(3, vec![commit("x", Some("px"))]);
        let d = change(4, vec![commit("x", Some("px")), commit("y", Some("py"))]);
        assert_eq!(stacks(&[c, d])[0].bases, [3]);
    }

    #[test]
    fn changes_holding_each_other_only_share_history() {
        let a = change(
            1,
            vec![
                commit("s1", Some("p1")),
                commit("s2", Some("p2")),
                commit("a", Some("pa")),
            ],
        );
        let b = change(
            2,
            vec![
                commit("s1", Some("p1")),
                commit("s2", Some("p2")),
                commit("b", Some("pb")),
            ],
        );
        assert!(stacks(&[a, b]).is_empty());
        // The same commits twice: neither has work of its own.
        let c = change(3, vec![commit("x", Some("px"))]);
        let d = change(4, vec![commit("x", Some("px"))]);
        assert!(stacks(&[c, d]).is_empty());
    }

    #[test]
    fn a_base_of_a_base_is_not_a_direct_base() {
        let one = change(1, vec![commit("a", Some("pa"))]);
        let two = change(2, vec![commit("a", Some("pa")), commit("b", Some("pb"))]);
        let three = change(
            3,
            vec![
                commit("a", Some("pa")),
                commit("b", Some("pb")),
                commit("c", Some("pc")),
            ],
        );
        let found = stacks(&[one, two, three]);
        let three = found.iter().find(|s| s.number == 3).unwrap();
        assert_eq!(three.bases, [2]);
        // Its own work excludes the base's base too.
        assert_eq!(three.new_commits, 1);
        assert_eq!(series(&found), [vec![1, 2, 3]]);
    }
}
