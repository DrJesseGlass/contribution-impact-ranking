//! The report as one HTML page of tabs (M1 steps 9 to 11): an overview
//! with the counts per topic, the review order, the principle checks each
//! pull request breaks, the work graph, duplicates, stacks, the reach map,
//! issues with fixes waiting on merge as problems, and the dependency
//! bumps, those that conflict first. A topic filter
//! applies to every tab. The tables are rendered here and need no script;
//! they are the views' table equivalent, and every part of a score is in
//! them, for screen readers too. Without script the tabs are one page,
//! each a section. The views are drawn by a script in the page from data
//! in the page, so it needs no server or network and opens from disk as
//! well as from Pages. Text from the source is escaped, and characters
//! past ASCII become character references, so the page is ASCII.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use super::text::{
    describe_also, describe_classes, describe_closed, describe_duplicate, describe_edits,
    describe_fixes, describe_hours, describe_radius, describe_reach, describe_reasons,
    describe_shared, describe_stack, describe_too_large, describe_topics, describe_waiting,
    review_time, why_duplicate,
};
use super::{BumpReport, Bumped, ChangeReport, IssueReport, Report};
use crate::checks::{self, Check};
use crate::codegraph::Language;
use crate::conflicts::Conflict;
use crate::fixes::How;
use crate::fork::{Breaks, Picked};
use crate::order::Lane;
use crate::repeats::{Added, CodeCopy};
use crate::scores::Tier;
use crate::together::{self as plans, Plan};
use crate::topics;
use crate::views::Views;
use crate::workgraph::{Overlap, Stack};

use anyhow::Result;

/// Draws the views from `#views-data` into each tab's `#app-*` box, and
/// runs the tabs, the topic filter and the lane picker.
const SCRIPT: &str = include_str!("views.js");

/// What each lane is for.
fn purpose(lane: Lane) -> &'static str {
    match lane {
        Lane::Fast => "Low risk, reviewed in batches.",
        Lane::Standard => "Medium risk, and low-risk changes that are never batched.",
        Lane::Careful => "High risk: careful files, or many end points edited.",
        Lane::Waiting => {
            "Not ready for review, whatever the risk: waiting on the author, another \
                          pull request or a decision."
        }
    }
}

/// What makes a pull request wait, as a sentence after the others on lanes,
/// or nothing when nothing does.
/// Whether the page shows a waiting lane, apart from the three by risk.
fn waits_apart(report: &Report) -> bool {
    report.lanes_shown().contains(&Lane::Waiting)
}

fn waiting_rule(report: &Report) -> String {
    describe_waiting(&report.rules.waiting).map_or_else(String::new, |rule| {
        format!(
            " {} isn't ready for review, and goes to the waiting lane whatever its risk.",
            capitalized(&rule)
        )
    })
}

/// The page's tabs: id and name. Some have a count beside the name, of
/// what they list (see `html`).
const TABS: &[(&str, &str)] = &[
    ("overview", "Overview"),
    ("review", "Review order"),
    ("together", "Merge together"),
    ("checks", "Checks"),
    ("graph", "Work graph"),
    ("duplicates", "Duplicates"),
    ("stacks", "Stacks"),
    ("reach", "Reach map"),
    ("issues", "Issues"),
    ("dependencies", "Dependencies"),
    ("repeats", "Repeated code"),
];

pub fn html(report: &Report, views: &Views) -> Result<String> {
    let mut out = String::new();
    let repo = esc(&report.repository);
    let _ = write!(
        out,
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{repo} review order</title>\n<style>\n{STYLE}</style>\n</head>\n<body>\n"
    );
    let mut facts = format!(
        "{} pull requests and {} open issues with fixes, compared with <code>{}</code> \
         (<code>{}</code>)",
        report.changes.len(),
        report.issues.len(),
        esc(&report.rev),
        esc(report.short_commit())
    );
    if let Some(synced) = report.synced_at {
        let _ = write!(
            facts,
            "; snapshot synced {} UTC",
            synced.strftime("%Y-%m-%d %H:%M")
        );
    }
    let _ = writeln!(
        out,
        "<header class=\"masthead\">\n<h1>{repo}: open pull requests in review order</h1>\n\
         <p>{facts}.</p>\n</header>"
    );
    let counts: BTreeMap<&str, usize> = [
        ("review", report.changes.len()),
        (
            "checks",
            report.changes.iter().map(|c| c.checks.len()).sum(),
        ),
        ("duplicates", report.clusters.len()),
        ("stacks", report.series.len()),
        ("issues", report.issues.len()),
        ("dependencies", report.bumped.len()),
        ("repeats", report.repeats.pieces.len()),
    ]
    .into();
    let _ = writeln!(
        out,
        "<div class=\"bar\">\n<nav class=\"tabs\" aria-label=\"Report\">"
    );
    for (id, name) in TABS {
        let count = counts
            .get(id)
            .map(|n| format!(" <span class=\"count\">{n}</span>"))
            .unwrap_or_default();
        let _ = writeln!(out, "<a href=\"#{id}\">{name}{count}</a>");
    }
    let _ = writeln!(
        out,
        "</nav>\n<div id=\"controls\" hidden></div>\n</div>\n<main>"
    );
    overview(&mut out, report);
    let _ = writeln!(
        out,
        "<section id=\"review\" class=\"tab\">\n<h2>Review order</h2>\n<p class=\"intro\">Three \
         queues, each reviewed from the top{}. Risk decides the lane; within a lane, pull requests \
         go by a score that votes, conflicts with other pull requests and copies of repeated code \
         replaced raise, and review time lowers, and a pull request comes after the ones it is \
         stacked on.{}</p>\n<div id=\"lanes\"></div>",
        if waits_apart(report) {
            ", and a waiting lane apart"
        } else {
            ""
        },
        waiting_rule(report)
    );
    for lane in report.lanes_shown() {
        lane_table(&mut out, report, lane);
    }
    let _ = writeln!(out, "</section>");
    together(&mut out, report);
    principles(&mut out, report);
    view(
        &mut out,
        "graph",
        "Work graph",
        "Pull requests joined by stacks, fixes and duplicates, the largest groups first. Arrows \
         run from a base to the pull request stacked on it, and dashed ones from a pull request \
         to an issue it fixes; dotted boxes hold a duplicate cluster. Click a pull request to \
         select it, and a dashed node to unfold what it holds.",
    );
    let _ = writeln!(
        out,
        "<section id=\"duplicates\" class=\"tab\">\n<h2>Duplicates</h2>\n<p class=\"intro\">Pull \
         requests that look like the same work, and the files they change in common: a Venn \
         diagram for two or three, an UpSet plot for more. Choose a cluster or a pair, then a \
         region for its files. Usually one of a cluster is kept.</p>\n\
         <div id=\"app-duplicates\" class=\"app\" hidden></div>"
    );
    clusters(&mut out, report);
    let _ = writeln!(out, "</section>");
    let _ = writeln!(
        out,
        "<section id=\"stacks\" class=\"tab\">\n<h2>Stacks</h2>\n<p class=\"intro\">Every pull \
         request once, by lane in review order, under the one it is stacked on: review the base \
         first. One stacked on several sits under the one reviewed last.</p>\n\
         <div id=\"app-stacks\" class=\"app\" hidden></div>"
    );
    stacks(&mut out, report);
    let _ = writeln!(out, "</section>");
    view(
        &mut out,
        "reach",
        "Reach map",
        &format!(
            "The code's end points{} by directory, with the ones the selected pull request adds \
             marked +, edits marked ~, and reaches through {} marked >, with the way it \
             reaches each. The more it reaches, the more a review has to check.",
            kinds(report, "and"),
            match report.graph.language {
                Language::Rust => "code",
                Language::Lean => "imports",
            }
        ),
    );
    issues(&mut out, report);
    dependencies(&mut out, report);
    repeats(&mut out, report);
    let _ = writeln!(
        out,
        "</main>\n<script type=\"application/json\" id=\"views-data\">{}</script>\n\
         <script>\n{SCRIPT}</script>\n</body>\n</html>",
        views.script_json()?
    );
    Ok(out)
}

/// The target's end point kinds, as its config names them, in brackets,
/// `last` before the last: " (backends, examples and models)". None
/// without any.
fn kinds(report: &Report, last: &str) -> String {
    let names: Vec<String> = report.endpoints.keys().map(|kind| esc(kind)).collect();
    match names.as_slice() {
        [] => String::new(),
        [one] => format!(" ({one})"),
        [rest @ .., end] => format!(" ({} {last} {end})", rest.join(", ")),
    }
}

/// A tab the script draws.
fn view(out: &mut String, id: &str, name: &str, intro: &str) {
    let _ = writeln!(
        out,
        "<section id=\"{id}\" class=\"tab\">\n<h2>{name}</h2>\n<p class=\"intro\">{intro}</p>\n\
         <noscript><p>This view needs script; the review order holds the same facts.</p>\
         </noscript>\n<div id=\"app-{id}\" class=\"app\" hidden></div>\n</section>"
    );
}

/// The topics an element is shown under, for the filter.
fn topics_attr<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    tags("data-topics", names)
}

/// ` data-topics="a b"`: topic names as an attribute, each once.
fn tags<'a>(attribute: &str, names: impl IntoIterator<Item = &'a str>) -> String {
    let names: std::collections::BTreeSet<&str> = names.into_iter().collect();
    let names: Vec<&str> = names.into_iter().collect();
    format!(" {attribute}=\"{}\"", esc(&names.join(" ")))
}

/// `1 issue`, `3 issues`.
fn counted(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", plural(n))
}

/// `1 family`, `3 families`: [`counted`] for a noun not plural with `s`.
fn counted_as(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn change_topics(report: &Report, numbers: &[u64]) -> String {
    topics_attr(
        numbers
            .iter()
            .filter_map(|n| report.change(*n))
            .flat_map(|c| c.topics.iter().map(|t| t.name.as_str())),
    )
}

fn overview(out: &mut String, report: &Report) {
    let _ = writeln!(
        out,
        "<section id=\"overview\" class=\"tab\">\n<h2>Overview</h2>"
    );
    todo(out, report);
    glossary(out, report);
    let _ = writeln!(
        out,
        "<h3>Topics</h3>\n<p class=\"intro\">Choose a topic to see only its work in every tab, \
         these lists too, or a tab for one view of the whole backlog. A pull request chosen in one \
         tab stays chosen in the others.</p>\n<div class=\"columns\">\n<div>"
    );
    // The most first, each topic followed by its subtopics, the most first.
    let by_count =
        |t: &&super::TopicCount| (std::cmp::Reverse(t.changes), std::cmp::Reverse(t.issues));
    let mut top: Vec<_> = report
        .topics
        .iter()
        .filter(|t| topics::parent(&t.name).is_none())
        .collect();
    top.sort_by_key(by_count);
    let mut topics = Vec::new();
    for topic in top {
        topics.push(topic);
        let mut subtopics: Vec<_> = report
            .topics
            .iter()
            .filter(|t| topics::parent(&t.name) == Some(topic.name.as_str()))
            .collect();
        subtopics.sort_by_key(by_count);
        topics.extend(subtopics);
    }
    let most = topics.iter().map(|t| t.changes).max().unwrap_or(0).max(1);
    let _ = writeln!(
        out,
        "<table class=\"topics\">\n<thead><tr><th scope=\"col\">Topic</th>\
         <th scope=\"col\">Pull requests</th><th scope=\"col\">Issues</th></tr></thead>\n<tbody>"
    );
    for topic in &topics {
        let name = esc(&topic.name);
        // A subtopic is listed under its topic by the rest of its name.
        let (class, shown) = match topic.name.rsplit_once('/') {
            Some((_, sub)) => (" class=\"sub\"", esc(sub)),
            None => ("", name.clone()),
        };
        // A bar is at least a pixel wide, so a topic with one change shows
        // one; a topic only issues have shows none.
        let bar = if topic.changes > 0 {
            format!(
                "<span class=\"bar-fill\" style=\"width: {}px\"></span>",
                (240 * topic.changes / most).max(1)
            )
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "<tr{class}><th scope=\"row\"><a href=\"#tab=review&amp;topic={name}\" \
             data-topic=\"{name}\">{shown}</a></th><td>{bar}{}</td><td>{}</td></tr>",
            topic.changes, topic.issues
        );
    }
    let _ = writeln!(
        out,
        "<tr class=\"none\"><th scope=\"row\">no topic</th><td>{}</td><td>{}</td></tr>\n\
         </tbody>\n</table>\n<p class=\"note\">A pull request can have several topics, and has \
         those of the issues it fixes; an issue counts under its own and its fixes' topics. A \
         subtopic, listed under its topic, is part of it: its work is the topic's too.</p>\n\
         </div>\n<div>\n<h4>At a glance</h4>",
        report.no_topic.changes, report.no_topic.issues
    );
    summary(out, report);
    let _ = writeln!(out, "</div>\n</div>\n</section>");
}

/// How many of each list under "What to do" are shown: the first, of the
/// topic chosen if one is.
const NEXT: usize = 3;
const ASK: usize = 5;

/// The checks that ask an author to split a pull request, and those that
/// say it may close.
const SPLIT: &[&str] = &["too-large", "edits-others"];
const CLOSE: &[&str] = &["duplicates", "fixes-closed"];

/// What to do, first on the page: the next reviews in each lane, the pull
/// requests to ask their authors to split, and those that may close. The
/// terms they use are explained before them.
fn todo(out: &mut String, report: &Report) {
    let _ = writeln!(
        out,
        "<div class=\"todo\">\n<h3>What to do</h3>\n<p class=\"intro\">{} pull requests are \
         open. Each{} is in one of three <a href=\"#term-lane\">lanes</a> by the risk of merging \
         it, and each lane is a queue to review from the top. The <b>fast</b> lane holds low-risk \
         changes, to review in batches, several at a sitting; the <b>careful</b> lane holds \
         high-risk ones, which change <a href=\"#term-tier\">careful files</a> or edit many \
         <a href=\"#term-reach\">end points</a>{}; the \
         <b>standard</b> lane holds the rest. Within a lane, pull requests go by a \
         <a href=\"#term-lane\">score</a>: their <a href=\"#term-votes\">votes</a> \
         (thumbs-up, their own and those of the issues they fix) and the open pull requests they \
         <a href=\"#term-conflicts\">conflict</a> with, over their review time. Review time \
         comes from \
         <a href=\"#term-effective-lines\">effective lines</a>: lines changed, weighted by the \
         kind of file, at {:.0} an hour.{} Each term is explained under \
         <a href=\"#glossary\">How to read this report</a>, after these lists.</p>\n\
         <div class=\"todo-lists\">\n<div>\n<h4>Review next</h4>",
        report.changes.len(),
        if waits_apart(report) {
            " one ready for review"
        } else {
            ""
        },
        kinds(report, "or"),
        report.lines_per_hour,
        match (report.changes.iter())
            .filter(|c| c.lane == Lane::Waiting)
            .count()
        {
            0 => waiting_rule(report),
            n => format!(
                "{} Of the open pull requests, {n} wait, and the lanes below hold the rest.",
                waiting_rule(report)
            ),
        }
    );
    for lane in Lane::REVIEW {
        let numbers = report.lanes.get(&lane).map_or(&[][..], Vec::as_slice);
        let name = lane.name();
        let _ = writeln!(
            out,
            "<h5>{} lane <small>{}</small></h5>",
            capitalized(name),
            purpose(lane)
        );
        todo_list(out, report, numbers, NEXT, |change| {
            let mut why = vec![
                format!("place {}", change.rank),
                format!(
                    "{}, about {}",
                    effective_lines(change.size.effective),
                    review_time(&change.size)
                ),
            ];
            why.push(match change.votes.total() {
                0 => "no votes".to_string(),
                n => counted(n as usize, "vote"),
            });
            why.join("; ")
        });
        let _ = writeln!(
            out,
            "<p class=\"more\"><a href=\"#lane-{name}\">The whole lane</a>: {}</p>",
            tally(report, numbers)
        );
    }
    let split = breaking(report, SPLIT);
    let _ = writeln!(
        out,
        "</div>\n<div>\n<h4>Ask the authors to split</h4>\n<p>Pull requests too large for one \
         review (more than {:.0} effective lines), or that add an end point and also edit \
         others, which is better reviewed apart: {}. The first, in review order:</p>",
        report.one_review,
        tally(report, &split)
    );
    todo_list(out, report, &split, ASK, |change| {
        let mut why = vec![format!(
            "{} lane, place {}",
            change.lane.name(),
            change.rank
        )];
        for check in &change.checks {
            match check {
                Check::TooLarge {
                    effective, hours, ..
                } => why.push(format!(
                    "{}, about {}",
                    effective_lines(*effective),
                    describe_hours(*hours)
                )),
                Check::EditsOthers { adds, edits } => why.push(esc(&describe_edits(adds, edits))),
                _ => {}
            }
        }
        why.join("; ")
    });
    let _ = writeln!(
        out,
        "<p class=\"more\">All of them, with the evidence: <a href=\"#check-too-large\">too \
         large</a>, <a href=\"#check-edits-others\">adds an end point and edits others</a>.</p>"
    );
    let close = breaking(report, CLOSE);
    let _ = writeln!(
        out,
        "</div>\n<div>\n<h4>May close</h4>\n<p>Pull requests like an open one opened earlier, \
         or that fix an issue that is closed: {}. Look at them before a review: of copies of the \
         same work usually one is kept, and the fix of a closed issue may no longer be needed. \
         The first, in review order:</p>",
        tally(report, &close)
    );
    todo_list(out, report, &close, ASK, |change| {
        let mut why = vec![format!(
            "{} lane, place {}",
            change.lane.name(),
            change.rank
        )];
        for check in &change.checks {
            match check {
                Check::Duplicates { earlier } => {
                    why.push(format!("like {}, opened earlier", links(earlier)));
                }
                Check::FixesClosed { issues } => {
                    for issue in issues {
                        why.push(format!(
                            "fixes <a href=\"{}\">#{}</a>, {}",
                            esc(&issue.url),
                            issue.number,
                            esc(&describe_closed(report, change.number, issue))
                        ));
                    }
                }
                _ => {}
            }
        }
        why.join("; ")
    });
    let _ = writeln!(
        out,
        "<p class=\"more\">All of them, with the evidence: \
         <a href=\"#check-duplicates\">duplicates</a>, <a href=\"#check-fixes-closed\">fixes a \
         closed issue</a>; and every cluster of the same work under \
         <a href=\"#duplicates\">Duplicates</a>.</p>\n</div>\n</div>\n</div>"
    );
}

/// `1 effective line`, `under 1 effective line`, `59 effective lines`.
fn effective_lines(effective: f64) -> String {
    if effective > 0.0 && effective < 0.5 {
        "under 1 effective line".to_string()
    } else {
        counted(effective.round() as usize, "effective line")
    }
}

/// The changes that break any of these checks, in review order.
fn breaking(report: &Report, names: &[&str]) -> Vec<u64> {
    let mut changes: Vec<&ChangeReport> = report
        .changes
        .iter()
        .filter(|c| c.checks.iter().any(|check| names.contains(&check.name())))
        .collect();
    changes.sort_by_key(|c| (c.lane, c.rank));
    changes.iter().map(|c| c.number).collect()
}

/// A list of the first `first` of `numbers`, each with `why`. It holds the
/// first of each topic too, hidden: the script shows the first the topic
/// filter leaves, so the list is right under any topic.
fn todo_list(
    out: &mut String,
    report: &Report,
    numbers: &[u64],
    first: usize,
    why: impl Fn(&ChangeReport) -> String,
) {
    let _ = writeln!(out, "<ul class=\"todo-list\" data-first=\"{first}\">");
    let mut shown = 0;
    let mut of_topic: BTreeMap<&str, usize> = BTreeMap::new();
    for change in numbers.iter().filter_map(|n| report.change(*n)) {
        let mut keep = shown < first;
        for topic in &change.topics {
            let count = of_topic.entry(topic.name.as_str()).or_default();
            keep |= *count < first;
            *count += 1;
        }
        if !keep {
            continue;
        }
        let hidden = if shown < first { "" } else { " hidden" };
        shown += 1;
        let draft = if change.draft {
            " <span class=\"tag\">draft</span>"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "<li{}{hidden}>{} {}{draft}<small>{}</small></li>",
            change_topics(report, &[change.number]),
            link(change.number),
            esc(&change.title),
            why(change)
        );
    }
    let empty = if numbers.is_empty() { "" } else { " hidden" };
    let _ = writeln!(out, "<li class=\"empty\"{empty}>None.</li>\n</ul>");
}

/// How many `numbers` there are, of all and of each topic; the script shows
/// the count of the topic chosen.
fn tally(report: &Report, numbers: &[u64]) -> String {
    let mut of_topic: BTreeMap<&str, usize> = BTreeMap::new();
    for change in numbers.iter().filter_map(|n| report.change(*n)) {
        for topic in &change.topics {
            *of_topic.entry(topic.name.as_str()).or_default() += 1;
        }
    }
    let by: Vec<String> = of_topic
        .iter()
        .map(|(name, count)| format!("{name}={count}"))
        .collect();
    format!(
        "<span class=\"tally\" data-all=\"{0}\" data-by-topic=\"{1}\">{0}</span>",
        numbers.len(),
        esc(&by.join(" "))
    )
}

fn summary(out: &mut String, report: &Report) {
    let in_lane = |lane: Lane| report.lanes.get(&lane).map_or(0, Vec::len);
    let lanes: Vec<String> = report
        .lanes_shown()
        .iter()
        .map(|&lane| {
            format!(
                "<a href=\"#lane-{0}\">{0} {1}</a>",
                lane.name(),
                in_lane(lane)
            )
        })
        .collect();
    let mut tiers: BTreeMap<Tier, usize> = BTreeMap::new();
    for change in &report.changes {
        *tiers.entry(change.risk.tier).or_default() += 1;
    }
    let lowered = report.changes.iter().filter(|c| c.risk.lowered).count();
    let tiers: Vec<String> = tiers
        .iter()
        .rev()
        .map(|(tier, count)| match tier {
            Tier::Medium if lowered > 0 => {
                format!("medium {count} ({lowered} lowered from high)")
            }
            tier => format!("{} {count}", tier.name()),
        })
        .collect();
    // A change can fix several issues.
    let fixing: BTreeSet<u64> = report
        .issues
        .iter()
        .flat_map(|i| i.fixed_by.iter().map(|(number, _)| *number))
        .collect();
    let inheriting = report
        .changes
        .iter()
        .filter(|c| c.votes.inherited() > 0)
        .count();
    let endpoints: Vec<String> = report
        .endpoints
        .iter()
        .map(|(kind, count)| format!("{} {count}", esc(kind)))
        .collect();
    let broken: Vec<String> = checks::NAMES
        .iter()
        .map(|name| {
            let n = report
                .changes
                .iter()
                .filter(|c| c.checks.iter().any(|check| check.name() == *name))
                .count();
            format!("<a href=\"#check-{name}\">{}</a> {n}", checks::title(name))
        })
        .collect();
    // The tab's badge counts checks broken; a pull request can break
    // several.
    let breaking = counted(
        report
            .changes
            .iter()
            .filter(|c| !c.checks.is_empty())
            .count(),
        "pull request",
    );
    let broken_all = counted(
        report.changes.iter().map(|c| c.checks.len()).sum(),
        "principle check",
    );
    let _ = writeln!(
        out,
        "<ul class=\"summary\">\n\
         <li>Lanes: {}</li>\n\
         <li>Risk: {}</li>\n\
         <li><a href=\"#checks\">{broken_all} broken</a> by {breaking}: {}</li>\n\
         <li><a href=\"#issues\">{} open issues</a> ({} problems) have a fix waiting on merge, \
         in {} pull requests; {inheriting} pull requests count an issue's votes</li>\n\
         <li><a href=\"#dependencies\">{} dependencies bumped</a>, {} of them by several pull \
         requests</li>\n\
         <li><a href=\"#stacks\">{} stacks in {} series</a>; <a href=\"#duplicates\">{} duplicate \
         pairs in {} clusters</a>; {} overlapping pairs, among {} pull requests compared</li>\n\
         <li><a href=\"#repeats\">{}</a> in {} families of copies, which would replace {} lines; \
         open pull requests edit {}</li>\n\
         <li>End points: {}</li>\n</ul>",
        lanes.join(", "),
        tiers.join(", "),
        broken.join(", "),
        report.issues.len(),
        report.problems.len(),
        fixing.len(),
        report.bumped.len(),
        report.bumped.iter().filter(|b| b.changes.len() > 1).count(),
        report.stacks.len(),
        report.series.len(),
        report.duplicates.len(),
        report.clusters.len(),
        report.overlaps.len(),
        report.compared,
        counted_as(
            report.repeats.pieces.len(),
            "piece of repeated code",
            "pieces of repeated code"
        ),
        report.repeats.families().count(),
        report.repeats.replaced(),
        counted_as(
            report
                .repeats
                .families()
                .filter(|f| !f.changes.is_empty())
                .count(),
            "family",
            "families"
        ),
        endpoints.join(", ")
    );
    if !report.warnings.is_empty() {
        let _ = writeln!(out, "<ul class=\"warnings\">");
        for warning in &report.warnings {
            let _ = writeln!(out, "<li>Warning: {}</li>", esc(warning));
        }
        let _ = writeln!(out, "</ul>");
    }
}

fn lane_table(out: &mut String, report: &Report, lane: Lane) {
    let numbers = report.lanes.get(&lane).map_or(&[][..], Vec::as_slice);
    let name = lane.name();
    let _ = writeln!(
        out,
        "<section id=\"lane-{name}\" class=\"lane\">\n<h3>{} lane: \
         <span class=\"shown\">{}</span></h3>\n<p>{}</p>",
        capitalized(name),
        numbers.len(),
        purpose(lane)
    );
    if numbers.is_empty() {
        let _ = writeln!(out, "</section>");
        return;
    }
    let _ = writeln!(
        out,
        "<div class=\"scroll\"><table>\n<thead><tr>{}</tr></thead>\n<tbody>",
        COLUMNS
            .iter()
            .map(|(name, gloss)| format!("<th scope=\"col\">{name}<small>{gloss}</small></th>"))
            .collect::<String>()
    );
    for number in numbers {
        if let Some(change) = report.change(*number) {
            row(out, report, change);
        }
    }
    let _ = writeln!(out, "</tbody>\n</table></div>\n</section>");
}

/// The review order's columns, each with what it holds.
const COLUMNS: &[(&str, &str)] = &[
    ("Place", "in the lane, and why"),
    ("Pull request", "title, author, checks it breaks"),
    ("Types", "kinds of change"),
    ("Reach", "end points +added ~edited, and blast radius"),
    ("Size", "effective lines"),
    ("Risk", "tier H, M or L, and why"),
    ("Votes", "own and its issues'"),
    ("Work graph", "stacks, duplicates, overlaps, conflicts"),
];

fn row(out: &mut String, report: &Report, change: &ChangeReport) {
    let repo = &report.repository;
    let _ = write!(
        out,
        "<tr id=\"pr-{0}\"{4}><td><a class=\"place\" href=\"#pr-{0}\" title=\"A link to this \
         row\">{1}</a><small>{5}</small></td><td><a href=\"{2}\">#{0}</a> {3}",
        change.number,
        change.rank,
        esc(&change.url),
        esc(&change.title),
        change_topics(report, &[change.number]),
        why_place(report, change)
    );
    let mut meta = Vec::new();
    if let Some(author) = &change.author {
        meta.push(format!("by {}", esc(author)));
    }
    meta.push(format!(
        "updated {}",
        change.updated_at.strftime("%Y-%m-%d")
    ));
    meta.push(format!("+{} -{}", change.additions, change.deletions));
    let draft = if change.draft {
        "<span class=\"tag\">draft</span> "
    } else {
        ""
    };
    // What it waits on, a draft's tag aside.
    let waits: String = change
        .waiting
        .iter()
        .filter(|reason| !(change.draft && *reason == "draft"))
        .map(|reason| format!("<span class=\"tag\">{}</span> ", esc(reason)))
        .collect();
    let _ = write!(out, "<small>{draft}{waits}{}</small>", meta.join(", "));
    if !change.topics.is_empty() {
        let _ = write!(
            out,
            "<small class=\"topics\">{}</small>",
            esc(&describe_topics(&change.topics))
        );
    }
    if !change.checks.is_empty() {
        let _ = write!(out, "<ul class=\"checks\">");
        for check in &change.checks {
            let _ = write!(
                out,
                "<li><a href=\"#check-{}\">{}</a>: {}</li>",
                check.name(),
                checks::title(check.name()),
                check_evidence(report, change.number, check)
            );
        }
        let _ = write!(out, "</ul>");
    }
    let _ = write!(out, "</td>");

    // Types, machines, and what an addition also changes.
    let _ = write!(out, "<td>");
    let types: Vec<String> = change.types.iter().map(|t| esc(&t.name)).collect();
    let _ = write!(
        out,
        "{}",
        if types.is_empty() {
            "-".to_string()
        } else {
            types.join(", ")
        }
    );
    if !change.machines.is_empty() {
        let _ = write!(
            out,
            " <small>[{}]</small>",
            esc(&change.machines.join(", "))
        );
    }
    for t in change.types.iter().filter(|t| !t.also_changes.is_empty()) {
        let files: usize = t.also_changes.iter().map(|g| g.paths.len()).sum();
        let _ = write!(
            out,
            "<small class=\"note\">{} also changes {files} file{}: {}</small>",
            esc(&t.name),
            plural(files),
            esc(&describe_also(change, &t.name))
        );
    }
    let _ = write!(out, "</td><td>{}", esc(&describe_reach(change)));
    if let Some(radius) = describe_radius(change, &report.endpoints) {
        let _ = write!(
            out,
            "<small class=\"note\"><a href=\"#tab=reach&amp;pr={}\">blast radius</a>: {}</small>",
            change.number,
            esc(&radius)
        );
    }
    let _ = write!(out, "</td>");

    // Size.
    let at_least = if change.partial { "at least " } else { "" };
    let _ = write!(
        out,
        "<td>{at_least}{:.0} lines, {}<small>",
        change.size.effective,
        review_time(&change.size)
    );
    if change.own_commits {
        let _ = write!(out, "in its own commits; ");
    }
    let _ = write!(out, "{}</small></td>", esc(&describe_classes(&change.size)));

    // Risk.
    let risk = &change.risk;
    let tier = risk.tier.name();
    let letter = tier[..1].to_uppercase();
    let lowered = if risk.lowered {
        ", lowered from high"
    } else {
        ""
    };
    let _ = write!(
        out,
        "<td><span class=\"tier {tier}\"><b>{letter}</b> {tier}</span>{lowered}"
    );
    let reasons = describe_reasons(risk);
    if !reasons.is_empty() {
        let _ = write!(out, ": {}", esc(&reasons.join("; ")));
    }
    let _ = write!(out, "<small>{}</small></td>", esc(&describe_shared(risk)));

    // Votes.
    let votes = &change.votes;
    let _ = write!(out, "<td>{}<small>own {}", votes.total(), votes.own);
    for (inherited, text) in votes.through.iter().zip(describe_fixes(votes, repo)) {
        let issue = &inherited.issue;
        let _ = write!(
            out,
            "; <a href=\"https://github.com/{}/issues/{}\">{}</a>",
            esc(&issue.repo),
            issue.number,
            esc(&text)
        );
    }
    let _ = write!(out, "</small></td><td>");
    work(out, report, change);
    let _ = writeln!(out, "</td></tr>");
}

/// The factors of a change's score that its counts and the target's
/// exponents leave in, each with its exponent unless that is 1:
/// `(1 + 2 votes) x (1 + 3 conflicts) over 1.6 h`, or `no votes or
/// conflicts, over 12 min`. Copies replaced are named only when there are
/// some, as few changes replace any.
fn factors(report: &Report, change: &ChangeReport) -> String {
    let weights = &report.rank_weights;
    let power = |exponent: f64| {
        if exponent == 1.0 {
            String::new()
        } else {
            format!("<sup>{exponent}</sup>")
        }
    };
    let mut product = Vec::new();
    let mut none = Vec::new();
    for (count, noun, exponent) in [
        (change.votes.total() as usize, "vote", weights.votes),
        (change.conflicts.len(), "conflict", weights.conflicts),
    ] {
        // Its conflicts aren't known when it conflicts with the revision,
        // which its place says next.
        if exponent == 0.0 || (noun == "conflict" && change.conflicts_with_rev) {
            continue;
        }
        if count == 0 {
            none.push(format!("{noun}s"));
        } else {
            product.push(format!("(1 + {}){}", counted(count, noun), power(exponent)));
        }
    }
    if change.replaced > 0 && weights.replaced > 0.0 {
        product.push(format!(
            "(1 + {} replaced){}",
            counted_as(change.replaced, "copy", "copies"),
            power(weights.replaced)
        ));
    }
    let text = match (product.is_empty(), none.is_empty()) {
        (false, _) => product.join(" x "),
        (true, false) => format!("no {},", none.join(" or ")),
        (true, true) => String::new(),
    };
    let time = format!("{}{}", review_time(&change.size), power(weights.hours));
    match (text.is_empty(), weights.hours > 0.0) {
        (false, true) => format!("{text} over {time}"),
        (false, false) => text.trim_end_matches(',').to_string(),
        (true, true) => format!("{time} of review"),
        (true, false) => "1".to_string(),
    }
}

/// A score: whole from 10, one decimal from 0.1, and below that two
/// significant figures, so that none is shown as 0. Exponents are bounded
/// so a score is above 0 and finite, but one that isn't is shown as it is.
fn rate(per_hour: f64) -> String {
    if !(per_hour > 0.0 && per_hour.is_finite()) {
        format!("{per_hour}")
    } else if per_hour >= 9.95 {
        format!("{per_hour:.0}")
    } else if per_hour >= 0.095 {
        format!("{per_hour:.1}")
    } else {
        let decimals = (1 - per_hour.log10().floor() as i32).max(1) as usize;
        format!("{per_hour:.decimals$}")
    }
}

/// Why a change is at its place in its lane: its score and the factors it
/// multiplies, and the rules that move it: after its bases, before the
/// changes stacked on it, and with its duplicates. Drafts go after ready
/// changes unless one of those rules takes them ahead.
fn why_place(report: &Report, change: &ChangeReport) -> String {
    let mut why = vec![format!(
        "score {}: {}",
        rate(change.score),
        factors(report, change)
    )];
    if change.conflicts_with_rev && report.rank_weights.conflicts > 0.0 {
        why.push(format!(
            "it conflicts with <code>{}</code>, so its conflicts with others aren't known",
            esc(change.compared_with(&report.rev))
        ));
    }
    if !change.waiting.is_empty() {
        why.push(format!(
            "waiting ({}), so in the waiting lane",
            esc(&change.waiting.join(", "))
        ));
    }
    if change.draft {
        // A change stacked on it, or its cluster, can take it ahead of
        // ready ones; the reasons below say which.
        why.push(
            if change.ahead_of_ready || change.lane == Lane::Waiting && report.rules.waiting.drafts
            {
                "a draft"
            } else if change.lane == Lane::Waiting {
                "a draft, so after the others"
            } else {
                "a draft, so after those ready"
            }
            .to_string(),
        );
    }
    // Its lane holds every open change, reported or not.
    let lane = report
        .lanes
        .get(&change.lane)
        .map_or(&[][..], Vec::as_slice);
    let in_lane = |n: &u64| lane.contains(n);
    let bases: Vec<u64> = report
        .stack(change.number)
        .map(|stack| stack.bases.iter().copied().filter(in_lane).collect())
        .unwrap_or_default();
    if !bases.is_empty() {
        why.push(format!(
            "after {}, its base{}",
            links(&bases),
            plural(bases.len())
        ));
    }
    // Its place can come from them: a change's bases come before it.
    let heads: Vec<u64> = change.base_of.iter().copied().filter(in_lane).collect();
    if !heads.is_empty() {
        why.push(format!("before {}, stacked on it", links(&heads)));
    }
    // A cluster's members follow the first of them in the lane.
    let first = change
        .cluster
        .and_then(|i| report.clusters.get(i))
        .and_then(|members| lane.iter().copied().find(|n| members.contains(n)));
    // Unless it is a base, said already.
    if let Some(first) = first.filter(|first| *first != change.number && !bases.contains(first)) {
        why.push(format!(
            "follows {}, first in the lane of its <a href=\"#term-work-graph\">cluster of \
             duplicates</a>",
            link(first)
        ));
    }
    why.join("; ")
}

/// Stacks, clusters, duplicates and overlaps of a change.
fn work(out: &mut String, report: &Report, change: &ChangeReport) {
    let mut parts = Vec::new();
    if let Some(branch) = &change.branch {
        parts.push(format!(
            "lands on <code>{}</code>, so it is compared with that branch, not <code>{}</code>, \
             and with the pull requests that land there",
            esc(branch),
            esc(&report.rev)
        ));
    }
    if let Some(stack) = report.stack(change.number) {
        parts.push(stacked(stack));
    }
    if !change.base_of.is_empty() {
        parts.push(format!("base of {}", links(&change.base_of)));
    }
    if let Some(cluster) = change.cluster {
        let others: Vec<u64> = report.clusters[cluster]
            .iter()
            .copied()
            .filter(|&n| n != change.number)
            .collect();
        parts.push(format!(
            "<a href=\"#cluster-{}\">cluster {}</a> with {}",
            cluster + 1,
            cluster + 1,
            links(&others)
        ));
    }
    for (other, duplicate) in report.duplicates_of(change.number) {
        parts.push(format!(
            "duplicates {}: {}",
            link(other),
            esc(&describe_duplicate(&duplicate.evidence, &report.repository))
        ));
    }
    let overlaps: Vec<(u64, &Overlap)> = report.overlaps_of(change.number).collect();
    if !overlaps.is_empty() {
        let mut list = String::new();
        for (other, overlap) in &overlaps {
            let _ = write!(list, "<li>{}: {}</li>", link(*other), shared_items(overlap));
        }
        parts.push(format!(
            "<details><summary>overlaps {} pull request{}</summary><ul>{list}</ul></details>",
            overlaps.len(),
            plural(overlaps.len())
        ));
    }
    if change.conflicts_with_rev {
        parts.push(format!(
            "<a href=\"#term-conflicts\">conflicts</a> with <code>{}</code>, so it needs a \
             rebase",
            esc(change.compared_with(&report.rev))
        ));
    }
    let mut conflicts: Vec<(u64, &Conflict)> = report.conflicts.of(change.number).collect();
    conflicts.sort_by_key(|(other, _)| *other);
    if !conflicts.is_empty() {
        let mut list = String::new();
        for (other, conflict) in &conflicts {
            let files: Vec<String> = conflict
                .files
                .iter()
                .map(|f| format!("<code>{}</code>", esc(f)))
                .collect();
            let _ = write!(list, "<li>{}: {}</li>", link(*other), files.join(", "));
        }
        parts.push(format!(
            "<details><summary><a href=\"#term-conflicts\">conflicts</a> with {} pull \
             request{}</summary><ul>{list}</ul></details>",
            conflicts.len(),
            plural(conflicts.len())
        ));
    }
    let mut list = String::new();
    let mut edited = 0;
    for piece in &report.repeats.pieces {
        for family in piece
            .families
            .iter()
            .filter(|f| f.changes.contains(&change.number))
        {
            edited += 1;
            let _ = write!(
                list,
                "<li><a href=\"#{}\"><code>{}</code></a>: {} copies in {}</li>",
                repeat_id(&piece.name),
                esc(family.name()),
                family.copies.len(),
                counted(family.files(), "file")
            );
        }
    }
    if edited > 0 {
        parts.push(format!(
            "<details><summary>edits <a href=\"#term-repeated-code\">repeated code</a>: {}\
             </summary><ul>{list}</ul></details>",
            counted_as(edited, "family", "families")
        ));
    }
    if let Some(copies) = report
        .repeats
        .of(change.number)
        .filter(|c| !c.replaces.is_empty())
    {
        let list: String = copies
            .replaces
            .iter()
            .map(|replaced| {
                let cuts: Vec<String> = replaced
                    .cuts
                    .iter()
                    .map(|cut| {
                        let how = if cut.left == 0 {
                            "removed".to_string()
                        } else {
                            format!("cut from {} lines to {}", cut.lines, cut.left)
                        };
                        format!(
                            "<code>{}</code> in <code>{}</code> {how}",
                            esc(&cut.item),
                            esc(&cut.file)
                        )
                    })
                    .collect();
                format!(
                    "<li><a href=\"#{}\"><code>{}</code></a>: {} of {} copies; {}</li>",
                    repeat_id(&replaced.family.piece),
                    esc(&replaced.family.name),
                    replaced.count,
                    replaced.family.copies,
                    cuts.join(", ")
                )
            })
            .collect();
        parts.push(format!(
            "<details><summary>replaces <a href=\"#term-copies-replaced\">{}</a> of repeated \
             code</summary><ul>{list}</ul></details>",
            counted_as(copies.replaced(), "copy", "copies")
        ));
    }
    if parts.is_empty() {
        let _ = write!(out, "-");
    }
    for part in parts {
        let _ = write!(out, "<div>{part}</div>");
    }
}

/// The items two changes both change, by file: `a.rs (f, g and 2 more)`.
fn shared_items(overlap: &Overlap) -> String {
    let mut by_file: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for item in &overlap.items {
        by_file.entry(&item.path).or_default().push(&item.item);
    }
    let files: Vec<String> = by_file
        .iter()
        .map(|(path, items)| {
            let shown: Vec<String> = items.iter().take(3).map(|i| esc(i)).collect();
            let more = match items.len().saturating_sub(3) {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            format!("<code>{}</code> ({}{more})", esc(path), shown.join(", "))
        })
        .collect();
    files.join(", ")
}

fn clusters(out: &mut String, report: &Report) {
    let _ = writeln!(
        out,
        "<h3>Clusters: <span class=\"shown\">{}</span></h3>\n<p>Pull requests look like the \
         same work when they share commits, close the same issue, add the same item, make the \
         same change to a file, or have alike titles over a rarely changed item. Within a \
         lane, a cluster's members are listed together.</p>",
        report.clusters.len()
    );
    for (i, cluster) in report.clusters.iter().enumerate() {
        let _ = writeln!(
            out,
            "<div class=\"entry\"{2}>\n<h4 id=\"cluster-{0}\">Cluster {0}: {1}</h4>\n<ul>",
            i + 1,
            links(cluster),
            change_topics(report, cluster)
        );
        for number in cluster {
            let _ = writeln!(out, "<li>{}</li>", member(report, *number));
        }
        let _ = writeln!(out, "</ul>\n<ul class=\"evidence\">");
        for duplicate in &report.duplicates {
            let (a, b) = duplicate.pair;
            if cluster.contains(&a) {
                let _ = writeln!(
                    out,
                    "<li>{} and {}: {}</li>",
                    link(a),
                    link(b),
                    esc(&describe_duplicate(&duplicate.evidence, &report.repository))
                );
            }
        }
        let _ = writeln!(out, "</ul>\n</div>");
    }
}

fn stacks(out: &mut String, report: &Report) {
    let _ = writeln!(
        out,
        "<h3>Series: <span class=\"shown\">{}</span></h3>\n<p>{} pull requests are stacked on \
         others, in these series. One stacked on others holds their commits; its size and risk \
         are of its own commits, and each lane lists its bases before it.</p>",
        report.series.len(),
        report.stacks.len()
    );
    for series in &report.series {
        let _ = writeln!(
            out,
            "<div class=\"entry\"{}>\n<h4>Series {}</h4>\n<ul>",
            change_topics(report, series),
            links(series)
        );
        for number in series {
            let more = report
                .stack(*number)
                .map(|stack| format!("; {}", stacked(stack)))
                .unwrap_or_default();
            let _ = writeln!(out, "<li>{}</li>", member_with(report, *number, &more));
        }
        let _ = writeln!(out, "</ul>\n</div>");
    }
}

/// Which pull requests to merge together: a plan per lane and per topic,
/// and the drawing of the one chosen.
fn together(out: &mut String, report: &Report) {
    let waiting = if report.lanes_shown().contains(&Lane::Waiting) {
        " Those in the waiting lane aren't considered."
    } else {
        ""
    };
    let _ = writeln!(
        out,
        "<section id=\"together\" class=\"tab\">\n<h2>Merge together</h2>\n<p class=\"intro\">Of \
         each lane's first {} pull requests, and each topic's, the set worth most that merges \
         together: no two in it conflict or look like the same work, and one stacked on others \
         comes after them.{waiting} Merge it from the top. The rest are left out, each with why, \
         and the open pull requests listed after it then need a rebase. Choose a topic above for \
         its plan.{built}</p>\n<div id=\"app-together\" class=\"app\" hidden></div>\n<div id=\"plans\">",
        plans::FIRST,
        built = built_intro(report)
    );
    if report.together.is_empty() {
        let _ = writeln!(
            out,
            "<p class=\"note\">No plans: they are made by <code>report</code>, which merges \
             each with git.</p>"
        );
    }
    for plan in &report.together {
        plan_html(out, report, plan);
    }
    let _ = writeln!(out, "</div>\n</section>");
}

fn plan_html(out: &mut String, report: &Report, plan: &Plan) {
    let name = match plan.scope.strip_prefix("topic ") {
        Some(topic) => format!("Topic {}", esc(topic)),
        None => capitalized(&esc(&plan.scope)),
    };
    let (score, hours) = plan
        .merge
        .iter()
        .filter_map(|&n| report.change(n))
        .fold((0.0, 0.0), |(s, h), c| (s + c.score, h + c.size.hours));
    let _ = writeln!(
        out,
        "<div class=\"plan entry\" data-plan=\"{}\">\n<h3>{name}: merge {} of its first {}</h3>\n\
         <p>Score {score:.2} together, {} of review{}.</p>",
        esc(&plan.scope),
        plan.merge.len(),
        plan.considered.len(),
        describe_hours(hours),
        match plan.merged {
            true => "; merged with git one at a time in this order",
            false => "; not merged with git",
        }
    );
    let file = |f: &str| format!("<code>{}</code>", esc(f));
    if !plan.merge.is_empty() {
        let _ = writeln!(out, "<ol class=\"merge\">");
        for &n in &plan.merge {
            let score = report
                .change(n)
                .map(|c| format!("; score {:.2}", c.score))
                .unwrap_or_default();
            let _ = writeln!(out, "<li>{}</li>", member_with(report, n, &score));
        }
        let _ = writeln!(out, "</ol>");
    }
    if !plan.left_out.is_empty() {
        let _ = writeln!(out, "<h4>Left out</h4>\n<ul>");
        for left in &plan.left_out {
            let why = format!("; {}", left.why.describe(&link, &file));
            let _ = writeln!(out, "<li>{}</li>", member_with(report, left.number, &why));
        }
        let _ = writeln!(out, "</ul>");
    }
    if !plan.rebase.is_empty() {
        let _ = writeln!(out, "<h4>Then needing a rebase</h4>\n<ul>");
        for rebase in &plan.rebase {
            let with: Vec<String> = rebase
                .with
                .iter()
                .map(|w| format!("{} in {}", link(w.number), plans::some(&w.files, &file)))
                .collect();
            let with = format!("; conflicts with {}", with.join("; "));
            let _ = writeln!(
                out,
                "<li>{}</li>",
                member_with(report, rebase.number, &with)
            );
        }
        let _ = writeln!(out, "</ul>");
    }
    if let Some(picked) = report.built.iter().find(|p| p.scope == plan.scope) {
        built_html(out, report, picked);
    }
    let _ = writeln!(out, "</div>");
}

/// Which plans' sets were built, of those shown: none, if none was.
fn built_intro(report: &Report) -> String {
    let scopes: Vec<String> = (report.together.iter())
        .filter(|plan| report.built.iter().any(|b| b.scope == plan.scope))
        .map(|plan| format!("the {}", esc(&plan.scope)))
        .collect();
    let (sets, are) = match scopes.as_slice() {
        [] => return String::new(),
        [one] => (format!("set of {one}"), "is"),
        [rest @ .., last] => (format!("sets of {} and {last}", rest.join(", ")), "are"),
    };
    format!(
        " The {sets} {are} built and tested too, sandboxed, with the target's steps: a pull \
         request whose merge fails one, when those before it pass, is left out, with what it \
         printed."
    )
}

/// How a plan's set did, built and tested: each pull request left out once
/// built, with why and what it printed, and how the branch, or the revision
/// itself, did.
fn built_html(out: &mut String, report: &Report, picked: &Picked) {
    use super::together::{describe_seconds, took};
    let built = &picked.built;
    let printed =
        |step: &crate::fork::StepRun| format!("<pre class=\"printed\">{}</pre>", esc(&step.output));
    let short = |commit: &str| commit.get(..12).unwrap_or(commit).to_string();
    let on = match picked.revision == report.commit {
        true => String::new(),
        false => format!(
            ", on {} rather than the plan's revision",
            esc(&short(&picked.revision))
        ),
    };
    let _ = writeln!(
        out,
        "<h4>Built</h4>\n<p>As the branch <code>{}</code>{on}, merging {} of them{}.</p>",
        esc(&picked.branch),
        built.merged.len(),
        match built.merged.is_empty() {
            true => String::new(),
            false => format!(": {}", links(&built.merged)),
        }
    );
    if !built.left_out.is_empty() {
        let _ = writeln!(out, "<h4>Left out once built</h4>\n<ul>");
        for broken in &built.left_out {
            let (why, step) = match &broken.why {
                Breaks::Fails { step } => (
                    format!(
                        "; fails {}, twice, once merged after those before it, which pass it; {}",
                        esc(&step.name),
                        took(step)
                    ),
                    Some(step),
                ),
                Breaks::Conflicts => (
                    "; its merge conflicts with those before it, without those above".to_string(),
                    None,
                ),
                Breaks::StackedOn { on } => {
                    (format!("; stacked on {}, which fails", link(*on)), None)
                }
            };
            let _ = writeln!(
                out,
                "<li>{}{}</li>",
                member_with(report, broken.number, &why),
                step.map(printed).unwrap_or_default()
            );
        }
        let _ = writeln!(out, "</ul>");
    }
    match (&built.revision, built.run.failed()) {
        (Some(revision), Some(failed)) => {
            let step = revision.failed().unwrap_or(failed);
            let rev = format!("{} ({})", esc(&report.rev), esc(&short(&picked.revision)));
            let fails = match step.name == failed.name {
                true => format!("so does {rev} itself"),
                false => format!("{rev} itself fails {}, a step before it", esc(&step.name)),
            };
            let _ = writeln!(
                out,
                "<p>The branch fails {}, and {fails}, twice, so which merge fails the branch's \
                 step isn't known, and none is left out for it; {}:</p>\n{}",
                esc(&failed.name),
                took(step),
                printed(step)
            );
        }
        (None, Some(failed)) => {
            let _ = writeln!(
                out,
                "<p>The branch fails {}; {}:</p>\n{}",
                esc(&failed.name),
                took(failed),
                printed(failed)
            );
        }
        (_, None) if built.run.steps.is_empty() => {}
        (_, None) => {
            let steps: Vec<String> = (built.run.steps.iter())
                .map(|step| format!("{} in {}", esc(&step.name), describe_seconds(step.seconds)))
                .collect();
            let _ = writeln!(out, "<p>It passes {}.</p>", steps.join(", "));
        }
    }
    if built.stopped {
        let _ = writeln!(out, "<p>{}</p>", super::together::stopped(built));
    }
}

/// What each check asks, and why.
fn principle(report: &Report, name: &str) -> String {
    match name {
        "fixes-closed" => {
            "An issue it says it fixes is closed: it may no longer be needed, or should name the \
             issue it does fix."
        }
        "duplicates" => {
            "It looks like the same work as an open pull request opened before it, by the \
             evidence given. The earlier one isn't listed: when it was opened, there was \
             nothing to duplicate. Usually one is kept, or one is built on the other."
        }
        "edits-others" => {
            "It adds an end point and also edits end points it doesn't add. An addition is reviewed as a whole of its own, and the other edits \
             are a pull request of their own."
        }
        "copies-code" => {
            "It adds a function, method or type like code in another file, which one shared \
             version could serve: calling the code it copies, or sharing one version of both, \
             keeps them from drifting apart. Moving code isn't copying it, nor is adding a \
             shared version that replaces copies."
        }
        "too-large" => {
            return format!(
                "It has more effective lines than one review covers, {:.0} here: reviewers find \
                 fewer defects past 200 to 400 lines at a time. A stacked pull request counts its \
                 own commits.",
                report.one_review
            );
        }
        _ => "",
    }
    .to_string()
}

/// The principle checks: each with the pull requests that break it, in
/// review order.
fn principles(out: &mut String, report: &Report) {
    let _ = writeln!(
        out,
        "<section id=\"checks\" class=\"tab\">\n<h2>Principle checks</h2>\n<p class=\"intro\">\
         Pull requests that do what a contribution usually shouldn't, each with its evidence: \
         something to ask the author about, or a reason to close it. A pull request can break \
         several.</p>"
    );
    let mut changes: Vec<&ChangeReport> = report
        .changes
        .iter()
        .filter(|c| !c.checks.is_empty())
        .collect();
    changes.sort_by_key(|c| (c.lane, c.rank));
    for name in checks::NAMES {
        let breaking: Vec<(&ChangeReport, &Check)> = changes
            .iter()
            .filter_map(|c| Some((*c, c.checks.iter().find(|check| check.name() == name)?)))
            .collect();
        let _ = writeln!(
            out,
            "<section id=\"check-{name}\" class=\"part\">\n<h3>{}: <span class=\"shown\">{}</span>\
             </h3>\n<p>{}</p>",
            capitalized(checks::title(name)),
            breaking.len(),
            principle(report, name)
        );
        if !breaking.is_empty() {
            let _ = writeln!(out, "<ul class=\"checked\">");
            for (change, check) in breaking {
                let _ = writeln!(
                    out,
                    "<li{}>{}<br>{}</li>",
                    change_topics(report, &[change.number]),
                    member(report, change.number),
                    check_evidence(report, change.number, check)
                );
            }
            let _ = writeln!(out, "</ul>");
        }
        let _ = writeln!(out, "</section>");
    }
    let _ = writeln!(out, "</section>");
}

/// A check's evidence, with its pull requests and issues linked.
fn check_evidence(report: &Report, number: u64, check: &Check) -> String {
    match check {
        Check::FixesClosed { issues } => {
            let all: Vec<String> = issues
                .iter()
                .map(|issue| {
                    format!(
                        "<a href=\"{}\">#{}</a> {}, {}",
                        esc(&issue.url),
                        issue.number,
                        esc(&issue.title),
                        esc(&describe_closed(report, number, issue))
                    )
                })
                .collect();
            all.join("; ")
        }
        Check::Duplicates { earlier } => {
            let all: Vec<String> = earlier
                .iter()
                .map(|&other| {
                    format!(
                        "{} ({})",
                        link(other),
                        esc(&why_duplicate(report, number, other))
                    )
                })
                .collect();
            all.join("; ")
        }
        Check::EditsOthers { adds, edits } => esc(&describe_edits(adds, edits)),
        Check::CopiesCode { copies } => copies_evidence(report, copies),
        Check::TooLarge {
            effective,
            hours,
            one_review,
        } => esc(&describe_too_large(*effective, *hours, *one_review)),
    }
}

fn issues(out: &mut String, report: &Report) {
    let fixing: BTreeSet<u64> = report
        .issues
        .iter()
        .flat_map(|i| i.fixed_by.iter().map(|(number, _)| *number))
        .collect();
    let several = fixing
        .iter()
        .filter(|n| report.solves(**n).len() > 1)
        .count();
    let _ = writeln!(
        out,
        "<section id=\"issues\" class=\"tab\">\n<h2>Issues with fixes waiting on merge: \
         <span class=\"shown\">{}</span></h2>\n<p class=\"intro\">Open issues that an open pull \
         request closes, or says it fixes in its title, description or commits: each issue on \
         the left, and the pull requests that fix it on the right, the smallest first. Issues \
         that share a fix and name the same thing are one problem. An issue's thumbs-up are \
         added to the votes of each pull request that fixes it, so a fix for a wanted issue \
         comes earlier in its lane.</p>\n<p>In all, {} {} {}, which {} {}; {several} {} more \
         than one problem.</p>",
        report.issues.len(),
        counted(report.issues.len(), "issue"),
        if report.issues.len() == 1 {
            "is"
        } else {
            "are"
        },
        counted(report.problems.len(), "problem"),
        counted(fixing.len(), "pull request"),
        if fixing.len() == 1 { "fixes" } else { "fix" },
        if several == 1 { "solves" } else { "solve" },
    );
    if report.issues.is_empty() {
        let _ = writeln!(out, "</section>");
        return;
    }
    let _ = writeln!(
        out,
        "<div class=\"scroll\"><table class=\"fixes\">\n<thead><tr><th scope=\"col\">Issue</th>\
         <th scope=\"col\" class=\"fix\">Fixed by</th></tr></thead>"
    );
    let issue = |number: u64| report.issues.iter().find(|i| i.number == number);
    let thumbs = |problem: &crate::problems::Problem| -> u64 {
        problem
            .issues
            .iter()
            .filter_map(|n| issue(*n))
            .map(|i| i.votes)
            .sum()
    };
    let mut problems: Vec<(usize, &crate::problems::Problem)> =
        report.problems.iter().enumerate().collect();
    problems.sort_by_key(|(_, p)| (std::cmp::Reverse(thumbs(p)), p.issues[0]));
    for (index, problem) in problems {
        let issues: Vec<&IssueReport> = problem.issues.iter().filter_map(|n| issue(*n)).collect();
        let mut fixes: Vec<(u64, How)> = Vec::new();
        for issue in &issues {
            for &(number, found) in &issue.fixed_by {
                if !fixes.iter().any(|(n, _)| *n == number) {
                    fixes.push((number, found));
                }
            }
        }
        let size = |n: u64| report.change(n).map_or(f64::MAX, |c| c.size.effective);
        fixes.sort_by(|a, b| size(a.0).total_cmp(&size(b.0)).then(a.0.cmp(&b.0)));
        let topics = topics_attr(issues.iter().flat_map(|i| report.issue_topics(i)));
        let _ = writeln!(
            out,
            "<tbody class=\"problem\"{topics}>\n<tr><td class=\"issue\">"
        );
        for issue in &issues {
            let votes = match issue.votes {
                0 => "no thumbs-up".to_string(),
                1 => "1 thumbs-up".to_string(),
                n => format!("{n} thumbs-up"),
            };
            // A problem counts as its issues of the topic chosen.
            let _ = writeln!(
                out,
                "<p id=\"issue-{0}\"{3}><a href=\"{1}\">#{0}</a> {2} <small>{votes}</small></p>",
                issue.number,
                esc(&issue.url),
                esc(&issue.title),
                tags("data-issue-topics", report.issue_topics(issue))
            );
        }
        if issues.len() > 1 {
            let words: Vec<String> = problem
                .words
                .iter()
                .map(|w| format!("\"{}\"", esc(w)))
                .collect();
            let _ = writeln!(
                out,
                "<small class=\"note\">One problem of {} issues, of which a topic shows only \
                 its own: their titles name {}, and a pull request fixes more than one of \
                 them.</small>",
                issues.len(),
                words.join(", ")
            );
        }
        let _ = writeln!(out, "</td><td class=\"fix\">");
        for (i, (number, found)) in fixes.iter().enumerate() {
            let Some(change) = report.change(*number) else {
                continue;
            };
            let smallest = if i == 0 && fixes.len() > 1 {
                "<span class=\"tag\">smallest</span> "
            } else {
                ""
            };
            let mut notes = vec![
                size_note(report, change),
                format!(
                    "{} lane, {} of {}",
                    change.lane.name(),
                    change.rank,
                    report.lanes.get(&change.lane).map_or(0, Vec::len)
                ),
                fixes_how(*found).to_string(),
            ];
            let solves = report.solves(*number);
            let here = issues
                .iter()
                .filter(|i| i.fixed_by.iter().any(|(n, _)| n == number))
                .count();
            if solves.len() > 1 {
                let others: Vec<String> = solves
                    .iter()
                    .filter(|p| **p != index)
                    .filter_map(|p| report.problems[*p].issues.first())
                    .map(|n| format!("<a href=\"#issue-{n}\">#{n}</a>"))
                    .collect();
                notes.push(format!(
                    "solves {} problems: this one and {}",
                    solves.len(),
                    others.join(", ")
                ));
            }
            if here > 1 {
                notes.push(format!("fixes {here} issues of this one problem"));
            }
            let _ = writeln!(
                out,
                "<p>{smallest}{} {} <small>{}</small></p>",
                link(*number),
                esc(&change.title),
                notes.join("; ")
            );
        }
        let _ = writeln!(out, "</td></tr>\n</tbody>");
    }
    let _ = writeln!(out, "</table></div>\n</section>");
}

/// `21 lines, 3 min`, its effective size and review time; with its lines
/// as changed and by class when some count for less than source, as
/// vendored kernels do: `0 lines, 1 min (+322 -232: generated 554 at 0)`.
/// A stacked change's are those of its own commits, as its size is.
fn size_note(report: &Report, change: &ChangeReport) -> String {
    let at_least = if change.partial { "at least " } else { "" };
    let note = format!(
        "{at_least}{:.0} lines, {}",
        change.size.effective,
        review_time(&change.size)
    );
    if change
        .size
        .classes
        .keys()
        .all(|c| *c == crate::scores::SOURCE)
    {
        return note;
    }
    let (additions, deletions, own) = match report.stack(change.number) {
        Some(stack) if change.own_commits => {
            (stack.additions, stack.deletions, " in its own commits")
        }
        _ => (change.additions, change.deletions, ""),
    };
    format!(
        "{note} (+{additions} -{deletions}{own}: {})",
        esc(&describe_classes(&change.size))
    )
}

/// How a fix was found, said of the issue.
fn fixes_how(how: How) -> &'static str {
    match how {
        How::Closes => "closes it",
        How::Title => "says so in its title",
        How::Body => "says so in its description",
        How::Commit => "says so in a commit",
    }
}

/// The dependency bumps: those several changes make first, then the rest.
fn dependencies(out: &mut String, report: &Report) {
    let (several, one): (Vec<&Bumped>, Vec<&Bumped>) =
        report.bumped.iter().partition(|b| b.changes.len() > 1);
    let _ = writeln!(
        out,
        "<section id=\"dependencies\" class=\"tab\">\n<h2>Dependency bumps: \
         <span class=\"shown\">{}</span></h2>\n<p class=\"intro\">Open pull requests that \
         require another version of a dependency in a Cargo manifest, Dependabot's or anyone's. \
         Pull requests that bump a dependency in the same manifest conflict, as each changes \
         the same line: one is merged, and the rest are rebased or closed. In different \
         manifests they can all merge, though the manifests may then ask for different \
         versions. One that changes more than the manifests usually carries the code changes \
         the new version needs. Main's version says whether a bump is still needed.</p>",
        report.bumped.len()
    );
    let _ = writeln!(
        out,
        "<section class=\"part\">\n<h3>Bumped by several pull requests: \
         <span class=\"shown\">{}</span></h3>",
        several.len()
    );
    for bumped in &several {
        let _ = writeln!(
            out,
            "<div class=\"entry\"{}>\n<h4 id=\"dep-{1}\">{1}</h4>",
            change_topics(report, &bumped.changes),
            esc(&bumped.name)
        );
        let note = if bumped.conflicts.is_empty() {
            "No conflict: each bumps it in a different manifest.".to_string()
        } else {
            let manifests: Vec<String> = bumped
                .conflicts
                .iter()
                .map(|m| format!("<code>{}</code>", esc(m)))
                .collect();
            format!(
                "They conflict: more than one bumps it in {}.",
                manifests.join(", ")
            )
        };
        let _ = writeln!(out, "<p class=\"note\">{note}</p>");
        bump_table(out, report, bumped, false);
        let _ = writeln!(out, "</div>");
    }
    let _ = writeln!(
        out,
        "</section>\n<section class=\"part\">\n<h3>Bumped by one: \
         <span class=\"shown\">{}</span></h3>",
        one.len()
    );
    if !one.is_empty() {
        let _ = writeln!(out, "<div class=\"scroll\">");
        bump_head(out, true);
        for bumped in &one {
            bump_rows(out, report, bumped, true);
        }
        let _ = writeln!(out, "</tbody>\n</table></div>");
    }
    let _ = writeln!(out, "</section>\n</section>");
}

fn repeats(out: &mut String, report: &Report) {
    let repeats = &report.repeats;
    let settings = &repeats.settings;
    let skipped = match settings.skip.as_slice() {
        [] => String::new(),
        [one] => format!(" outside {}", esc(one)),
        [rest @ .., last] => format!(" outside {} and {}", esc(&rest.join(", ")), esc(last)),
    };
    let unparsed = if repeats.unparsed.is_empty() {
        String::new()
    } else {
        let files: Vec<String> = repeats
            .unparsed
            .iter()
            .map(|f| format!("<code>{}</code>", esc(f)))
            .collect();
        format!(
            " These don't parse, so aren't compared: {}.",
            files.join(", ")
        )
    };
    let _ = writeln!(
        out,
        "<section id=\"repeats\" class=\"tab\">\n<h2>Repeated code: <span class=\"shown\">{}\
         </span></h2>\n<p class=\"intro\">Code written in several files, in the {} Rust \
         files{skipped} at <code>{}</code>, alike enough that one shared version may replace it. \
         Alike in text, copies may still differ in the types their names stand for, as a model \
         and its quantized copy do, so their one version would be generic over those types. Two \
         items, functions or types, are copies when they share at least {}% of their sequences of 8 tokens, with the \
         names of variables and fields, numbers and strings replaced, and keywords, type names \
         and the names of what they call kept; a function is compared by its body. Items \
         shorter than {} tokens aren't compared. Copies joined by likeness are a family, which \
         the most common name names, and families are grouped by the type their items belong \
         to, the most lines one version would replace first. A shared version is a copy outside \
         the end points, which the others could call. Under a topic, only the pieces its pull \
         requests edit, copy or replace are shown, each with all its families.{unparsed}</p>\n<p class=\"note\">{} families, {} copies of \
         the {} items compared; one version of each family would replace {} lines. {} \
         families have a shared version, and open pull requests edit {}. Of the open pull \
         requests, {} copies of repeated code, and {} <a href=\"#check-copies-code\">code in \
         other files</a>.</p>",
        repeats.pieces.len(),
        repeats.files,
        esc(&report.rev),
        percent(settings.similarity),
        settings.min_tokens,
        repeats.families().count(),
        repeats.families().map(|f| f.copies.len()).sum::<usize>(),
        repeats.items,
        repeats.replaced(),
        repeats
            .families()
            .filter(|f| !f.shared().is_empty())
            .count(),
        repeats.families().filter(|f| !f.changes.is_empty()).count(),
        match report.changes.iter().filter(|c| c.replaced > 0).count() {
            1 => "1 replaces".to_string(),
            n => format!("{n} replace"),
        },
        match report
            .changes
            .iter()
            .filter(|c| c.checks.iter().any(|check| check.name() == "copies-code"))
            .count()
        {
            1 => "1 copies".to_string(),
            n => format!("{n} copy"),
        },
    );
    // The pull requests that copy or replace each piece's code.
    let mut copying: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    for copies in &repeats.changes {
        let pieces = (copies.adds.iter().filter_map(|a| a.family.as_ref()))
            .chain(copies.replaces.iter().map(|r| &r.family));
        for family in pieces {
            copying
                .entry(family.piece.as_str())
                .or_default()
                .push(copies.number);
        }
    }
    for piece in &repeats.pieces {
        let mut changes: Vec<u64> = piece
            .families
            .iter()
            .flat_map(|f| f.changes.iter().copied())
            .chain(
                copying
                    .get(piece.name.as_str())
                    .into_iter()
                    .flatten()
                    .copied(),
            )
            .collect();
        changes.sort_unstable();
        changes.dedup();
        let _ = writeln!(
            out,
            "<div class=\"entry\"{}>\n<h3 id=\"{}\">{}</h3>\n<p class=\"note\">{}, {} \
             copies; one version of each would replace {} lines.</p>\n<table class=\"repeats\">\n\
             <thead><tr><th scope=\"col\">Item</th><th scope=\"col\">Copies</th>\
             <th scope=\"col\">Lines each</th><th scope=\"col\">Replaced</th>\
             <th scope=\"col\">Shared version</th><th scope=\"col\">Pull requests editing it\
             </th></tr></thead>\n<tbody>",
            change_topics(report, &changes),
            repeat_id(&piece.name),
            esc(&piece.name),
            counted_as(piece.families.len(), "family", "families"),
            piece.copies(),
            piece.replaced()
        );
        for family in &piece.families {
            let others = family.other_names();
            let also = if others.is_empty() {
                String::new()
            } else {
                let shown: Vec<String> = others
                    .iter()
                    .take(3)
                    .map(|n| format!("<code>{}</code>", esc(n)))
                    .collect();
                let more = others.len().saturating_sub(3);
                format!(
                    "<br><small>also {}{}</small>",
                    shown.join(", "),
                    if more > 0 {
                        format!(" and {more} more")
                    } else {
                        String::new()
                    }
                )
            };
            let copies: Vec<String> = family
                .copies
                .iter()
                .map(|copy| {
                    let shared = if copy.endpoint.is_none() && !family.shared().is_empty() {
                        ", shared"
                    } else {
                        ""
                    };
                    format!(
                        "<li>{} <code>{}</code>, {} lines, {}% alike{shared}</li>",
                        blob(report, copy),
                        esc(&copy.item),
                        copy.lines(),
                        percent(copy.similarity)
                    )
                })
                .collect();
            let lines: Vec<usize> = family.copies.iter().map(|c| c.lines()).collect();
            let (least, most) = (
                lines.iter().min().copied().unwrap_or(0),
                lines.iter().max().copied().unwrap_or(0),
            );
            let each = if least == most {
                least.to_string()
            } else {
                format!("{least} to {most}")
            };
            let shared: Vec<String> = family
                .shared()
                .into_iter()
                .map(|c| blob(report, c))
                .collect();
            let shared = if shared.is_empty() {
                "none".to_string()
            } else {
                shared.join("<br>")
            };
            let editing = if family.changes.is_empty() {
                "none".to_string()
            } else {
                links(&family.changes)
            };
            let _ = writeln!(
                out,
                "<tr><td><code>{}</code>{also}<details><summary>The copies</summary><ul>{}</ul>\
                 </details></td><td>{} in {}</td><td>{each}</td><td>{}</td><td>{shared}</td>\
                 <td>{editing}</td></tr>",
                esc(family.name()),
                copies.join(""),
                family.copies.len(),
                counted(family.files(), "file"),
                family.replaced()
            );
        }
        let _ = writeln!(out, "</tbody>\n</table>\n</div>");
    }
    let _ = writeln!(out, "</section>");
}

/// A copy, linked to its lines on GitHub at the commit compared.
fn blob(report: &Report, copy: &CodeCopy) -> String {
    format!(
        "<a href=\"https://github.com/{}/blob/{}/{}#L{}-L{}\"><code>{}</code>:{}</a>",
        esc(&report.repository),
        esc(&report.commit),
        esc(&copy.file),
        copy.start,
        copy.end,
        esc(&copy.file),
        copy.start
    )
}

/// The items a change adds that copy code, each with the code it is most
/// like, linked, and that code's family or shared version.
fn copies_evidence(report: &Report, copies: &[Added]) -> String {
    let items: String = copies
        .iter()
        .map(|added| {
            let like = &added.like;
            let of = match &added.family {
                Some(family) => {
                    let shared = match family.shared.first() {
                        Some(shared) => format!("; the shared version is {}", blob(report, shared)),
                        None => String::new(),
                    };
                    format!(
                        ", one of <a href=\"#{}\">{} copies</a>{shared}",
                        repeat_id(&family.piece),
                        family.copies
                    )
                }
                None => String::new(),
            };
            format!(
                "<li><code>{}</code> in <code>{}</code>, {}% like <code>{}</code> in {}{of}</li>",
                esc(&added.item),
                esc(&added.file),
                percent(like.similarity),
                esc(&like.item),
                blob(report, like)
            )
        })
        .collect();
    format!(
        "<details><summary>{} like code in other files</summary><ul>{items}</ul></details>",
        counted(copies.len(), "item")
    )
}

/// The id of a piece of repeated code: `repeat-` and its name, with what
/// isn't a letter, digit or `_` as `-`, as the page's links need.
fn repeat_id(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("repeat-{slug}")
}

/// A share from 0 to 1 as a whole percentage.
fn percent(share: f64) -> String {
    format!("{:.0}", share * 100.0)
}

/// What main's version `now` says of a bump: nothing when the bump is
/// still to do. Past it is beyond `to` in the bump's direction: newer for
/// an upgrade, older for a downgrade.
fn describe_now(bump: &BumpReport, now: &str) -> &'static str {
    let read = |requirement: &str| version(requirement).ok_or_else(|| requirement.to_string());
    let (now, from, to) = (read(now), read(&bump.from), read(&bump.to));
    if now == from {
        ""
    } else if now == to {
        ", so has this already"
    } else if let (Ok(now), Ok(from), Ok(to)) = (now, from, to)
        && ((to > from && now > to) || (to < from && now < to))
    {
        ", past this already"
    } else {
        ", changed since"
    }
}

/// Whether a bump requires an older version than before, as #3738 takes
/// symphonia from 0.6.0 to 0.5.4.
fn is_downgrade(bump: &BumpReport) -> bool {
    version(&bump.to)
        .zip(version(&bump.from))
        .is_some_and(|(to, from)| to < from)
}

/// A requirement's version as numbers, without its operator or trailing
/// zeros, so `3`, `3.0` and `^3` are one version and compare as if padded:
/// `=0.3.104` is `[0, 3, 104]`. `None` for anything else, such as
/// `>=1, <2`.
fn version(requirement: &str) -> Option<Vec<u64>> {
    let mut parts: Vec<u64> = requirement
        .trim_start_matches(['=', '^', '~', ' '])
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    while parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

fn bump_head(out: &mut String, named: bool) {
    let dependency = if named {
        "<th scope=\"col\">Dependency</th>"
    } else {
        ""
    };
    let _ = writeln!(
        out,
        "<table class=\"bumps\">\n<thead><tr>{dependency}<th scope=\"col\">Pull request</th>\
         <th scope=\"col\">Bump</th><th scope=\"col\">Besides manifests</th><th scope=\"col\">Size</th></tr></thead>\n<tbody>"
    );
}

fn bump_table(out: &mut String, report: &Report, bumped: &Bumped, named: bool) {
    bump_head(out, named);
    bump_rows(out, report, bumped, named);
    let _ = writeln!(out, "</tbody>\n</table>");
}

/// A row for each change that bumps `bumped`: tagged with its topics when
/// the rows stand alone, `named`, rather than in a dependency's entry.
fn bump_rows(out: &mut String, report: &Report, bumped: &Bumped, named: bool) {
    for &number in &bumped.changes {
        let Some(change) = report.change(number) else {
            continue;
        };
        let bumps: Vec<&BumpReport> = change
            .bumps
            .iter()
            .filter(|b| b.name == bumped.name)
            .collect();
        let what: Vec<String> = bumps
            .iter()
            .map(|b| {
                let manifests = b.manifests.len();
                let place = if manifests == 1 {
                    esc(&b.manifests[0])
                } else {
                    format!("{manifests} manifests")
                };
                let now = match &b.now {
                    Some(now) => format!("main has {}{}", esc(now), describe_now(b, now)),
                    None => "main doesn't list it".to_string(),
                };
                let down = if is_downgrade(b) { ", a downgrade" } else { "" };
                format!(
                    "<p>{} to {}{down} <small>in {place}; {now}</small></p>",
                    esc(&b.from),
                    esc(&b.to)
                )
            })
            .collect();
        let beyond = match change.beyond_manifests {
            0 => "nothing".to_string(),
            n => format!("{n} file{}", plural(n)),
        };
        let (cell, tags) = if named {
            (
                format!(
                    "<th scope=\"row\" id=\"dep-{0}\">{0}</th>",
                    esc(&bumped.name)
                ),
                change_topics(report, &[number]),
            )
        } else {
            (String::new(), String::new())
        };
        let _ = writeln!(
            out,
            "<tr{tags}>{cell}<td>{}</td><td class=\"bump\">{}</td><td>{beyond}</td>\
             <td>{}</td></tr>",
            member_with(
                report,
                number,
                &format!(
                    ", by {}",
                    esc(change.author.as_deref().unwrap_or("unknown"))
                )
            ),
            what.join(""),
            size_note(report, change)
        );
    }
}

/// A change in a list: link, title, lane and place.
fn member(report: &Report, number: u64) -> String {
    member_with(report, number, "")
}

/// A change in a list, with `more` after its place.
fn member_with(report: &Report, number: u64, more: &str) -> String {
    match report.change(number) {
        Some(change) => format!(
            "{} {} <small>{} lane, {}; {} risk{more}</small>",
            link(number),
            esc(&change.title),
            change.lane.name(),
            change.rank,
            change.risk.tier.name()
        ),
        None => format!("#{number} (not reported){more}"),
    }
}

/// How descriptions declare stacks, after "Stacks hold other pull
/// requests' commits", or nothing.
fn declared(phrases: &[String]) -> String {
    let quoted: Vec<String> = phrases.iter().map(|p| format!("\"{p}\"")).collect();
    match quoted.as_slice() {
        [] => String::new(),
        [one] => format!(
            ", or say in their description that they are built on them, on a line that starts with {one}, its box unticked"
        ),
        [rest @ .., last] => format!(
            ", or say in their description that they are built on them, on a line that starts with {} or {last}, its box unticked",
            rest.join(", ")
        ),
    }
}

/// A link to a change's row.
fn link(number: u64) -> String {
    format!("<a href=\"#pr-{number}\">#{number}</a>")
}

fn links(numbers: &[u64]) -> String {
    let all: Vec<String> = numbers.iter().map(|&n| link(n)).collect();
    all.join(", ")
}

/// What a stacked change is built on, with its bases linked.
fn stacked(stack: &Stack) -> String {
    let text = describe_stack(stack);
    let own = text.split_once(": ").map_or("", |(_, own)| own);
    format!("stacked on {}: {}", links(&stack.bases), esc(own))
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_ascii_uppercase().to_string() + chars.as_str()
    })
}

/// `text` for HTML text and attribute values: markup escaped, characters
/// past ASCII as character references, and control characters, which
/// HTML doesn't allow, as the replacement character.
pub(super) fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            ' '..='~' | '\n' | '\t' => out.push(c),
            c if c.is_control() => out.push_str("&#xfffd;"),
            c => {
                let _ = write!(out, "&#x{:x};", c as u32);
            }
        }
    }
    out
}

/// What the page's terms mean, each with an id the page links to, and the
/// target's rules as its config gives them.
fn glossary(out: &mut String, report: &Report) {
    let rules = &report.rules;
    let listed = |names: &[String]| {
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        match names.as_slice() {
            [] => String::new(),
            [one] => (*one).to_string(),
            [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
        }
    };
    let unbatched = if rules.unbatched.is_empty() {
        String::new()
    } else {
        format!(
            ", with the low-risk changes of type {}, which are never batched: each needs \
             measurements of its own",
            listed(&rules.unbatched)
        )
    };
    let weights = &report.rank_weights;
    let power = |exponent: f64| {
        if exponent == 1.0 {
            String::new()
        } else {
            format!("^{exponent}")
        }
    };
    let score = format!(
        "(1 + votes){} x (1 + conflicts){} x (1 + copies replaced){} / review hours{}. One is added to each count, so that none makes it 0, \
         and a review counts at least a minute: a pull request with no votes, conflicts or \
         copies replaced that takes an hour scores 1. The target sets each factor's exponent, \
         here votes {}, conflicts {}, copies replaced {} and review hours {}; one of 0 leaves \
         the factor out",
        power(weights.votes),
        power(weights.conflicts),
        power(weights.replaced),
        power(weights.hours),
        weights.votes,
        weights.conflicts,
        weights.replaced,
        weights.hours
    );
    let careful = if rules.careful.is_empty() {
        "a careful file (this target names none)".to_string()
    } else {
        format!("a careful file ({})", listed(&rules.careful))
    };
    let low_types = if rules.low_types.is_empty() {
        String::new()
    } else {
        format!(
            ", has only the types {} and at most {} lines of shared source",
            listed(&rules.low_types),
            rules.small
        )
    };
    // What keeps an edit of one end point from low, and what is shared.
    let (contained, medium, shared) = if rules.depended_on.is_empty() {
        (
            "edits at most one end point and no shared source".to_string(),
            "it edits shared source, or more than one end point".to_string(),
            "source in no end point, or in a careful file".to_string(),
        )
    } else {
        let runs_on = listed(&rules.depended_on);
        (
            format!(
                "edits at most one end point, not one of the {runs_on}, which other code runs \
                 on, and no shared source"
            ),
            format!("it edits shared source, more than one end point, or one of the {runs_on}"),
            format!("source in no end point, in one of the {runs_on}, or in a careful file"),
        )
    };
    let terms = [
        (
            "lane",
            "Lanes and places",
            format!(
                "High risk goes to the careful lane. Low risk goes to the fast lane, to review in \
                 batches: several small changes read and merged at one sitting. The rest is the \
                 standard lane{unbatched}.{} Within a lane, pull requests go by a score, \
                 {score}; then the quicker review, then the older; drafts go last. Two rules then \
                 move some: a pull request comes after the ones it is stacked on, and the members \
                 of a cluster of duplicates follow the first of them in the lane, so copies of \
                 the same work are reviewed together. Each place says why it is there.",
                waiting_rule(report)
            ),
        ),
        (
            "reach",
            "Reach and end points",
            format!(
                "End points are the units the code is counted in{}. A pull request's reach is \
                 the end points its files fall in: +N it adds, ~N it edits. Shared files, which \
                 other code depends on, are in no end point. Its blast radius is, of each kind's \
                 end points, those it edits and {} {}",
                kinds(report, "and"),
                match report.graph.language {
                    Language::Rust => {
                        "those whose code uses code it edits, directly or through other code: a \
                         change to a function many call reaches every end point whose code calls \
                         it."
                    }
                    Language::Lean => {
                        "those whose modules import a module it edits, directly or through other \
                         modules: a change to a module many import reaches every end point whose \
                         modules import it."
                    }
                },
                match &report.graph.error {
                    Some(_) => "The code graph wasn't built for this report, so it reaches \
                                none through code."
                        .to_string(),
                    None if report.graph.language == Language::Lean => format!(
                        "The imports come from the graph of the {} modules of the code at the \
                         revision, each with the modules its header imports, tests left out \
                         (a test imports code, but no code imports a test). Each row also says \
                         how many modules import those it edits, directly or not (downstream): \
                         each is built after what it imports, so a build may build them again \
                         after the change, though a change that leaves what a module exports as \
                         it was may spare some. A change to what every module is built with, \
                         such as the toolchain, the lakefile or the manifest of packages, builds \
                         them all again, which isn't counted.",
                        report.graph.items
                    ),
                    None => format!(
                        "The uses come from a graph of the {} items of the code at the \
                         revision, each with the items its code names: a path names what its \
                         file imports or defines, and a method call the methods of that name of \
                         the types the item names, or the signatures of the code it calls name. \
                         It is approximate: a call through a value whose type none of those says \
                         is missed, every method of a name such a type has counts as called, and \
                         every path counts, whatever the config.",
                        report.graph.items
                    ),
                }
            ),
        ),
        (
            "effective-lines",
            "Size: effective lines",
            format!(
                "Lines added and removed, weighted by the class of their file: source counts in \
                 full, and tests, examples, docs and generated code less. Review time assumes {:.0} \
                 effective lines an hour. One review covers at most {:.0}: a pull request with more \
                 is too large for one. A stacked pull request counts only its own commits.",
                report.lines_per_hour, report.one_review
            ),
        ),
        (
            "tier",
            "Risk tier",
            format!(
                "H, M or L, shown as a letter as well as a color. High when it changes {careful}, \
                 or edits at least {:.0}% of a kind's end points, and three or more; lowered to \
                 medium when it has tests and at most {} lines of shared source. Low when it only \
                 adds end points{low_types}, or {contained}. Otherwise medium: {medium}, as each \
                 row says. Shared source is code other code depends on: {shared}.",
                rules.wide * 100.0,
                rules.small
            ),
        ),
        (
            "types",
            "Types",
            format!(
                "What kind of change a pull request is, from its paths and title by the target's \
                 rules: {}. A pull request can have several, or none.",
                listed(&rules.types)
            ),
        ),
        (
            "checks",
            "Checks",
            "Principles a pull request breaks, each with its evidence: it fixes an issue that is \
             closed, duplicates an open pull request opened before it, adds an end point and edits \
             others, or is too large for one review."
                .to_string(),
        ),
        (
            "votes",
            "Votes",
            "Thumbs-up on the pull request, plus those of the open issues it fixes: linked by \
             GitHub, or named in its title, body or commits (marked)."
                .to_string(),
        ),
        (
            "conflicts",
            "Conflicts",
            format!(
                "Each pull request is merged onto {rev} with git merge-tree. One that doesn't \
                 merge cleanly needs a rebase. Two that each do conflict when they don't merge \
                 together: whichever is merged first, the other has to be rebased. A pull request \
                 that many others conflict with is worth reviewing early, since merging it \
                 settles what they share. Its conflicts list each with the files they conflict \
                 in.",
                rev = report.rev
            ),
        ),
        (
            "repeated-code",
            "Repeated code",
            format!(
                "Code written in several files, alike enough that one shared version may \
                 replace it, though copies alike in text may differ in the types their names \
                 stand for. Two functions or types are copies when they share at least {}% of their sequences \
                 of 8 tokens, with the names of variables and fields, numbers and strings \
                 replaced, and the names of what they call kept. A shared version is a copy \
                 outside the end points, which the others could call.",
                percent(report.repeats.settings.similarity)
            ),
        ),
        (
            "copies-replaced",
            "Copies replaced",
            "Copies of repeated code a pull request removes, or cuts to half their lines or \
             fewer, from files it keeps, less the copies of the same code it adds: one that adds \
             a shared version and has twenty models call it replaces 19, and one that moves code, \
             to another file, a test or within its own, replaces none. Merged, there is less to keep in step, so they count in its score."
                .to_string(),
        ),
        (
            "work-graph",
            "Work graph",
            format!(
                "Stacks hold other pull requests' commits{}. Duplicates look like the same work, \
                 by the evidence each pair gives; a cluster of duplicates is joined pair by pair, \
                 so two of its members may only be alike through a third. Overlaps change the \
                 same {}, so merging one may make the other conflict.",
                declared(&report.rules.declared),
                match report.graph.language {
                    Language::Rust => "functions or types",
                    Language::Lean => "declarations",
                }
            ),
        ),
    ];
    let _ = writeln!(
        out,
        "<details id=\"glossary\" class=\"legend\" open><summary>How to read this report\
         </summary>\n<dl>"
    );
    for (id, term, meaning) in terms {
        let _ = writeln!(
            out,
            "<dt id=\"term-{id}\">{term}</dt><dd>{}</dd>",
            esc(&meaning)
        );
    }
    let _ = writeln!(out, "</dl>\n</details>");
}

const STYLE: &str = ":root {
  color-scheme: light dark;
  --bg: #ffffff; --fg: #1f2328; --muted: #59636e; --line: #d1d9e0; --head: #f6f8fa;
  --link: #0969da; --low: #1a7f37; --medium: #9a6700; --high: #cf222e;
  --set0: #0969da; --set1: #bf3989; --set2: #1a7f37;
  --issue-bg: #fff4e5; --fix-bg: #eaf3ff;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #0d1117; --fg: #e6edf3; --muted: #9198a1; --line: #3d444d; --head: #151b23;
    --link: #4493f8; --low: #3fb950; --medium: #d29922; --high: #f85149;
    --set0: #4493f8; --set1: #db61a2; --set2: #3fb950;
    --issue-bg: #2a2012; --fix-bg: #0f2136;
  }
}
* { box-sizing: border-box; }
body { margin: 0; padding: 16px; background: var(--bg); color: var(--fg);
  font: 14px/1.45 -apple-system, BlinkMacSystemFont, \"Segoe UI\", Helvetica, Arial, sans-serif; }
.masthead, main, .bar > * { max-width: 1600px; margin-left: auto; margin-right: auto; }
.masthead p { margin: 0 0 8px; color: var(--muted); }
h1 { font-size: 1.5em; margin: 0 0 4px; }
h2 { font-size: 1.25em; margin: 20px 0 4px; }
h3 { font-size: 1.05em; margin: 20px 0 4px; }
h4 { font-size: 1em; margin: 16px 0 4px; }
/* The tabs and controls stay at the top. */
.bar { position: sticky; top: 0; z-index: 10; background: var(--bg); margin: 0 -16px; padding: 0 16px;
  border-bottom: 1px solid var(--line); }
nav.tabs { display: flex; flex-wrap: wrap; gap: 2px; }
nav.tabs a { padding: 8px 14px 6px; color: var(--fg); text-decoration: none; border-bottom: 3px solid transparent; }
nav.tabs a:hover { background: var(--head); }
nav.tabs a[aria-current=\"page\"] { border-bottom-color: var(--link); font-weight: 600; }
.count { display: inline-block; min-width: 1.8em; padding: 0 6px; border-radius: 10px; font-size: 12px;
  font-weight: 400; text-align: center; color: var(--muted); background: var(--head); border: 1px solid var(--line); }
#controls { display: flex; flex-wrap: wrap; gap: 6px 20px; align-items: center; padding: 8px 0; }
#controls label { display: inline-flex; gap: 6px; align-items: center; }
#controls select, #controls input { font: inherit; padding: 3px 6px; color: var(--fg); background: var(--bg);
  border: 1px solid var(--line); border-radius: 6px; }
#controls .status { flex-basis: 100%; }
#controls .status:empty { display: none; }
#controls .status p { margin: 2px 0; }
.filtered b { padding: 0 6px; border-radius: 4px; color: var(--bg); background: var(--link); }
[id], .scroll { scroll-margin-top: 140px; }
.intro { max-width: 90ch; margin-top: 0; }
.columns { display: grid; grid-template-columns: auto minmax(0, 1fr); gap: 0 48px; align-items: start; }
@media (max-width: 900px) { .columns { grid-template-columns: minmax(0, 1fr); } }
.columns .summary { margin-top: 4px; }
.columns .note { max-width: 36em; }
.columns .summary li { margin-bottom: 6px; }
table.topics { width: auto; min-width: 26em; }
table.topics th, table.topics td { padding: 3px 8px; }
table.topics th[scope=\"row\"] { position: static; background: none; }
table.topics th[scope=\"row\"] { font-weight: 400; }
table.topics td { white-space: nowrap; }
table.topics tr.none { color: var(--muted); }
table.topics tr.sub th[scope=\"row\"] { padding-left: 1.6em; }
.bar-fill { display: inline-block; height: 10px; margin-right: 8px; border-radius: 2px; background: var(--link);
  opacity: 0.55; vertical-align: middle; }
small.topics { color: var(--link); }
.lane-picker { display: flex; gap: 4px; margin: 8px 0; }
.lane-picker button { font: inherit; padding: 6px 14px; cursor: pointer; color: var(--fg); background: var(--head);
  border: 1px solid var(--line); border-radius: 6px; }
.lane-picker button[aria-selected=\"true\"] { background: var(--bg); border-color: var(--link); font-weight: 600; }
.entry { border-top: 1px solid var(--line); }
/* Issues on the left and their fixes on the right, each shaded. */
table.fixes td { width: 50%; padding: 8px 10px; }
table.repeats td:first-child { width: 45%; }
table.repeats details ul { margin: 4px 0; padding-left: 1.2em; }
table.fixes td.issue { background: var(--issue-bg); }
table.fixes .fix { background: var(--fix-bg); text-align: right; }
table.fixes td p { margin: 0 0 6px; }
table.fixes tbody.problem { border-top: 2px solid var(--bg); }
td.bump p { margin: 0 0 4px; }
a { color: var(--link); }
code { font: 12px ui-monospace, SFMono-Regular, Menlo, monospace; }
pre.printed { font: 12px ui-monospace, SFMono-Regular, Menlo, monospace; overflow: auto; max-height: 24em; margin: 4px 0 8px; }
small { display: block; color: var(--muted); }
small.note { margin-top: 2px; }
ul.checks { margin: 4px 0 0; padding-left: 18px; font-size: 12px; }
ul.checks li::marker { color: var(--medium); }
ul.checked li { margin-bottom: 4px; }
.summary, .warnings { padding-left: 20px; }
.warnings { color: var(--high); }
.legend { margin: 8px 0; }
.todo-lists { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 0 32px; align-items: start; }
@media (max-width: 1100px) { .todo-lists { grid-template-columns: minmax(0, 1fr); } }
.todo-lists h5 { font-size: 1em; margin: 12px 0 2px; }
.todo-lists h5 small { display: inline; font-weight: 400; }
.todo-lists p { margin: 4px 0; }
.todo-list { margin: 4px 0; padding-left: 18px; }
.todo-list li { margin-bottom: 6px; }
.todo-list .empty { list-style: none; margin-left: -18px; color: var(--muted); }
p.more { font-size: 12px; }
th small { font-weight: 400; }
a.place { font-weight: 600; }
.legend dt { font-weight: 600; margin-top: 6px; }
.legend dd { margin: 0 0 0 16px; max-width: 80ch; }
/* The table scrolls in its own box, so its header sticks within it. */
/* It fits below the bar, so the page can scroll it whole into view. */
.scroll { overflow: auto; max-height: calc(100vh - 150px); border-bottom: 1px solid var(--line); }
table { border-collapse: collapse; width: 100%; }
th, td { text-align: left; vertical-align: top; padding: 6px 8px; border-bottom: 1px solid var(--line); }
th { position: sticky; top: 0; background: var(--head); font-weight: 600; }
.lane td:nth-child(1) { min-width: 9em; max-width: 12em; color: var(--muted); }
.lane td:nth-child(2) { min-width: 18em; }
.lane td:nth-child(3) { max-width: 16em; }
.lane td:nth-child(6) { min-width: 13em; }
.lane td:nth-child(7) { min-width: 8em; }
.lane td:nth-child(8) { min-width: 18em; }
tr:target, tr.chosen { outline: 2px solid var(--link); outline-offset: -2px; }
.tier { white-space: nowrap; font-weight: 600; }
.tier b { display: inline-block; min-width: 1.5em; text-align: center; border-radius: 4px;
  color: var(--bg); }
.tier.low { color: var(--low); } .tier.low b { background: var(--low); }
.tier.medium { color: var(--medium); } .tier.medium b { background: var(--medium); }
.tier.high { color: var(--high); } .tier.high b { background: var(--high); }
.tag { display: inline-block; padding: 0 6px; border: 1px solid var(--line); border-radius: 8px; }
details summary { cursor: pointer; }
details ul, .evidence { margin: 4px 0; padding-left: 18px; }
/* The views. */
small.inline { display: inline; }
.note { color: var(--muted); max-width: 100ch; }
.scrollbox { overflow: auto; max-height: 78vh; position: relative; }
button.fold, button.link { font: inherit; color: var(--link); background: none; border: none;
  padding: 0; cursor: pointer; text-align: left; }
button.fold { font-style: italic; }
svg text { fill: var(--fg); font-size: 12px; }
svg .muted { fill: var(--muted); font-size: 11px; }
svg .strong, .strong { font-weight: 600; }
svg .group { fill: none; stroke: var(--line); }
.node { cursor: pointer; }
.node .box { fill: var(--bg); stroke: var(--muted); }
.node.issue .box, .node.fold .box { fill: var(--head); }
.node.fold .box { stroke-dasharray: 4 3; }
.node.fold text { fill: var(--link); font-style: italic; }
.node.selected .box { stroke: var(--link); stroke-width: 3; }
.node:focus { outline: none; }
.node:focus .box { stroke: var(--link); stroke-width: 2; }
.badge.low { fill: var(--low); } .badge.medium { fill: var(--medium); } .badge.high { fill: var(--high); }
svg .badge-letter { fill: var(--bg); font-size: 11px; font-weight: 700; }
svg .votes { fill: var(--link); font-size: 11px; font-weight: 600; }
.edge { fill: none; stroke: var(--muted); stroke-width: 1.5; }
.tedge { fill: none; stroke-width: 1.5; }
.tedge.conflicts { stroke: var(--high); }
.tedge.duplicates { stroke: var(--medium); stroke-dasharray: 6 4; }
.tedge.change-same-items { stroke: var(--muted); stroke-dasharray: 2 3; }
.tedge.stacked-on { stroke: var(--link); }
.tedge.faint { opacity: 0.15; }
.stack-head { fill: var(--link); }
.tnode { cursor: pointer; }
.tnode .dot { stroke-width: 1.5; }
.tnode.merge .dot { fill: var(--low); fill-opacity: 0.3; stroke: var(--low); }
.tnode.out .dot { fill: var(--head); stroke: var(--muted); }
.tnode.selected .dot { stroke: var(--link); stroke-width: 3; }
.tnode:focus { outline: none; }
.tnode:focus .dot { stroke: var(--link); stroke-width: 2; }
.legend svg.sample { vertical-align: middle; }
.edge.fixes { stroke-dasharray: 5 4; }
.arrowhead { fill: var(--muted); }
svg .edge-label { fill: var(--muted); font-size: 11px; paint-order: stroke; stroke: var(--bg);
  stroke-width: 4px; stroke-linejoin: round; }
.cluster { fill: none; stroke: var(--medium); stroke-width: 1.5; stroke-dasharray: 2 3; }
.pick select { font: inherit; max-width: 100%; }
.members { padding-left: 0; list-style: none; }
.set-key::before { content: \"\"; display: inline-block; width: 10px; height: 10px; margin-right: 6px;
  border-radius: 50%; background: var(--line); }
.set-key.set-0::before { background: var(--set0); } .set-key.set-1::before { background: var(--set1); }
.set-key.set-2::before { background: var(--set2); }
.set { fill-opacity: 0.18; stroke-width: 2; }
.set-0 { fill: var(--set0); stroke: var(--set0); } .set-1 { fill: var(--set1); stroke: var(--set1); }
.set-2 { fill: var(--set2); stroke: var(--set2); }
svg .region { font-weight: 600; cursor: pointer; }
svg .region.chosen { fill: var(--link); text-decoration: underline; }
.upset .row-bg { fill: var(--head); }
.upset .hit { fill: transparent; cursor: pointer; }
.upset .bar { fill: var(--muted); } .upset .bar.chosen { fill: var(--link); }
.upset .dot { fill: var(--line); } .upset .dot.on { fill: var(--fg); }
.upset .dot-line { stroke: var(--fg); stroke-width: 2; }
.regions { padding-left: 18px; }
.regions li.chosen > button { font-weight: 600; }
ul.tree, ul.tree ul { list-style: none; margin: 0; padding: 0; }
ul.tree ul { margin-left: 9px; padding-left: 12px; border-left: 1px solid var(--line); }
.tree .row { display: flex; gap: 6px; align-items: baseline; width: 100%; padding: 2px 4px; font: inherit;
  color: var(--fg); background: none; border: none; border-radius: 4px; text-align: left; cursor: pointer; }
.tree .row:hover { background: var(--head); }
.tree .row.selected { outline: 2px solid var(--link); }
.tree .row .title { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.tree .row .meta { color: var(--muted); font-size: 12px; white-space: nowrap; }
.tree .fold { padding: 2px 4px; }
.tree-box h3 { margin-top: 12px; }
.code li { padding: 1px 0; }
.code .dir { font-weight: 600; }
.code .mark { display: inline-block; width: 1em; font-weight: 700; color: var(--link); }
.code li.marked { color: var(--link); }
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_escaped_into_ascii() {
        assert_eq!(
            esc("<b>\"x\" & 'y'</b> \u{2014} \u{2060}caf\u{e9}\u{7}"),
            "&lt;b&gt;&quot;x&quot; &amp; &#39;y&#39;&lt;/b&gt; &#x2014; &#x2060;caf&#xe9;&#xfffd;"
        );
    }

    #[test]
    fn a_small_rate_of_votes_is_not_shown_as_none() {
        assert_eq!(rate(0.0), "0");
        assert_eq!(rate(f64::INFINITY), "inf");
        assert_eq!(rate(1e-25), "0.00000000000000000000000010");
        for (per_hour, shown) in [
            (39.4, "39"),
            (9.96, "10"),
            (3.66, "3.7"),
            (0.1, "0.1"),
            (0.022, "0.022"),
            (0.0012, "0.0012"),
        ] {
            assert_eq!(rate(per_hour), shown, "{per_hour}");
        }
    }

    #[test]
    fn effective_lines_are_counted_as_read() {
        assert_eq!(effective_lines(0.0), "0 effective lines");
        // One docs line at 0.25 is something to read.
        assert_eq!(effective_lines(0.25), "under 1 effective line");
        assert_eq!(effective_lines(1.2), "1 effective line");
        assert_eq!(effective_lines(59.4), "59 effective lines");
    }

    #[test]
    fn stacked_links_each_base() {
        let stack = Stack {
            number: 30,
            bases: vec![2, 20],
            new_commits: 1,
            new_merges: 0,
            additions: 3,
            deletions: 1,
            files: BTreeMap::new(),
        };
        assert_eq!(
            stacked(&stack),
            "stacked on <a href=\"#pr-2\">#2</a>, <a href=\"#pr-20\">#20</a>: \
             1 commit of its own, +3 -1"
        );
    }

    #[test]
    fn main_says_whether_a_bump_is_still_needed() {
        let bump = |from: &str, to: &str| BumpReport {
            name: "x".into(),
            from: from.into(),
            to: to.into(),
            now: None,
            manifests: Vec::new(),
        };
        assert_eq!(describe_now(&bump("2", "3"), "2"), "");
        assert_eq!(describe_now(&bump("2", "3"), "3"), ", so has this already");
        assert_eq!(
            describe_now(&bump("=0.3.104", "=0.3.107"), "=0.3.110"),
            ", past this already"
        );
        assert_eq!(
            describe_now(&bump("0.19.8", "0.19.9"), "0.19.10"),
            ", past this already"
        );
        assert_eq!(describe_now(&bump("1", "2"), "1.5"), ", changed since");
        assert_eq!(describe_now(&bump("1", "2"), ">=1, <3"), ", changed since");
        // A downgrade is past when main is older still; newer, it is
        // further away, not done.
        assert_eq!(
            describe_now(&bump("0.6.0", "0.5.4"), "0.6.1"),
            ", changed since"
        );
        assert_eq!(
            describe_now(&bump("0.6.0", "0.5.4"), "0.5.0"),
            ", past this already"
        );
        // The same version written another way.
        assert_eq!(describe_now(&bump("2", "3"), "^3"), ", so has this already");
        assert_eq!(
            describe_now(&bump("2", "3"), "3.0"),
            ", so has this already"
        );
        assert_eq!(describe_now(&bump("2", "3"), "=2"), "");
        assert_eq!(describe_now(&bump("1", "2"), ">=1, <3"), ", changed since");
        assert_eq!(version("3.0.0"), Some(vec![3]));
        assert_eq!(version("0"), Some(vec![]));
        assert!(is_downgrade(&bump("0.6.0", "0.5.4")));
        assert!(!is_downgrade(&bump("0.5.4", "0.6.0")));
        assert!(!is_downgrade(&bump("1", ">=1, <3")));
        assert_eq!(version("^0.3.104"), Some(vec![0, 3, 104]));
        assert_eq!(version("1.*"), None);
    }
}
