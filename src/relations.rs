//! How open changes relate to one another, each relation with its evidence:
//! one is stacked on the other, they look like the same work, they conflict,
//! they fix the same issue, change the same items, or bump the same
//! dependency. All of it is in the report already; this puts it by pair, so
//! that `related` can answer "what open work touches this?" for a branch or
//! a pull request, and a view can show how several relate at once.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::order::Lane;
use crate::report::{ChangeReport, Report};
use crate::workgraph::{Evidence, FileItem};

/// One way a change relates to another, from the first one's side. The
/// order is their weight: the first say most about what to do.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Relation {
    /// It holds the other's commits: the other merges first.
    StackedOn,
    /// The other holds its commits.
    BaseOf,
    /// They look like the same work.
    Duplicates { evidence: Vec<Evidence> },
    /// Each merges cleanly onto the revision, but not with the other: they
    /// conflict in these files.
    Conflicts { files: Vec<String> },
    /// Both fix these issues.
    FixSameIssues { issues: Vec<u64> },
    /// Both change these items, so merging one may make the other conflict.
    ChangeSameItems { items: Vec<FileItem> },
    /// Both bump this dependency, and in these manifests both: they change
    /// the same line there. With none, the versions may still need to
    /// agree.
    BumpSameDependency {
        name: String,
        manifests: Vec<String>,
    },
}

impl Relation {
    /// Its name, as JSON gives it.
    pub fn kind(&self) -> &'static str {
        match self {
            Relation::StackedOn => "stacked-on",
            Relation::BaseOf => "base-of",
            Relation::Duplicates { .. } => "duplicates",
            Relation::Conflicts { .. } => "conflicts",
            Relation::FixSameIssues { .. } => "fix-same-issues",
            Relation::ChangeSameItems { .. } => "change-same-items",
            Relation::BumpSameDependency { .. } => "bump-same-dependency",
        }
    }

    /// Its place in the order of weight.
    fn weight(&self) -> usize {
        match self {
            Relation::StackedOn => 0,
            Relation::BaseOf => 1,
            Relation::Duplicates { .. } => 2,
            Relation::Conflicts { .. } => 3,
            Relation::FixSameIssues { .. } => 4,
            Relation::ChangeSameItems { .. } => 5,
            Relation::BumpSameDependency { .. } => 6,
        }
    }
}

/// The relations among the open changes of a report, by ordered pair.
#[derive(Debug, Default)]
pub struct Relations {
    pairs: BTreeMap<(u64, u64), Vec<Relation>>,
}

impl Relations {
    pub fn new(report: &Report) -> Relations {
        let mut relations = Relations::default();
        for stack in &report.stacks {
            for &base in &stack.bases {
                relations.add(stack.number, base, Relation::StackedOn);
                relations.add(base, stack.number, Relation::BaseOf);
            }
        }
        for duplicate in &report.duplicates {
            relations.both(
                duplicate.pair,
                Relation::Duplicates {
                    evidence: duplicate.evidence.clone(),
                },
            );
        }
        for conflict in &report.conflicts.pairs {
            relations.both(
                conflict.pair,
                Relation::Conflicts {
                    files: conflict.files.clone(),
                },
            );
        }
        // By issue of the repository, the changes that fix it, whether the
        // issue is open or not.
        let mut fixed: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
        for change in &report.changes {
            for fix in &change.votes.through {
                if fix.issue.repo == report.repository {
                    fixed
                        .entry(fix.issue.number)
                        .or_default()
                        .insert(change.number);
                }
            }
        }
        let mut issues: BTreeMap<(u64, u64), Vec<u64>> = BTreeMap::new();
        for (issue, fixes) in fixed {
            for &a in &fixes {
                for &b in fixes.range(a + 1..) {
                    issues.entry((a, b)).or_default().push(issue);
                }
            }
        }
        for (pair, mut issues) in issues {
            issues.sort_unstable();
            relations.both(pair, Relation::FixSameIssues { issues });
        }
        for overlap in &report.overlaps {
            relations.both(
                overlap.pair,
                Relation::ChangeSameItems {
                    items: overlap.items.clone(),
                },
            );
        }
        // By dependency, each change that bumps it and where: in every
        // manifest, though a change may take it to one version here and
        // another there.
        let mut bumps: BTreeMap<&str, BTreeMap<u64, BTreeSet<&str>>> = BTreeMap::new();
        for change in &report.changes {
            for bump in &change.bumps {
                bumps
                    .entry(bump.name.as_str())
                    .or_default()
                    .entry(change.number)
                    .or_default()
                    .extend(bump.manifests.iter().map(String::as_str));
            }
        }
        for (name, changes) in bumps {
            let changes: Vec<(u64, BTreeSet<&str>)> = changes.into_iter().collect();
            for (i, (a, in_a)) in changes.iter().enumerate() {
                for (b, in_b) in &changes[i + 1..] {
                    let manifests = in_a.intersection(in_b).map(|m| m.to_string()).collect();
                    let relation = Relation::BumpSameDependency {
                        name: name.to_string(),
                        manifests,
                    };
                    relations.both((*a.min(b), *a.max(b)), relation);
                }
            }
        }
        for list in relations.pairs.values_mut() {
            list.sort_by_key(Relation::weight);
        }
        relations
    }

    fn add(&mut self, from: u64, to: u64, relation: Relation) {
        if from != to {
            self.pairs.entry((from, to)).or_default().push(relation);
        }
    }

    fn both(&mut self, (a, b): (u64, u64), relation: Relation) {
        self.add(b, a, relation.clone());
        self.add(a, b, relation);
    }

    /// How `a` relates to `b`, weightiest first.
    pub fn between(&self, a: u64, b: u64) -> &[Relation] {
        self.pairs.get(&(a, b)).map_or(&[], Vec::as_slice)
    }

    /// The changes `number` relates to, each with how: those it relates to
    /// most weightily first, then in review order.
    pub fn of<'a>(&'a self, number: u64, report: &Report) -> Vec<(u64, &'a [Relation])> {
        let mut related: Vec<(u64, &[Relation])> = self
            .pairs
            .range((number, 0)..=(number, u64::MAX))
            .map(|(&(_, other), relations)| (other, relations.as_slice()))
            .collect();
        let place = |n: u64| {
            report
                .change(n)
                .map_or((Lane::Careful, usize::MAX), |c| (c.lane, c.rank))
        };
        related.sort_by_key(|&(other, relations)| {
            let weight = relations.first().map_or(usize::MAX, Relation::weight);
            (weight, place(other), other)
        });
        related
    }
}

/// What `related` says, as JSON: for each change asked about, where the
/// report places it, and the open changes it relates to.
#[derive(Debug, Serialize)]
pub struct Related<'a> {
    pub repository: &'a str,
    pub rev: &'a str,
    pub commit: &'a str,
    /// The branch asked about, if one was: it is change #0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<&'a Branch>,
    pub changes: Vec<Asked<'a>>,
}

/// A branch asked about, as the pull request it would open.
#[derive(Debug, Clone, Serialize)]
pub struct Branch {
    /// As given: a branch, or a commit.
    pub name: String,
    pub head: String,
    pub commits: usize,
    /// The open pull request it is checked in place of: one it is the
    /// branch of, with commits on top, or the one `--instead-of` names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_place_of: Option<u64>,
}

/// A change asked about.
#[derive(Debug, Serialize)]
pub struct Asked<'a> {
    /// Everything the report says of it: lane and place, risk, size,
    /// reach and blast radius, and the checks it breaks.
    pub change: &'a ChangeReport,
    /// How many changes its lane holds.
    pub in_lane: usize,
    pub related: Vec<Other<'a>>,
}

/// An open change one asked about relates to.
#[derive(Debug, Serialize)]
pub struct Other<'a> {
    pub number: u64,
    pub title: &'a str,
    pub url: &'a str,
    pub draft: bool,
    pub lane: Lane,
    /// Its place in its lane's review order, from 1.
    pub rank: usize,
    /// Its own votes, and those of the open issues it fixes.
    pub votes: u64,
    /// About how long it takes to review.
    pub hours: f64,
    pub relations: &'a [Relation],
}

impl<'a> Related<'a> {
    /// What the report and `relations` say of `numbers`, each a change the
    /// report holds.
    pub fn new(
        report: &'a Report,
        relations: &'a Relations,
        numbers: &[u64],
        branch: Option<&'a Branch>,
    ) -> Related<'a> {
        let changes = numbers
            .iter()
            .filter_map(|&number| report.change(number))
            .map(|change| Asked {
                change,
                in_lane: report.lanes.get(&change.lane).map_or(0, Vec::len),
                related: relations
                    .of(change.number, report)
                    .into_iter()
                    .filter_map(|(other, relations)| {
                        let c = report.change(other)?;
                        Some(Other {
                            number: other,
                            title: &c.title,
                            url: &c.url,
                            draft: c.draft,
                            lane: c.lane,
                            rank: c.rank,
                            votes: c.votes.own + c.votes.inherited(),
                            hours: c.size.hours,
                            relations,
                        })
                    })
                    .collect(),
            })
            .collect();
        Related {
            repository: &report.repository,
            rev: &report.rev,
            commit: &report.commit,
            branch,
            changes,
        }
    }
}
