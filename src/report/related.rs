//! What `related` prints: for each change asked about, where the report
//! would place it and what it would say of it, then each open change it
//! relates to, with how.

use super::text::{
    describe_check, describe_duplicate, describe_hours, describe_radius, describe_reach,
    describe_risk, describe_size,
};
use super::{Report, ascii};
use crate::proposed;
use crate::relations::{Asked, Other, Related, Relation};
use crate::workgraph::FileItem;

/// `related` as text: a few lines per change asked about, and two or more
/// per change it relates to.
pub fn related_text(related: &Related, report: &Report) -> String {
    let mut out = String::new();
    for asked in &related.changes {
        describe_asked(&mut out, related, report, asked);
    }
    // Titles and paths from the source, spelled in ASCII.
    ascii(&out)
}

fn describe_asked(out: &mut String, related: &Related, report: &Report, asked: &Asked) {
    let change = asked.change;
    let mut line = |indent: usize, text: &str| {
        out.push_str(&" ".repeat(indent));
        out.push_str(text);
        out.push('\n');
    };
    match related.branch.filter(|_| change.number == proposed::NUMBER) {
        Some(branch) => {
            line(
                0,
                &format!(
                    "{}{} as a pull request against {} ({}), {} commit{}: {}",
                    branch.name,
                    match branch.in_place_of {
                        Some(n) => format!(", in place of #{n},"),
                        None => String::new(),
                    },
                    related.rev,
                    report.short_commit(),
                    branch.commits,
                    if branch.commits == 1 { "" } else { "s" },
                    change.title
                ),
            );
        }
        None => line(
            0,
            &format!("#{} {} {}", change.number, change.title, change.url),
        ),
    }
    line(
        2,
        &format!(
            "lane {}, {} of {} in review order",
            change.lane.name(),
            change.rank,
            asked.in_lane
        ),
    );
    line(2, &describe_risk(&change.risk));
    line(2, &describe_size(change));
    let mut reach = format!("reach {}", describe_reach(change));
    if let Some(radius) = describe_radius(change, &report.endpoints) {
        reach.push_str(&format!("; blast radius {radius}"));
    }
    line(2, &reach);
    for check in &change.checks {
        line(
            2,
            &format!("check: {}", describe_check(report, change.number, check)),
        );
    }
    if change.conflicts_with_rev {
        line(
            2,
            &format!(
                "doesn't merge cleanly onto {}, so which open work it conflicts with isn't known",
                change.compared_with(related.rev)
            ),
        );
    }
    match asked.related.len() {
        0 => line(2, "no open pull request relates to it"),
        n => line(
            2,
            &format!(
                "{n} open pull request{} relate{} to it: {}",
                if n == 1 { "" } else { "s" },
                if n == 1 { "s" } else { "" },
                tally(&asked.related)
            ),
        ),
    }
    for other in &asked.related {
        line(4, &describe_other(other));
        for relation in other.relations {
            line(6, &describe_relation(relation, &report.repository));
        }
    }
}

/// How many relate each way: `it is stacked on 4, 1 conflicts with it, 26
/// change the same items`.
fn tally(related: &[Other]) -> String {
    let ways = [
        ("stacked-on", "it is stacked on ", ""),
        ("base-of", "", " stacked on it"),
        ("duplicates", "", " may be the same work"),
        ("conflicts", "", " conflict with it"),
        ("fix-same-issues", "", " fix the same issues"),
        ("change-same-items", "", " change the same items"),
        ("bump-same-dependency", "", " bump the same dependencies"),
    ];
    let parts: Vec<String> = ways
        .iter()
        .filter_map(|&(kind, before, after)| {
            let n = related
                .iter()
                .filter(|other| other.relations.iter().any(|r| r.kind() == kind))
                .count();
            (n > 0).then(|| format!("{before}{n}{after}"))
        })
        .collect();
    parts.join(", ")
}

/// `#3668 Fused backward [standard 12, 3 votes, 2.1 h]`.
fn describe_other(other: &Other) -> String {
    let mut about = vec![format!("{} {}", other.lane.name(), other.rank)];
    if other.draft {
        about.push("draft".into());
    }
    if other.votes > 0 {
        let s = if other.votes == 1 { "" } else { "s" };
        about.push(format!("{} vote{s}", other.votes));
    }
    about.push(describe_hours(other.hours));
    format!("#{} {} [{}]", other.number, other.title, about.join(", "))
}

/// One relation, from the side of the change asked about.
fn describe_relation(relation: &Relation, repo: &str) -> String {
    match relation {
        Relation::StackedOn => "this is stacked on it: it merges first".into(),
        Relation::BaseOf => "it is stacked on this".into(),
        Relation::Duplicates { evidence } => {
            format!("the same work? {}", describe_duplicate(evidence, repo))
        }
        Relation::Conflicts { files } => format!("conflicts with this in {}", some(files, 3)),
        Relation::FixSameIssues { issues } => {
            let issues: Vec<String> = issues.iter().map(|n| format!("#{n}")).collect();
            format!("also fixes {}", issues.join(", "))
        }
        Relation::ChangeSameItems { items } => {
            format!("also changes {}", describe_items(items))
        }
        Relation::BumpSameDependency { name, manifests } => match manifests.as_slice() {
            [] => format!("also bumps {name}, in other manifests"),
            manifests => format!("also bumps {name}, in {} too", some(manifests, 3)),
        },
    }
}

/// `Tensor::matmul, Tensor::reshape in core/tensor.rs; Linear in
/// nn/linear.rs`, the first few items.
fn describe_items(items: &[FileItem]) -> String {
    let mut files: Vec<(&str, Vec<&str>)> = Vec::new();
    for item in items.iter().take(4) {
        match files.iter_mut().find(|(path, _)| *path == item.path) {
            Some((_, names)) => names.push(&item.item),
            None => files.push((&item.path, vec![&item.item])),
        }
    }
    let shown: Vec<String> = files
        .iter()
        .map(|(path, names)| format!("{} in {path}", names.join(", ")))
        .collect();
    match items.len().saturating_sub(4) {
        0 => shown.join("; "),
        n => format!("{}; and {n} more", shown.join("; ")),
    }
}

/// The first `at_most` of `all`, and how many more.
fn some(all: &[String], at_most: usize) -> String {
    let shown = all[..all.len().min(at_most)].join(", ");
    match all.len().saturating_sub(at_most) {
        0 => shown,
        n => format!("{shown} and {n} more"),
    }
}
