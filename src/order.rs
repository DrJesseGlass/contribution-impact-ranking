//! Review order: the lane each change goes to, and the order to review a
//! lane's changes in.
//!
//! The lane follows the risk tier, as bors rollups and nixpkgs `staging`
//! split work: high risk goes to the careful lane, low risk to the fast
//! lane, which is reviewed in batches, and the rest to the standard lane.
//! A change with a type the config marks unbatched (a performance change,
//! which needs measurements of its own) never goes to the fast lane. A
//! change not ready for review, waiting on its author or another change as
//! the target's `[lanes.waiting]` reads its state, goes to the waiting lane
//! whatever its risk, so the other three hold only what can be reviewed now.
//!
//! Within a lane, changes go by a score, the product of weighted factors
//! (see [`score`]): the votes a change has and inherits, the other open
//! changes it conflicts with, the copies of repeated code it replaces, and
//! its estimated review time, over which the rest are divided. Each factor's exponent is in the target's `[rank]`.
//! An equal score goes to the quicker review, then to the older change,
//! and drafts go last. Two rules then move changes, so the order can be followed: the
//! bases a change is stacked on come before it, so a valued head pulls its
//! bases forward; and the other members of a duplicate cluster follow the
//! first of them, so copies of the same work are reviewed together. Both
//! keep to the lane.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;

use crate::config::Rank;
use crate::scores::Tier;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Lane {
    Fast,
    Standard,
    Careful,
    Waiting,
}

impl Lane {
    pub const ALL: [Lane; 4] = [Lane::Fast, Lane::Standard, Lane::Careful, Lane::Waiting];

    /// The lanes changes ready for review go to.
    pub const REVIEW: [Lane; 3] = [Lane::Fast, Lane::Standard, Lane::Careful];

    pub fn name(self) -> &'static str {
        match self {
            Lane::Fast => "fast",
            Lane::Standard => "standard",
            Lane::Careful => "careful",
            Lane::Waiting => "waiting",
        }
    }
}

/// The lane for a change of this tier and these types, which `waits` or
/// not.
pub fn lane<'a>(
    waits: bool,
    tier: Tier,
    types: impl IntoIterator<Item = &'a str>,
    unbatched: &[String],
) -> Lane {
    let batched = || !types.into_iter().any(|t| unbatched.iter().any(|u| u == t));
    match tier {
        _ if waits => Lane::Waiting,
        Tier::High => Lane::Careful,
        Tier::Low if batched() => Lane::Fast,
        _ => Lane::Standard,
    }
}

/// The least a review takes, in hours, so that a change with no effective
/// lines (only generated files, say) doesn't score infinitely high.
pub const MIN_HOURS: f64 = 1.0 / 60.0;

/// What the order reads of a change.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub number: u64,
    pub lane: Lane,
    pub draft: bool,
    /// Its votes, own and inherited.
    pub votes: u64,
    /// Its estimated review time.
    pub hours: f64,
    /// How many other open changes it conflicts with.
    pub conflicts: usize,
    /// How many copies of repeated code it replaces.
    pub replaced: usize,
    /// The changes it is stacked on.
    pub bases: Vec<u64>,
    /// Its duplicate cluster, by any id the clusters share.
    pub cluster: Option<usize>,
}

/// A change's score: `(1 + votes)^a x (1 + conflicts)^b x (1 +
/// replaced)^d / hours^c`, with `rank`'s exponents. One is added to each
/// count, so that none makes the product 0; review time counts at least
/// [`MIN_HOURS`].
pub fn score(votes: u64, conflicts: usize, replaced: usize, hours: f64, rank: &Rank) -> f64 {
    (1.0 + votes as f64).powf(rank.votes)
        * (1.0 + conflicts as f64).powf(rank.conflicts)
        * (1.0 + replaced as f64).powf(rank.replaced)
        / hours.max(MIN_HOURS).powf(rank.hours)
}

impl Candidate {
    pub fn score(&self, rank: &Rank) -> f64 {
        score(self.votes, self.conflicts, self.replaced, self.hours, rank)
    }
}

/// Each lane's changes, in review order, with `rank`'s weights. Bases and
/// cluster members that aren't candidates are left out.
pub fn review_order(candidates: &[Candidate], rank: &Rank) -> BTreeMap<Lane, Vec<u64>> {
    let mut sorted: Vec<&Candidate> = candidates.iter().collect();
    sorted.sort_by(|a, b| {
        a.draft
            .cmp(&b.draft)
            .then(b.score(rank).total_cmp(&a.score(rank)))
            .then(a.hours.total_cmp(&b.hours))
            .then(a.number.cmp(&b.number))
    });
    let mut members: HashMap<usize, Vec<u64>> = HashMap::new();
    for candidate in &sorted {
        if let Some(cluster) = candidate.cluster {
            members.entry(cluster).or_default().push(candidate.number);
        }
    }
    let mut order = Order {
        by_number: sorted.iter().map(|c| (c.number, *c)).collect(),
        members,
        placed: HashSet::new(),
        lanes: BTreeMap::new(),
    };
    for candidate in &sorted {
        order.place(candidate.number);
    }
    let mut lanes = std::mem::take(&mut order.lanes);
    for numbers in lanes.values_mut() {
        *numbers = bases_first(numbers, &order.by_number);
    }
    lanes
}

/// `numbers` with each change after its bases among them, and otherwise in
/// the same order. Placing a cluster after its first member can reach a
/// change whose base is still being placed, when the cluster spans two
/// levels of a stack (#4 duplicates #1 and #3, which is stacked on #2,
/// which is stacked on #1), and that change would come out before its
/// base. A change waits until its bases are out, and follows as soon as
/// they are.
fn bases_first(numbers: &[u64], by_number: &HashMap<u64, &Candidate>) -> Vec<u64> {
    let listed: HashSet<u64> = numbers.iter().copied().collect();
    let ready = |number: u64, out: &HashSet<u64>| {
        by_number[&number]
            .bases
            .iter()
            .all(|base| !listed.contains(base) || out.contains(base))
    };
    let mut order = Vec::with_capacity(numbers.len());
    let mut out = HashSet::new();
    let mut waiting: Vec<u64> = Vec::new();
    for &number in numbers {
        waiting.push(number);
        while let Some(i) = waiting.iter().position(|&n| ready(n, &out)) {
            let next = waiting.remove(i);
            out.insert(next);
            order.push(next);
        }
    }
    // Only a cycle of bases, which stacks don't form, is left waiting.
    order.extend(waiting);
    order
}

struct Order<'a> {
    by_number: HashMap<u64, &'a Candidate>,
    /// Each cluster's members, in sorted order.
    members: HashMap<usize, Vec<u64>>,
    placed: HashSet<u64>,
    lanes: BTreeMap<Lane, Vec<u64>>,
}

impl Order<'_> {
    /// Places `number` after its bases in the lane, and then the rest of
    /// its cluster in the lane.
    fn place(&mut self, number: u64) {
        if !self.placed.insert(number) {
            return;
        }
        let candidate = self.by_number[&number];
        let in_lane = |order: &Self, other: &u64| {
            order
                .by_number
                .get(other)
                .is_some_and(|c| c.lane == candidate.lane)
        };
        for base in &candidate.bases {
            if in_lane(self, base) {
                self.place(*base);
            }
        }
        self.lanes.entry(candidate.lane).or_default().push(number);
        let mates = candidate
            .cluster
            .and_then(|cluster| self.members.get(&cluster))
            .cloned()
            .unwrap_or_default();
        for mate in mates {
            if in_lane(self, &mate) {
                self.place(mate);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(number: u64, votes: u64, hours: f64) -> Candidate {
        Candidate {
            number,
            lane: Lane::Standard,
            draft: false,
            votes,
            hours,
            conflicts: 0,
            replaced: 0,
            bases: Vec::new(),
            cluster: None,
        }
    }

    fn review_order(candidates: &[Candidate]) -> BTreeMap<Lane, Vec<u64>> {
        super::review_order(candidates, &Rank::default())
    }

    fn standard(candidates: &[Candidate]) -> Vec<u64> {
        review_order(candidates)
            .remove(&Lane::Standard)
            .unwrap_or_default()
    }

    #[test]
    fn the_tier_sets_the_lane_and_unbatched_types_leave_the_fast_one() {
        let unbatched = vec!["cpu-perf".to_string()];
        assert_eq!(lane(false, Tier::High, ["docs"], &unbatched), Lane::Careful);
        assert_eq!(
            lane(false, Tier::Medium, ["docs"], &unbatched),
            Lane::Standard
        );
        assert_eq!(lane(false, Tier::Low, ["docs"], &unbatched), Lane::Fast);
        assert_eq!(lane(false, Tier::Low, [], &unbatched), Lane::Fast);
        assert_eq!(
            lane(false, Tier::Low, ["op-kernel", "cpu-perf"], &unbatched),
            Lane::Standard
        );
        // Waiting, any tier goes to the waiting lane.
        for tier in [Tier::High, Tier::Medium, Tier::Low] {
            assert_eq!(lane(true, tier, ["docs"], &unbatched), Lane::Waiting);
        }
    }

    #[test]
    fn the_score_then_the_quicker_and_older_change_and_drafts_last() {
        let mut draft = candidate(1, 50, 0.1);
        draft.draft = true;
        let conflicted = |number, conflicts, hours| Candidate {
            conflicts,
            ..candidate(number, 0, hours)
        };
        let order = standard(&[
            // (1 + 1) / 1 h.
            candidate(10, 1, 1.0),
            // (1 + 3) / 2 h is as much, but takes longer.
            candidate(11, 3, 2.0),
            // 1 / 0.25 h, and (1 + 3 conflicts) / 1 h as much.
            candidate(12, 0, 0.25),
            conflicted(13, 3, 1.0),
            draft,
            // No effective lines: a minute, not nothing.
            candidate(14, 1, 0.0),
            candidate(15, 0, 0.0),
            // The same score and review time: the older first.
            candidate(16, 0, 2.0),
            candidate(9, 0, 2.0),
        ]);
        assert_eq!(order, [14, 15, 12, 13, 10, 11, 9, 16, 1]);
    }

    #[test]
    fn each_exponent_weighs_its_factor() {
        let candidates = [
            candidate(1, 4, 4.0),
            Candidate {
                conflicts: 1,
                ..candidate(2, 0, 0.5)
            },
            candidate(3, 0, 0.1),
            Candidate {
                replaced: 3,
                ..candidate(4, 0, 1.0)
            },
        ];
        let order = |votes, conflicts, replaced, hours| {
            let rank = Rank {
                votes,
                conflicts,
                replaced,
                hours,
            };
            super::review_order(&candidates, &rank).remove(&Lane::Standard)
        };
        // 5 / 4, 2 / 0.5, 1 / 0.1 and 4 / 1, the quicker of the 4s first.
        assert_eq!(order(1.0, 1.0, 1.0, 1.0).unwrap(), [3, 2, 4, 1]);
        // Without review time: 5, 2, 1 and 4.
        assert_eq!(order(1.0, 1.0, 1.0, 0.0).unwrap(), [1, 4, 2, 3]);
        // Conflicts alone: 1, 2, 1 and 1, the quicker first.
        assert_eq!(order(0.0, 1.0, 0.0, 0.0).unwrap(), [2, 3, 4, 1]);
        // Copies replaced alone: 4 for the one that replaces 3.
        assert_eq!(order(0.0, 0.0, 1.0, 0.0).unwrap(), [4, 3, 2, 1]);
        // Squared votes: 25 / 4 against 2 / 0.5.
        assert_eq!(order(2.0, 1.0, 1.0, 1.0).unwrap(), [3, 1, 2, 4]);
    }

    #[test]
    fn bases_come_first_and_pull_forward_within_the_lane() {
        let mut head = candidate(30, 9, 1.0);
        head.bases = vec![20, 21, 25, 99];
        let careful = |number, votes| Candidate {
            lane: Lane::Careful,
            ..candidate(number, votes, 1.0)
        };
        let mut base = candidate(21, 0, 2.0);
        base.bases = vec![20];
        let order = review_order(&[
            candidate(10, 1, 1.0),
            candidate(20, 0, 5.0),
            base,
            head,
            careful(25, 0),
            careful(26, 1),
        ]);
        // #30 is worth most, so its bases come first, #20 before #21, which
        // is stacked on it. #25 is in another lane, which #30 doesn't
        // reorder, and #99 isn't reported.
        assert_eq!(order[&Lane::Standard], [20, 21, 30, 10]);
        assert_eq!(order[&Lane::Careful], [26, 25]);
    }

    #[test]
    fn a_cluster_follows_its_first_member() {
        let member = |number, votes, hours| Candidate {
            cluster: Some(7),
            ..candidate(number, votes, hours)
        };
        let mut other_lane = member(43, 0, 0.1);
        other_lane.lane = Lane::Fast;
        let mut stacked = member(44, 0, 3.0);
        stacked.bases = vec![50];
        let order = review_order(&[
            candidate(40, 2, 1.0),
            member(41, 0, 2.0),
            member(42, 5, 1.0),
            other_lane,
            stacked,
            candidate(50, 0, 0.5),
            candidate(51, 0, 1.0),
        ]);
        // #42 leads, then the rest of its cluster in the lane, each after
        // its bases: #50 comes before #44.
        assert_eq!(order[&Lane::Standard], [42, 41, 50, 44, 40, 51]);
        assert_eq!(order[&Lane::Fast], [43]);
    }

    #[test]
    fn a_cluster_across_a_stack_keeps_bases_first() {
        // #3 is stacked on #2, which is stacked on #1, and #4 duplicates #1
        // and #3. #2 is worth most, so it pulls #1 forward, and #1's
        // cluster follows it; #3 has to wait for #2.
        let member = |number| Candidate {
            cluster: Some(1),
            ..candidate(number, 0, 1.0)
        };
        let mut middle = candidate(2, 5, 1.0);
        middle.bases = vec![1];
        let mut top = member(3);
        top.bases = vec![2];
        let order = standard(&[member(1), middle, top, member(4), candidate(5, 0, 0.5)]);
        assert_eq!(order, [1, 4, 2, 3, 5]);
    }
}
