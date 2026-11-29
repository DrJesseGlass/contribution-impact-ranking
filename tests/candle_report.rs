//! M1 steps 7 and 8 against the recorded Candle fixtures: the report shows
//! every M1 fixture, its HTML, CSV, JSON and text agree on the review order,
//! and its views draw the fixtures and fold the rest.
//! See `tests/candle_stacks.rs` for re-recording the git fixture.

use std::path::Path;

use contribution_impact_ranking::classify::Classifier;
use contribution_impact_ranking::config::Config;
use contribution_impact_ranking::fixtures::{Fixture, GitFixture};
use contribution_impact_ranking::local::Gathered;
use contribution_impact_ranking::order::Lane;
use contribution_impact_ranking::repo::Tree;
use contribution_impact_ranking::report::{self, Inputs, Report};
use contribution_impact_ranking::scores::Scorer;
use contribution_impact_ranking::views::{self, Edge, EdgeKind, TreeNode, Views};

fn report() -> Report {
    report_of(&[])
}

/// The report of `numbers`, or of every open pull request.
fn report_of(numbers: &[u64]) -> Report {
    built(numbers).0
}

/// The report of every open pull request, and its views.
fn views() -> (Report, Views) {
    built(&[])
}

fn built(numbers: &[u64]) -> (Report, Views) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = Config::load(&root.join("targets/huggingface-candle.toml")).unwrap();
    let listing =
        std::fs::read_to_string(root.join("tests/fixtures/huggingface-candle-tree.txt")).unwrap();
    let tree = Tree::from_files(listing.lines().filter(|line| !line.starts_with('#')));
    let classifier = Classifier::new(&config, tree).unwrap();
    let scorer = Scorer::new(&config).unwrap();
    let items = Fixture::load(&root.join("tests/fixtures/huggingface-candle.json")).unwrap();
    let git = GitFixture::load(&root.join("tests/fixtures/huggingface-candle-git.json")).unwrap();
    let gathered = Gathered {
        facts: git.facts,
        unfetched: Vec::new(),
        fetch_error: None,
        moved: Vec::new(),
        unrelated: Vec::new(),
    };
    let report = Report::build(&Inputs {
        repo: "huggingface/candle",
        rev: "upstream/main",
        commit: &git.rev,
        synced_at: Some(items.recorded_at),
        classifier: &classifier,
        scorer: &scorer,
        unbatched: &config.lanes.unbatched,
        items: &items.items,
        numbers,
        gathered: &gathered,
    });
    let views = Views::build(&report, &items.items, &classifier);
    (report, views)
}

/// A change's row in the HTML.
fn row(html: &str, number: u64) -> &str {
    let start = html
        .find(&format!("<tr id=\"pr-{number}\">"))
        .unwrap_or_else(|| panic!("no row for #{number}"));
    let end = start + html[start..].find("</tr>").unwrap();
    &html[start..end]
}

/// The HTML between `from` and the next `<h3` or `</section>`.
fn part<'a>(html: &'a str, from: &str) -> &'a str {
    let start = html.find(from).unwrap_or_else(|| panic!("no {from}"));
    let rest = &html[start + from.len()..];
    let end = [rest.find("<h3"), rest.find("</section>")]
        .into_iter()
        .flatten()
        .min()
        .unwrap();
    &html[start..start + from.len() + end]
}

fn link(number: u64) -> String {
    format!("<a href=\"#pr-{number}\">#{number}</a>")
}

/// Fields of a CSV record, as RFC 4180 quotes them.
fn fields(line: &str) -> Vec<String> {
    let mut fields = vec![String::new()];
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                fields.last_mut().unwrap().push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => fields.push(String::new()),
            c => fields.last_mut().unwrap().push(c),
        }
    }
    fields
}

#[test]
fn every_open_pull_request_has_a_lane_and_a_place_in_it() {
    let report = report();
    assert_eq!(report.changes.len(), 39);
    let mut placed = 0;
    for (lane, numbers) in &report.lanes {
        for (i, number) in numbers.iter().enumerate() {
            let change = report.change(*number).unwrap();
            assert_eq!((change.lane, change.rank), (*lane, i + 1), "#{number}");
        }
        placed += numbers.len();
    }
    assert_eq!(placed, 39);
    // Every base in a change's lane comes before it.
    for stack in &report.stacks {
        let head = report.change(stack.number).unwrap();
        for base in &stack.bases {
            let base = report.change(*base).unwrap();
            if base.lane == head.lane {
                assert!(base.rank < head.rank, "#{} #{}", base.number, head.number);
            }
        }
    }
    // High risk is careful, and low risk fast unless it is a performance
    // change.
    let lane = |number| report.change(number).unwrap().lane;
    assert_eq!(lane(3801), Lane::Careful);
    assert_eq!(lane(3666), Lane::Fast);
    assert_eq!(lane(3668), Lane::Standard);
}

#[test]
fn the_fused_backward_passes_are_one_cluster_reviewed_together() {
    let (report, views) = views();
    let fused = [3526, 3613, 3724, 3823, 4059];
    let cluster = report.change(4059).unwrap().cluster.unwrap();
    assert_eq!(report.clusters[cluster], fused);
    let mut ranks: Vec<usize> = fused
        .iter()
        .map(|&n| {
            let change = report.change(n).unwrap();
            assert_eq!(change.lane, Lane::Standard);
            change.rank
        })
        .collect();
    ranks.sort_unstable();
    assert_eq!(ranks[4] - ranks[0], 4, "{ranks:?}");

    let html = report::html(&report, &views).unwrap();
    let section = part(&html, &format!("<h3 id=\"cluster-{}\">", cluster + 1));
    for number in fused {
        assert!(section.contains(&link(number)), "#{number}");
    }
    assert!(section.contains(&format!(
        "<li>{} and {}: both add &lt;RmsNorm as CustomOp2&gt;::bwd</li>",
        link(3526),
        link(4059)
    )));
    assert!(row(&html, 3526).contains(&format!(
        "cluster {}</a> with {}",
        cluster + 1,
        [3613, 3724, 3823, 4059].map(link).join(", ")
    )));
}

#[test]
fn the_conv_transpose1d_pair_closes_one_issue() {
    let (report, views) = views();
    let html = report::html(&report, &views).unwrap();
    for (number, other) in [(4079, 4082), (4082, 4079)] {
        assert!(
            row(&html, number).contains(&format!("duplicates {}: both close #4064; ", link(other))),
            "{}",
            row(&html, number)
        );
    }
    let cluster = report.change(4079).unwrap().cluster;
    assert!(cluster.is_some() && cluster == report.change(4082).unwrap().cluster);
}

#[test]
fn issues_list_the_pull_requests_that_fix_them() {
    let (report, views) = views();
    let html = report::html(&report, &views).unwrap();
    // The fixture has #4064's pull requests but not the issue, so they
    // inherit nothing from it, and it isn't listed.
    assert!(!report.issues.iter().any(|issue| issue.number == 4064));
    let wgpu = report.issues.iter().find(|i| i.number == 344).unwrap();
    assert_eq!(wgpu.votes, 37);
    let start = html.find("<tr id=\"issue-344\">").unwrap();
    let issue_row = &html[start..start + html[start..].find("</tr>").unwrap()];
    assert!(
        issue_row.ends_with(&format!("<td>37</td><td>{} (body)</td>", link(3379))),
        "{issue_row}"
    );
    assert!(row(&html, 3379).contains(">#344 +37 (body)</a>"));
}

#[test]
fn the_3668_stack_shows_its_bases_and_comes_after_them() {
    let (report, views) = views();
    let html = report::html(&report, &views).unwrap();
    let head = row(&html, 3668);
    assert!(head.contains(&format!(
        "stacked on {}: 8 commits of its own (3 merges), +293 -139",
        [3664, 3665, 3666, 3667].map(link).join(", ")
    )));
    assert!(
        head.contains(
            "338 lines, 51 min<small>in its own commits; source 245, examples 187 at 0.5"
        )
    );
    assert!(row(&html, 3684).contains(&format!("stacked on {}:", link(3682))));
    assert!(row(&html, 3667).contains(&format!("base of {}", link(3668))));
    // Bases in the head's lane come before it; #3666 is low risk, in the
    // fast lane.
    let rank = |number| report.change(number).unwrap().rank;
    for base in [3664, 3665, 3667] {
        assert!(rank(base) < rank(3668), "#{base}");
    }
    assert_eq!(report.change(3666).unwrap().lane, Lane::Fast);
    let series = part(&html, "<h3>Series ");
    assert!(series.contains(&link(3668)) && series.contains(&link(3664)));
}

#[test]
fn the_packed_neon_gemm_overlaps_the_cpu_series_in_three_files() {
    let (report, views) = views();
    let html = report::html(&report, &views).unwrap();
    let neon = row(&html, 3723);
    let start = neon
        .find(&format!("<li>{}: ", link(3667)))
        .expect("an overlap with #3667");
    let overlap = &neon[start..start + neon[start..].find("</li>").unwrap()];
    let files: Vec<&str> = overlap
        .split("<code>")
        .skip(1)
        .map(|file| &file[..file.find("</code>").unwrap()])
        .collect();
    assert_eq!(
        files,
        [
            "candle-core/src/quantized/mod.rs",
            "candle-core/src/quantized/neon.rs",
            "candle-core/src/utils.rs",
        ]
    );
    assert!(neon.contains(&format!(
        "duplicates {}: both add vdot_laneq, par_chunks_mut; the same change to \
         candle-core/src/utils.rs",
        link(3667)
    )));
}

#[test]
fn the_qwen3_embedding_model_add_shows_what_else_it_changes() {
    let (report, views) = views();
    let html = report::html(&report, &views).unwrap();
    assert!(
        row(&html, 3458).contains(
            "model-add also changes 6 files: candle-transformers/src/models/gemma4 (5 files), \
             candle-examples/examples/gemma4</small>"
        ),
        "{}",
        row(&html, 3458)
    );
}

#[test]
fn every_format_has_the_same_order_and_is_ascii() {
    let (report, views) = views();
    let order: Vec<(String, String, String)> = Lane::ALL
        .iter()
        .flat_map(|lane| {
            report.lanes[lane]
                .iter()
                .enumerate()
                .map(|(i, n)| (lane.name().to_string(), (i + 1).to_string(), n.to_string()))
        })
        .collect();

    let csv = report::csv(&report);
    let mut lines = csv.split("\r\n");
    let header = fields(lines.next().unwrap());
    assert_eq!(&header[..4], ["lane", "order", "number", "title"]);
    let rows: Vec<Vec<String>> = lines.filter(|l| !l.is_empty()).map(fields).collect();
    assert!(rows.iter().all(|row| row.len() == header.len()));
    let from_csv: Vec<(String, String, String)> = rows
        .iter()
        .map(|row| (row[0].clone(), row[1].clone(), row[2].clone()))
        .collect();
    assert_eq!(from_csv, order);
    let title = rows.iter().find(|row| row[2] == "3668").unwrap();
    assert!(title[3].starts_with("cpu-optimization: wire f16kv changes to Qwen3"));

    let json: serde_json::Value = serde_json::from_str(&report.json().unwrap()).unwrap();
    let standard: Vec<u64> = json["lanes"]["standard"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_u64().unwrap())
        .collect();
    assert_eq!(standard, report.lanes[&Lane::Standard]);
    let head = json["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["number"] == 3668)
        .unwrap();
    assert_eq!(head["risk"]["tier"], "medium");
    assert_eq!(
        head["size"]["classes"]["examples"],
        serde_json::json!([187, 0.5])
    );

    let html = report::html(&report, &views).unwrap();
    let text = report::text(&report);
    for (name, output) in [("html", &html), ("csv", &csv), ("text", &text)] {
        assert!(output.is_ascii(), "{name}");
    }
    let lanes = format!(
        "lanes: fast {}, standard {}, careful {}\n",
        report.lanes[&Lane::Fast].len(),
        report.lanes[&Lane::Standard].len(),
        report.lanes[&Lane::Careful].len()
    );
    assert!(text.contains(&lanes), "{text}");
    let rank = report.change(3668).unwrap().rank;
    assert!(text.contains(&format!(
        "       lane standard, {rank} of {}\n",
        report.lanes[&Lane::Standard].len()
    )));
}

#[test]
fn a_pull_request_keeps_its_place_when_only_some_are_reported() {
    let all = report();
    let some = report_of(&[3668, 3666]);
    assert_eq!(
        some.changes.iter().map(|c| c.number).collect::<Vec<_>>(),
        [3668, 3666]
    );
    for number in [3668, 3666] {
        let (full, part) = (all.change(number).unwrap(), some.change(number).unwrap());
        assert_eq!((part.lane, part.rank), (full.lane, full.rank), "#{number}");
    }
    // Its bases are placed before it though they aren't reported, and the
    // tallies count what is.
    assert_eq!(some.lanes, all.lanes);
    let text = report::text(&some);
    let standard = all.lanes[&Lane::Standard].len();
    let rank = all.change(3668).unwrap().rank;
    assert!(text.contains(&format!("       lane standard, {rank} of {standard}\n")));
    assert!(
        text.contains("lanes: fast 1, standard 1, careful 0\n"),
        "{text}"
    );
}

#[test]
fn a_short_commit_is_shown_whole() {
    let (mut report, views) = views();
    assert_eq!(report.short_commit(), &report.commit[..12]);
    report.commit = "e91e465".into();
    assert_eq!(report.short_commit(), "e91e465");
    assert!(report::text(&report).starts_with(
        "huggingface/candle: 39 pull requests, compared with upstream/main (e91e465)\n"
    ));
    assert!(
        report::html(&report, &views)
            .unwrap()
            .contains("(<code>e91e465</code>)")
    );
}

// Step 8: the views.

/// The overlap view of exactly `members`.
fn overlap<'a>(views: &'a Views, members: &[u64]) -> &'a views::Overlap {
    views
        .overlaps
        .iter()
        .find(|o| o.members == members)
        .unwrap_or_else(|| panic!("no overlap of {members:?}"))
}

fn paths(region: &views::Region) -> Vec<&str> {
    region.files.iter().map(|f| f.path.as_str()).collect()
}

#[test]
fn the_3668_stack_shows_four_bases_and_its_own_commits() {
    let (_, views) = views();
    let group = views
        .graph
        .groups
        .iter()
        .find(|g| g.nodes.iter().any(|n| n.id == "pr-3668"))
        .unwrap();
    let mut bases: Vec<(&str, Option<&str>)> = group
        .edges
        .iter()
        .filter(|e| e.to == "pr-3668" && e.kind == EdgeKind::Stacked)
        .map(|e| (e.from.as_str(), e.label.as_deref()))
        .collect();
    bases.sort_unstable();
    assert_eq!(
        bases,
        ["pr-3664", "pr-3665", "pr-3666", "pr-3667"].map(|b| (b, Some("+8 commits")))
    );
    // The bases and the head are shown, not folded.
    for id in ["pr-3664", "pr-3665", "pr-3666", "pr-3667", "pr-3668"] {
        let node = group.nodes.iter().find(|n| n.id == id).unwrap();
        assert_eq!(node.fold, None, "{id}");
    }
    // #3684 sits on #3682.
    let edges: Vec<&Edge> = views.graph.groups.iter().flat_map(|g| &g.edges).collect();
    assert!(edges.iter().any(|e| e.from == "pr-3682"
        && e.to == "pr-3684"
        && e.kind == EdgeKind::Stacked
        && e.label.as_deref() == Some("+6 commits")));

    // In the tree, #3668 sits under #3667, reviewed last of its bases.
    let standard = views
        .tree
        .iter()
        .find(|t| t.lane == Some(Lane::Standard))
        .unwrap();
    let find = |number: u64| -> Option<(u64, Vec<u64>)> {
        fn under(node: &TreeNode, number: u64) -> Option<(u64, Vec<u64>)> {
            for child in &node.children {
                if child.number == Some(number) {
                    return Some((node.number?, child.also_on.clone()));
                }
                if let Some(found) = under(child, number) {
                    return Some(found);
                }
            }
            None
        }
        under(standard, number)
    };
    assert_eq!(find(3668), Some((3667, vec![3664, 3665, 3666])));
    assert_eq!(find(3684), Some((3682, vec![])));
}

#[test]
fn the_conv_transpose1d_pair_is_a_two_set_venn_closing_one_issue() {
    let (_, views) = views();
    let pair = overlap(&views, &[4079, 4082]);
    assert!(pair.venn());
    assert_eq!(pair.circles.len(), 2);
    assert_eq!(
        paths(pair.region(&[4079, 4082]).unwrap()),
        [
            "candle-core/src/backprop.rs",
            "candle-core/src/cpu_backend/mod.rs",
            "candle-core/tests/conv_tests.rs"
        ]
    );
    assert_eq!(pair.fixes, [4064]);
    // The circles overlap: each pair of circles shares its shared lines.
    let [a, b] = [pair.circles[0], pair.circles[1]];
    let d = ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt();
    assert!(d < a.r + b.r);
}

#[test]
fn the_packed_neon_gemm_and_the_cpu_series_are_a_venn_of_three_files() {
    let (_, views) = views();
    let pair = overlap(&views, &[3667, 3723]);
    assert!(pair.venn());
    assert_eq!(
        paths(pair.region(&[3667, 3723]).unwrap()),
        [
            "candle-core/src/quantized/mod.rs",
            "candle-core/src/quantized/neon.rs",
            "candle-core/src/utils.rs"
        ]
    );
}

#[test]
fn the_fused_backward_cluster_is_an_upset_without_the_backend_prs() {
    let (_, views) = views();
    let fused = overlap(&views, &[3526, 3613, 3724, 3823, 4059]);
    assert!(!fused.venn());
    assert!(fused.circles.is_empty());
    // Every member changes ops.rs, the first intersection; the backend
    // PRs that also do are not members.
    assert_eq!(fused.regions[0].members, [0, 1, 2, 3, 4]);
    assert_eq!(paths(&fused.regions[0]), ["candle-nn/src/ops.rs"]);
    for backend in [3379, 3424, 3801] {
        assert!(!fused.members.contains(&backend));
    }
    assert_eq!(
        (fused.shown, fused.folded.as_deref()),
        (fused.regions.len(), None)
    );
}

#[test]
fn folded_the_backlog_fits_one_screen_and_every_pr_can_be_reached() {
    let (report, views) = views();
    let mut all: Vec<u64> = report.changes.iter().map(|c| c.number).collect();
    all.sort_unstable();

    // The graph: the groups shown, and one node each for the rest and for
    // PRs with no edge.
    let graph = &views.graph;
    let shown: usize = graph.groups[..graph.shown]
        .iter()
        .map(|g| g.visible())
        .sum();
    assert!(shown <= views::GRAPH_NODES, "{shown}");
    let mut reached: Vec<u64> = Vec::new();
    for group in &graph.groups {
        for node in &group.nodes {
            if let Some(fold) = &node.fold {
                let fold = group.folds.iter().find(|f| &f.id == fold).unwrap();
                assert!(fold.hides.contains(&node.id));
            }
            if !node.issue {
                reached.push(node.number);
            }
        }
    }
    reached.sort_unstable();
    reached.dedup();
    assert_eq!(reached.len() + graph.independent, all.len());

    // The tree: a few rows a lane, and every PR in it once.
    let rows: usize = views.tree.iter().map(TreeNode::visible).sum();
    assert!(rows <= views::GRAPH_NODES, "{rows}");
    let mut numbers: Vec<u64> = views.tree.iter().flat_map(TreeNode::numbers).collect();
    numbers.sort_unstable();
    assert_eq!(numbers, all);

    // The reach map holds every end point of the base tree once.
    fn leaves(node: &views::CodeNode, out: &mut Vec<String>) {
        out.extend(node.path.clone());
        for child in &node.children {
            leaves(child, out);
        }
    }
    let mut endpoints = Vec::new();
    for node in &views.code {
        leaves(node, &mut endpoints);
    }
    let count = endpoints.len();
    endpoints.sort();
    endpoints.dedup();
    assert_eq!(endpoints.len(), count);
    assert_eq!(count, report.endpoints.values().sum::<usize>());
}

#[test]
fn the_page_carries_the_views_and_their_script() {
    let (report, views) = views();
    let html = report::html(&report, &views).unwrap();
    let start = "<script type=\"application/json\" id=\"views-data\">";
    let data = &html[html.find(start).unwrap() + start.len()..];
    let data = &data[..data.find("</script>").unwrap()];
    let parsed: serde_json::Value = serde_json::from_str(data).unwrap();
    assert_eq!(parsed["prs"]["3668"]["lane"], "standard");
    assert!(html.contains("<div id=\"views-app\" hidden></div>"));
    // The script is the last thing in the page and holds no `</script`.
    let script = &html[html.rfind("<script>").unwrap()..];
    assert_eq!(script.matches("</script>").count(), 1);
    assert!(script.ends_with("</script>\n</body>\n</html>\n"));
}
