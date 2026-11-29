//! The report as one HTML page: the views (step 8), then a table per lane
//! in review order, clusters, stacks and the issues votes flow from. The
//! tables are rendered here and need no script; they are the views' table
//! equivalent, and every part of a score is in them, for screen readers
//! too. The views are drawn by a script in the page from data in the page,
//! so it needs no server or network and opens from disk as well as from
//! Pages. Text from the source is escaped, and characters past ASCII
//! become character references, so the page is ASCII.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::text::{
    describe_also, describe_classes, describe_duplicate, describe_fixes, describe_reach,
    describe_reasons, describe_shared, describe_stack, how, review_time,
};
use super::{ChangeReport, Report};
use crate::order::Lane;
use crate::scores::Tier;
use crate::views::Views;
use crate::workgraph::{Overlap, Stack};

use anyhow::Result;

/// Draws the views from `#views-data` into `#views-app`.
const SCRIPT: &str = include_str!("views.js");

/// What each lane is for.
fn purpose(lane: Lane) -> &'static str {
    match lane {
        Lane::Fast => "Low risk, reviewed in batches.",
        Lane::Standard => "Medium risk, and low-risk changes that are never batched.",
        Lane::Careful => "High risk: careful files, or many end points edited.",
    }
}

pub fn html(report: &Report, views: &Views) -> Result<String> {
    let mut out = String::new();
    let repo = esc(&report.repository);
    let _ = write!(
        out,
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{repo} review order</title>\n<style>\n{STYLE}</style>\n</head>\n<body>\n"
    );
    let _ = writeln!(
        out,
        "<header>\n<h1>{repo}: open pull requests in review order</h1>"
    );
    let mut facts = format!(
        "{} pull requests, compared with <code>{}</code> (<code>{}</code>)",
        report.changes.len(),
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
    let _ = writeln!(out, "<p>{facts}.</p>");
    summary(&mut out, report);
    let _ = writeln!(out, "</header>\n<main>");
    let _ = writeln!(
        out,
        "<section id=\"views\">\n<h2>Views</h2>\n<noscript><p>The views need script; the \
         tables below hold the same facts.</p></noscript>\n<div id=\"views-app\" hidden></div>\n\
         </section>"
    );
    for lane in Lane::ALL {
        lane_table(&mut out, report, lane);
    }
    clusters(&mut out, report);
    stacks(&mut out, report);
    issues(&mut out, report);
    let _ = writeln!(
        out,
        "</main>\n<script type=\"application/json\" id=\"views-data\">{}</script>\n\
         <script>\n{SCRIPT}</script>\n</body>\n</html>",
        views.script_json()?
    );
    Ok(out)
}

fn summary(out: &mut String, report: &Report) {
    let in_lane = |lane: Lane| report.lanes.get(&lane).map_or(0, Vec::len);
    let lanes: Vec<String> = Lane::ALL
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
    let edges: usize = report.issues.iter().map(|i| i.fixed_by.len()).sum();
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
    let _ = writeln!(
        out,
        "<ul class=\"summary\">\n\
         <li>Lanes: {}</li>\n\
         <li>Risk: {}</li>\n\
         <li><a href=\"#issues\">{edges} fixes edges</a> to {} open issues; {inheriting} pull \
         requests inherit votes</li>\n\
         <li><a href=\"#stacks\">{} stacks in {} series</a>; <a href=\"#clusters\">{} duplicate \
         pairs in {} clusters</a>; {} overlapping pairs, among {} pull requests compared</li>\n\
         <li>End points: {}</li>\n</ul>",
        lanes.join(", "),
        tiers.join(", "),
        report.issues.len(),
        report.stacks.len(),
        report.series.len(),
        report.duplicates.len(),
        report.clusters.len(),
        report.overlaps.len(),
        report.compared,
        endpoints.join(", ")
    );
    if !report.warnings.is_empty() {
        let _ = writeln!(out, "<ul class=\"warnings\">");
        for warning in &report.warnings {
            let _ = writeln!(out, "<li>Warning: {}</li>", esc(warning));
        }
        let _ = writeln!(out, "</ul>");
    }
    let _ = writeln!(out, "{LEGEND}");
}

fn lane_table(out: &mut String, report: &Report, lane: Lane) {
    let numbers = report.lanes.get(&lane).map_or(&[][..], Vec::as_slice);
    let name = lane.name();
    let _ = writeln!(
        out,
        "<section id=\"lane-{name}\">\n<h2>{} lane: {}</h2>\n<p>{}</p>",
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
        "<div class=\"scroll\"><table>\n<thead><tr><th scope=\"col\">Order</th>\
         <th scope=\"col\">Pull request</th><th scope=\"col\">Types</th>\
         <th scope=\"col\">Reach</th><th scope=\"col\">Size</th><th scope=\"col\">Risk</th>\
         <th scope=\"col\">Votes</th><th scope=\"col\">Work graph</th></tr></thead>\n<tbody>"
    );
    for number in numbers {
        if let Some(change) = report.change(*number) {
            row(out, report, change);
        }
    }
    let _ = writeln!(out, "</tbody>\n</table></div>\n</section>");
}

fn row(out: &mut String, report: &Report, change: &ChangeReport) {
    let repo = &report.repository;
    let _ = write!(
        out,
        "<tr id=\"pr-{0}\"><td>{1}</td><td><a href=\"{2}\">#{0}</a> {3}",
        change.number,
        change.rank,
        esc(&change.url),
        esc(&change.title)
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
    let _ = write!(out, "<small>{draft}{}</small></td>", meta.join(", "));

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
    let _ = write!(out, "</td><td>{}</td>", esc(&describe_reach(change)));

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

/// Stacks, clusters, duplicates and overlaps of a change.
fn work(out: &mut String, report: &Report, change: &ChangeReport) {
    let mut parts = Vec::new();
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
        "<section id=\"clusters\">\n<h2>Clusters: {}</h2>\n<p>Pull requests that look like \
         the same work: they share commits, close the same issue, add the same item, make the \
         same change to a file, or have alike titles over a rarely changed item. Within a \
         lane, a cluster's members are listed together.</p>",
        report.clusters.len()
    );
    for (i, cluster) in report.clusters.iter().enumerate() {
        let _ = writeln!(
            out,
            "<h3 id=\"cluster-{0}\">Cluster {0}: {1}</h3>\n<ul>",
            i + 1,
            links(cluster)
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
        let _ = writeln!(out, "</ul>");
    }
    let _ = writeln!(out, "</section>");
}

fn stacks(out: &mut String, report: &Report) {
    let _ = writeln!(
        out,
        "<section id=\"stacks\">\n<h2>Stacks: {} in {} series</h2>\n<p>A pull request \
         stacked on others holds their commits; its size and risk are of its own commits, \
         and each lane lists its bases before it.</p>",
        report.stacks.len(),
        report.series.len()
    );
    for series in &report.series {
        let _ = writeln!(out, "<h3>Series {}</h3>\n<ul>", links(series));
        for number in series {
            let mut text = member(report, *number);
            if let Some(stack) = report.stack(*number) {
                let _ = write!(text, ": {}", stacked(stack));
            }
            let _ = writeln!(out, "<li>{text}</li>");
        }
        let _ = writeln!(out, "</ul>");
    }
    let _ = writeln!(out, "</section>");
}

fn issues(out: &mut String, report: &Report) {
    let _ = writeln!(
        out,
        "<section id=\"issues\">\n<h2>Issues fixed: {}</h2>\n<p>Open issues that a pull \
         request closes, or says it fixes in its title, body or commits; their votes count \
         for each pull request that fixes them.</p>",
        report.issues.len()
    );
    if report.issues.is_empty() {
        let _ = writeln!(out, "</section>");
        return;
    }
    let _ = writeln!(
        out,
        "<div class=\"scroll\"><table>\n<thead><tr><th scope=\"col\">Issue</th>\
         <th scope=\"col\">Votes</th><th scope=\"col\">Fixed by</th></tr></thead>\n<tbody>"
    );
    let mut issues: Vec<_> = report.issues.iter().collect();
    issues.sort_by_key(|issue| (std::cmp::Reverse(issue.votes), issue.number));
    for issue in issues {
        let fixed_by: Vec<String> = issue
            .fixed_by
            .iter()
            .map(|(number, found)| format!("{}{}", link(*number), how(*found)))
            .collect();
        let _ = writeln!(
            out,
            "<tr id=\"issue-{0}\"><td><a href=\"{1}\">#{0}</a> {2}</td><td>{3}</td><td>{4}</td></tr>",
            issue.number,
            esc(&issue.url),
            esc(&issue.title),
            issue.votes,
            fixed_by.join(", ")
        );
    }
    let _ = writeln!(out, "</tbody>\n</table></div>\n</section>");
}

/// A change in a list: link, title, lane and place.
fn member(report: &Report, number: u64) -> String {
    match report.change(number) {
        Some(change) => format!(
            "{} {} <small>{} lane, {}; {} risk</small>",
            link(number),
            esc(&change.title),
            change.lane.name(),
            change.rank,
            change.risk.tier.name()
        ),
        None => format!("#{number} (not reported)"),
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

const LEGEND: &str = "<details class=\"legend\"><summary>How to read this report</summary>
<dl>
<dt>Lanes and order</dt><dd>High risk goes to the careful lane and low risk to the fast lane;
the rest is the standard lane. Within a lane, pull requests go by votes per hour of review,
then the quicker review, then the older; drafts go last. A pull request comes after the ones
it is stacked on, and a duplicate cluster's members in the lane are listed together.</dd>
<dt>Reach</dt><dd>The end points (models, backends, examples) a pull request's files fall in:
+N added, ~N edited; shared files are in no end point.</dd>
<dt>Size</dt><dd>Effective lines: lines changed, weighted by the class of their file (tests,
examples, docs and generated code weigh less than source), with the review time they suggest.
A stacked pull request counts only its own commits.</dd>
<dt>Risk</dt><dd>A tier, never color alone: H, M or L. High for careful files or editing many
end points of a kind; lowered to medium with tests and little shared source. Low when it only
adds end points, has only low-risk types, or edits at most one end point and no shared source.
Shared source is code other code depends on.</dd>
<dt>Votes</dt><dd>Thumbs-up on the pull request, plus those of the open issues it fixes:
linked by GitHub, or named in its title, body or commits (marked).</dd>
<dt>Work graph</dt><dd>Stacks hold other pull requests' commits. Duplicates look like the same
work. Overlaps change the same functions or types, so merging one may make the other
conflict.</dd>
</dl>
</details>";

const STYLE: &str = ":root {
  color-scheme: light dark;
  --bg: #ffffff; --fg: #1f2328; --muted: #59636e; --line: #d1d9e0; --head: #f6f8fa;
  --link: #0969da; --low: #1a7f37; --medium: #9a6700; --high: #cf222e;
  --set0: #0969da; --set1: #bf3989; --set2: #1a7f37;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #0d1117; --fg: #e6edf3; --muted: #9198a1; --line: #3d444d; --head: #151b23;
    --link: #4493f8; --low: #3fb950; --medium: #d29922; --high: #f85149;
    --set0: #4493f8; --set1: #db61a2; --set2: #3fb950;
  }
}
* { box-sizing: border-box; }
body { margin: 0; padding: 16px; background: var(--bg); color: var(--fg);
  font: 14px/1.45 -apple-system, BlinkMacSystemFont, \"Segoe UI\", Helvetica, Arial, sans-serif; }
header, main { max-width: 1600px; margin: 0 auto; }
h1 { font-size: 1.5em; margin: 0 0 8px; }
h2 { font-size: 1.25em; margin: 32px 0 4px; padding-bottom: 4px; border-bottom: 1px solid var(--line); }
h3 { font-size: 1em; margin: 20px 0 4px; }
a { color: var(--link); }
code { font: 12px ui-monospace, SFMono-Regular, Menlo, monospace; }
small { display: block; color: var(--muted); }
small.note { margin-top: 2px; }
.summary, .warnings { padding-left: 20px; }
.warnings { color: var(--high); }
.legend { margin: 8px 0; }
.legend dt { font-weight: 600; margin-top: 6px; }
.legend dd { margin: 0 0 0 16px; max-width: 80ch; }
/* The table scrolls in its own box, so its header sticks within it. */
.scroll { overflow: auto; max-height: 85vh; border-bottom: 1px solid var(--line); }
table { border-collapse: collapse; width: 100%; }
th, td { text-align: left; vertical-align: top; padding: 6px 8px; border-bottom: 1px solid var(--line); }
th { position: sticky; top: 0; background: var(--head); font-weight: 600; }
td:nth-child(1) { text-align: right; color: var(--muted); }
td:nth-child(2) { min-width: 18em; }
td:nth-child(3) { max-width: 16em; }
td:nth-child(6) { min-width: 13em; }
td:nth-child(7) { min-width: 8em; }
td:nth-child(8) { min-width: 18em; }
tr:target { outline: 2px solid var(--link); }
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
.selection { margin: 8px 0; min-height: 2.9em; }
small.inline { display: inline; }
.tabs { display: flex; flex-wrap: wrap; gap: 4px; border-bottom: 1px solid var(--line); }
.tabs button { font: inherit; padding: 6px 12px; cursor: pointer; color: var(--fg);
  background: var(--head); border: 1px solid var(--line); border-bottom: none; border-radius: 6px 6px 0 0; }
.tabs button[aria-selected=\"true\"] { background: var(--bg); font-weight: 600; position: relative; top: 1px; }
.panel { padding: 4px 0 8px; }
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
}
