//! What the report page's views show (M1 step 8): the work graph, the
//! overlap of a cluster or duplicate pair, the dependency tree, and the
//! code tree a change's reach is marked on.
//!
//! Each view says what it shows and what folds into an ellipsis ("+12
//! more, 3 high risk", "... 4 PRs"), so that folded, the open backlog fits
//! one screen, and expanding reaches every PR. The page's script lays the
//! views out and draws them; what they hold is decided here, where it is
//! tested.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::f64::consts::PI;
use std::fmt::Write as _;

use anyhow::Result;
use serde::Serialize;

use crate::classify::Classifier;
use crate::codegraph::Language;
use crate::model::{Item, ItemKind};
use crate::order::Lane;
#[cfg(test)]
use crate::report::Tally;
use crate::report::{ChangeReport, IssueReport, Report, Touched};
use crate::scores::Tier;

/// Nodes the folded work graph shows, about one screen.
pub const GRAPH_NODES: usize = 40;
/// A chain of more PRs than this, each with one base and one head, folds
/// to its two ends.
pub const CHAIN: usize = 3;
/// A node with more children than this shows the most valuable of them.
pub const WIDE: usize = 5;
/// Tree levels shown below a lane before deeper ones fold.
pub const DEPTH: usize = 3;
/// UpSet intersections shown before the rest fold.
pub const INTERSECTIONS: usize = 10;

#[derive(Debug, Serialize)]
pub struct Views {
    /// What a view shows of each reported PR and each issue they fix.
    pub prs: BTreeMap<u64, Pr>,
    pub issues: BTreeMap<u64, Issue>,
    /// How many PRs each lane holds, reported or not.
    pub lanes: BTreeMap<Lane, usize>,
    pub graph: Graph,
    pub overlaps: Vec<Overlap>,
    /// One root per lane, holding the PRs with no open base.
    pub tree: Vec<TreeNode>,
    /// Crates, their directories, and the end points in them.
    pub code: Vec<CodeNode>,
    /// The items on the ways PRs reach end points through code, `[file,
    /// item]`, as [`crate::codegraph::CodeGraph::steps`], and the end
    /// points reached, for [`Pr::radius`]. Lean's are modules, each
    /// imported by the next.
    pub items: Vec<(String, String)>,
    pub language: Language,
    pub endpoints: Vec<String>,
    /// The work graph and tree of each topic's PRs, for the topic filter.
    pub topics: Vec<TopicView>,
    /// Which PRs to merge together, of each lane's first few and each
    /// topic's, as the report has them.
    pub together: Vec<crate::together::Plan>,
}

/// What the page shows filtered to one topic.
#[derive(Debug, Serialize)]
pub struct TopicView {
    pub name: String,
    pub changes: usize,
    pub issues: usize,
    /// How many of its PRs each lane holds. Not those under the lane's
    /// root in `tree`: a PR stacked on one in another lane sits there.
    pub lanes: BTreeMap<Lane, usize>,
    pub graph: Graph,
    pub tree: Vec<TreeNode>,
}

impl Views {
    /// The views of `report`. `items` gives each change's files, and
    /// `classifier` the end points of the base tree.
    pub fn build(report: &Report, items: &[Item], classifier: &Classifier) -> Views {
        let listed: BTreeSet<&str> = classifier
            .endpoints()
            .into_values()
            .flatten()
            .map(String::as_str)
            .collect();
        let mut endpoints: Vec<String> = Vec::new();
        let prs = report
            .changes
            .iter()
            .map(|c| {
                let mut pr = Pr::of(c, report, &listed);
                pr.radius = radius(c, report, &mut endpoints);
                (c.number, pr)
            })
            .collect();
        Views {
            prs,
            issues: report
                .issues
                .iter()
                .map(|i| {
                    let issue = Issue {
                        title: i.title.clone(),
                        url: i.url.clone(),
                        votes: i.votes,
                        topics: report
                            .issue_topics(i)
                            .into_iter()
                            .map(String::from)
                            .collect(),
                    };
                    (i.number, issue)
                })
                .collect(),
            lanes: lanes(report),
            graph: graph(report),
            overlaps: overlaps(report, items),
            tree: tree(report),
            code: code(classifier),
            items: report
                .graph
                .steps
                .iter()
                .map(|step| (step.file.clone(), step.item.clone()))
                .collect(),
            language: report.graph.language,
            endpoints,
            together: report.together.clone(),
            topics: report
                .topics
                .iter()
                .map(|count| {
                    let scope = Scope {
                        report,
                        topic: Some(&count.name),
                    };
                    TopicView {
                        name: count.name.clone(),
                        changes: count.changes,
                        issues: count.issues,
                        lanes: lanes_of(scope),
                        graph: graph_of(scope),
                        tree: tree_of(scope),
                    }
                })
                .collect(),
        }
    }

    /// The views as JSON to put in a page's script: ASCII, and with no
    /// `<`, `>` or `&` to end the script early.
    pub fn script_json(&self) -> Result<String> {
        let json = serde_json::to_string(self)?;
        let mut out = String::with_capacity(json.len());
        // Outside strings JSON has none of these, and inside them an
        // escape means the same thing.
        for c in json.chars() {
            match c {
                '<' | '>' | '&' => {
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c if c.is_ascii() && c != '\x7f' => out.push(c),
                c => {
                    let mut units = [0u16; 2];
                    for unit in c.encode_utf16(&mut units) {
                        let _ = write!(out, "\\u{unit:04x}");
                    }
                }
            }
        }
        Ok(out)
    }
}

/// A PR as the views show it.
#[derive(Debug, Serialize)]
pub struct Pr {
    pub title: String,
    pub url: String,
    pub draft: bool,
    /// Why it waits, if it does: see [`ChangeReport::waiting`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<String>,
    pub types: Vec<String>,
    pub topics: Vec<String>,
    pub tier: Tier,
    pub lane: Lane,
    pub rank: usize,
    /// Its score, to two places.
    pub score: f64,
    pub votes: u64,
    /// Effective lines, and the review they suggest in minutes, of its own
    /// commits for a stacked PR.
    pub lines: u64,
    pub minutes: u64,
    /// By kind, the end points it adds and edits.
    pub reach: BTreeMap<String, Touched>,
    /// Open issues it fixes.
    pub fixes: Vec<u64>,
    /// Changed files in no end point.
    pub shared: usize,
    /// End points it adds or edits that the base tree lacks, placed for the
    /// reach map: those it adds, and those it edits that the base has
    /// since removed or renamed.
    pub unlisted: Vec<Placed>,
    /// The end points it reaches through code, in [`Views::endpoints`],
    /// each with the way it reaches it, in [`Views::items`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub radius: Vec<(usize, Vec<usize>)>,
    /// Lean only: the modules that import those it edits, directly or not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downstream: Option<usize>,
}

/// An end point placed in the code tree: its crate, its directory there
/// (empty for one at the crate's top), and its leaf.
#[derive(Debug, Serialize)]
pub struct Placed {
    pub top: String,
    pub dir: String,
    pub leaf: CodeNode,
}

impl Placed {
    fn of(path: &str, kind: &str) -> Placed {
        let (top, rest) = path.split_once('/').unwrap_or((path, ""));
        let (dir, name) = rest.rsplit_once('/').unwrap_or(("", rest));
        let name = if name.is_empty() { top } else { name };
        Placed {
            top: top.to_string(),
            dir: dir.to_string(),
            leaf: CodeNode {
                name: name.to_string(),
                path: Some(path.to_string()),
                kind: Some(kind.to_string()),
                children: Vec::new(),
            },
        }
    }
}

/// Each end point a PR reaches through code that its reach lists, in
/// [`Views::endpoints`], with the way it reaches it, in [`Views::items`]:
/// from the item it edits to the one in the end point. `endpoints` gains
/// those it lacks.
fn radius(
    change: &ChangeReport,
    report: &Report,
    endpoints: &mut Vec<String>,
) -> Vec<(usize, Vec<usize>)> {
    let Some(found) = report.graph.of(change.number) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (kind, touched) in &change.reach {
        for point in &touched.reached {
            let Some(way) = found.reached.get(kind).and_then(|r| r.get(point)) else {
                continue;
            };
            let at = match endpoints.iter().position(|e| e == point) {
                Some(at) => at,
                None => {
                    endpoints.push(point.clone());
                    endpoints.len() - 1
                }
            };
            out.push((at, way.clone()));
        }
    }
    out
}

impl Pr {
    /// `listed` holds the end points of the base tree.
    fn of(change: &ChangeReport, report: &Report, listed: &BTreeSet<&str>) -> Pr {
        Pr {
            title: change.title.clone(),
            url: change.url.clone(),
            draft: change.draft,
            waiting: change.waiting.clone(),
            types: change.types.iter().map(|t| t.name.clone()).collect(),
            topics: change.topics.iter().map(|t| t.name.clone()).collect(),
            tier: change.risk.tier,
            lane: change.lane,
            rank: change.rank,
            score: (change.score * 100.0).round() / 100.0,
            votes: change.votes.total(),
            lines: change.size.effective.round() as u64,
            minutes: (change.size.hours * 60.0).round() as u64,
            // The end points reached are in `radius`, by index.
            reach: change
                .reach
                .iter()
                .map(|(kind, t)| {
                    let touched = Touched {
                        reached: Vec::new(),
                        ..t.clone()
                    };
                    (kind.clone(), touched)
                })
                .collect(),
            fixes: change
                .votes
                .through
                .iter()
                .filter(|i| i.issue.repo == report.repository && i.votes.is_some())
                .map(|i| i.issue.number)
                .collect(),
            shared: change.shared_files.len(),
            unlisted: change
                .reach
                .iter()
                .flat_map(|(kind, t)| {
                    t.added
                        .iter()
                        .chain(&t.edited)
                        .filter(|path| !listed.contains(path.as_str()))
                        .map(move |path| Placed::of(path, kind))
                })
                .collect(),
            radius: Vec::new(),
            downstream: change.downstream,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Issue {
    pub title: String,
    pub url: String,
    pub votes: u64,
    /// The topics it is shown under: its own and its fixes'.
    pub topics: Vec<String>,
}

/// How many PRs each lane holds, an empty lane too: the report only has
/// the lanes some PR is in.
/// How many of a scope's PRs each lane holds.
fn lanes_of(scope: Scope) -> BTreeMap<Lane, usize> {
    scope
        .report
        .lanes_shown()
        .into_iter()
        .map(|lane| (lane, scope.changes().filter(|c| c.lane == lane).count()))
        .collect()
}

fn lanes(report: &Report) -> BTreeMap<Lane, usize> {
    report
        .lanes_shown()
        .into_iter()
        .map(|lane| (lane, report.lanes.get(&lane).map_or(0, Vec::len)))
        .collect()
}

// The work graph.

#[derive(Debug, Serialize)]
pub struct Graph {
    /// Connected work, the most PRs first; each group is laid out apart.
    pub groups: Vec<GraphGroup>,
    /// How many groups are shown before the rest fold into "... N more
    /// groups".
    pub shown: usize,
    /// Reported PRs with no edge, shown as one node that opens the tables.
    pub independent: usize,
}

#[derive(Debug, Serialize)]
pub struct GraphGroup {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub folds: Vec<Fold>,
    pub prs: usize,
    pub issues: usize,
    /// Votes on its PRs and issues.
    pub votes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Node {
    /// `pr-N` or `issue-N`.
    pub id: String,
    pub number: u64,
    pub issue: bool,
    /// The duplicate cluster a PR is in, drawn as a box around its shown
    /// members.
    pub cluster: Option<usize>,
    /// The fold it is hidden in until that is expanded.
    pub fold: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub kind: EdgeKind,
    /// A stacked PR's own work, `+8 commits`.
    pub label: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeKind {
    /// Base to the PR stacked on it.
    Stacked,
    /// PR to the issue it fixes.
    Fixes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fold {
    pub id: String,
    pub label: String,
    /// The nodes it hides, in the order they are shown when expanded.
    pub hides: Vec<String>,
}

fn pr_id(number: u64) -> String {
    format!("pr-{number}")
}

fn issue_id(number: u64) -> String {
    format!("issue-{number}")
}

/// The PRs a view shows: every reported one, or those with a topic.
#[derive(Clone, Copy)]
struct Scope<'a> {
    report: &'a Report,
    topic: Option<&'a str>,
}

impl<'a> Scope<'a> {
    fn all(report: &'a Report) -> Self {
        Self {
            report,
            topic: None,
        }
    }

    fn change(&self, number: u64) -> Option<&'a ChangeReport> {
        self.report
            .change(number)
            .filter(|c| self.topic.is_none_or(|t| c.has_topic(t)))
    }

    fn changes(&self) -> impl Iterator<Item = &'a ChangeReport> + use<'a> {
        let topic = self.topic;
        self.report
            .changes
            .iter()
            .filter(move |c| topic.is_none_or(|t| c.has_topic(t)))
    }

    /// Whether `issue` is shown: under the topic as the issues tab and the
    /// counts have it, not merely fixed by a change that is. A change can
    /// have the topic from one issue it fixes and not the others.
    fn issue(&self, issue: &IssueReport) -> bool {
        self.topic
            .is_none_or(|t| self.report.issue_topics(issue).contains(t))
    }
}

/// A change's votes and place, for choosing what stays shown: the most
/// votes, then the earliest in its lane.
fn value(change: &ChangeReport) -> (std::cmp::Reverse<u64>, Lane, usize) {
    (
        std::cmp::Reverse(change.votes.total()),
        change.lane,
        change.rank,
    )
}

fn graph(report: &Report) -> Graph {
    graph_of(Scope::all(report))
}

/// The work graph of the PRs in `scope` and the issues they fix.
fn graph_of(scope: Scope) -> Graph {
    let report = scope.report;
    // Edges among reported PRs and the open issues they fix.
    let mut edges: Vec<Edge> = Vec::new();
    for stack in &report.stacks {
        if scope.change(stack.number).is_none() {
            continue;
        }
        for base in &stack.bases {
            if scope.change(*base).is_some() {
                let plural = if stack.new_commits == 1 { "" } else { "s" };
                edges.push(Edge {
                    from: pr_id(*base),
                    to: pr_id(stack.number),
                    kind: EdgeKind::Stacked,
                    label: Some(format!("+{} commit{plural}", stack.new_commits)),
                });
            }
        }
    }
    for issue in report.issues.iter().filter(|i| scope.issue(i)) {
        for (number, _) in &issue.fixed_by {
            if scope.change(*number).is_none() {
                continue;
            }
            edges.push(Edge {
                from: pr_id(*number),
                to: issue_id(issue.number),
                kind: EdgeKind::Fixes,
                label: None,
            });
        }
    }

    // Groups: connected by edges and by duplicate clusters.
    let mut ids: BTreeSet<String> = BTreeSet::new();
    let mut links: Vec<(String, String)> = edges
        .iter()
        .map(|e| (e.from.clone(), e.to.clone()))
        .collect();
    for edge in &edges {
        ids.insert(edge.from.clone());
        ids.insert(edge.to.clone());
    }
    for cluster in &report.clusters {
        let members: Vec<String> = cluster
            .iter()
            .filter(|n| scope.change(**n).is_some())
            .map(|n| pr_id(*n))
            .collect();
        if members.len() < 2 {
            continue;
        }
        ids.extend(members.iter().cloned());
        for pair in members.windows(2) {
            links.push((pair[0].clone(), pair[1].clone()));
        }
    }
    let mut parent: HashMap<String, String> =
        ids.iter().map(|id| (id.clone(), id.clone())).collect();
    fn root(parent: &mut HashMap<String, String>, id: &str) -> String {
        let up = parent[id].clone();
        if up == id {
            return up;
        }
        let top = root(parent, &up);
        parent.insert(id.to_string(), top.clone());
        top
    }
    for (a, b) in &links {
        let (a, b) = (root(&mut parent, a), root(&mut parent, b));
        if a != b {
            let (low, high) = if a < b { (a, b) } else { (b, a) };
            parent.insert(high, low);
        }
    }
    let mut members: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for id in &ids {
        let top = root(&mut parent, id);
        members.entry(top).or_default().push(id.clone());
    }

    let issue_votes: HashMap<u64, u64> =
        report.issues.iter().map(|i| (i.number, i.votes)).collect();
    let mut groups: Vec<GraphGroup> = members
        .into_values()
        .map(|ids| {
            let set: BTreeSet<&String> = ids.iter().collect();
            let group_edges: Vec<Edge> = edges
                .iter()
                .filter(|e| set.contains(&e.from))
                .cloned()
                .collect();
            let nodes: Vec<Node> = ids
                .iter()
                .map(|id| {
                    let (issue, number) = match id.split_once('-') {
                        Some(("issue", n)) => (true, n.parse().unwrap_or(0)),
                        Some((_, n)) => (false, n.parse().unwrap_or(0)),
                        None => (false, 0),
                    };
                    Node {
                        id: id.clone(),
                        number,
                        issue,
                        cluster: if issue {
                            None
                        } else {
                            report.change(number).and_then(|c| c.cluster)
                        },
                        fold: None,
                    }
                })
                .collect();
            let prs = nodes.iter().filter(|n| !n.issue).count();
            let votes = nodes
                .iter()
                .map(|n| match n.issue {
                    true => issue_votes.get(&n.number).copied().unwrap_or(0),
                    false => report.change(n.number).map_or(0, |c| c.votes.own),
                })
                .sum();
            let mut group = GraphGroup {
                issues: nodes.len() - prs,
                prs,
                votes,
                nodes,
                edges: group_edges,
                folds: Vec::new(),
            };
            fold_group(report, &mut group);
            group
        })
        .collect();
    groups.sort_by_key(|g| {
        let first = g.nodes.iter().filter(|n| !n.issue).map(|n| n.number).min();
        (std::cmp::Reverse(g.prs), std::cmp::Reverse(g.votes), first)
    });

    let mut shown = 0;
    let mut visible = 0;
    for group in &groups {
        let size = group.visible();
        if shown > 0 && visible + size > GRAPH_NODES {
            break;
        }
        visible += size;
        shown += 1;
    }
    let in_graph: BTreeSet<u64> = groups
        .iter()
        .flat_map(|g| g.nodes.iter().filter(|n| !n.issue).map(|n| n.number))
        .collect();
    Graph {
        shown,
        independent: scope
            .changes()
            .filter(|c| !in_graph.contains(&c.number))
            .count(),
        groups,
    }
}

impl GraphGroup {
    /// Nodes shown while its folds are closed, the folds included.
    pub fn visible(&self) -> usize {
        self.nodes.iter().filter(|n| n.fold.is_none()).count() + self.folds.len()
    }

    fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    fn hide(&mut self, ids: &[String], fold: Fold) {
        for node in &mut self.nodes {
            if ids.contains(&node.id) {
                node.fold = Some(fold.id.clone());
            }
        }
        self.folds.push(fold);
    }
}

/// Folds a group: long chains to their ends, wide nodes to their most
/// valuable children, and a cluster's members with no other edge to one.
fn fold_group(report: &Report, group: &mut GraphGroup) {
    let stacked = |group: &GraphGroup| -> Vec<(String, String)> {
        group
            .edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Stacked)
            .map(|e| (e.from.clone(), e.to.clone()))
            .collect()
    };
    let hidden = |group: &GraphGroup, id: &str| group.node(id).is_some_and(|n| n.fold.is_some());

    // Chains: runs of PRs with one base and one head, between two ends.
    let edges = stacked(group);
    let bases = |id: &str| {
        edges
            .iter()
            .filter(|(_, to)| to == id)
            .map(|(f, _)| f.clone())
            .collect::<Vec<_>>()
    };
    let heads = |id: &str| {
        edges
            .iter()
            .filter(|(f, _)| f == id)
            .map(|(_, t)| t.clone())
            .collect::<Vec<_>>()
    };
    let inner = |id: &str| bases(id).len() == 1 && heads(id).len() == 1;
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let ids: Vec<String> = group
        .nodes
        .iter()
        .filter(|n| !n.issue)
        .map(|n| n.id.clone())
        .collect();
    for id in &ids {
        // Start at a run's first inner PR: one whose base is not inner.
        if !inner(id) || seen.contains(id) || inner(&bases(id)[0]) {
            continue;
        }
        let mut run = vec![id.clone()];
        let mut at = id.clone();
        while let Some(next) = heads(&at).first().cloned() {
            if !inner(&next) || run.contains(&next) {
                break;
            }
            run.push(next.clone());
            at = next;
        }
        seen.extend(run.iter().cloned());
        // The run and its two ends.
        if run.len() + 2 > CHAIN {
            let fold = Fold {
                id: format!("chain-{}", run[0]),
                label: format!("... {} PRs", run.len()),
                hides: run.clone(),
            };
            group.hide(&run, fold);
        }
    }

    // Wide nodes: a PR's heads, or the PRs that fix an issue.
    let children = |group: &GraphGroup, node: &Node| -> Vec<String> {
        group
            .edges
            .iter()
            .filter_map(|e| match (node.issue, e.kind) {
                (false, EdgeKind::Stacked) if e.from == node.id => Some(e.to.clone()),
                (true, EdgeKind::Fixes) if e.to == node.id => Some(e.from.clone()),
                _ => None,
            })
            .filter(|id| !hidden(group, id))
            .collect()
    };
    let ids: Vec<String> = group.nodes.iter().map(|n| n.id.clone()).collect();
    for id in ids {
        // A node already folded is drawn as its fold, with nothing of its
        // own to fold.
        let Some(node) = group.node(&id).filter(|n| n.fold.is_none()).cloned() else {
            continue;
        };
        let mut kids = children(group, &node);
        if kids.len() <= WIDE {
            continue;
        }
        kids.sort_by_key(|id| {
            let number = group.node(id).map_or(0, |n| n.number);
            report.change(number).map(value)
        });
        let mut rest: Vec<String> = kids.split_off(WIDE);
        // What is stacked only on the folded PRs folds with them, as a
        // tree's fold holds the subtrees under it.
        loop {
            let under: BTreeSet<String> = group
                .edges
                .iter()
                .filter(|e| e.kind == EdgeKind::Stacked && rest.contains(&e.from))
                .map(|e| e.to.clone())
                .filter(|to| !rest.contains(to) && !hidden(group, to))
                .filter(|to| {
                    group
                        .edges
                        .iter()
                        .filter(|e| e.kind == EdgeKind::Stacked && &e.to == to)
                        .all(|e| rest.contains(&e.from) || hidden(group, &e.from))
                })
                .collect();
            if under.is_empty() {
                break;
            }
            rest.extend(under);
        }
        // So does the fold of a node folded here, made before it was.
        let owned: Vec<String> = rest.iter().map(|id| format!("more-{id}")).collect();
        let mut absorbed = Vec::new();
        group.folds.retain(|fold| {
            let mine = owned.contains(&fold.id);
            if mine {
                absorbed.extend(fold.hides.iter().cloned());
            }
            !mine
        });
        rest.extend(absorbed);
        let high = rest
            .iter()
            .filter_map(|id| group.node(id))
            .filter(|n| {
                report
                    .change(n.number)
                    .is_some_and(|c| c.risk.tier == Tier::High)
            })
            .count();
        let fold = Fold {
            id: format!("more-{}", node.id),
            label: more(rest.len(), high),
            hides: rest.clone(),
        };
        group.hide(&rest, fold);
    }

    // Clusters: members with no edge but the cluster fold into the most
    // valuable of them, unless another member is shown anyway.
    let mut clusters: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for node in &group.nodes {
        if let Some(cluster) = node.cluster {
            clusters.entry(cluster).or_default().push(node.id.clone());
        }
    }
    for (cluster, mut ids) in clusters {
        let linked = |id: &String| group.edges.iter().any(|e| &e.from == id || &e.to == id);
        ids.retain(|id| !hidden(group, id));
        ids.sort_by_key(|id| {
            let number = group.node(id).map_or(0, |n| n.number);
            report.change(number).map(value)
        });
        let mut alone: Vec<String> = ids.iter().filter(|id| !linked(id)).cloned().collect();
        if !ids.iter().any(linked) && !alone.is_empty() {
            alone.remove(0);
        }
        if alone.is_empty() {
            continue;
        }
        let fold = Fold {
            id: format!("in-cluster-{}", cluster + 1),
            label: format!("+{} in the cluster", alone.len()),
            hides: alone.clone(),
        };
        group.hide(&alone, fold);
    }
}

/// `+12 more`, `+12 more, 3 high risk`.
fn more(count: usize, high: usize) -> String {
    match high {
        0 => format!("+{count} more"),
        _ => format!("+{count} more, {high} high risk"),
    }
}

// Overlap: Venn diagrams for two or three PRs, UpSet past that.

#[derive(Debug, Serialize)]
pub struct Overlap {
    /// `cluster-N` for a cluster, `pair-A-B` for a duplicate pair in a
    /// larger cluster.
    pub id: String,
    pub members: Vec<u64>,
    /// Lines each member changes, over all its files.
    pub lines: Vec<u64>,
    /// Files changed by exactly some members: one region per set of
    /// members, those of more than one member first, then the most files.
    pub regions: Vec<Region>,
    /// Issues of the repository every member fixes, open or not.
    pub fixes: Vec<u64>,
    /// Regions shown before the rest fold: every region of a Venn, and the
    /// first [`INTERSECTIONS`] of an UpSet.
    pub shown: usize,
    /// What the folded regions are: `... 4 more intersections`.
    pub folded: Option<String>,
    /// For two or three members, a circle each, its area for its lines and
    /// its overlap with each other for their shared lines. Empty for an
    /// UpSet.
    pub circles: Vec<Circle>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Region {
    /// Indexes into [`Overlap::members`].
    pub members: Vec<usize>,
    pub files: Vec<SharedFile>,
    /// Lines changed in its files: for a shared region, the fewest any of
    /// its members changes in each file, summed.
    pub lines: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SharedFile {
    pub path: String,
    /// The lines each of the region's members changes in it.
    pub lines: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Circle {
    pub x: f64,
    pub y: f64,
    pub r: f64,
}

impl Overlap {
    pub fn venn(&self) -> bool {
        self.members.len() <= 3
    }

    /// The region of exactly these members.
    pub fn region(&self, numbers: &[u64]) -> Option<&Region> {
        let mut wanted: Vec<usize> = numbers
            .iter()
            .filter_map(|n| self.members.iter().position(|m| m == n))
            .collect();
        wanted.sort_unstable();
        self.regions.iter().find(|r| r.members == wanted)
    }
}

fn overlaps(report: &Report, items: &[Item]) -> Vec<Overlap> {
    let files: HashMap<u64, BTreeMap<&str, u64>> = items
        .iter()
        .filter(|item| item.kind == ItemKind::Change)
        .map(|item| {
            let files = item
                .change
                .iter()
                .flat_map(|c| &c.files)
                .map(|f| (f.path.as_str(), f.additions + f.deletions))
                .collect();
            (item.number, files)
        })
        .collect();
    let reported = |n: &u64| report.change(*n).is_some();
    let mut views = Vec::new();
    for (i, cluster) in report.clusters.iter().enumerate() {
        let members: Vec<u64> = cluster.iter().copied().filter(reported).collect();
        if members.len() < 2 {
            continue;
        }
        views.push(overlap(
            format!("cluster-{}", i + 1),
            &members,
            report,
            &files,
        ));
        if members.len() > 2 {
            for duplicate in &report.duplicates {
                let (a, b) = duplicate.pair;
                if members.contains(&a) && members.contains(&b) {
                    views.push(overlap(format!("pair-{a}-{b}"), &[a, b], report, &files));
                }
            }
        }
    }
    views
}

fn overlap(
    id: String,
    members: &[u64],
    report: &Report,
    files: &HashMap<u64, BTreeMap<&str, u64>>,
) -> Overlap {
    let empty = BTreeMap::new();
    let of: Vec<&BTreeMap<&str, u64>> = members
        .iter()
        .map(|n| files.get(n).unwrap_or(&empty))
        .collect();
    let mut by_set: BTreeMap<Vec<usize>, Vec<SharedFile>> = BTreeMap::new();
    let all: BTreeSet<&str> = of.iter().flat_map(|f| f.keys().copied()).collect();
    for path in all {
        let set: Vec<usize> = (0..members.len())
            .filter(|&i| of[i].contains_key(path))
            .collect();
        let lines = set.iter().map(|&i| of[i][path]).collect();
        by_set.entry(set).or_default().push(SharedFile {
            path: path.to_string(),
            lines,
        });
    }
    let mut regions: Vec<Region> = by_set
        .into_iter()
        .map(|(members, files)| Region {
            lines: files
                .iter()
                .map(|f| f.lines.iter().copied().min().unwrap_or(0))
                .sum(),
            members,
            files,
        })
        .collect();
    regions.sort_by(|a, b| {
        (b.members.len() > 1)
            .cmp(&(a.members.len() > 1))
            .then(b.files.len().cmp(&a.files.len()))
            .then(b.lines.cmp(&a.lines))
            .then(a.members.cmp(&b.members))
    });
    let lines: Vec<u64> = of.iter().map(|f| f.values().sum()).collect();
    let fixes = members
        .iter()
        .map(|n| {
            report.change(*n).map_or_else(BTreeSet::new, |c| {
                c.votes
                    .through
                    .iter()
                    .filter(|i| i.issue.repo == report.repository)
                    .map(|i| i.issue.number)
                    .collect::<BTreeSet<u64>>()
            })
        })
        .reduce(|a, b| a.intersection(&b).copied().collect())
        .unwrap_or_default()
        .into_iter()
        .collect();
    let circles = if members.len() <= 3 {
        // Each pair's shared lines, wherever else the files are changed.
        let shared = |i: usize, j: usize| -> f64 {
            of[i]
                .iter()
                .filter_map(|(path, &a)| of[j].get(path).map(|&b| a.min(b)))
                .sum::<u64>() as f64
        };
        let areas: Vec<f64> = lines.iter().map(|&l| l as f64).collect();
        let mut pairs = BTreeMap::new();
        for i in 0..members.len() {
            for j in i + 1..members.len() {
                pairs.insert((i, j), shared(i, j));
            }
        }
        circles(&areas, &pairs)
    } else {
        Vec::new()
    };
    let shown = if members.len() <= 3 {
        regions.len()
    } else {
        regions.len().min(INTERSECTIONS)
    };
    let folded = match regions.len() - shown {
        0 => None,
        1 => Some("... 1 more intersection".to_string()),
        n => Some(format!("... {n} more intersections")),
    };
    Overlap {
        id,
        members: members.to_vec(),
        lines,
        regions,
        fixes,
        shown,
        folded,
        circles,
    }
}

/// The area two circles of radii `r1` and `r2` share, `d` apart.
pub fn lens(r1: f64, r2: f64, d: f64) -> f64 {
    if d >= r1 + r2 {
        return 0.0;
    }
    if d <= (r1 - r2).abs() {
        return PI * r1.min(r2).powi(2);
    }
    let a = ((d * d + r1 * r1 - r2 * r2) / (2.0 * d * r1)).clamp(-1.0, 1.0);
    let b = ((d * d + r2 * r2 - r1 * r1) / (2.0 * d * r2)).clamp(-1.0, 1.0);
    let k = (-d + r1 + r2) * (d + r1 - r2) * (d - r1 + r2) * (d + r1 + r2);
    r1 * r1 * a.acos() + r2 * r2 * b.acos() - 0.5 * k.max(0.0).sqrt()
}

/// How far apart two circles must be to share `area`; circles that share
/// nothing are set a little apart.
pub fn distance(r1: f64, r2: f64, area: f64) -> f64 {
    if area <= 0.0 {
        return r1 + r2 + 0.1 * r1.min(r2);
    }
    let (mut near, mut far) = ((r1 - r2).abs(), r1 + r2);
    if area >= lens(r1, r2, near) {
        return near;
    }
    for _ in 0..60 {
        let mid = (near + far) / 2.0;
        if lens(r1, r2, mid) > area {
            near = mid;
        } else {
            far = mid;
        }
    }
    (near + far) / 2.0
}

/// Circles of `areas` placed so each pair overlaps by about its shared
/// area: exactly for two, and for three as the pairwise distances allow.
/// The smallest box around them starts at 0, 0.
pub fn circles(areas: &[f64], shared: &BTreeMap<(usize, usize), f64>) -> Vec<Circle> {
    // A circle for an empty change is still drawn, small.
    let largest = areas.iter().copied().fold(0.0, f64::max).max(1.0);
    let r: Vec<f64> = areas
        .iter()
        .map(|&a| (a.max(largest * 0.01) / PI).sqrt())
        .collect();
    let d = |i: usize, j: usize| distance(r[i], r[j], shared.get(&(i, j)).copied().unwrap_or(0.0));
    let mut placed = vec![Circle {
        x: 0.0,
        y: 0.0,
        r: r[0],
    }];
    if r.len() > 1 {
        placed.push(Circle {
            x: d(0, 1),
            y: 0.0,
            r: r[1],
        });
    }
    if r.len() > 2 {
        let (d01, d02, d12) = (d(0, 1), d(0, 2), d(1, 2));
        let x = if d01 > 0.0 {
            (d01 * d01 + d02 * d02 - d12 * d12) / (2.0 * d01)
        } else {
            d02
        };
        let y = (d02 * d02 - x * x).max(0.0).sqrt();
        placed.push(Circle { x, y, r: r[2] });
    }
    let left = placed
        .iter()
        .map(|c| c.x - c.r)
        .fold(f64::INFINITY, f64::min);
    let top = placed
        .iter()
        .map(|c| c.y - c.r)
        .fold(f64::INFINITY, f64::min);
    for circle in &mut placed {
        circle.x -= left;
        circle.y -= top;
    }
    placed
}

// The dependency tree.

#[derive(Debug, Serialize)]
pub struct TreeNode {
    /// For a lane's root: the lane.
    pub lane: Option<Lane>,
    /// For a PR's row: its number.
    pub number: Option<u64>,
    /// A PR stacked on several sits under the base reviewed last; these
    /// are its others.
    pub also_on: Vec<u64>,
    pub children: Vec<TreeNode>,
    /// Children shown before the rest fold.
    pub shown: usize,
    /// What the folded children are: `+12 more, 3 high risk`.
    pub folded: Option<String>,
}

impl TreeNode {
    /// Every PR in the tree, folded or not.
    pub fn numbers(&self) -> Vec<u64> {
        let mut all: Vec<u64> = self.number.into_iter().collect();
        for child in &self.children {
            all.extend(child.numbers());
        }
        all
    }

    /// The rows shown while folds are closed, this one included.
    pub fn visible(&self) -> usize {
        1 + usize::from(self.folded.is_some())
            + self.children[..self.shown]
                .iter()
                .map(TreeNode::visible)
                .sum::<usize>()
    }
}

fn tree(report: &Report) -> Vec<TreeNode> {
    tree_of(Scope::all(report))
}

/// The dependency tree of the PRs in `scope`: one under a base outside it
/// is a root.
fn tree_of(scope: Scope) -> Vec<TreeNode> {
    let report = scope.report;
    // Each PR sits under one base: in its own lane if it can be, the one
    // reviewed last.
    let mut parent: HashMap<u64, u64> = HashMap::new();
    let mut also: HashMap<u64, Vec<u64>> = HashMap::new();
    for stack in &report.stacks {
        let Some(head) = scope.change(stack.number) else {
            continue;
        };
        let bases: Vec<&ChangeReport> = stack
            .bases
            .iter()
            .filter_map(|b| scope.change(*b))
            .collect();
        let Some(chosen) = bases
            .iter()
            .max_by_key(|b| (b.lane == head.lane, b.lane, b.rank))
        else {
            continue;
        };
        parent.insert(head.number, chosen.number);
        also.insert(
            head.number,
            bases
                .iter()
                .map(|b| b.number)
                .filter(|n| *n != chosen.number)
                .collect(),
        );
    }
    // Containment is approximate, so bad data could make a cycle of
    // stacks, which would leave its PRs under each other and under no
    // root. Break it where it closes: that PR becomes a root.
    let mut heads: Vec<u64> = parent.keys().copied().collect();
    heads.sort_unstable();
    for start in heads {
        let mut path = vec![start];
        let mut at = start;
        while let Some(&up) = parent.get(&at) {
            if path.contains(&up) {
                if let Some(base) = parent.remove(&up) {
                    let others = also.entry(up).or_default();
                    others.push(base);
                    others.sort_unstable();
                }
                break;
            }
            path.push(up);
            at = up;
        }
    }
    let mut children: HashMap<u64, Vec<u64>> = HashMap::new();
    for (child, base) in &parent {
        children.entry(*base).or_default().push(*child);
    }
    fn node(
        report: &Report,
        number: u64,
        depth: usize,
        children: &HashMap<u64, Vec<u64>>,
        also: &HashMap<u64, Vec<u64>>,
    ) -> TreeNode {
        let mut kids: Vec<&ChangeReport> = children
            .get(&number)
            .into_iter()
            .flatten()
            .filter_map(|n| report.change(*n))
            .collect();
        kids.sort_by_key(|c| (c.lane, c.rank));
        let nodes: Vec<TreeNode> = kids
            .iter()
            .map(|c| node(report, c.number, depth + 1, children, also))
            .collect();
        folded(
            TreeNode {
                lane: None,
                number: Some(number),
                also_on: also.get(&number).cloned().unwrap_or_default(),
                children: nodes,
                shown: 0,
                folded: None,
            },
            depth,
            report,
        )
    }
    report
        .lanes_shown()
        .into_iter()
        .map(|lane| {
            let roots: Vec<TreeNode> = report
                .lanes
                .get(&lane)
                .into_iter()
                .flatten()
                .filter(|n| scope.change(**n).is_some() && !parent.contains_key(n))
                .map(|n| node(report, *n, 1, &children, &also))
                .collect();
            folded(
                TreeNode {
                    lane: Some(lane),
                    number: None,
                    also_on: Vec::new(),
                    children: roots,
                    shown: 0,
                    folded: None,
                },
                0,
                report,
            )
        })
        .collect()
}

/// Folds a tree node's children past the first few, and all of them below
/// [`DEPTH`].
fn folded(mut node: TreeNode, depth: usize, report: &Report) -> TreeNode {
    node.shown = if depth >= DEPTH {
        0
    } else {
        node.children.len().min(WIDE)
    };
    let rest: Vec<u64> = node.children[node.shown..]
        .iter()
        .flat_map(TreeNode::numbers)
        .collect();
    if !rest.is_empty() {
        let high = rest
            .iter()
            .filter(|n| {
                report
                    .change(**n)
                    .is_some_and(|c| c.risk.tier == Tier::High)
            })
            .count();
        node.folded = Some(more(rest.len(), high));
    }
    node
}

// The code tree for the reach map.

#[derive(Debug, Serialize)]
pub struct CodeNode {
    pub name: String,
    /// For an end point, its path and kind.
    pub path: Option<String>,
    pub kind: Option<String>,
    pub children: Vec<CodeNode>,
}

/// Crates, the directories in them that hold end points, and the end
/// points, named as their paths end: `candle-transformers`, `src/models`,
/// then `gemma4` for a directory or `llama.rs` for a file.
fn code(classifier: &Classifier) -> Vec<CodeNode> {
    let mut crates: BTreeMap<String, BTreeMap<String, Vec<CodeNode>>> = BTreeMap::new();
    for (kind, endpoints) in classifier.endpoints() {
        for path in endpoints {
            let Placed { top, dir, leaf } = Placed::of(path, kind);
            crates
                .entry(top)
                .or_default()
                .entry(dir)
                .or_default()
                .push(leaf);
        }
    }
    crates
        .into_iter()
        .map(|(name, dirs)| CodeNode {
            name,
            path: None,
            kind: None,
            children: dirs
                .into_iter()
                .flat_map(|(dir, mut leaves)| {
                    leaves.sort_by(|a, b| a.name.cmp(&b.name));
                    if dir.is_empty() {
                        leaves
                    } else {
                        vec![CodeNode {
                            name: dir,
                            path: None,
                            kind: None,
                            children: leaves,
                        }]
                    }
                })
                .collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Rules;
    use crate::scores::{Risk, Size, Votes};
    use crate::workgraph::Stack;
    use jiff::Timestamp;

    /// A change in the standard lane at `rank`, with `votes`.
    fn change(number: u64, rank: usize, votes: u64, tier: Tier) -> ChangeReport {
        ChangeReport {
            number,
            title: format!("change {number}"),
            url: format!("https://github.com/o/r/pull/{number}"),
            author: None,
            draft: false,
            created_at: Timestamp::UNIX_EPOCH,
            updated_at: Timestamp::UNIX_EPOCH,
            additions: 0,
            deletions: 0,
            files_listed: 0,
            file_count: 0,
            types: Vec::new(),
            machines: Vec::new(),
            topics: Vec::new(),
            reach: BTreeMap::new(),
            downstream: None,
            shared_files: Vec::new(),
            size: Size {
                effective: 0.0,
                classes: BTreeMap::new(),
                hours: 0.0,
            },
            own_commits: false,
            partial: false,
            risk: Risk {
                tier,
                reasons: Vec::new(),
                lowered: false,
                shared_source: 0.0,
                tests: false,
            },
            votes: Votes {
                own: votes,
                through: Vec::new(),
            },
            waiting: Vec::new(),
            lane: Lane::Standard,
            rank,
            ahead_of_ready: false,
            score: 0.0,
            branch: None,
            conflicts: Vec::new(),
            conflicts_with_rev: false,
            replaced: 0,
            cluster: None,
            base_of: Vec::new(),
            bumps: Vec::new(),
            beyond_manifests: 0,
            checks: Vec::new(),
        }
    }

    fn stack(number: u64, bases: &[u64]) -> Stack {
        Stack {
            number,
            bases: bases.to_vec(),
            new_commits: 2,
            new_merges: 0,
            additions: 0,
            deletions: 0,
            files: BTreeMap::new(),
        }
    }

    /// A report of `changes`, ranked in the order given, with `stacks` and
    /// duplicate `clusters`.
    fn report(
        mut changes: Vec<ChangeReport>,
        stacks: Vec<Stack>,
        clusters: Vec<Vec<u64>>,
    ) -> Report {
        for (i, change) in changes.iter_mut().enumerate() {
            change.rank = i + 1;
            change.cluster = clusters.iter().position(|c| c.contains(&change.number));
        }
        let lanes = BTreeMap::from([(Lane::Standard, changes.iter().map(|c| c.number).collect())]);
        Report {
            repository: "o/r".into(),
            rev: "main".into(),
            commit: "0".repeat(40),
            synced_at: None,
            endpoints: BTreeMap::new(),
            topics: Vec::new(),
            no_topic: Tally::default(),
            changes,
            issues: Vec::new(),
            open_issues: 0,
            problems: Vec::new(),
            bumped: Vec::new(),
            compared: 0,
            stacks,
            series: Vec::new(),
            overlaps: Vec::new(),
            conflicts: Default::default(),
            repeats: Default::default(),
            graph: Default::default(),
            duplicates: Vec::new(),
            clusters,
            rank_weights: Default::default(),
            together: Vec::new(),
            built: Vec::new(),
            lanes,
            warnings: Vec::new(),
            one_review: 400.0,
            lines_per_hour: 400.0,
            rules: Rules::default(),
        }
    }

    fn ids(numbers: &[u64]) -> Vec<String> {
        numbers.iter().map(|n| pr_id(*n)).collect()
    }

    /// The nodes of `group` shown while its folds are closed.
    fn shown(group: &GraphGroup) -> Vec<&str> {
        group
            .nodes
            .iter()
            .filter(|n| n.fold.is_none())
            .map(|n| n.id.as_str())
            .collect()
    }

    #[test]
    fn a_chain_of_more_than_three_folds_to_its_ends() {
        let changes = (1..=5).map(|n| change(n, 0, 0, Tier::Medium)).collect();
        let stacks = (2..=5).map(|n| stack(n, &[n - 1])).collect();
        let drawn = graph(&report(changes, stacks, Vec::new()));
        let group = &drawn.groups[0];
        assert_eq!(shown(group), ["pr-1", "pr-5"]);
        assert_eq!(
            group.folds,
            [Fold {
                id: "chain-pr-2".into(),
                label: "... 3 PRs".into(),
                hides: ids(&[2, 3, 4]),
            }]
        );
        assert_eq!(group.visible(), 3);

        // Three is short enough to show whole.
        let changes = (1..=3).map(|n| change(n, 0, 0, Tier::Medium)).collect();
        let stacks = (2..=3).map(|n| stack(n, &[n - 1])).collect();
        let drawn = graph(&report(changes, stacks, Vec::new()));
        assert!(drawn.groups[0].folds.is_empty());
    }

    #[test]
    fn a_wide_node_shows_its_five_most_valuable_children() {
        // Heads 10 to 16 of base 1, with as many votes as their number; the
        // least valuable, 10, is high risk.
        let mut changes = vec![change(1, 0, 0, Tier::Medium)];
        changes.extend((10..=16).map(|n| {
            let tier = if n == 10 { Tier::High } else { Tier::Low };
            change(n, 0, n, tier)
        }));
        let stacks = (10..=16).map(|n| stack(n, &[1])).collect();
        let drawn = graph(&report(changes, stacks, Vec::new()));
        let group = &drawn.groups[0];
        assert_eq!(
            shown(group),
            ["pr-1", "pr-12", "pr-13", "pr-14", "pr-15", "pr-16"]
        );
        assert_eq!(group.folds[0].label, "+2 more, 1 high risk");
        assert_eq!(group.folds[0].hides, ids(&[11, 10]));
    }

    #[test]
    fn a_wide_fold_holds_what_is_stacked_on_it_and_never_nests() {
        // The base has heads 10 to 16, and 10 has heads 20 to 26, each with
        // as many votes as its number: 10 and 11 fold, and 10's heads with
        // them. With base 5, "pr-10" sorts first, so 10's own fold is made
        // first and joins the base's; with base 1, 10 is folded first.
        for base in [1, 5] {
            let mut changes = vec![change(base, 0, 0, Tier::Medium)];
            changes.extend(
                (10..=16)
                    .chain(20..=26)
                    .map(|n| change(n, 0, n, Tier::Medium)),
            );
            let mut stacks: Vec<Stack> = (10..=16).map(|n| stack(n, &[base])).collect();
            stacks.extend((20..=26).map(|n| stack(n, &[10])));
            let drawn = graph(&report(changes, stacks, Vec::new()));
            let group = &drawn.groups[0];
            let mut visible = shown(group);
            visible.sort_unstable();
            let mut expected = ids(&[base, 12, 13, 14, 15, 16]);
            expected.sort_unstable();
            assert_eq!(visible, expected, "base {base}");
            assert_eq!(group.folds.len(), 1, "base {base}");
            assert_eq!(group.folds[0].label, "+9 more");
            let mut hides = group.folds[0].hides.clone();
            hides.sort_unstable();
            let mut expected = ids(&[10, 11, 20, 21, 22, 23, 24, 25, 26]);
            expected.sort_unstable();
            assert_eq!(hides, expected, "base {base}");
            assert_eq!(group.visible(), 7);
        }
    }

    #[test]
    fn a_folded_node_makes_no_fold_of_its_own() {
        // As above with base 1, but 20 to 26 are also on 99, which is shown,
        // so they stay out of 1's fold; folded 10 must not fold them again.
        let mut changes = vec![
            change(1, 0, 0, Tier::Medium),
            change(99, 0, 99, Tier::Medium),
        ];
        changes.extend(
            (10..=16)
                .chain(20..=26)
                .map(|n| change(n, 0, n, Tier::Medium)),
        );
        let mut stacks: Vec<Stack> = (10..=16).map(|n| stack(n, &[1])).collect();
        stacks.extend((20..=26).map(|n| stack(n, &[10, 99])));
        let drawn = graph(&report(changes, stacks, Vec::new()));
        let folds: Vec<&str> = drawn.groups[0]
            .folds
            .iter()
            .map(|f| f.id.as_str())
            .collect();
        assert_eq!(folds, ["more-pr-1", "more-pr-99"]);
    }

    #[test]
    fn an_upset_shows_its_first_ten_intersections_shared_first() {
        let changes = (1..=4).map(|n| change(n, 0, 0, Tier::Medium)).collect();
        let report = report(changes, Vec::new(), Vec::new());
        // A file for every set of the four, changing more lines the fewer
        // PRs change it.
        let names: Vec<String> = (1..16u32).map(|mask| format!("f{mask}")).collect();
        let mut files: HashMap<u64, BTreeMap<&str, u64>> = HashMap::new();
        for (i, name) in names.iter().enumerate() {
            let mask = i as u32 + 1;
            for member in 0..4u32 {
                if mask & (1 << member) != 0 {
                    files
                        .entry(u64::from(member) + 1)
                        .or_default()
                        .insert(name.as_str(), 100 / u64::from(mask.count_ones()));
                }
            }
        }
        let upset = overlap("cluster-1".into(), &[1, 2, 3, 4], &report, &files);
        assert!(!upset.venn());
        assert_eq!((upset.regions.len(), upset.shown), (15, INTERSECTIONS));
        // The ten shown are shared; what folds is the one all four change
        // and the four single-PR regions, though those change more lines.
        assert!(upset.regions[..10].iter().all(|r| r.members.len() > 1));
        assert_eq!(upset.folded.as_deref(), Some("... 5 more intersections"));
    }

    #[test]
    fn an_empty_lane_is_counted() {
        let report = report(vec![change(1, 0, 0, Tier::Medium)], Vec::new(), Vec::new());
        assert!(!report.lanes.contains_key(&Lane::Careful));
        assert_eq!(
            lanes(&report),
            BTreeMap::from([(Lane::Fast, 0), (Lane::Standard, 1), (Lane::Careful, 0)])
        );
    }

    #[test]
    fn a_cluster_shows_its_most_valuable_member_and_those_with_edges() {
        // 20 to 22 are alike and have no other edge: 21 has the most votes.
        let changes = vec![
            change(20, 0, 1, Tier::Medium),
            change(21, 0, 5, Tier::Medium),
            change(22, 0, 0, Tier::Medium),
        ];
        let drawn = graph(&report(changes, Vec::new(), vec![vec![20, 21, 22]]));
        let group = &drawn.groups[0];
        assert_eq!(shown(group), ["pr-21"]);
        assert_eq!(group.folds[0].label, "+2 in the cluster");
        assert_eq!(group.folds[0].id, "in-cluster-1");

        // A member with an edge stays, and the others fold into it.
        let changes = vec![
            change(1, 0, 0, Tier::Medium),
            change(20, 0, 1, Tier::Medium),
            change(21, 0, 5, Tier::Medium),
            change(22, 0, 0, Tier::Medium),
        ];
        let drawn = graph(&report(
            changes,
            vec![stack(22, &[1])],
            vec![vec![20, 21, 22]],
        ));
        let group = &drawn.groups[0];
        assert_eq!(shown(group), ["pr-1", "pr-22"]);
        assert_eq!(group.folds[0].hides, ids(&[21, 20]));
        assert_eq!(drawn.independent, 0);
    }

    #[test]
    fn groups_past_a_screen_fold_and_edgeless_prs_are_counted() {
        // Twenty pairs, each a base and a head: two nodes each.
        let changes = (1..=40)
            .map(|n| change(n, 0, 0, Tier::Medium))
            .chain([change(99, 0, 0, Tier::Low)])
            .collect();
        let stacks = (1..=20).map(|n| stack(2 * n, &[2 * n - 1])).collect();
        let drawn = graph(&report(changes, stacks, Vec::new()));
        assert_eq!(drawn.groups.len(), 20);
        assert_eq!(drawn.shown, GRAPH_NODES / 2);
        assert_eq!(drawn.independent, 1);
    }

    #[test]
    fn the_tree_folds_wide_and_deep_subtrees() {
        // 1 has seven heads; 2 heads a chain 2, 3, 4, 5; 30 is on 3 and 20.
        let mut changes: Vec<ChangeReport> =
            (1..=5).map(|n| change(n, 0, 0, Tier::Medium)).collect();
        changes.extend((10..=15).map(|n| change(n, 0, 0, Tier::Medium)));
        changes.push(change(20, 0, 0, Tier::High));
        changes.push(change(30, 0, 0, Tier::Medium));
        let mut stacks: Vec<Stack> = (10..=15).map(|n| stack(n, &[1])).collect();
        stacks.extend((2..=5).map(|n| stack(n, &[n - 1])));
        stacks.push(stack(30, &[3, 20]));
        let report = report(changes, stacks, Vec::new());
        let tree = tree(&report);
        let standard = &tree[1];
        assert_eq!(standard.lane, Some(Lane::Standard));
        // Roots are 1 and 20; every PR is in the tree once.
        let mut all = standard.numbers();
        all.sort_unstable();
        assert_eq!(all, [1, 2, 3, 4, 5, 10, 11, 12, 13, 14, 15, 20, 30]);
        let one = &standard.children[0];
        assert_eq!(one.number, Some(1));
        assert_eq!((one.children.len(), one.shown), (7, 5));
        // 2's subtree folds below the third level: 4, and 5 on it, under 3.
        let two = &one.children[0];
        let three = &two.children[0];
        assert_eq!(three.number, Some(3));
        assert_eq!(three.shown, 0);
        assert_eq!(three.folded.as_deref(), Some("+2 more"));
        // 30 sits under 20, the base reviewed last, and is also on 3.
        let twenty = &standard.children[1];
        assert_eq!(twenty.number, Some(20));
        assert_eq!(twenty.children[0].number, Some(30));
        assert_eq!(twenty.children[0].also_on, [3]);
        // The folded heads of 1 are counted with what is under them.
        assert_eq!(one.folded.as_deref(), Some("+2 more"));
    }

    #[test]
    fn a_cycle_of_stacks_is_broken_so_every_pr_is_in_the_tree() {
        let changes = (1..=4).map(|n| change(n, 0, 0, Tier::Medium)).collect();
        let stacks = vec![
            stack(1, &[3]),
            stack(2, &[1]),
            stack(3, &[2]),
            stack(4, &[3]),
        ];
        let tree = tree(&report(changes, stacks, Vec::new()));
        let mut all: Vec<u64> = tree.iter().flat_map(TreeNode::numbers).collect();
        all.sort_unstable();
        assert_eq!(all, [1, 2, 3, 4]);
        // The cycle closes at 1, which is a root, still also on 3.
        let root = &tree[1].children[0];
        assert_eq!((root.number, root.also_on.as_slice()), (Some(1), &[3][..]));
    }

    #[test]
    fn the_ways_prs_reach_end_points_index_tables_they_share() {
        use crate::codegraph::{CodeGraph, Radius, Step};
        let step = |file: &str, item: &str| Step {
            file: file.into(),
            item: item.into(),
        };
        let mut changes = vec![change(1, 0, 0, Tier::Medium), change(2, 0, 0, Tier::Medium)];
        let reach = |reached: &[&str]| Touched {
            reached: reached.iter().map(|r| r.to_string()).collect(),
            ..Default::default()
        };
        changes[0]
            .reach
            .insert("models".into(), reach(&["m/a.rs", "m/b.rs"]));
        changes[1].reach.insert("models".into(), reach(&["m/b.rs"]));
        let mut report = report(changes, Vec::new(), Vec::new());
        let ways = |list: &[(&str, &[usize])]| {
            let points = list
                .iter()
                .map(|(point, way)| (point.to_string(), way.to_vec()))
                .collect();
            BTreeMap::from([("models".to_string(), points)])
        };
        report.graph = CodeGraph {
            steps: vec![
                step("core/t.rs", "Tensor::matmul"),
                step("m/a.rs", "A::forward"),
                step("m/b.rs", "B::forward"),
                step("core/s.rs", "Shape"),
            ],
            changes: vec![
                Radius {
                    number: 1,
                    edited: 1,
                    // `m/c.rs` is one the PR edits, so its reach doesn't
                    // list it as reached.
                    reached: ways(&[("m/a.rs", &[0, 1]), ("m/b.rs", &[0, 2]), ("m/c.rs", &[0])]),
                    downstream: None,
                },
                Radius {
                    number: 2,
                    edited: 1,
                    reached: ways(&[("m/b.rs", &[3, 0, 2])]),
                    downstream: None,
                },
            ],
            ..Default::default()
        };
        let classifier = Classifier::new(
            &crate::config::Config::parse(
                "[repository]\nowner = \"o\"\nname = \"r\"\n[endpoints.models]\npaths = [\"m/*\"]\n",
            )
            .unwrap(),
            crate::repo::Tree::from_files(["m/a.rs", "m/b.rs", "m/c.rs"]),
        )
        .unwrap();
        let views = Views::build(&report, &[], &classifier);
        assert_eq!(views.endpoints, ["m/a.rs", "m/b.rs"]);
        assert_eq!(views.items.len(), 4);
        assert_eq!(
            views.items[0],
            ("core/t.rs".to_string(), "Tensor::matmul".to_string())
        );
        assert_eq!(views.prs[&1].radius, [(0, vec![0, 1]), (1, vec![0, 2])]);
        assert_eq!(views.prs[&2].radius, [(1, vec![3, 0, 2])]);
        // The paths are in `radius` alone.
        assert!(views.prs[&1].reach["models"].reached.is_empty());
    }

    #[test]
    fn end_points_the_base_tree_lacks_are_placed_for_the_reach_map() {
        let mut changed = change(1, 0, 0, Tier::Medium);
        changed.reach.insert(
            "models".into(),
            Touched {
                added: vec!["m/src/models/new.rs".into()],
                // `gone` was removed from the base after the PR was opened.
                edited: vec!["m/src/models/gone".into(), "m/src/models/llama.rs".into()],
                reached: Vec::new(),
                gone: 1,
            },
        );
        changed.reach.insert(
            "tools".into(),
            Touched {
                added: vec!["cli".into()],
                edited: Vec::new(),
                reached: Vec::new(),
                gone: 0,
            },
        );
        let report = report(vec![changed], Vec::new(), Vec::new());
        let listed = BTreeSet::from(["m/src/models/llama.rs"]);
        let pr = Pr::of(&report.changes[0], &report, &listed);
        let placed: Vec<(&str, &str, &str, &str)> = pr
            .unlisted
            .iter()
            .map(|p| {
                let kind = p.leaf.kind.as_deref().unwrap();
                (p.top.as_str(), p.dir.as_str(), p.leaf.name.as_str(), kind)
            })
            .collect();
        assert_eq!(
            placed,
            [
                ("m", "src/models", "new.rs", "models"),
                ("m", "src/models", "gone", "models"),
                ("cli", "", "cli", "tools"),
            ]
        );
    }

    #[test]
    fn a_topic_shows_only_its_prs_and_the_issues_they_fix() {
        let tagged = |number: u64, topic: &str| {
            let mut c = change(number, 0, 0, Tier::Medium);
            c.topics = vec![crate::report::TopicTag {
                name: topic.into(),
                from: Vec::new(),
            }];
            c
        };
        // 2 is stacked on 1, outside the topic; 3 is on 2; 4 and 5 both
        // fix issue 9, and 6 is alone.
        let changes = vec![
            change(1, 0, 0, Tier::Medium),
            tagged(2, "t"),
            tagged(3, "t"),
            tagged(4, "t"),
            change(5, 0, 0, Tier::Medium),
            tagged(6, "t"),
        ];
        let stacks = vec![stack(2, &[1]), stack(3, &[2])];
        let mut report = report(changes, stacks, Vec::new());
        report.issues = vec![crate::report::IssueReport {
            number: 9,
            title: "issue 9".into(),
            url: String::new(),
            votes: 0,
            topics: Vec::new(),
            fixed_by: vec![
                (4, crate::fixes::How::Closes),
                (5, crate::fixes::How::Closes),
            ],
            problem: 0,
        }];
        let scope = Scope {
            report: &report,
            topic: Some("t"),
        };
        let drawn = graph_of(scope);
        let nodes: Vec<Vec<&str>> = drawn
            .groups
            .iter()
            .map(|g| g.nodes.iter().map(|n| n.id.as_str()).collect())
            .collect();
        assert_eq!(nodes, [vec!["pr-2", "pr-3"], vec!["issue-9", "pr-4"]]);
        assert_eq!(drawn.independent, 1);
        let roots: Vec<u64> = tree_of(scope)[1]
            .children
            .iter()
            .filter_map(|c| c.number)
            .collect();
        assert_eq!(roots, [2, 4, 6]);
        assert_eq!(tree_of(scope)[1].children[0].children[0].number, Some(3));
        // Unfiltered, 1 is there and 2 is under it.
        assert_eq!(graph(&report).groups[0].nodes.len(), 3);
    }

    #[test]
    fn a_topics_lanes_count_its_prs_where_the_tree_puts_them() {
        // 2, in the fast lane, is stacked on 1, in the careful lane: the
        // tree puts it under 1, and it is still a fast lane PR.
        // 3, careful too, is not in the topic.
        let mut changes = vec![change(1, 0, 0, Tier::High), change(2, 0, 0, Tier::Low)];
        changes[0].lane = Lane::Careful;
        changes[1].lane = Lane::Fast;
        let mut other = change(3, 1, 0, Tier::High);
        other.lane = Lane::Careful;
        for c in &mut changes {
            c.topics = vec![crate::report::TopicTag {
                name: "t".into(),
                from: Vec::new(),
            }];
        }
        changes.push(other);
        let mut report = report(changes, vec![stack(2, &[1])], Vec::new());
        report.lanes = [(Lane::Fast, vec![2]), (Lane::Careful, vec![1, 3])].into();
        let scope = Scope {
            report: &report,
            topic: Some("t"),
        };
        let tree = tree_of(scope);
        assert_eq!(tree[0].lane, Some(Lane::Fast));
        assert!(tree[0].children.is_empty());
        assert_eq!(tree[2].children[0].children[0].number, Some(2));
        let lanes = lanes_of(scope);
        assert_eq!(
            lanes.into_iter().collect::<Vec<_>>(),
            [(Lane::Fast, 1), (Lane::Standard, 0), (Lane::Careful, 1)]
        );
    }

    #[test]
    fn script_json_cannot_end_the_script() {
        let mut changes = vec![change(1, 0, 0, Tier::Low)];
        changes[0].title = "</script><b>&amp; caf\u{e9}".into();
        let report = report(changes, Vec::new(), Vec::new());
        let views = Views {
            prs: report
                .changes
                .iter()
                .map(|c| (c.number, Pr::of(c, &report, &BTreeSet::new())))
                .collect(),
            issues: BTreeMap::new(),
            lanes: BTreeMap::new(),
            graph: graph(&report),
            overlaps: Vec::new(),
            tree: tree(&report),
            code: Vec::new(),
            items: Vec::new(),
            language: Language::Rust,
            endpoints: Vec::new(),
            topics: Vec::new(),
            together: Vec::new(),
        };
        let json = views.script_json().unwrap();
        assert!(json.is_ascii());
        assert!(!json.contains(['<', '>', '&']));
        let back: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(back["prs"]["1"]["title"], "</script><b>&amp; caf\u{e9}");
    }

    #[test]
    fn two_circles_share_their_shared_area() {
        for (a, b, shared) in [
            (100.0, 50.0, 20.0),
            (300.0, 300.0, 150.0),
            (80.0, 20.0, 20.0),
        ] {
            let mut pairs = BTreeMap::new();
            pairs.insert((0, 1), shared);
            let c = circles(&[a, b], &pairs);
            assert!((PI * c[0].r * c[0].r - a).abs() < 1e-6);
            assert!((PI * c[1].r * c[1].r - b).abs() < 1e-6);
            let d = ((c[0].x - c[1].x).powi(2) + (c[0].y - c[1].y).powi(2)).sqrt();
            assert!(
                (lens(c[0].r, c[1].r, d) - shared).abs() < 1e-6,
                "{a} {b} {shared}"
            );
            // The box starts at 0, 0.
            assert!((c[0].x - c[0].r).abs() < 1e-9 && (c[0].y - c[0].r).abs() < 1e-9);
        }
        // Sharing nothing, they don't touch.
        let c = circles(&[10.0, 10.0], &BTreeMap::new());
        assert!(c[1].x - c[0].x > c[0].r + c[1].r);
    }

    #[test]
    fn three_circles_keep_each_pairs_overlap() {
        let pairs = BTreeMap::from([((0, 1), 30.0), ((0, 2), 20.0), ((1, 2), 10.0)]);
        let c = circles(&[200.0, 150.0, 100.0], &pairs);
        for ((i, j), shared) in pairs {
            let d = ((c[i].x - c[j].x).powi(2) + (c[i].y - c[j].y).powi(2)).sqrt();
            assert!((lens(c[i].r, c[j].r, d) - shared).abs() < 1e-6, "{i} {j}");
        }
    }

    #[test]
    fn fold_labels_count_high_risk() {
        assert_eq!(more(12, 0), "+12 more");
        assert_eq!(more(12, 3), "+12 more, 3 high risk");
    }
}
