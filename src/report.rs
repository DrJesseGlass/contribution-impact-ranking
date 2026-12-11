//! The report: each change with its types, reach, scores and lane, and the
//! edges between changes, built once from the snapshot and the work
//! clone's facts. `analyze` prints it as text; `report` writes it as HTML,
//! CSV and JSON. Every format shows the same parts, so a ranking can be
//! explained from any of them.

mod csv;
mod html;
mod related;
mod text;
mod together;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;
use jiff::Timestamp;
use serde::Serialize;

use crate::checks::{Check, Checker, Subject};
use crate::classify::{Classifier, Touch};
use crate::codegraph::CodeGraph;
use crate::config::{Rank, Stacks, Waiting};
use crate::conflicts::Conflicts;
use crate::fixes::{Finder, How};
use crate::fixtures::to_ascii_json;
use crate::local::Gathered;
use crate::manifest::Bump;
use crate::model::{Item, ItemKind, ItemState};
use crate::order::{self, Candidate, Lane};
use crate::problems::{self, Problem};
use crate::repeats::Repeats;
use crate::repo::Facts;
use crate::scores::{self, Own, Risk, Scorer, Size, Votes};
use crate::topics::Topics;
use crate::workgraph::{self, Duplicate, Overlap, Stack, Work};

pub use csv::csv;
pub use html::html;
pub use related::related_text;
pub use text::text;
pub use together::{built_text, merge_message, together_text};

#[derive(Debug, Serialize)]
pub struct Report {
    /// `owner/name`.
    pub repository: String,
    /// The revision changes are compared with, as given, and its commit.
    pub rev: String,
    pub commit: String,
    /// When the snapshot was last brought up to date.
    pub synced_at: Option<Timestamp>,
    /// End points of each kind at the commit.
    pub endpoints: BTreeMap<String, usize>,
    /// The changes reported, newest first.
    pub changes: Vec<ChangeReport>,
    /// Per topic, how many reported changes and issues it holds; topics
    /// that hold none are left out.
    pub topics: Vec<TopicCount>,
    /// How many have no topic.
    pub no_topic: Tally,
    /// Open issues a reported change fixes, by number.
    pub issues: Vec<IssueReport>,
    /// Every open issue in the snapshot, fixed by a change or not.
    pub open_issues: usize,
    /// Those issues as problems: issues that share a fix and name the same
    /// thing are one.
    pub problems: Vec<Problem>,
    /// Each dependency reported changes bump, those bumped by the most
    /// changes first.
    pub bumped: Vec<Bumped>,
    /// How many changes' facts were compared for the edges below. Edges
    /// are found among every open change, not only the reported ones.
    pub compared: usize,
    pub stacks: Vec<Stack>,
    pub series: Vec<Vec<u64>>,
    pub overlaps: Vec<Overlap>,
    /// What `git merge-tree` says of them, onto the revision and together.
    pub conflicts: Conflicts,
    /// Code repeated at the revision, each family with the open changes
    /// that edit a copy.
    pub repeats: Repeats,
    /// The code graph at the revision, with the blast radius of each
    /// reported change: how it reaches each end point.
    pub graph: CodeGraph,
    pub duplicates: Vec<Duplicate>,
    pub clusters: Vec<Vec<u64>>,
    /// The exponents of the factors a change's score multiplies.
    pub rank_weights: Rank,
    /// Each lane's changes in review order: every open change, and the
    /// ones reported, so that a change's place is the same whichever are
    /// reported. A lane may hold changes that aren't reported.
    pub lanes: BTreeMap<Lane, Vec<u64>>,
    /// What couldn't be found out, one line each.
    pub warnings: Vec<String>,
    /// Effective lines one review covers, for the size check.
    pub one_review: f64,
    /// Effective lines an hour of review covers, for the review times.
    pub lines_per_hour: f64,
    /// The target's rules for risk and lanes, which the page states.
    pub rules: Rules,
    /// Which changes to merge together, of each lane's first few and each
    /// topic's: set by `report`, with git, after the report is built.
    pub together: Vec<crate::together::Plan>,
    /// Plans' sets built (`report --built`), each shown with its plan.
    pub built: Vec<crate::fork::Picked>,
}

/// The rules of the target's config that set a change's tier and lane, as
/// the page explains them.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Rules {
    /// Every type a change can have, in the config's order.
    pub types: Vec<String>,
    /// Patterns of the files a change to which is high risk.
    pub careful: Vec<String>,
    /// The share of a kind's end points a change edits, and at least three,
    /// to be high risk.
    pub wide: f64,
    /// Lines of shared source at most, for high risk with tests to be
    /// lowered, and for low types to be low.
    pub small: u64,
    /// Types that alone make a change low risk.
    pub low_types: Vec<String>,
    /// End point kinds other code runs on: their lines are shared source.
    pub depended_on: Vec<String>,
    /// Types never reviewed in a batch, so never in the fast lane.
    pub unbatched: Vec<String>,
    /// What makes a change wait, in the waiting lane.
    #[serde(skip_serializing_if = "waits_for_nothing")]
    pub waiting: Waiting,
    /// The phrases a description declares the changes it is built on with.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub declared: Vec<String>,
}

fn waits_for_nothing(waiting: &Waiting) -> bool {
    !waiting.any()
}

#[derive(Debug, Serialize)]
pub struct ChangeReport {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub author: Option<String>,
    pub draft: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub additions: u64,
    pub deletions: u64,
    /// The files the source lists, and how many the change has: fewer
    /// listed makes reach partial.
    pub files_listed: usize,
    pub file_count: u64,
    pub types: Vec<TypeReport>,
    pub machines: Vec<String>,
    pub topics: Vec<TopicTag>,
    /// By kind, the end points it adds and edits, and those it reaches
    /// through references to the code it edits.
    pub reach: BTreeMap<String, Touched>,
    /// Lean only: the modules that import those it edits, directly or not,
    /// as [`crate::codegraph::Radius::downstream`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downstream: Option<usize>,
    /// Changed files in no end point.
    pub shared_files: Vec<String>,
    pub size: Size,
    /// Size and risk are of its own commits, for a stacked change.
    pub own_commits: bool,
    /// The source listed fewer files than it has, so size is a floor.
    pub partial: bool,
    pub risk: Risk,
    pub votes: Votes,
    /// Why it isn't ready for review (see [`Waiting::reasons`]): it is in
    /// the waiting lane when this is not empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<String>,
    pub lane: Lane,
    /// Its place in its lane's review order ([`Report::lanes`]), from 1.
    pub rank: usize,
    /// A draft with a ready change after it in its lane, reported or not:
    /// a change stacked on it, or its cluster, took it there. Drafts
    /// otherwise go after ready changes.
    pub ahead_of_ready: bool,
    /// What its place comes from: see [`order::score`].
    pub score: f64,
    /// The branch it lands on, when it isn't the revision's: it targets
    /// it, or a change that lands there. It is compared with that branch,
    /// and with the changes that land on it too.
    pub branch: Option<String>,
    /// The open changes it conflicts with: each merges cleanly onto the
    /// revision, as it does, but not together with it.
    pub conflicts: Vec<u64>,
    /// It doesn't merge cleanly onto the revision, or onto the branch it
    /// lands on, so its conflicts with others aren't known.
    pub conflicts_with_rev: bool,
    /// The copies of repeated code it replaces with a shared version, as
    /// [`crate::repeats::ChangeCopies::replaced`] counts them; which they
    /// are is in [`Report::repeats`].
    pub replaced: usize,
    /// Its duplicate cluster, as an index into [`Report::clusters`].
    pub cluster: Option<usize>,
    /// Open changes stacked directly on it.
    pub base_of: Vec<u64>,
    /// The dependencies it requires another version of.
    pub bumps: Vec<BumpReport>,
    /// For a change with bumps, the files it changes that are not Cargo
    /// manifests: what it does besides the bump.
    pub beyond_manifests: usize,
    /// The principle checks it breaks, in the order of
    /// [`crate::checks::NAMES`].
    pub checks: Vec<Check>,
}

/// A dependency a change bumps, with the manifests it bumps it in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BumpReport {
    pub name: String,
    pub from: String,
    pub to: String,
    /// What the revision compared with requires now.
    pub now: Option<String>,
    pub manifests: Vec<String>,
}

/// The changes that bump one dependency. Two that bump it in the same
/// manifest conflict, as each changes the same line; in different
/// manifests they don't, though the versions may need to agree.
#[derive(Debug, Serialize)]
pub struct Bumped {
    pub name: String,
    /// In review order: by lane, then place.
    pub changes: Vec<u64>,
    /// The manifests that more than one of them bumps it in.
    pub conflicts: Vec<String>,
}

impl ChangeReport {
    /// What it is compared with: the branch it lands on, or `rev`.
    pub fn compared_with<'a>(&'a self, rev: &'a str) -> &'a str {
        self.branch.as_deref().unwrap_or(rev)
    }

    pub fn has_topic(&self, name: &str) -> bool {
        self.topics.iter().any(|t| t.name == name)
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Touched {
    pub added: Vec<String>,
    pub edited: Vec<String>,
    /// Those whose code refers to code it edits, directly or through
    /// other code, that it doesn't add or edit: see [`Report::graph`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reached: Vec<String>,
    /// Of those it edits, how many the revision has since removed or
    /// renamed.
    #[serde(skip)]
    pub gone: usize,
}

impl Touched {
    /// Its blast radius in the end points of the revision: those it edits
    /// that the revision has, and those it reaches.
    pub fn radius(&self) -> usize {
        self.edited.len() - self.gone + self.reached.len()
    }
}

#[derive(Debug, Serialize)]
pub struct TypeReport {
    pub name: String,
    /// The end point kind it adds, for an `adds` type.
    pub adds: Option<String>,
    /// What else an `adds` type changes besides the addition, by end point
    /// or else by top-level directory, the largest group first.
    pub also_changes: Vec<Group>,
}

#[derive(Debug, Serialize)]
pub struct Group {
    pub label: String,
    /// The label is an end point, not a directory.
    pub endpoint: bool,
    pub paths: Vec<String>,
}

/// A topic of a change: from its own rules, or from issues it fixes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TopicTag {
    pub name: String,
    /// The fixed issues it comes from, when the change's own rules don't
    /// give it.
    pub from: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TopicCount {
    pub name: String,
    pub changes: usize,
    /// Issues with the topic, or fixed by a change with it.
    pub issues: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Tally {
    pub changes: usize,
    pub issues: usize,
}

#[derive(Debug, Serialize)]
pub struct IssueReport {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub votes: u64,
    /// From its own rules. It is also shown under the topics of the
    /// changes that fix it: see [`Report::issue_topics`].
    pub topics: Vec<String>,
    /// The reported changes that fix it, and how each was found.
    pub fixed_by: Vec<(u64, How)>,
    /// Its problem, as an index into [`Report::problems`].
    pub problem: usize,
}

/// What a report is built from.
pub struct Inputs<'a> {
    pub repo: &'a str,
    pub rev: &'a str,
    pub commit: &'a str,
    pub synced_at: Option<Timestamp>,
    pub classifier: &'a Classifier,
    pub scorer: &'a Scorer,
    pub topics: &'a Topics,
    /// Types never reviewed in a batch (`[lanes] unbatched`).
    pub unbatched: &'a [String],
    /// What makes a change wait (`[lanes.waiting]`).
    pub waiting: &'a Waiting,
    /// How descriptions declare stacks (`[stacks]`).
    pub stacks: &'a Stacks,
    /// The exponents of the review order's factors (`[rank]`).
    pub rank: &'a Rank,
    /// Every stored item of the repository, changes and issues.
    pub items: &'a [Item],
    /// The changes to report: these, in any state, or every open one.
    pub numbers: &'a [u64],
    /// Facts for [`related`] changes.
    pub gathered: &'a Gathered,
    /// Code repeated at the revision.
    pub repeats: &'a Repeats,
    /// The code graph at the revision.
    pub graph: &'a CodeGraph,
}

/// Whether `item` is one of the changes to report.
fn reported(item: &Item, numbers: &[u64]) -> bool {
    item.kind == ItemKind::Change
        && if numbers.is_empty() {
            item.state == ItemState::Open
        } else {
            numbers.contains(&item.number)
        }
}

/// Whether `path` is a Cargo manifest or lock file.
fn is_manifest(path: &str) -> bool {
    matches!(path.rsplit('/').next(), Some("Cargo.toml" | "Cargo.lock"))
}

/// The dependencies a change bumps, by its facts, one entry for each bump
/// with the manifests it is in; and with any, how many files it changes
/// that are not manifests.
fn bumps_of(facts: Option<&Facts>) -> (Vec<BumpReport>, usize) {
    let Some(facts) = facts else {
        return (Vec::new(), 0);
    };
    let mut bumps: BTreeMap<&Bump, Vec<String>> = BTreeMap::new();
    for file in &facts.files {
        for bump in &file.bumps {
            bumps.entry(bump).or_default().push(file.path.clone());
        }
    }
    if bumps.is_empty() {
        return (Vec::new(), 0);
    }
    let beyond = facts.files.iter().filter(|f| !is_manifest(&f.path)).count();
    let bumps = bumps
        .into_iter()
        .map(|(bump, manifests)| BumpReport {
            name: bump.name.clone(),
            from: bump.from.clone(),
            to: bump.to.clone(),
            now: bump.now.clone(),
            manifests,
        })
        .collect();
    (bumps, beyond)
}

/// The dependencies `changes` bump, each with the changes that bump it in
/// review order, those with the most changes first.
fn bumped(changes: &[ChangeReport]) -> Vec<Bumped> {
    let mut by_name: BTreeMap<&str, Vec<&ChangeReport>> = BTreeMap::new();
    for change in changes {
        let names: BTreeSet<&str> = change.bumps.iter().map(|b| b.name.as_str()).collect();
        for name in names {
            by_name.entry(name).or_default().push(change);
        }
    }
    let mut bumped: Vec<Bumped> = by_name
        .into_iter()
        .map(|(name, mut changes)| {
            changes.sort_by_key(|c| (c.lane, c.rank));
            let manifests = changes.iter().map(|c| {
                c.bumps
                    .iter()
                    .filter(|b| b.name == name)
                    .flat_map(|b| b.manifests.iter().map(String::as_str))
                    .collect::<BTreeSet<&str>>()
            });
            Bumped {
                name: name.to_string(),
                changes: changes.iter().map(|c| c.number).collect(),
                conflicts: shared(manifests),
            }
        })
        .collect();
    bumped.sort_by_key(|b| std::cmp::Reverse(b.changes.len()));
    bumped
}

/// The manifests in more than one of `each`.
fn shared<'a>(each: impl IntoIterator<Item = BTreeSet<&'a str>>) -> Vec<String> {
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for manifests in each {
        for manifest in manifests {
            *seen.entry(manifest).or_default() += 1;
        }
    }
    seen.into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(manifest, _)| manifest.to_string())
        .collect()
}

/// The changes whose facts a report needs: every open one, since edges
/// are found among them all, and the ones reported.
pub fn related<'a>(items: &'a [Item], numbers: &[u64]) -> Vec<&'a Item> {
    items
        .iter()
        .filter(|item| {
            item.kind == ItemKind::Change
                && (item.state == ItemState::Open || reported(item, numbers))
        })
        .collect()
}

impl Report {
    pub fn build(inputs: &Inputs) -> Report {
        let Inputs {
            repo,
            classifier,
            scorer,
            topics,
            gathered,
            ..
        } = *inputs;
        // Every related change is scored and placed in its lane, so a
        // reported change's place doesn't depend on which others are.
        let mut related_changes = related(inputs.items, inputs.numbers);
        related_changes.sort_by_key(|item| std::cmp::Reverse(item.number));
        let issues: HashMap<u64, &Item> = inputs
            .items
            .iter()
            .filter(|item| item.kind == ItemKind::Issue)
            .map(|issue| (issue.number, issue))
            .collect();
        let changes: HashMap<u64, &Item> = related(inputs.items, inputs.numbers)
            .into_iter()
            .map(|item| (item.number, item))
            .collect();

        // Changes that land on different branches never merge into one,
        // so a change is compared only with those that land on its own: a
        // backport holds the same patches as the change it backports, and
        // says it fixes the same issue, but is neither stacked on it nor
        // the same work.
        let branch = |n: u64| gathered.branch(n);
        // The changes compared that each declares itself built on.
        let finder = Finder::new(repo);
        let declared: workgraph::Declared = changes
            .values()
            .filter_map(|item| {
                let bases: BTreeSet<u64> = finder
                    .declared(&item.body, &inputs.stacks.phrases)
                    .into_iter()
                    .filter(|base| *base != item.number && changes.contains_key(base))
                    .collect();
                (!bases.is_empty()).then(|| (item.number, bases.into_iter().collect()))
            })
            .collect();
        let mut by_branch: BTreeMap<Option<&str>, Vec<&Facts>> = BTreeMap::new();
        for facts in &gathered.facts {
            by_branch
                .entry(branch(facts.number))
                .or_default()
                .push(facts);
        }
        let mut stacks: Vec<Stack> = by_branch
            .values()
            .flat_map(|facts| workgraph::stacks_of(facts, &declared))
            .collect();
        let at: HashMap<u64, usize> = gathered
            .facts
            .iter()
            .enumerate()
            .map(|(i, f)| (f.number, i))
            .collect();
        stacks.sort_by_key(|stack| at[&stack.number]);
        let series = workgraph::series(&stacks);
        // A change and one it is stacked on, declared or by commits, don't
        // conflict or overlap: merging the base first settles what they
        // share, as conflicts already take for a stack by commits.
        let stacked = workgraph::stacked_pairs(&stacks);
        let conflicts = Conflicts {
            with_rev: gathered.conflicts.with_rev.clone(),
            pairs: (gathered.conflicts.pairs.iter())
                .filter(|conflict| !stacked.contains(&conflict.pair))
                .cloned()
                .collect(),
        };
        let works: Vec<Work> = gathered
            .facts
            .iter()
            .filter_map(|facts| {
                let item = changes.get(&facts.number)?;
                Some(Work {
                    facts,
                    title: &item.title,
                    closes: item.change.as_ref().map_or(&[], |change| &change.closes),
                    declares: declared.get(&facts.number).map_or(&[], Vec::as_slice),
                })
            })
            .collect();
        // An overlap is of two changes alone, so those across branches
        // are left out; duplicates are found on each branch by itself.
        let mut overlaps = workgraph::overlaps(&gathered.facts);
        overlaps.retain(|overlap| {
            branch(overlap.pair.0) == branch(overlap.pair.1) && !stacked.contains(&overlap.pair)
        });
        let duplicates = workgraph::duplicates_by(&works, branch);
        let clusters = workgraph::clusters(&duplicates);

        let checker = Checker {
            repo,
            classifier,
            one_review: scorer.one_review(),
            duplicates: &duplicates,
            changes: &changes,
            issues: &issues,
            repeats: inputs.repeats,
        };
        let mut issue_topics: HashMap<u64, Vec<String>> = HashMap::new();
        let mut topics_of_issue = |number: u64| -> Vec<String> {
            issue_topics
                .entry(number)
                .or_insert_with(|| topics.of(issues[&number], &[], &[]))
                .clone()
        };
        let mut reports = Vec::new();
        let at_rev = classifier.endpoints();
        for &item in &related_changes {
            let current = gathered.current(item.number);
            let classification = classifier.classify_with(item, current);
            let machines = gathered
                .facts(item.number)
                .map_or_else(Vec::new, |facts| classifier.machines(facts));
            // Scores are judged on the revision the classification is: a
            // moved head's stack and facts describe a newer one, so they are
            // left out and the snapshot's files stand.
            // A change declared built on others whose commits it doesn't
            // hold has only its own: its diff is its size, which summing
            // its commits would overstate where they change a line twice.
            let stack = stacks.iter().find(|stack| {
                stack.number == item.number
                    && current.is_some_and(|facts| stack.new_commits < facts.commits.len())
            });
            let own = Own::of(item, stack);
            let risk = scorer.risk(classifier, &own, &classification, current);
            let fixes = finder.fixes(item, |number| issues.contains_key(&number));
            let votes = scores::votes(item, &fixes, |issue| {
                (issue.repo == repo)
                    .then(|| issues.get(&issue.number).copied())
                    .flatten()
            });
            let mut reach: BTreeMap<String, Touched> = BTreeMap::new();
            for (kind, endpoints) in &classification.reach.endpoints {
                let touched = reach.entry(kind.clone()).or_default();
                let listed = at_rev.get(kind.as_str()).copied().unwrap_or_default();
                for (endpoint, touch) in endpoints {
                    match touch {
                        Touch::Adds => touched.added.push(endpoint.clone()),
                        Touch::Edits => {
                            touched.gone += usize::from(!listed.contains(endpoint));
                            touched.edited.push(endpoint.clone());
                        }
                    }
                }
            }
            // A moved head's radius is of code the snapshot's files, which
            // the rest is built from, don't show.
            let radius = inputs.graph.of(item.number).filter(|_| current.is_some());
            for (kind, points) in radius.map_or(&BTreeMap::new(), |r| &r.reached) {
                let touched = reach.entry(kind.clone()).or_default();
                for point in points.keys() {
                    if !touched.added.contains(point) && !touched.edited.contains(point) {
                        touched.reached.push(point.clone());
                    }
                }
            }
            let types = classification
                .types
                .iter()
                .map(|t| TypeReport {
                    name: t.name.clone(),
                    adds: t.adds.clone(),
                    also_changes: groups(classifier, &t.also_changes),
                })
                .collect();
            let type_names: Vec<&str> = classification
                .types
                .iter()
                .map(|t| t.name.as_str())
                .collect();
            let own_topics = topics.of(item, &type_names, &machines);
            let mut from: BTreeMap<String, Vec<u64>> = BTreeMap::new();
            for inherited in &votes.through {
                let issue = &inherited.issue;
                if issue.repo == repo && inherited.votes.is_some() {
                    for name in topics_of_issue(issue.number) {
                        if !own_topics.contains(&name) {
                            from.entry(name).or_default().push(issue.number);
                        }
                    }
                }
            }
            let mut change_topics: Vec<TopicTag> = own_topics
                .into_iter()
                .map(|name| TopicTag {
                    name,
                    from: Vec::new(),
                })
                .chain(from.into_iter().map(|(name, mut from)| {
                    from.sort_unstable();
                    from.dedup();
                    TopicTag { name, from }
                }))
                .collect();
            change_topics.sort_by(|a, b| a.name.cmp(&b.name));
            let change = item.change.as_ref();
            let draft = change.is_some_and(|c| c.draft);
            let waiting = inputs.waiting.reasons(draft, &item.labels);
            let lane = order::lane(
                !waiting.is_empty(),
                risk.tier,
                classification.types.iter().map(|t| t.name.as_str()),
                inputs.unbatched,
            );
            let (bumps, beyond_manifests) = bumps_of(current);
            let size = scorer.size(&own);
            let claims = finder.claims(item, |number| issues.contains_key(&number));
            let checks = checker.check(&Subject {
                item,
                classification: &classification,
                claims: &claims,
                size: &size,
            });
            reports.push(ChangeReport {
                number: item.number,
                title: item.title.clone(),
                url: item.url.clone(),
                author: item.author.clone(),
                draft,
                created_at: item.created_at,
                updated_at: item.updated_at,
                additions: change.map_or(0, |c| c.additions),
                deletions: change.map_or(0, |c| c.deletions),
                files_listed: change.map_or(0, |c| c.files.len()),
                file_count: change.map_or(0, |c| c.file_count),
                types,
                machines,
                topics: change_topics,
                reach,
                downstream: radius.and_then(|r| r.downstream),
                shared_files: classification.reach.shared.clone(),
                size,
                own_commits: own.own_commits,
                partial: own.partial,
                risk,
                votes,
                waiting,
                lane,
                rank: 0,
                ahead_of_ready: false,
                score: 0.0,
                branch: gathered.branch(item.number).map(String::from),
                conflicts: {
                    let mut others: Vec<u64> = conflicts.of(item.number).map(|(o, _)| o).collect();
                    others.sort_unstable();
                    others
                },
                conflicts_with_rev: conflicts.with_rev.contains(&item.number),
                replaced: inputs
                    .repeats
                    .of(item.number)
                    .map_or(0, |copies| copies.replaced()),
                cluster: clusters.iter().position(|c| c.contains(&item.number)),
                base_of: {
                    let mut tops: Vec<u64> = stacks
                        .iter()
                        .filter(|stack| stack.bases.contains(&item.number))
                        .map(|stack| stack.number)
                        .collect();
                    tops.sort_unstable();
                    tops
                },
                bumps,
                beyond_manifests,
                checks,
            });
        }

        for change in &mut reports {
            change.score = order::score(
                change.votes.total(),
                change.conflicts.len(),
                change.replaced,
                change.size.hours,
                inputs.rank,
            );
        }
        let candidates: Vec<Candidate> = reports
            .iter()
            .map(|change| Candidate {
                number: change.number,
                lane: change.lane,
                draft: change.draft,
                votes: change.votes.total(),
                hours: change.size.hours,
                conflicts: change.conflicts.len(),
                replaced: change.replaced,
                bases: stacks
                    .iter()
                    .find(|stack| stack.number == change.number)
                    .map_or_else(Vec::new, |stack| stack.bases.clone()),
                cluster: change.cluster,
            })
            .collect();
        let lanes = order::review_order(&candidates, inputs.rank);
        // A draft waiting is behind no ready change, as none is ready there.
        let ready: HashSet<u64> = candidates
            .iter()
            .filter(|c| !c.draft && c.lane != Lane::Waiting)
            .map(|c| c.number)
            .collect();
        for numbers in lanes.values() {
            for (i, number) in numbers.iter().enumerate() {
                if let Some(change) = reports.iter_mut().find(|c| c.number == *number) {
                    change.rank = i + 1;
                    change.ahead_of_ready =
                        change.draft && numbers[i + 1..].iter().any(|n| ready.contains(n));
                }
            }
        }

        let shown: Vec<u64> = related_changes
            .iter()
            .filter(|item| reported(item, inputs.numbers))
            .map(|item| item.number)
            .collect();
        reports.retain(|change| shown.contains(&change.number));

        let mut fixed: BTreeMap<u64, Vec<(u64, How)>> = BTreeMap::new();
        for change in &reports {
            for inherited in &change.votes.through {
                if inherited.issue.repo == repo && inherited.votes.is_some() {
                    let by = fixed.entry(inherited.issue.number).or_default();
                    by.push((change.number, inherited.how));
                }
            }
        }
        let mut fixed_issues: Vec<IssueReport> = fixed
            .into_iter()
            .map(|(number, mut fixed_by)| {
                let issue = issues[&number];
                fixed_by.sort();
                IssueReport {
                    number,
                    title: issue.title.clone(),
                    url: issue.url.clone(),
                    votes: issue.thumbs_up,
                    topics: topics_of_issue(number),
                    fixed_by,
                    problem: 0,
                }
            })
            .collect();
        let grouped: Vec<(u64, &str, Vec<u64>)> = fixed_issues
            .iter()
            .map(|issue| {
                let fixes = issue.fixed_by.iter().map(|(n, _)| *n).collect();
                (issue.number, issue.title.as_str(), fixes)
            })
            .collect();
        let open_titles = issues
            .values()
            .filter(|issue| issue.state == ItemState::Open)
            .map(|issue| issue.title.as_str());
        let problems = problems::group(&grouped, open_titles);
        for (i, problem) in problems.iter().enumerate() {
            for issue in fixed_issues
                .iter_mut()
                .filter(|issue| problem.issues.contains(&issue.number))
            {
                issue.problem = i;
            }
        }
        let bumped = bumped(&reports);
        let mut graph = inputs.graph.clone();
        graph.keep(|number| {
            reports.iter().any(|c| c.number == number) && gathered.current(number).is_some()
        });

        let mut report = Report {
            repository: repo.to_string(),
            rev: inputs.rev.to_string(),
            commit: inputs.commit.to_string(),
            synced_at: inputs.synced_at,
            endpoints: classifier
                .counts()
                .into_iter()
                .map(|(kind, count)| (kind.to_string(), count))
                .collect(),
            topics: Vec::new(),
            no_topic: Tally::default(),
            changes: reports,
            issues: fixed_issues,
            open_issues: (inputs.items.iter())
                .filter(|item| item.kind == ItemKind::Issue && item.state == ItemState::Open)
                .count(),
            problems,
            bumped,
            compared: gathered.facts.len(),
            stacks,
            series,
            overlaps,
            conflicts,
            repeats: {
                let open: Vec<&Facts> = gathered
                    .facts
                    .iter()
                    .filter(|f| {
                        changes
                            .get(&f.number)
                            .is_some_and(|item| item.state == ItemState::Open)
                    })
                    .collect();
                let mut repeats = inputs.repeats.clone();
                repeats.edited_by(&open);
                repeats
            },
            graph,
            duplicates,
            clusters,
            rank_weights: *inputs.rank,
            together: Vec::new(),
            built: Vec::new(),
            lanes,
            warnings: {
                let mut warnings = warnings(gathered, inputs.rev);
                if let Some(error) = &inputs.repeats.error {
                    warnings.push(format!("repeated code wasn't mapped: {error}"));
                }
                if let Some(error) = &inputs.graph.error {
                    warnings.push(format!(
                        "the code graph wasn't built, so reach is by file: {error}"
                    ));
                }
                warnings
            },
            one_review: scorer.one_review(),
            lines_per_hour: scorer.lines_per_hour(),
            rules: Rules {
                types: inputs.classifier.type_names().map(String::from).collect(),
                careful: scorer.careful().to_vec(),
                wide: scorer.wide_and_small().0,
                small: scorer.wide_and_small().1,
                low_types: scorer.low_types().map(String::from).collect(),
                depended_on: scorer.depended_on().map(String::from).collect(),
                unbatched: inputs.unbatched.to_vec(),
                waiting: inputs.waiting.clone(),
                declared: inputs.stacks.phrases.clone(),
            },
        };
        report.count_topics(topics);
        report
    }

    fn count_topics(&mut self, topics: &Topics) {
        let shown: Vec<BTreeSet<&str>> = self.issues.iter().map(|i| self.issue_topics(i)).collect();
        let counts = topics
            .names()
            .map(|name| TopicCount {
                name: name.to_string(),
                changes: self.changes.iter().filter(|c| c.has_topic(name)).count(),
                issues: shown.iter().filter(|s| s.contains(name)).count(),
            })
            .filter(|count| count.changes + count.issues > 0)
            .collect();
        let no_topic = Tally {
            changes: self.changes.iter().filter(|c| c.topics.is_empty()).count(),
            issues: shown.iter().filter(|s| s.is_empty()).count(),
        };
        self.topics = counts;
        self.no_topic = no_topic;
    }

    /// The topics an issue is shown under: its own and those the reported
    /// changes that fix it have of their own, not those a change has from
    /// another issue it fixes.
    pub fn issue_topics<'a>(&'a self, issue: &'a IssueReport) -> BTreeSet<&'a str> {
        let mut all: BTreeSet<&str> = issue.topics.iter().map(String::as_str).collect();
        for (number, _) in &issue.fixed_by {
            if let Some(change) = self.change(*number) {
                let own = change.topics.iter().filter(|t| t.from.is_empty());
                all.extend(own.map(|t| t.name.as_str()));
            }
        }
        all
    }

    /// The problems `number` solves, as indices into [`Report::problems`]:
    /// those of the issues it fixes.
    pub fn solves(&self, number: u64) -> BTreeSet<usize> {
        self.issues
            .iter()
            .filter(|issue| issue.fixed_by.iter().any(|(n, _)| *n == number))
            .map(|issue| issue.problem)
            .collect()
    }

    /// The commit's first 12 characters, or all of a shorter one.
    pub fn short_commit(&self) -> &str {
        &self.commit[..12.min(self.commit.len())]
    }

    /// The lanes the report shows: the waiting lane only when the target
    /// says what makes a change wait, or one does.
    pub fn lanes_shown(&self) -> Vec<Lane> {
        let waiting = self.rules.waiting.any() || self.lanes.contains_key(&Lane::Waiting);
        Lane::ALL
            .into_iter()
            .filter(|&lane| lane != Lane::Waiting || waiting)
            .collect()
    }

    pub fn change(&self, number: u64) -> Option<&ChangeReport> {
        self.changes.iter().find(|change| change.number == number)
    }

    pub fn stack(&self, number: u64) -> Option<&Stack> {
        self.stacks.iter().find(|stack| stack.number == number)
    }

    /// The changes `number` duplicates, each with why.
    pub fn duplicates_of(&self, number: u64) -> impl Iterator<Item = (u64, &Duplicate)> {
        self.duplicates
            .iter()
            .filter_map(move |duplicate| other(duplicate.pair, number).map(|o| (o, duplicate)))
    }

    /// The changes `number` overlaps, each with the items both change.
    pub fn overlaps_of(&self, number: u64) -> impl Iterator<Item = (u64, &Overlap)> {
        self.overlaps
            .iter()
            .filter_map(move |overlap| other(overlap.pair, number).map(|o| (o, overlap)))
    }

    /// The report as ASCII-only JSON: text from the source is escaped.
    pub fn json(&self) -> Result<String> {
        to_ascii_json(self)
    }
}

/// The other member of `pair`, if `number` is one.
fn other((a, b): (u64, u64), number: u64) -> Option<u64> {
    match number {
        _ if number == a => Some(b),
        _ if number == b => Some(a),
        _ => None,
    }
}

/// `paths` grouped by end point, and other files by top-level directory, so
/// that 40 files in one place read as one entry. The largest group first.
fn groups(classifier: &Classifier, paths: &[String]) -> Vec<Group> {
    // An end point's label never names a directory group: a path whose
    // top-level directory is an end point is in that end point.
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    for path in paths {
        let (label, endpoint) = match classifier.endpoint_of(path) {
            Some((_, endpoint)) => (endpoint, true),
            None => (path.split('/').next().unwrap_or(path), false),
        };
        groups
            .entry(label.to_string())
            .or_insert_with(|| Group {
                label: label.to_string(),
                endpoint,
                paths: Vec::new(),
            })
            .paths
            .push(path.clone());
    }
    let mut groups: Vec<Group> = groups.into_values().collect();
    groups.sort_by_key(|group| std::cmp::Reverse(group.paths.len()));
    groups
}

/// What `gather` could not do, one line each.
pub fn warnings(gathered: &Gathered, rev: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(error) = &gathered.fetch_error {
        warnings.push(format!("fetching stopped: {error}"));
    }
    if !gathered.unfetched.is_empty() {
        warnings.push(format!(
            "could not fetch the head of {}; they have no stacks or machines",
            numbered(&gathered.unfetched)
        ));
    }
    if !gathered.moved.is_empty() {
        warnings.push(format!(
            "{} moved since the snapshot; their stacks and machines are for the new head, \
             and `snapshot` updates the rest",
            numbered(&gathered.moved)
        ));
    }
    if !gathered.unrelated.is_empty() {
        warnings.push(format!(
            "{} share no history with what they are compared with, {rev} or the branch they \
             land on; they have no stacks or machines",
            numbered(&gathered.unrelated)
        ));
    }
    if let Some(branch) = &gathered.stray_default {
        warnings.push(format!(
            "no open pull request lands on {branch}, the revision's branch: if the \
             repository's default branch is another, name it in the target's [repository] \
             branch"
        ));
    }
    for (branch, tip) in &gathered.branches {
        let on: Vec<u64> = (gathered.landing.iter())
            .filter(|(_, b)| *b == branch)
            .map(|(n, _)| *n)
            .collect();
        if tip.is_none() {
            warnings.push(format!(
                "could not fetch {branch}, which {} land on; they have no stacks or machines",
                numbered(&on)
            ));
        }
    }
    for (branch, error) in &gathered.branch_conflicts_errors {
        warnings.push(format!(
            "conflicts among the pull requests that land on {branch} weren't found, so none of \
             theirs are counted: {error}"
        ));
    }
    if let Some(error) = &gathered.conflicts_error {
        warnings.push(format!(
            "conflicts weren't found, so none are counted: {error}"
        ));
    }
    let unparsed = gathered.unparsed();
    if !unparsed.is_empty() {
        warnings.push(format!(
            "{} have source files whose items can't be read, as a Rust file that doesn't parse \
             does; their items there are not compared",
            numbered(&unparsed)
        ));
    }
    warnings
}

/// `text` in ASCII: the usual spelling of common punctuation, nothing for
/// invisible characters, and `?` for the rest.
fn ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            ' '..='~' | '\n' | '\r' | '\t' => out.push(c),
            '\u{2018}' | '\u{2019}' | '\u{2032}' => out.push('\''),
            '\u{201c}' | '\u{201d}' | '\u{2033}' => out.push('"'),
            '\u{2010}'..='\u{2015}' | '\u{2212}' => out.push('-'),
            '\u{2026}' => out.push_str("..."),
            '\u{00a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' => out.push(' '),
            '\u{00d7}' => out.push('x'),
            '\u{2192}' => out.push_str("->"),
            '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}' => {}
            _ => out.push('?'),
        }
    }
    out
}

/// `#1, #2, #3`.
pub fn numbered(numbers: &[u64]) -> String {
    let all: Vec<String> = numbers.iter().map(|n| format!("#{n}")).collect();
    all.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicts_not_found_are_a_warning() {
        let gathered = Gathered {
            conflicts_error: Some("git merge-tree failed".into()),
            ..Default::default()
        };
        assert_eq!(
            warnings(&gathered, "main"),
            ["conflicts weren't found, so none are counted: git merge-tree failed"]
        );
    }

    #[test]
    fn a_branch_s_conflicts_not_found_are_a_warning() {
        let gathered = Gathered {
            branch_conflicts_errors: [("release".to_string(), "git merge-tree failed".to_string())]
                .into(),
            ..Default::default()
        };
        assert_eq!(
            warnings(&gathered, "main"),
            [
                "conflicts among the pull requests that land on release weren't found, so none \
                 of theirs are counted: git merge-tree failed"
            ]
        );
    }

    #[test]
    fn a_revision_branch_nothing_lands_on_is_a_warning() {
        let gathered = Gathered {
            stray_default: Some("main".into()),
            ..Default::default()
        };
        assert_eq!(
            warnings(&gathered, "origin/master"),
            [
                "no open pull request lands on main, the revision's branch: if the repository's \
                 default branch is another, name it in the target's [repository] branch"
            ]
        );
    }

    #[test]
    fn bumps_conflict_only_in_a_manifest_they_share() {
        let set =
            |manifests: &[&'static str]| manifests.iter().copied().collect::<BTreeSet<&str>>();
        // Two bumps of rand in different manifests can both merge.
        assert!(shared([set(&["Cargo.toml"]), set(&["candle-nn/Cargo.toml"])]).is_empty());
        assert_eq!(
            shared([
                set(&["a/Cargo.toml", "b/Cargo.toml"]),
                set(&["b/Cargo.toml"]),
                set(&["c/Cargo.toml"]),
            ]),
            ["b/Cargo.toml"]
        );
    }
}
