//! Several open changes at once (M3 step 8): of a lane's first few, a
//! topic's, or chosen ones, the set worth most that merges together, the
//! order to merge it in, why each of the rest is left out, and the open
//! changes that then need a rebase.
//!
//! The set is chosen from what the report knows of each pair: two that
//! conflict, or that look like the same work, aren't both in it, and a
//! change stacked on others is in it only with them. Of the sets that keep
//! to that, it is the one whose scores sum highest, as the review order
//! takes the most value per hour of review first. Then it is merged with
//! `git merge-tree` onto the revision, change by change in its order:
//! changes that each merge cleanly with every other can still conflict
//! with them all, and one that does is left out, with what is stacked on
//! it, and the set is chosen again without them. The changes that then
//! need a rebase are the open ones not considered that conflict with a
//! change in it; those considered and left out each say why already.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use serde::Serialize;

use crate::local::parallel;
use crate::order::Lane;
use crate::relations::{Relation, Relations};
use crate::repo::{Merges, WorkClone};
use crate::report::Report;

/// How many of a lane's or a topic's first changes a plan considers, by
/// default: a sitting's worth.
pub const FIRST: usize = 12;

/// The search stops after this many steps and keeps the best set found
/// by then. Its first set is the greedy one, the highest score first.
const STEPS: usize = 200_000;

/// Changes to merge together, and the rest of those considered.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Plan {
    /// What it considers: `fast lane`, `topic quantization`, `chosen`.
    pub scope: String,
    /// The changes considered, in review order (chosen ones as given).
    pub considered: Vec<u64>,
    /// The changes to merge, in the order to merge them: each after the
    /// changes it is stacked on, and otherwise in review order.
    pub merge: Vec<u64>,
    /// The changes considered and left out, each with why, in the order
    /// considered.
    pub left_out: Vec<LeftOut>,
    /// The open changes not considered that conflict with a change to
    /// merge, so need a rebase once it is, in review order.
    pub rebase: Vec<Rebase>,
    /// How the changes considered relate, pair by pair.
    pub edges: Vec<Edge>,
    /// Whether the set was merged with git, change by change. Without it,
    /// it keeps to what the report knows of each pair.
    pub merged: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LeftOut {
    pub number: u64,
    pub why: Why,
}

/// Why a change considered is left out.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Why {
    /// A draft isn't ready to merge.
    Draft,
    /// It isn't ready for review, for these reasons (the target's
    /// `[lanes.waiting]`), so isn't ready to merge.
    Waiting { reasons: Vec<String> },
    /// It lands on this branch, not the revision's.
    OtherBranch { branch: String },
    /// It doesn't merge cleanly onto the revision.
    ConflictsWithRev,
    /// It looks like the same work as one to merge.
    SameWork { with: u64 },
    /// It conflicts with one to merge, in these files.
    Conflicts { with: u64, files: Vec<String> },
    /// It is stacked on one that isn't merged: left out, or not
    /// considered.
    StackedOn { base: u64 },
    /// It merges cleanly with each one to merge, but not with those before
    /// it merged in order, in these files.
    Together { files: Vec<String> },
    /// Its head isn't in the work clone, so it couldn't be merged.
    Unread,
}

impl Why {
    /// Why, in words, with each change as `link` gives it and each file
    /// or branch as `name` does, at most three files named.
    pub fn describe(&self, link: &dyn Fn(u64) -> String, name: &dyn Fn(&str) -> String) -> String {
        match self {
            Why::Draft => "a draft".to_string(),
            Why::Waiting { reasons } => format!("waiting ({})", reasons.join(", ")),
            Why::OtherBranch { branch } => format!("lands on {}, not the revision", name(branch)),
            Why::ConflictsWithRev => {
                "conflicts with the revision, so needs a rebase first".to_string()
            }
            Why::SameWork { with } => format!("the same work as {}", link(*with)),
            Why::Conflicts { with, files } => {
                format!("conflicts with {} in {}", link(*with), some(files, name))
            }
            Why::StackedOn { base } => format!("stacked on {}, which isn't merged", link(*base)),
            Why::Together { files } => format!(
                "merges with each before it, but not with them all merged, in {}",
                some(files, name)
            ),
            Why::Unread => "its head isn't in the work clone".to_string(),
        }
    }
}

/// At most three of `files`, as `file` gives each, and how many more.
pub fn some(files: &[String], file: &dyn Fn(&str) -> String) -> String {
    let named: Vec<String> = files.iter().take(3).map(|f| file(f)).collect();
    match files.len() {
        0 => "files git didn't name".to_string(),
        n if n > 3 => format!("{} and {} more", named.join(", "), n - 3),
        _ => named.join(", "),
    }
}

/// An open change that needs a rebase once the set is merged.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Rebase {
    pub number: u64,
    /// The changes to merge it conflicts with, each with the files.
    pub with: Vec<With>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct With {
    pub number: u64,
    pub files: Vec<String>,
}

/// How two changes considered relate: `conflicts`, `duplicates`,
/// `change-same-items`, or `stacked-on`, from `from` to the base `to`.
/// Others are left out, lower number first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Edge {
    pub from: u64,
    pub to: u64,
    pub kind: &'static str,
}

/// What a plan considers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// A lane's first `n` changes, in its order.
    Lane(Lane, usize),
    /// A topic's first `n` changes in review order, ready ones first, and
    /// none in the waiting lane, as a lane's are of a review lane. A change
    /// with a subtopic has its topic too.
    Topic(String, usize),
    /// These changes, each once.
    Chosen(Vec<u64>),
}

impl Scope {
    /// Its name, as a plan gives it.
    pub fn name(&self) -> String {
        match self {
            Scope::Lane(lane, _) => format!("{} lane", lane.name()),
            Scope::Topic(topic, _) => format!("topic {topic}"),
            Scope::Chosen(_) => "chosen".to_string(),
        }
    }

    /// The changes it considers, in order.
    pub fn changes(&self, report: &Report) -> Vec<u64> {
        match self {
            Scope::Lane(lane, n) => report.lanes.get(lane).map_or_else(Vec::new, |numbers| {
                numbers.iter().take(*n).copied().collect()
            }),
            Scope::Topic(topic, n) => {
                let mut of: Vec<_> = report
                    .changes
                    .iter()
                    .filter(|c| c.has_topic(topic) && c.lane != Lane::Waiting)
                    .collect();
                of.sort_by_key(|c| (c.draft, c.lane, c.rank, c.number));
                of.iter().take(*n).map(|c| c.number).collect()
            }
            Scope::Chosen(numbers) => {
                let mut seen = BTreeSet::new();
                numbers
                    .iter()
                    .copied()
                    .filter(|n| seen.insert(*n))
                    .collect()
            }
        }
    }
}

/// The plans the report's page holds: of each lane's first [`FIRST`]
/// changes, and of each topic's with two or more to consider, each merged with git
/// onto `rev` from the changes' `heads`.
pub fn plans(
    report: &Report,
    merges: &Merges,
    rev: &str,
    heads: &HashMap<u64, String>,
) -> Result<Vec<Plan>> {
    let relations = Relations::new(report);
    let lanes = lanes(report, FIRST);
    let topics = report
        .topics
        .iter()
        .map(|t| Scope::Topic(t.name.clone(), FIRST))
        .filter(|scope| scope.changes(report).len() >= 2);
    // Each plan's merges wait on git: they are made several at a time.
    let scopes: Vec<Scope> = lanes.into_iter().chain(topics).collect();
    parallel(&scopes, |scope| {
        let mut plan = plan(report, &relations, scope);
        plan.merge_with(report, &relations, merges, rev, heads)?;
        Ok(plan)
    })
}

/// The order in which a branch made from a plan merges `merge`, the
/// plan's set: each after the changes it is stacked on, and otherwise by
/// number, not by place, so that the same set makes the same branch as
/// places move.
pub fn branch_order(report: &Report, merge: &[u64]) -> Vec<u64> {
    let direct: HashMap<u64, &[u64]> = report
        .stacks
        .iter()
        .map(|s| (s.number, s.bases.as_slice()))
        .collect();
    order(merge.to_vec(), |n| n, &direct)
}

/// The first `first` of each lane that holds changes ready for review.
pub fn lanes(report: &Report, first: usize) -> Vec<Scope> {
    Lane::REVIEW
        .into_iter()
        .filter(|lane| report.lanes.get(lane).is_some_and(|l| !l.is_empty()))
        .map(|lane| Scope::Lane(lane, first))
        .collect()
}

/// Puts [`plans`] in the report, from the work clone's merges. Plans that
/// can't be made, as when git is older than 2.38, are a warning: the rest
/// of the report stands without them.
pub fn put_in(report: &mut Report, work: &WorkClone, heads: &HashMap<u64, String>) {
    let made = work
        .merges()
        .and_then(|merges| plans(report, &merges, &report.commit, heads));
    match made {
        Ok(plans) => report.together = plans,
        Err(error) => report.warnings.push(format!(
            "which pull requests to merge together wasn't found: {error:#}"
        )),
    }
}

/// Puts plans' sets built (`report --built`) in the report, each to be
/// shown with its plan: one whose plan the report hasn't is warned of.
pub fn put_built(report: &mut Report, built: Vec<crate::fork::Picked>) {
    for picked in &built {
        if !report
            .together
            .iter()
            .any(|plan| plan.scope == picked.scope)
        {
            report.warnings.push(format!(
                "the set built as {} is of the plan \"{}\", which the report hasn't, so it \
                 isn't shown",
                picked.branch, picked.scope
            ));
        }
    }
    report.built = built;
}

/// The plan for `scope`, from what the report knows of each pair: not yet
/// merged with git (see [`Plan::merge_with`]).
pub fn plan(report: &Report, relations: &Relations, scope: &Scope) -> Plan {
    choose(
        report,
        relations,
        scope.name(),
        scope.changes(report),
        &BTreeMap::new(),
    )
}

/// The plan for `scope`, of the changes `considered`, with those in `out`
/// left out for the reason given.
fn choose(
    report: &Report,
    relations: &Relations,
    scope: String,
    considered: Vec<u64>,
    out: &BTreeMap<u64, Why>,
) -> Plan {
    let mut left_out: BTreeMap<u64, Why> = BTreeMap::new();
    // Those that can be merged at all.
    let mut candidates: Vec<u64> = Vec::new();
    for &n in &considered {
        let Some(change) = report.change(n) else {
            continue;
        };
        if let Some(why) = out.get(&n) {
            left_out.insert(n, why.clone());
        } else if change.draft {
            left_out.insert(n, Why::Draft);
        } else if !change.waiting.is_empty() {
            left_out.insert(
                n,
                Why::Waiting {
                    reasons: change.waiting.clone(),
                },
            );
        } else if let Some(branch) = &change.branch {
            left_out.insert(
                n,
                Why::OtherBranch {
                    branch: branch.clone(),
                },
            );
        } else if change.conflicts_with_rev {
            left_out.insert(n, Why::ConflictsWithRev);
        } else {
            candidates.push(n);
        }
    }
    // Each candidate with the bases it can't be merged without, direct or
    // not; one with a base that isn't a candidate can't be merged.
    let direct: HashMap<u64, &[u64]> = report
        .stacks
        .iter()
        .map(|s| (s.number, s.bases.as_slice()))
        .collect();
    let mut needs: HashMap<u64, BTreeSet<u64>> = HashMap::new();
    for &n in &candidates {
        let mut all = BTreeSet::new();
        let mut todo: Vec<u64> = direct.get(&n).map_or_else(Vec::new, |b| b.to_vec());
        while let Some(base) = todo.pop() {
            if all.insert(base) {
                todo.extend(direct.get(&base).map_or(&[][..], |b| *b));
            }
        }
        match all.iter().find(|base| !candidates.contains(base)) {
            Some(&base) => {
                left_out.insert(n, Why::StackedOn { base });
            }
            None => {
                needs.insert(n, all);
            }
        }
    }
    candidates.retain(|n| needs.contains_key(n));
    let score = |n: u64| report.change(n).map_or(0.0, |c| c.score);
    let at: HashMap<u64, usize> = candidates
        .iter()
        .enumerate()
        .map(|(i, &n)| (n, i))
        .collect();
    let exclusive = |a: u64, b: u64| {
        relations
            .between(a, b)
            .iter()
            .any(|r| matches!(r, Relation::Conflicts { .. } | Relation::Duplicates { .. }))
    };
    let mut apart = BTreeSet::new();
    for (i, &a) in candidates.iter().enumerate() {
        for (j, &b) in candidates.iter().enumerate().skip(i + 1) {
            if exclusive(a, b) {
                apart.insert((i, j));
            }
        }
    }
    let with: Vec<Vec<usize>> = candidates
        .iter()
        .map(|n| {
            let mut all: Vec<usize> = needs[n].iter().map(|b| at[b]).collect();
            all.push(at[n]);
            all
        })
        .collect();
    let scores: Vec<f64> = candidates.iter().map(|&n| score(n)).collect();
    let chosen = best(&scores, &apart, &with);
    let place = |n: u64| {
        report
            .change(n)
            .map_or((Lane::Waiting, usize::MAX, n), |c| (c.lane, c.rank, n))
    };
    let merge = order(
        chosen.iter().map(|&i| candidates[i]).collect(),
        place,
        &direct,
    );
    // Why each other candidate is left out: the same work as one to
    // merge, a conflict with one, or a base left out.
    for &n in &candidates {
        if merge.contains(&n) {
            continue;
        }
        let why = merge
            .iter()
            .find(|&&m| {
                relations
                    .between(n, m)
                    .iter()
                    .any(|r| matches!(r, Relation::Duplicates { .. }))
            })
            .map(|&m| Why::SameWork { with: m })
            .or_else(|| {
                merge.iter().find_map(|&m| {
                    relations.between(n, m).iter().find_map(|r| match r {
                        Relation::Conflicts { files } => Some(Why::Conflicts {
                            with: m,
                            files: files.clone(),
                        }),
                        _ => None,
                    })
                })
            })
            .or_else(|| {
                needs[&n]
                    .iter()
                    .find(|base| !merge.contains(base))
                    .map(|&base| Why::StackedOn { base })
            })
            .expect("the set chosen is maximal");
        left_out.insert(n, why);
    }
    let mut plan = Plan {
        scope,
        left_out: considered
            .iter()
            .filter_map(|n| left_out.remove(n).map(|why| LeftOut { number: *n, why }))
            .collect(),
        edges: edges(relations, &considered),
        considered,
        merge,
        rebase: Vec::new(),
        merged: false,
    };
    plan.rebase = rebase(report, relations, &plan);
    plan
}

/// Of the candidates, by index, the set whose `scores` sum highest with no
/// pair in `apart`, where taking one takes all of its `with` (itself and
/// the bases it needs). Of sets worth as much, the one found first.
fn best(scores: &[f64], apart: &BTreeSet<(usize, usize)>, with: &[Vec<usize>]) -> Vec<usize> {
    // Searched highest score first, earlier ones first of equal scores,
    // so the first set found is the greedy one, and a search cut short
    // keeps at least that.
    let mut by: Vec<usize> = (0..scores.len()).collect();
    by.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then(a.cmp(&b)));
    let mut at = vec![0; by.len()];
    for (k, &i) in by.iter().enumerate() {
        at[i] = k;
    }
    let sorted: Vec<f64> = by.iter().map(|&i| scores[i]).collect();
    let apart: BTreeSet<(usize, usize)> = apart
        .iter()
        .map(|&(a, b)| (at[a].min(at[b]), at[a].max(at[b])))
        .collect();
    let with: Vec<Vec<usize>> = by
        .iter()
        .map(|&i| with[i].iter().map(|&j| at[j]).collect())
        .collect();
    let mut chosen: Vec<usize> = search(&sorted, &apart, &with)
        .into_iter()
        .map(|k| by[k])
        .collect();
    chosen.sort_unstable();
    chosen
}

/// [`best`] of candidates in the order to search them. Branch and bound,
/// taking each before leaving it out; past [`STEPS`], the best found so
/// far, filled out with any that still fit.
fn search(scores: &[f64], apart: &BTreeSet<(usize, usize)>, with: &[Vec<usize>]) -> Vec<usize> {
    struct Search<'a> {
        scores: &'a [f64],
        with: &'a [Vec<usize>],
        /// Those each is apart from.
        apart: Vec<Vec<usize>>,
        /// Whether what taking each takes holds a pair apart.
        torn: Vec<bool>,
        chosen: Vec<bool>,
        out: Vec<bool>,
        /// How many chosen each is apart from.
        blocked: Vec<usize>,
        best: (f64, Vec<bool>),
        steps: usize,
    }
    impl Search<'_> {
        /// Whether taking `i` keeps every pair apart: what it takes is
        /// neither ruled out nor apart from one chosen or from each other.
        fn fits(&self, i: usize) -> bool {
            !self.torn[i]
                && self.with[i]
                    .iter()
                    .all(|&j| !self.out[j] && self.blocked[j] == 0)
        }
        fn set(&mut self, j: usize, chosen: bool) {
            self.chosen[j] = chosen;
            for k in 0..self.apart[j].len() {
                let k = self.apart[j][k];
                match chosen {
                    true => self.blocked[k] += 1,
                    false => self.blocked[k] -= 1,
                }
            }
        }
        fn take(&mut self, i: usize) -> Vec<usize> {
            let added: Vec<usize> = self.with[i]
                .iter()
                .copied()
                .filter(|&j| !self.chosen[j])
                .collect();
            for &j in &added {
                self.set(j, true);
            }
            added
        }
        fn go(&mut self, i: usize, value: f64) {
            self.steps += 1;
            if self.steps > STEPS {
                return;
            }
            // What is left can add at most the scores of those that still
            // fit.
            let bound: f64 = value
                + (i..self.scores.len())
                    .filter(|&j| !self.chosen[j] && !self.out[j] && self.fits(j))
                    .map(|j| self.scores[j])
                    .sum::<f64>();
            if bound <= self.best.0 {
                return;
            }
            // Past the bound, a set is worth more than the best before
            // it: one worth as much as an earlier one isn't kept.
            if i == self.scores.len() {
                self.best = (value, self.chosen.clone());
                return;
            }
            if self.chosen[i] || self.out[i] {
                return self.go(i + 1, value);
            }
            if self.fits(i) {
                let added = self.take(i);
                let gain: f64 = added.iter().map(|&j| self.scores[j]).sum();
                self.go(i + 1, value + gain);
                for &j in &added {
                    self.set(j, false);
                }
            }
            self.out[i] = true;
            self.go(i + 1, value);
            self.out[i] = false;
        }
    }
    let n = scores.len();
    let mut neighbours = vec![Vec::new(); n];
    for &(a, b) in apart {
        neighbours[a].push(b);
        neighbours[b].push(a);
    }
    let torn = with
        .iter()
        .map(|all| {
            all.iter()
                .any(|&a| all.iter().any(|&b| apart.contains(&(a.min(b), a.max(b)))))
        })
        .collect();
    let mut search = Search {
        scores,
        with,
        apart: neighbours,
        torn,
        chosen: vec![false; n],
        out: vec![false; n],
        blocked: vec![0; n],
        best: (0.0, vec![false; n]),
        steps: 0,
    };
    search.go(0, 0.0);
    // Cut short, the best set may leave room: fill it out.
    let best = search.best.1.clone();
    for (i, chosen) in best.into_iter().enumerate() {
        if chosen && !search.chosen[i] {
            search.set(i, true);
        }
    }
    for i in 0..n {
        if !search.chosen[i] && search.fits(i) {
            search.take(i);
        }
    }
    (0..n).filter(|&i| search.chosen[i]).collect()
}

/// `chosen` in the order to merge them: each after the changes it is
/// stacked on (by `direct`, its direct bases), and otherwise by `place`,
/// its place in review order.
fn order<P: Ord>(
    mut chosen: Vec<u64>,
    place: impl Fn(u64) -> P,
    direct: &HashMap<u64, &[u64]>,
) -> Vec<u64> {
    chosen.sort_by_key(|&n| place(n));
    let mut merge: Vec<u64> = Vec::new();
    while !chosen.is_empty() {
        // The first whose bases are all merged: none still waits.
        let next = chosen
            .iter()
            .position(|n| {
                direct
                    .get(n)
                    .is_none_or(|bases| bases.iter().all(|b| !chosen.contains(b)))
            })
            .unwrap_or(0);
        merge.push(chosen.remove(next));
    }
    merge
}

/// The open changes not considered that conflict with one to merge.
fn rebase(report: &Report, relations: &Relations, plan: &Plan) -> Vec<Rebase> {
    report
        .lanes
        .values()
        .flatten()
        .filter(|n| !plan.considered.contains(n))
        .filter_map(|&number| {
            let with: Vec<With> = plan
                .merge
                .iter()
                .filter_map(|&m| {
                    relations.between(number, m).iter().find_map(|r| match r {
                        Relation::Conflicts { files } => Some(With {
                            number: m,
                            files: files.clone(),
                        }),
                        _ => None,
                    })
                })
                .collect();
            (!with.is_empty()).then_some(Rebase { number, with })
        })
        .collect()
}

/// How the changes `considered` relate, pair by pair.
fn edges(relations: &Relations, considered: &[u64]) -> Vec<Edge> {
    let mut edges = BTreeSet::new();
    for &a in considered {
        for &b in considered {
            for relation in relations.between(a, b) {
                let edge = |kind| Edge {
                    from: a.min(b),
                    to: a.max(b),
                    kind,
                };
                match relation {
                    Relation::StackedOn => {
                        edges.insert(Edge {
                            from: a,
                            to: b,
                            kind: "stacked-on",
                        });
                    }
                    Relation::Conflicts { .. } => {
                        edges.insert(edge("conflicts"));
                    }
                    Relation::Duplicates { .. } => {
                        edges.insert(edge("duplicates"));
                    }
                    Relation::ChangeSameItems { .. } => {
                        edges.insert(edge("change-same-items"));
                    }
                    _ => {}
                }
            }
        }
    }
    edges.into_iter().collect()
}

impl Plan {
    /// Merges the set onto `rev`, a commit, change by change in its order,
    /// from each change's head in `heads`; one that conflicts with those
    /// before it, or whose head isn't known, is left out, with the changes
    /// to merge stacked on it. Then the set is chosen again without those,
    /// as one they kept out may now fit, until it merges.
    pub fn merge_with(
        &mut self,
        report: &Report,
        relations: &Relations,
        merges: &Merges,
        rev: &str,
        heads: &HashMap<u64, String>,
    ) -> Result<()> {
        let bases: HashMap<u64, &[u64]> = report
            .stacks
            .iter()
            .map(|s| (s.number, s.bases.as_slice()))
            .collect();
        // Each round leaves out one more at least, so it ends.
        let mut out: BTreeMap<u64, Why> = BTreeMap::new();
        loop {
            let (_, dropped) = merged(&self.merge, &bases, merges, rev, heads)?;
            if dropped.is_empty() {
                break;
            }
            out.extend(dropped.into_iter().map(|l| (l.number, l.why)));
            *self = choose(
                report,
                relations,
                std::mem::take(&mut self.scope),
                std::mem::take(&mut self.considered),
                &out,
            );
        }
        self.merged = true;
        Ok(())
    }
}

/// `order` merged onto `rev`, change by change, from `heads`: those that
/// merge, in order, and those left out, each with why. A change stacked on
/// one left out (by `bases`, its direct bases) is left out too.
fn merged(
    order: &[u64],
    bases: &HashMap<u64, &[u64]>,
    merges: &Merges,
    rev: &str,
    heads: &HashMap<u64, String>,
) -> Result<(Vec<u64>, Vec<LeftOut>)> {
    let mut at = rev.to_string();
    let mut kept: Vec<u64> = Vec::new();
    let mut dropped: Vec<LeftOut> = Vec::new();
    for &n in order {
        let left = |base: &&u64| dropped.iter().any(|d| d.number == **base);
        if let Some(&base) = bases.get(&n).and_then(|b| b.iter().find(left)) {
            dropped.push(LeftOut {
                number: n,
                why: Why::StackedOn { base },
            });
            continue;
        }
        let Some(head) = heads.get(&n) else {
            dropped.push(LeftOut {
                number: n,
                why: Why::Unread,
            });
            continue;
        };
        match merges.into(&at, head)? {
            Some(merged) => {
                at = merged;
                kept.push(n);
            }
            None => {
                let files = merges.conflicts(&at, head)?.unwrap_or_default();
                dropped.push(LeftOut {
                    number: n,
                    why: Why::Together { files },
                });
            }
        }
    }
    Ok((kept, dropped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::WorkClone;
    use crate::repo::testing::{commit, git, write};

    #[test]
    fn a_set_is_merged_change_by_change_and_what_conflicts_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        let lines = |edit: &[(usize, &str)]| -> String {
            (1..=12)
                .map(|n| {
                    let line = edit.iter().find(|(at, _)| *at == n).map_or("", |e| e.1);
                    format!("line {n}{line}\n")
                })
                .collect()
        };
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "a.txt", &lines(&[]));
        let main = commit(&root, "base");
        let change = |name: &str, from: &str, edit: &[(usize, &str)]| {
            git(&root, &["checkout", "-q", "-B", name, from]);
            write(&root, "a.txt", &lines(edit));
            commit(&root, name)
        };
        // #1 and #2 edit line 2 each their way; #3 is stacked on #2; #4
        // edits line 10; #5's head isn't known.
        let one = change("one", &main, &[(2, " one")]);
        let two = change("two", &main, &[(2, " two")]);
        let three = change("three", &two, &[(2, " two"), (6, " three")]);
        let four = change("four", &main, &[(10, " four")]);
        // #6 is stacked on #5, and edits the line after #5's.
        let five = change("five", &main, &[(7, " five")]);
        let six = change("six", &five, &[(7, " five"), (8, " six")]);
        git(&root, &["checkout", "-q", "main"]);
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let merges = work.merges().unwrap();
        let heads: HashMap<u64, String> = [
            (1, one),
            (2, two),
            (3, three),
            (4, four),
            (6, six),
            (7, five),
        ]
        .into();
        let stacked: &[u64] = &[2];
        let on_seven: &[u64] = &[7];
        let bases: HashMap<u64, &[u64]> = [(3, stacked), (6, on_seven)].into();
        let (kept, dropped) = merged(&[1, 2, 3, 4, 5], &bases, &merges, &main, &heads).unwrap();
        assert_eq!(kept, [1, 4]);
        let dropped: Vec<(u64, Why)> = dropped.into_iter().map(|l| (l.number, l.why)).collect();
        assert_eq!(
            dropped,
            [
                (
                    2,
                    Why::Together {
                        files: vec!["a.txt".into()]
                    }
                ),
                (3, Why::StackedOn { base: 2 }),
                (5, Why::Unread),
            ]
        );
        // In another order, #2 and the change stacked on it merge, and #1
        // is left out.
        let (kept, dropped) = merged(&[2, 3, 4, 1], &bases, &merges, &main, &heads).unwrap();
        assert_eq!(kept, [2, 3, 4]);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].number, 1);
        // A change stacked on one merged before it merges onto it, though
        // it edits beside it.
        let (kept, dropped) = merged(&[7, 6, 1], &bases, &merges, &main, &heads).unwrap();
        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(kept, [7, 6, 1]);
    }

    fn apart(pairs: &[(usize, usize)]) -> BTreeSet<(usize, usize)> {
        pairs.iter().copied().collect()
    }

    fn alone(n: usize) -> Vec<Vec<usize>> {
        (0..n).map(|i| vec![i]).collect()
    }

    #[test]
    fn a_change_is_merged_after_the_changes_it_is_stacked_on() {
        // #1 is first in review order, but is stacked on #3, which is
        // stacked on #2; #5 is stacked on #6, which isn't chosen.
        let on_three: &[u64] = &[3];
        let on_two: &[u64] = &[2];
        let on_six: &[u64] = &[6];
        let direct: HashMap<u64, &[u64]> = [(1, on_three), (3, on_two), (5, on_six)].into();
        assert_eq!(order(vec![4, 3, 2, 1, 5], |n| n, &direct), [2, 3, 1, 4, 5]);
    }

    #[test]
    fn the_set_worth_most_beats_the_greedy_one() {
        // #0 conflicts with each of three others worth less each, but more
        // together.
        let scores = [10.0, 4.0, 4.0, 4.0];
        let chosen = best(&scores, &apart(&[(0, 1), (0, 2), (0, 3)]), &alone(4));
        assert_eq!(chosen, [1, 2, 3]);
        // Worth more alone, it is the set.
        let scores = [13.0, 4.0, 4.0, 4.0];
        let chosen = best(&scores, &apart(&[(0, 1), (0, 2), (0, 3)]), &alone(4));
        assert_eq!(chosen, [0]);
    }

    #[test]
    fn a_stacked_change_comes_with_its_bases_or_not_at_all() {
        // #1 is stacked on #2, which conflicts with #0.
        let with = vec![vec![0], vec![2, 1], vec![2]];
        let chosen = best(&[5.0, 4.0, 2.0], &apart(&[(0, 2)]), &with);
        assert_eq!(chosen, [1, 2]);
        let chosen = best(&[7.0, 4.0, 2.0], &apart(&[(0, 2)]), &with);
        assert_eq!(chosen, [0]);
        // A base that conflicts with the change stacked on it can't be.
        let chosen = best(&[1.0, 4.0, 2.0], &apart(&[(1, 2)]), &with);
        assert_eq!(chosen, [0, 2]);
    }

    #[test]
    fn why_a_change_is_left_out_is_said_with_its_links() {
        let link = |n: u64| format!("[{n}]");
        let file = |f: &str| format!("`{f}`");
        let files = |n: usize| (1..=n).map(|i| format!("f{i}")).collect::<Vec<_>>();
        let said: Vec<String> = [
            Why::Draft,
            Why::Waiting {
                reasons: vec!["awaiting-author".into(), "WIP".into()],
            },
            Why::ConflictsWithRev,
            Why::SameWork { with: 2 },
            Why::Conflicts {
                with: 3,
                files: files(3),
            },
            Why::StackedOn { base: 4 },
            Why::Together { files: files(5) },
            Why::Together { files: Vec::new() },
            Why::Unread,
        ]
        .iter()
        .map(|why| why.describe(&link, &file))
        .collect();
        assert_eq!(
            said,
            [
                "a draft",
                "waiting (awaiting-author, WIP)",
                "conflicts with the revision, so needs a rebase first",
                "the same work as [2]",
                "conflicts with [3] in `f1`, `f2`, `f3`",
                "stacked on [4], which isn't merged",
                "merges with each before it, but not with them all merged, in `f1`, `f2`, `f3` \
                 and 2 more",
                "merges with each before it, but not with them all merged, in files git didn't \
                 name",
                "its head isn't in the work clone",
            ]
        );
    }

    #[test]
    fn of_sets_worth_as_much_the_one_found_first_is_kept() {
        // #0 alone is worth as much as #1 and #2: fewer to merge, and
        // found first, the highest score first.
        let chosen = best(&[2.0, 1.0, 1.0], &apart(&[(0, 1), (0, 2)]), &alone(3));
        assert_eq!(chosen, [0]);
        // Of two worth as much that conflict, the earlier.
        assert_eq!(best(&[1.0, 1.0], &apart(&[(0, 1)]), &alone(2)), [0]);
        assert_eq!(best(&[1.0, 2.0, 1.0], &apart(&[(0, 2)]), &alone(3)), [0, 1]);
    }

    #[test]
    fn changes_worth_nothing_are_still_merged_when_they_fit() {
        let chosen = best(&[0.0, 0.0, 2.0], &apart(&[(0, 2)]), &alone(3));
        assert_eq!(chosen, [1, 2]);
        let chosen = best(&[0.0, 0.0], &apart(&[]), &alone(2));
        assert_eq!(chosen, [0, 1]);
    }

    #[test]
    fn a_set_with_nothing_apart_takes_every_change() {
        let chosen = best(&[3.0, 2.0, 1.0], &apart(&[]), &alone(3));
        assert_eq!(chosen, [0, 1, 2]);
        assert!(best(&[], &apart(&[]), &[]).is_empty());
    }

    #[test]
    fn cut_short_the_search_keeps_a_full_set() {
        // A ring of 60, each apart from the next: past the step limit, the
        // set is still one that keeps every pair apart and has no room.
        let n = 60;
        let ring: Vec<(usize, usize)> = (0..n)
            .map(|i| (i.min((i + 1) % n), i.max((i + 1) % n)))
            .collect();
        let apart = apart(&ring);
        let scores: Vec<f64> = (0..n).map(|i| 1.0 + (i % 7) as f64).collect();
        let chosen = best(&scores, &apart, &alone(n));
        // It is worth at least the greedy set, the highest score first.
        let mut greedy: Vec<usize> = Vec::new();
        let mut by_score: Vec<usize> = (0..n).collect();
        by_score.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then(a.cmp(&b)));
        for i in by_score {
            if greedy
                .iter()
                .all(|&g| !apart.contains(&(i.min(g), i.max(g))))
            {
                greedy.push(i);
            }
        }
        let worth = |set: &[usize]| set.iter().map(|&i| scores[i]).sum::<f64>();
        assert!(
            worth(&chosen) >= worth(&greedy),
            "{} < {}",
            worth(&chosen),
            worth(&greedy)
        );
        for (i, &a) in chosen.iter().enumerate() {
            for &b in &chosen[i + 1..] {
                assert!(!apart.contains(&(a, b)), "{a} and {b}");
            }
        }
        for i in 0..n {
            if !chosen.contains(&i) {
                assert!(
                    chosen
                        .iter()
                        .any(|&c| apart.contains(&(i.min(c), i.max(c)))),
                    "room for {i}"
                );
            }
        }
    }
}
