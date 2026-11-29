//! M1 step 7 against the recorded Candle fixtures: the report shows every
//! M1 fixture, and its HTML, CSV, JSON and text agree on the review order.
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

fn report() -> Report {
    report_of(&[])
}

/// The report of `numbers`, or of every open pull request.
fn report_of(numbers: &[u64]) -> Report {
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
    Report::build(&Inputs {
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
    })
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
    let report = report();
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

    let html = report::html(&report);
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
    let report = report();
    let html = report::html(&report);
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
    let report = report();
    let html = report::html(&report);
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
    let report = report();
    let html = report::html(&report);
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
    let report = report();
    let html = report::html(&report);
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
    let report = report();
    let html = report::html(&report);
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
    let report = report();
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

    let html = report::html(&report);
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
    let mut report = report();
    assert_eq!(report.short_commit(), &report.commit[..12]);
    report.commit = "e91e465".into();
    assert_eq!(report.short_commit(), "e91e465");
    assert!(report::text(&report).starts_with(
        "huggingface/candle: 39 pull requests, compared with upstream/main (e91e465)\n"
    ));
    assert!(report::html(&report).contains("(<code>e91e465</code>)"));
}
