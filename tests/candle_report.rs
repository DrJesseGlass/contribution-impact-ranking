//! M1 steps 7 to 9 against the recorded Candle fixtures: the report shows
//! every M1 fixture, its HTML, CSV, JSON and text agree on the review order,
//! its views draw the fixtures and fold the rest, and its topics filter
//! every tab.
//! See `tests/candle_stacks.rs` for re-recording the git fixture.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use contribution_impact_ranking::classify::Classifier;
use contribution_impact_ranking::codegraph::{CodeGraph, Language, Radius};
use contribution_impact_ranking::config::Config;
use contribution_impact_ranking::fixtures::{Fixture, GitFixture, to_ascii_json};
use contribution_impact_ranking::fork;
use contribution_impact_ranking::history;
use contribution_impact_ranking::local::Gathered;
use contribution_impact_ranking::model::{ChangedFile, FileStatus, Item, ItemKind, ItemState};
use contribution_impact_ranking::order::{self, Lane};
use contribution_impact_ranking::proposed::{self, Proposal};
use contribution_impact_ranking::relations::{self, Related, Relation, Relations};
use contribution_impact_ranking::repeats::{ChangeCopies, Cut, FamilyRef, Repeats, Replaced};
use contribution_impact_ranking::repo::{Branch, BranchCommit, Tree, WorkClone};
use contribution_impact_ranking::report::{self, BumpReport, Bumped, Inputs, Report, TopicCount};
use contribution_impact_ranking::scores::{Scorer, Tier};
use contribution_impact_ranking::together::{self, Plan, Scope, Why};
use contribution_impact_ranking::topics::{self, Topics};
use contribution_impact_ranking::views::{self, Edge, EdgeKind, TreeNode, Views};
use contribution_impact_ranking::workgraph::Evidence;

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
    built_with(numbers, "")
}

/// As [`built`], with `more` added to the target's config.
fn built_with(numbers: &[u64], more: &str) -> (Report, Views) {
    built_from(numbers, &format!("{}\n{more}", candle_config()))
}

/// Candle's config, as the target has it.
fn candle_config() -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(root.join("targets/huggingface-candle.toml")).unwrap()
}

/// The report of the fixtures with the config `text`.
fn built_from(numbers: &[u64], text: &str) -> (Report, Views) {
    built_editing(numbers, text, |_, _| {})
}

/// [`built_from`], with the fixtures changed by `edit` first.
fn built_editing(
    numbers: &[u64],
    text: &str,
    edit: impl Fn(&mut Vec<Item>, &mut GitFixture),
) -> (Report, Views) {
    built_moving(numbers, text, edit, &[])
}

/// [`built_editing`], with the heads of `moved` moved since the snapshot.
fn built_moving(
    numbers: &[u64],
    text: &str,
    edit: impl Fn(&mut Vec<Item>, &mut GitFixture),
    moved: &[u64],
) -> (Report, Views) {
    built_landing(numbers, text, edit, moved, &[])
}

/// [`built_moving`], with each change of `landing` landing on its branch.
fn built_landing(
    numbers: &[u64],
    text: &str,
    edit: impl Fn(&mut Vec<Item>, &mut GitFixture),
    moved: &[u64],
    landing: &[(u64, &str)],
) -> (Report, Views) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = Config::parse(text).unwrap();
    let listing =
        std::fs::read_to_string(root.join("tests/fixtures/huggingface-candle-tree.txt")).unwrap();
    let tree = Tree::from_files(listing.lines().filter(|line| !line.starts_with('#')));
    let classifier = Classifier::new(&config, tree).unwrap();
    let scorer = Scorer::new(&config).unwrap();
    let topics = Topics::new(&config, &classifier).unwrap();
    let mut items = Fixture::load(&root.join("tests/fixtures/huggingface-candle.json")).unwrap();
    let mut git =
        GitFixture::load(&root.join("tests/fixtures/huggingface-candle-git.json")).unwrap();
    edit(&mut items.items, &mut git);
    let gathered = Gathered {
        facts: git.facts,
        moved: moved.to_vec(),
        landing: (git.landing.into_iter())
            .chain(landing.iter().map(|(n, branch)| (*n, branch.to_string())))
            .collect(),
        conflicts: git.conflicts,
        ..Default::default()
    };
    let report = Report::build(&Inputs {
        repo: "huggingface/candle",
        rev: "upstream/main",
        commit: &git.rev,
        synced_at: Some(items.recorded_at),
        classifier: &classifier,
        scorer: &scorer,
        topics: &topics,
        unbatched: &config.lanes.unbatched,
        waiting: &config.lanes.waiting,
        stacks: &config.stacks,
        rank: &config.rank,
        items: &items.items,
        numbers,
        gathered: &gathered,
        repeats: &git.repeats,
        graph: &git.graph,
    });
    let views = Views::build(&report, &items.items, &classifier);
    (report, views)
}

/// The views of `report`, a report of the fixtures with Candle's config.
fn views_of(report: &Report) -> Views {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = Config::parse(&candle_config()).unwrap();
    let listing =
        std::fs::read_to_string(root.join("tests/fixtures/huggingface-candle-tree.txt")).unwrap();
    let tree = Tree::from_files(listing.lines().filter(|line| !line.starts_with('#')));
    let classifier = Classifier::new(&config, tree).unwrap();
    let items = Fixture::load(&root.join("tests/fixtures/huggingface-candle.json")).unwrap();
    Views::build(report, &items.items, &classifier)
}

/// The problem that holds issue `number` in the HTML: its `<tbody>`.
fn problem_of(html: &str, number: u64) -> &str {
    let at = html
        .find(&format!("<p id=\"issue-{number}\" "))
        .unwrap_or_else(|| panic!("no issue #{number}"));
    let start = html[..at].rfind("<tbody class=\"problem\"").unwrap();
    let end = at + html[at..].find("</tbody>").unwrap();
    &html[start..end]
}

/// A change's row in the HTML.
fn row(html: &str, number: u64) -> &str {
    let start = html
        .find(&format!("<tr id=\"pr-{number}\" "))
        .unwrap_or_else(|| panic!("no row for #{number}"));
    let end = start + html[start..].find("</tr>").unwrap();
    &html[start..end]
}

/// The HTML between `from` and the next heading or `</section>`.
fn part<'a>(html: &'a str, from: &str) -> &'a str {
    let start = html.find(from).unwrap_or_else(|| panic!("no {from}"));
    let rest = &html[start + from.len()..];
    let end = [rest.find("<h3"), rest.find("<h4"), rest.find("</section>")]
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
    assert_eq!(report.changes.len(), 46);
    let mut placed = 0;
    for (lane, numbers) in &report.lanes {
        for (i, number) in numbers.iter().enumerate() {
            let change = report.change(*number).unwrap();
            assert_eq!((change.lane, change.rank), (*lane, i + 1), "#{number}");
        }
        placed += numbers.len();
    }
    assert_eq!(placed, 46);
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
    let section = part(&html, &format!("<h4 id=\"cluster-{}\">", cluster + 1));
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
    // The issue on the left with its thumbs-up, and its fix on the right,
    // saying how it was found.
    let problem = problem_of(&html, 344);
    assert!(
        problem.contains("WebGPU support <small>37 thumbs-up</small></p>"),
        "{problem}"
    );
    let (left, right) = problem.split_once("<td class=\"fix\">").unwrap();
    assert!(left.contains("<td class=\"issue\">"));
    assert!(right.contains(&format!("<p>{} Add experimental wgpu backend", link(3379))));
    assert!(right.contains("says so in its description"));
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
            "320 lines, 48 min<small>in its own commits; source 228, examples 183 at 0.5"
        ),
        "{head}"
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
    let series = part(&html, "<h4>Series ");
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
    let order: Vec<(String, String, String)> = report
        .lanes_shown()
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
        serde_json::json!([183, 0.5])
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
        "       lane standard, {rank} of {}, score ",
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
    assert!(text.contains(&format!(
        "       lane standard, {rank} of {standard}, score "
    )));
    assert!(
        text.contains("lanes: fast 1, standard 1, careful 0\n"),
        "{text}"
    );
}

#[test]
fn repeated_code_is_mapped_with_its_copies_and_the_pull_requests_editing_them() {
    let (report, views) = views();
    let repeats = &report.repeats;
    let family = |name: &str| {
        repeats
            .families()
            .find(|f| f.name() == name)
            .unwrap_or_else(|| panic!("no family {name}"))
    };
    // RoPE: each model's own, with no shared version.
    let new = family("RotaryEmbedding::new");
    assert_eq!((new.copies.len(), new.files()), (30, 30));
    assert!(
        new.copies
            .iter()
            .all(|c| c.endpoint.is_some() && c.file.starts_with("candle-transformers/src/models/"))
    );
    assert!(new.shared().is_empty());
    assert_eq!(
        new.other_names()[0],
        "DeepSeekV2RotaryEmbedding::new_unscaled"
    );
    // #3520 builds the tables in f32 in one of the 30.
    assert_eq!(new.changes, [3236, 3458, 3520]);
    assert_eq!(
        family("RotaryEmbedding::apply_rotary_emb_qkv").copies.len(),
        23
    );
    let rope = &repeats.pieces[3];
    assert_eq!(rope.name, "RotaryEmbedding");
    // rotate_half: candle-nn's is the shared version the models' could call.
    let half = family("rotate_half");
    assert_eq!(half.copies.len(), 8);
    let shared: Vec<&str> = half.shared().iter().map(|c| c.file.as_str()).collect();
    assert_eq!(shared, ["candle-nn/src/rotary_emb.rs"]);
    assert_eq!(
        half.replaced(),
        half.copies[1..].iter().map(|c| c.lines()).sum::<usize>()
    );
    // The models' repeat_kv methods call the shared one, so only llama2_c's
    // and its quantized copy, which repeat another layout, are copies.
    let kv: Vec<Vec<&str>> = repeats
        .families()
        .filter(|f| f.copies.iter().any(|c| c.item.ends_with("::repeat_kv")))
        .map(|f| f.copies.iter().map(|c| c.file.as_str()).collect())
        .collect();
    assert_eq!(
        kv,
        [[
            "candle-transformers/src/models/llama2_c.rs",
            "candle-transformers/src/models/quantized_llama2_c.rs"
        ]]
    );
    // Tests and examples aren't compared, nor the file of a test module;
    // the most lines replaced first.
    assert!(repeats.families().flat_map(|f| &f.copies).all(|c| {
        !c.file.starts_with("candle-examples")
            && !c.file.contains("/tests/")
            && c.file != "candle-metal-kernels/src/tests.rs"
    }));
    assert!(
        repeats
            .pieces
            .windows(2)
            .all(|w| w[0].replaced() >= w[1].replaced())
    );
    assert_eq!(
        (repeats.families().count(), repeats.replaced()),
        (344, 15443)
    );

    // The tab: each piece under its topics, each family with its copies
    // linked at the commit, its shared version, and the pull requests
    // editing it.
    let html = report::html(&report, &views).unwrap();
    assert!(html.contains("<a href=\"#repeats\">Repeated code <span class=\"count\">162</span>"));
    assert!(html.contains(
        "in the 379 Rust files outside tests, examples, docs and generated at \
         <code>upstream/main</code>, alike enough"
    ));
    let piece = part(&html, "<h3 id=\"repeat-RotaryEmbedding\">");
    let start = html.find("<h3 id=\"repeat-RotaryEmbedding\">").unwrap();
    let entry = &html[html[..start].rfind("<div class=\"entry\"").unwrap()..start];
    for topic in &report.change(3520).unwrap().topics {
        assert!(entry.contains(&topic.name), "{entry}");
    }
    assert!(piece.contains("<td>30 in 30 files</td>"), "{piece}");
    // A piece is under the topics of the pull requests that copy its code
    // or replace copies of it, too.
    let entry_of = |name: &str| {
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
        let start = html.find(&format!("<h3 id=\"repeat-{slug}\">")).unwrap();
        &html[html[..start].rfind("<div class=\"entry\"").unwrap()..start]
    };
    let mut checked = 0;
    for copies in &report.repeats.changes {
        for family in copies.adds.iter().filter_map(|a| a.family.as_ref()) {
            for topic in &report.change(copies.number).unwrap().topics {
                assert!(
                    entry_of(&family.piece).contains(&topic.name),
                    "{}",
                    family.piece
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 0);
    assert!(piece.contains(&format!("{}, {}, {}", link(3236), link(3458), link(3520))));
    let half = part(&html, "<h3 id=\"repeat-rotate_half\">");
    let nn = format!(
        "<a href=\"https://github.com/huggingface/candle/blob/{}/candle-nn/src/rotary_emb.rs\
         #L583-L588\"><code>candle-nn/src/rotary_emb.rs</code>:583</a>",
        report.commit
    );
    assert!(half.contains(&format!("<td>{nn}</td>")), "{half}");
    assert!(half.contains(&format!(
        "<li>{nn} <code>rotate_half</code>, 6 lines, 100% alike, shared</li>"
    )));
    // A row says what repeated code it edits, linked to its piece.
    assert!(row(&html, 3520).contains(
        "edits <a href=\"#term-repeated-code\">repeated code</a>: 1 family</summary><ul><li>\
         <a href=\"#repeat-RotaryEmbedding\"><code>RotaryEmbedding::new</code></a>: 30 copies \
         in 30 files</li></ul>"
    ));
    let text = report::text(&report);
    assert!(text.contains(
        "repeated code: 344 families of 1200 copies, among the 3920 items compared in 379 \
         files; one version of each would replace 15443 lines"
    ));
    assert!(text.contains("\n  RotaryEmbedding: "));
    assert!(text.contains("       edits repeated code: RotaryEmbedding::new (30 copies)\n"));

    // Only open pull requests edit it: closed, #3520 is reported, but not
    // as editing it.
    let (closed, _) = built_editing(&[3520], &candle_config(), |items, _| {
        let item = items.iter_mut().find(|i| i.number == 3520).unwrap();
        item.state = ItemState::Closed;
    });
    let new = closed
        .repeats
        .families()
        .find(|f| f.name() == "RotaryEmbedding::new")
        .unwrap();
    assert_eq!(new.changes, [3236, 3458]);
    assert!(closed.change(3520).is_some());

    // A map that couldn't be read is a warning, and the rest is reported.
    let (failed, _) = built_editing(&[3520], &candle_config(), |_, git| {
        git.repeats = Repeats::failed("git cat-file failed".into());
    });
    assert!(
        failed
            .warnings
            .contains(&"repeated code wasn't mapped: git cat-file failed".to_string())
    );
    assert!(failed.repeats.pieces.is_empty() && failed.change(3520).is_some());
}

#[test]
fn conflicts_raise_a_score_and_each_row_lists_them() {
    let (report, views) = views();
    let html = report::html(&report, &views).unwrap();
    // The conv_transpose1d pair conflict in the backward pass and its
    // tests, and #3724 with two of the fused backward passes and a test.
    assert_eq!(report.change(4079).unwrap().conflicts, [4082]);
    assert_eq!(report.change(4082).unwrap().conflicts, [4079]);
    let fused = report.change(3724).unwrap();
    assert_eq!(fused.conflicts, [3612, 3823, 4059]);
    let votes = fused.votes.total();
    assert_eq!(
        fused.score,
        ((1 + votes) as f64).powi(2) * 4.0 / fused.size.hours.max(order::MIN_HOURS)
    );
    let product = match votes {
        0 => "(1 + 3 conflicts) over ".to_string(),
        n => format!(
            "(1 + {n} vote{})<sup>2</sup> x (1 + 3 conflicts) over ",
            if n == 1 { "" } else { "s" }
        ),
    };
    assert!(row(&html, 3724).contains(&product), "{product}");
    assert!(row(&html, 4079).contains(
        "<a href=\"#term-conflicts\">conflicts</a> with 1 pull request</summary><ul><li>\
         <a href=\"#pr-4082\">#4082</a>: <code>candle-core/src/backprop.rs</code>, \
         <code>candle-core/tests/conv_tests.rs</code></li></ul>"
    ));
    // One that conflicts with the revision needs a rebase, and its
    // conflicts with others aren't known.
    let stale = report.change(3668).unwrap();
    assert!(stale.conflicts_with_rev && stale.conflicts.is_empty());
    assert!(row(&html, 3668).contains(&format!(
        "<small>score {:.1}: no votes, over 48 min; it conflicts with <code>upstream/main</code>, \
         so its conflicts with others aren't known",
        stale.score
    )));
    assert!(row(&html, 3668).contains(
        "<a href=\"#term-conflicts\">conflicts</a> with <code>upstream/main</code>, so it needs \
         a rebase"
    ));
    // A pair conflicts only when each merges cleanly onto the revision, and
    // names the files.
    for conflict in &report.conflicts.pairs {
        let (a, b) = conflict.pair;
        assert!(a < b && !conflict.files.is_empty(), "{a} {b}");
        assert!(!report.conflicts.with_rev.contains(&a) && !report.conflicts.with_rev.contains(&b));
    }
    // With nothing to say, a place says so.
    let none = report
        .changes
        .iter()
        .find(|c| c.votes.total() == 0 && c.conflicts.is_empty() && !c.conflicts_with_rev)
        .unwrap();
    assert!(row(&html, none.number).contains("no votes or conflicts, over "));
    assert!(html.contains("<dt id=\"term-conflicts\">Conflicts</dt>"));
    // The text and the CSV say the same.
    let text = report::text(&report);
    assert!(text.contains("       conflicts with #3612, #3823, #4059\n"));
    assert!(text.contains("       conflicts with upstream/main\n"));
    assert!(text.contains(&format!(
        "; {} conflict with upstream/main, and {} pairs of the rest with each other",
        report.conflicts.with_rev.len(),
        report.conflicts.pairs.len()
    )));
    let csv = report::csv(&report);
    let header: Vec<&str> = csv.lines().next().unwrap().split(',').collect();
    let line = csv.lines().find(|l| l.contains(",3724,")).unwrap();
    let at = |name: &str| header.iter().position(|h| *h == name).unwrap();
    assert_eq!(header[at("conflicts") + 1], "conflicts_with_rev");
    assert!(line.contains("\"#3612, #3823, #4059\",no,"), "{line}");
    let _ = at("score");
    assert!(html.contains(
        "go by a score, (1 + votes)^2 x (1 + conflicts) x (1 + copies replaced) / review hours. \
         One is added to each count"
    ));

    // Without the conflicts factor, #3724 is lower in its lane, and a
    // place no longer names its conflicts.
    let text = ranked("[rank]\nvotes = 2\nconflicts = 0\nreplaced = 1\nhours = 1\n");
    let (without, views) = built_from(&[], &text);
    let unweighted = without.change(3724).unwrap();
    assert_eq!(
        unweighted.score,
        ((1 + votes) as f64).powi(2) / fused.size.hours.max(order::MIN_HOURS)
    );
    assert!(
        unweighted.rank > fused.rank,
        "{} {}",
        unweighted.rank,
        fused.rank
    );
    let html = report::html(&without, &views).unwrap();
    assert!(!row(&html, 3724).contains("conflicts) over"));
    assert!(html.contains(
        "go by a score, (1 + votes)^2 x (1 + conflicts)^0 x (1 + copies replaced) / review \
         hours."
    ));

    // With only review time, a place says it.
    let text = ranked("[rank]\nvotes = 0\nconflicts = 0\nreplaced = 0\nhours = 1\n");
    let (timed, views) = built_from(&[], &text);
    let html = report::html(&timed, &views).unwrap();
    let quick = timed.change(3724).unwrap();
    assert_eq!(quick.score, 1.0 / quick.size.hours);
    assert!(row(&html, 3724).contains(&format!(
        "<small>score {:.0}: 3 min of review</small>",
        quick.score
    )));
}

/// The Candle target with its `[rank]` exponents replaced by `rank`.
fn ranked(rank: &str) -> String {
    let config = candle_config();
    let at = "[rank]\nvotes = 2\nconflicts = 1\nreplaced = 1\nhours = 1\n";
    assert!(config.contains(at), "the target's [rank] isn't {at:?}");
    config.replace(at, rank)
}

#[test]
fn a_change_reaches_the_end_points_whose_code_uses_what_it_edits() {
    let (report, views) = views();
    let reached = |number: u64, kind: &str| -> Vec<String> {
        report.change(number).unwrap().reach[kind].reached.clone()
    };
    // The ONNX evaluator, which the ONNX examples (and silero-vad's)
    // call.
    assert_eq!(
        reached(3082, "examples"),
        [
            "candle-examples/examples/onnx",
            "candle-examples/examples/onnx-llm",
            "candle-examples/examples/onnx_basics.rs",
            "candle-examples/examples/silero-vad",
        ]
    );
    // A model's RoPE: the model it edits is edited, not reached, and the
    // MoE model built on its attention is reached.
    let rope = report.change(3666).unwrap();
    assert_eq!(
        rope.reach["models"].edited,
        ["candle-transformers/src/models/quantized_qwen3.rs"]
    );
    assert_eq!(
        reached(3666, "models"),
        ["candle-transformers/src/models/quantized_qwen3_moe.rs"]
    );
    let radius = report.graph.of(3666).unwrap();
    let way: Vec<(&str, &str)> =
        radius.reached["models"]["candle-transformers/src/models/quantized_qwen3_moe.rs"]
            .iter()
            .map(|&i| {
                let step = &report.graph.steps[i];
                (step.file.as_str(), step.item.as_str())
            })
            .collect();
    assert_eq!(
        way,
        [
            (
                "candle-transformers/src/models/quantized_qwen3.rs",
                "RotaryEmbedding::apply"
            ),
            (
                "candle-transformers/src/models/quantized_qwen3_moe.rs",
                "QuantizedAttention::forward"
            ),
        ]
    );
    // Shared code: a layer norm most models use, some through the
    // wrappers that trace it (bert's `with_tracing::LayerNorm`).
    assert_eq!(reached(3613, "models").len(), 90);
    assert!(
        reached(3613, "models").contains(&"candle-transformers/src/models/bert.rs".to_string())
    );
    assert!(
        report.change(3613).unwrap().reach["models"]
            .edited
            .is_empty()
    );
    // Changes to docs or a model's own files alone reach nothing.
    let reaching = report
        .changes
        .iter()
        .filter(|c| c.reach.values().any(|t| !t.reached.is_empty()))
        .count();
    assert_eq!(reaching, 33);
    assert_eq!(report.graph.items, 11180);

    // Each format says it: of each kind, edited and reached.
    let models = report.endpoints["models"];
    let examples = report.endpoints["examples"];
    let radius = format!("examples 2/{examples}, models 2/{models}");
    let text = report::text(&report);
    assert!(
        text.contains(&format!("       blast radius: {radius}\n")),
        "{text}"
    );
    assert!(text.contains("code graph: 11180 items in 635 files, "));
    let csv = report::csv(&report);
    let mut lines = csv.lines();
    let header = fields(lines.next().unwrap());
    let at = |name: &str| header.iter().position(|h| h == name).unwrap();
    let record = lines
        .map(fields)
        .find(|r| r[at("number")] == "3666")
        .unwrap();
    assert_eq!(record[at("radius")], radius);
    let html = report::html(&report, &views).unwrap();
    assert!(row(&html, 3666).contains(&format!(
        "<small class=\"note\"><a href=\"#tab=reach&amp;pr=3666\">blast radius</a>: {radius}</small>"
    )));
    // A change that reaches nothing says no radius.
    assert!(!row(&html, 3458).contains("blast radius"));
    assert!(html.contains("from a graph of the 11180 items of the code at the revision"));

    // The reach map marks them, each with its way, by index.
    let pr = &views.prs[&3666];
    assert_eq!(pr.radius.len(), 3);
    let (point, way) = pr
        .radius
        .iter()
        .find(|(e, _)| {
            views.endpoints[*e] == "candle-transformers/src/models/quantized_qwen3_moe.rs"
        })
        .unwrap();
    assert_eq!(
        views.endpoints[*point],
        "candle-transformers/src/models/quantized_qwen3_moe.rs"
    );
    let items: Vec<&str> = way.iter().map(|&i| views.items[i].1.as_str()).collect();
    assert_eq!(
        items,
        ["RotaryEmbedding::apply", "QuantizedAttention::forward"]
    );
    assert!(pr.reach["models"].reached.is_empty());
}

#[test]
fn a_module_graph_counts_the_modules_downstream_of_a_change() {
    // Candle's graph, said to be Lean's: its items are modules then, and
    // each change's radius counts the modules that import what it edits.
    let (report, views) = built_editing(&[], &candle_config(), |_, git| {
        git.graph.language = Language::Lean;
        if git.graph.of(3458).is_none() {
            git.graph.changes.push(Radius {
                number: 3458,
                ..Default::default()
            });
        }
        for radius in &mut git.graph.changes {
            radius.downstream = Some(match radius.number {
                3666 => 412,
                3458 => 1,
                _ => 0,
            });
        }
    });
    assert_eq!(report.change(3666).unwrap().downstream, Some(412));
    let models = report.endpoints["models"];
    let examples = report.endpoints["examples"];
    let radius = format!("examples 2/{examples}, models 2/{models}; 412 modules downstream");
    let text = report::text(&report);
    assert!(
        text.contains(&format!("       blast radius: {radius}\n")),
        "{text}"
    );
    assert!(text.contains("module graph: 11180 modules, "));
    assert!(text.contains("reached through imports, and the modules that import"));
    let csv = report::csv(&report);
    let mut lines = csv.lines();
    let header = fields(lines.next().unwrap());
    let at = |name: &str| header.iter().position(|h| h == name).unwrap();
    let records: Vec<Vec<String>> = lines.map(fields).collect();
    let record = |number: &str| records.iter().find(|r| r[at("number")] == number).unwrap();
    assert_eq!(record("3666")[at("radius")], radius);
    // Reaching no end point, it is still imported; none downstream says
    // nothing.
    assert_eq!(record("3458")[at("radius")], "1 module downstream");
    let none = report
        .changes
        .iter()
        .find(|c| c.downstream == Some(0) && c.reach.values().all(|t| t.reached.is_empty()))
        .unwrap();
    assert_eq!(record(&none.number.to_string())[at("radius")], "");
    let html = report::html(&report, &views).unwrap();
    assert!(row(&html, 3666).contains(&format!(
        "<small class=\"note\"><a href=\"#tab=reach&amp;pr=3666\">blast radius</a>: {radius}</small>"
    )));
    assert!(html.contains("from the graph of the 11180 modules of the code at the revision"));
    assert!(!html.contains("from a graph of the 11180 items"));
    // The tab and the glossary speak of imports, not calls.
    assert!(html.contains("reaches through imports marked >"));
    assert!(html.contains("those whose modules import a module it edits"));
    assert!(html.contains("the toolchain, the lakefile or the manifest of packages"));
    assert!(!html.contains("whose code uses code it edits"));
    assert!(html.contains("Overlaps change the same declarations, so merging one"));
    // The reach map says imports, and the count.
    assert_eq!(views.language, Language::Lean);
    assert_eq!(views.prs[&3666].downstream, Some(412));
    let json = views.script_json().unwrap();
    assert!(json.contains("\"language\":\"lean\""));
    assert!(json.contains("\"downstream\":412"));
    // Rust's graph says neither.
    let (rust, rust_views) = built(&[]);
    assert!(rust.changes.iter().all(|c| c.downstream.is_none()));
    assert!(!report::csv(&rust).contains("downstream"));
    let html = report::html(&rust, &rust_views).unwrap();
    assert!(html.contains("reaches through code marked >"));
    assert!(html.contains("those whose code uses code it edits"));
    assert!(!html.contains("import a module it edits"));
    assert!(html.contains("Overlaps change the same functions or types, so merging one"));
    let json = rust_views.script_json().unwrap();
    assert!(json.contains("\"language\":\"rust\"") && !json.contains("\"downstream\""));
}

#[test]
fn the_blast_radius_is_of_the_code_the_report_shows() {
    let config = candle_config();
    // A change that only reaches a kind doesn't say it adds or edits one.
    let (report, _) = views();
    let csv = report::csv(&report);
    let mut lines = csv.lines();
    let header = fields(lines.next().unwrap());
    let at = |name: &str| header.iter().position(|h| h == name).unwrap();
    let layer_norm = lines
        .map(fields)
        .find(|r| r[at("number")] == "3613")
        .unwrap();
    assert!(
        !layer_norm[at("reach")].contains("models"),
        "{layer_norm:?}"
    );
    assert!(layer_norm[at("radius")].contains("models 90/"));

    // A moved head's radius is of code its snapshot doesn't show.
    let (moved, views) = built_moving(&[], &config, |_, _| {}, &[3666]);
    let change = moved.change(3666).unwrap();
    assert!(change.reach.values().all(|t| t.reached.is_empty()));
    assert!(moved.graph.of(3666).is_none());
    assert!(views.prs[&3666].radius.is_empty());
    let html = report::html(&moved, &views).unwrap();
    assert!(!row(&html, 3666).contains("blast radius"));

    // An end point the revision has since removed isn't in its radius.
    let (gone, _) = built_editing(&[], &config, |items, _| {
        let item = items.iter_mut().find(|i| i.number == 3666).unwrap();
        item.change.as_mut().unwrap().files.push(ChangedFile {
            path: "candle-transformers/src/models/gone_model.rs".into(),
            status: FileStatus::Modified,
            additions: 1,
            deletions: 1,
        });
    });
    let change = gone.change(3666).unwrap();
    assert_eq!(change.reach["models"].edited.len(), 2);
    let models = gone.endpoints["models"];
    let csv = report::csv(&gone);
    let record = csv
        .lines()
        .skip(1)
        .map(fields)
        .find(|r| r[at("number")] == "3666")
        .unwrap();
    assert_eq!(
        record[at("radius")],
        format!("examples 2/111, models 2/{models}")
    );

    // A graph not built says so, not that it is empty.
    let (failed, views) = built_editing(&[], &config, |_, git| {
        git.graph = CodeGraph::failed("no blobs".into());
    });
    assert!(!report::text(&failed).contains("code graph:"));
    assert!(
        failed
            .warnings
            .contains(&"the code graph wasn't built, so reach is by file: no blobs".to_string())
    );
    let html = report::html(&failed, &views).unwrap();
    let glossary = part(&html, "<dt id=\"term-reach\">");
    assert!(glossary.contains("built for this report, so it reaches none through code."));
    assert!(!html.contains("from a graph of the 0 items"));
}

#[test]
fn copies_replaced_raise_a_score_and_each_format_names_them() {
    // No fixture replaces copies: #3666 is given two RoPE copies it cuts.
    let rope = FamilyRef {
        piece: "RotaryEmbedding".into(),
        name: "RotaryEmbedding::new".into(),
        copies: 30,
        shared: Vec::new(),
    };
    let cut = |file: &str, left| Cut {
        file: format!("candle-transformers/src/models/{file}"),
        item: "RotaryEmbedding::new".into(),
        lines: 20,
        left,
    };
    let replacing = |text: &str| {
        built_editing(&[], text, |_, git| {
            git.repeats.changes.push(ChangeCopies {
                number: 3666,
                adds: Vec::new(),
                replaces: vec![Replaced {
                    family: rope.clone(),
                    cuts: vec![cut("gemma.rs", 0), cut("llama.rs", 3)],
                    count: 2,
                }],
            });
        })
    };
    let (plain, _) = views();
    let before = plain.change(3666).unwrap();
    let (report, views) = replacing(&candle_config());
    let change = report.change(3666).unwrap();
    assert_eq!(change.replaced, 2);
    // (1 + 2) times the score without them.
    assert!((change.score / before.score - 3.0).abs() < 1e-12);
    assert!(
        change.rank <= before.rank,
        "{} {}",
        change.rank,
        before.rank
    );
    // None does: #3684 moves from_gguf into from_source in its own file,
    // which replaces nothing.
    assert!(plain.changes.iter().all(|c| c.replaced == 0));

    let html = report::html(&report, &views).unwrap();
    let place = row(&html, 3666);
    assert!(place.contains("(1 + 2 copies replaced) over "), "{place}");
    assert!(place.contains(
        "<details><summary>replaces <a href=\"#term-copies-replaced\">2 copies</a> of repeated \
         code</summary><ul><li><a href=\"#repeat-RotaryEmbedding\"><code>RotaryEmbedding::new\
         </code></a>: 2 of 30 copies; <code>RotaryEmbedding::new</code> in \
         <code>candle-transformers/src/models/gemma.rs</code> removed, \
         <code>RotaryEmbedding::new</code> in <code>candle-transformers/src/models/llama.rs</code> \
         cut from 20 lines to 3</li></ul></details>"
    ));
    assert!(html.contains(
        "open pull requests edit 13. Of the open pull requests, 1 replaces copies of repeated \
         code, and 6 copy <a href=\"#check-copies-code\">code in other files</a>."
    ));
    assert!(html.contains("<dt id=\"term-copies-replaced\">Copies replaced</dt>"));
    let text = report::text(&report);
    assert!(
        text.contains(
            "       replaces 2 copies of repeated code: RotaryEmbedding::new (2 of 30)\n"
        )
    );
    let csv = report::csv(&report);
    let mut lines = csv.lines();
    let header = fields(lines.next().unwrap());
    let at = |name: &str| header.iter().position(|h| h == name).unwrap();
    let records: Vec<Vec<String>> = lines.map(fields).collect();
    for record in &records {
        let replaced = if record[at("number")] == "3666" {
            "2"
        } else {
            "0"
        };
        assert_eq!(record[at("replaced")], replaced, "{record:?}");
    }
    assert_eq!(records.len(), 46);

    // With an exponent of 0, the copies don't count, and a place doesn't
    // name them.
    let (unweighted, views) = replacing(&ranked(
        "[rank]\nvotes = 2\nconflicts = 1\nreplaced = 0\nhours = 1\n",
    ));
    assert_eq!(unweighted.change(3666).unwrap().score, before.score);
    let html = report::html(&unweighted, &views).unwrap();
    assert!(!row(&html, 3666).contains("copies replaced"));
    assert!(html.contains("x (1 + copies replaced)^0 / review hours."));
}

#[test]
fn a_short_commit_is_shown_whole() {
    let (mut report, views) = views();
    assert_eq!(report.short_commit(), &report.commit[..12]);
    report.commit = "e91e465".into();
    assert_eq!(report.short_commit(), "e91e465");
    assert!(report::text(&report).starts_with(
        "huggingface/candle: 46 pull requests, compared with upstream/main (e91e465)\n"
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
    for tab in ["graph", "duplicates", "stacks", "reach"] {
        assert!(html.contains(&format!(
            "<div id=\"app-{tab}\" class=\"app\" hidden></div>"
        )));
    }
    // The script is the last thing in the page and holds no `</script`.
    let script = &html[html.rfind("<script>").unwrap()..];
    assert_eq!(script.matches("</script>").count(), 1);
    assert!(script.ends_with("</script>\n</body>\n</html>\n"));
}

/// The topics of a change in the report.
fn topics_of(report: &Report, number: u64) -> Vec<&str> {
    let change = report
        .change(number)
        .unwrap_or_else(|| panic!("no #{number}"));
    change.topics.iter().map(|t| t.name.as_str()).collect()
}

#[test]
fn topics_come_from_the_rules_of_the_target() {
    let report = report();
    assert!(topics_of(&report, 3458).contains(&"add-model"));
    for number in [3526, 3613, 3724, 3823, 4059, 4079, 4082] {
        assert!(
            topics_of(&report, number).contains(&"core-training"),
            "#{number}"
        );
    }
    assert!(topics_of(&report, 4137).contains(&"dependencies"));
    assert!(!topics_of(&report, 3458).contains(&"core-training"));
    // An issue: "No backward pass for `RmsNorm` ...", and #3526, which
    // fixes it.
    let rms = report.issues.iter().find(|i| i.number == 2168).unwrap();
    assert!(rms.topics.contains(&"core-training".to_string()));
    // A request for a model is one, and the GPU backend it asks for is not.
    let wgpu = report.issues.iter().find(|i| i.number == 344).unwrap();
    assert!(wgpu.topics.contains(&"gpu-backends".to_string()));
    assert!(!wgpu.topics.contains(&"add-model".to_string()));
    // Counted per topic, the largest first in the page; every topic that
    // holds something is counted, and nothing else.
    let core = report
        .topics
        .iter()
        .find(|t| t.name == "core-training")
        .unwrap();
    let expected = report
        .changes
        .iter()
        .filter(|c| c.has_topic("core-training"))
        .count();
    assert_eq!(core.changes, expected);
    assert!(report.topics.iter().all(|t| t.changes + t.issues > 0));
}

#[test]
fn a_subtopic_holds_part_of_its_topic() {
    let (report, views) = views();
    let has = |number: u64, name: &str| topics_of(&report, number).contains(&name);
    // KV caches and RoPE, by title.
    for number in [3665, 3684, 3768, 4113] {
        assert!(has(number, "model-abstraction/kv-cache"), "#{number}");
    }
    for number in [3520, 3612, 3666] {
        assert!(has(number, "model-abstraction/rope"), "#{number}");
    }
    // Speculative decoding, by the description: no title says so.
    for number in [3236, 3768, 4113] {
        assert!(
            has(number, "model-abstraction/speculative-decoding"),
            "#{number}"
        );
    }
    assert!(!has(3665, "model-abstraction/speculative-decoding"));
    // Missing backward passes are wrong gradients; one that skips work for
    // frozen operands isn't.
    for number in [3613, 3724, 4059, 4079, 4082] {
        assert!(has(number, "core-training/gradients"), "#{number}");
    }
    // A new op with its own backward pass is no fix to one.
    assert!(!has(4060, "core-training/gradients"));
    // Floating-point accuracy: RoPE tables in f32, an op computed in f32.
    for number in [3520, 4060] {
        assert!(has(number, "numerics"), "#{number}");
    }
    assert!(!has(3665, "numerics"));
    // A subtopic gives its topic, and the counts follow each topic with its
    // subtopics.
    for change in &report.changes {
        for tag in &change.topics {
            if let Some(parent) = topics::parent(&tag.name) {
                assert!(change.has_topic(parent), "#{} {}", change.number, tag.name);
            }
        }
    }
    let names: Vec<&str> = report.topics.iter().map(|t| t.name.as_str()).collect();
    let at = |name: &str| names.iter().position(|n| *n == name).unwrap();
    assert_eq!(
        at("model-abstraction/kv-cache"),
        at("model-abstraction") + 1
    );
    assert!(at("model-abstraction/speculative-decoding") < at("model-bug"));

    // The page lists a subtopic under its topic by the rest of its name, and
    // a row names the subtopic, which says the topic, but filters by both.
    let html = report::html(&report, &views).unwrap();
    let table = &html[html.find("<table class=\"topics\">").unwrap()..];
    let table = &table[..table.find("</table>").unwrap()];
    let parent = table
        .find("data-topic=\"model-abstraction\">model-abstraction</a>")
        .unwrap();
    let sub = table
        .find(
            "<tr class=\"sub\"><th scope=\"row\"><a href=\"#tab=review&amp;\
             topic=model-abstraction/kv-cache\" data-topic=\"model-abstraction/kv-cache\">\
             kv-cache</a>",
        )
        .unwrap();
    assert!(parent < sub);
    assert!(
        !table[parent..sub].contains("<tr>"),
        "another topic between"
    );
    let kv = row(&html, 3665);
    let shown = &kv[kv.find("<small class=\"topics\">").unwrap()..];
    let shown: Vec<&str> = shown["<small class=\"topics\">".len()..shown.find("</small>").unwrap()]
        .split(", ")
        .collect();
    assert!(shown.contains(&"model-abstraction/kv-cache"));
    assert!(!shown.contains(&"model-abstraction"));
    let start = kv.find("data-topics=\"").unwrap() + "data-topics=\"".len();
    let tags = &kv[start..start + kv[start..].find('"').unwrap()];
    for name in ["model-abstraction", "model-abstraction/kv-cache"] {
        assert!(tags.split(' ').any(|t| t == name), "{name} in {tags}");
    }

    // Subtopics go by their counts, not their names: one of a single pull
    // request, named first, is listed after the KV caches.
    let (report, views) = built_with(
        &[],
        "[[topics.\"model-abstraction/a-few\"]]\ntitle = '(?i)pagedkvcache'",
    );
    assert_eq!(
        report
            .topics
            .iter()
            .find(|t| t.name == "model-abstraction/a-few")
            .unwrap()
            .changes,
        1
    );
    let html = report::html(&report, &views).unwrap();
    let few = html
        .find("data-topic=\"model-abstraction/a-few\">")
        .unwrap();
    let kv = html
        .find("data-topic=\"model-abstraction/kv-cache\">")
        .unwrap();
    assert!(kv < few);
}

/// Candle's topics of an issue titled `title`: no files, no types.
fn topics_of_title(title: &str) -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = Config::load(&root.join("targets/huggingface-candle.toml")).unwrap();
    let listing =
        std::fs::read_to_string(root.join("tests/fixtures/huggingface-candle-tree.txt")).unwrap();
    let tree = Tree::from_files(listing.lines().filter(|line| !line.starts_with('#')));
    let classifier = Classifier::new(&config, tree).unwrap();
    let topics = Topics::new(&config, &classifier).unwrap();
    let fixture = Fixture::load(&root.join("tests/fixtures/huggingface-candle.json")).unwrap();
    let mut issue = fixture
        .items
        .into_iter()
        .find(|item| item.number == 344)
        .unwrap();
    issue.title = title.into();
    issue.body = String::new();
    topics.of(&issue, &[], &[])
}

#[test]
fn numerics_and_wrong_gradients_leave_out_their_look_alikes() {
    let numerics = |title: &str| topics_of_title(title).contains(&"numerics".to_string());
    assert!(numerics("Mamba model is broken with `f16` precision"));
    assert!(numerics(
        "Binary cross entropy is numerically unstable for high logits"
    ));
    for title in [
        "Add mixed precision training example",
        "Add bf16 precision support",
        "Gate the unstable portable_simd feature",
        "Inference is slow",
    ] {
        assert!(!numerics(title), "{title}");
    }
    let gradients =
        |title: &str| topics_of_title(title).contains(&"core-training/gradients".to_string());
    assert!(gradients("Add backward pass for conv_transpose1d"));
    assert!(gradients("Add backward passes to the fused rms_norm op"));
    for title in [
        "Add gradient checkpointing",
        "Add a gelu op with forward and backward kernels",
    ] {
        assert!(!gradients(title), "{title}");
    }
}

#[test]
fn a_change_has_the_topics_of_the_issues_it_fixes() {
    // A topic only an issue's rules give: #3526 fixes #2168, so it has it,
    // and says where from.
    let (report, views) = built_with(
        &[],
        "[[topics.rms-norm]]\nkind = \"issue\"\ntitle = 'RmsNorm'\n",
    );
    let rms = report.change(3526).unwrap();
    let tag = rms.topics.iter().find(|t| t.name == "rms-norm").unwrap();
    assert_eq!(tag.from, [2168]);
    assert_eq!(
        report
            .changes
            .iter()
            .filter(|c| c.has_topic("rms-norm"))
            .count(),
        1
    );
    let text = report::text(&report);
    assert!(text.contains("rms-norm (from #2168)"), "{text}");
    let topic = views.topics.iter().find(|t| t.name == "rms-norm").unwrap();
    assert_eq!((topic.changes, topic.issues), (1, 1));
    let nodes: Vec<&str> = topic.graph.groups[0]
        .nodes
        .iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(nodes, ["issue-2168", "pr-3526"]);
    // An issue is shown under its fixes' topics too: #344 asks for WebGPU,
    // and #3379, the wgpu backend that fixes it, is more than that.
    let wgpu = report.issues.iter().find(|i| i.number == 344).unwrap();
    let shown = report.issue_topics(wgpu);
    let extra: Vec<&str> = topics_of(&report, 3379)
        .into_iter()
        .filter(|t| !wgpu.topics.iter().any(|own| own == t))
        .collect();
    assert!(!extra.is_empty());
    for name in &extra {
        assert!(shown.contains(name), "{name}");
        let topic = views.topics.iter().find(|t| t.name == *name).unwrap();
        let nodes = topic.graph.groups.iter().flat_map(|g| &g.nodes);
        assert!(nodes.clone().any(|n| n.issue && n.number == 344), "{name}");
    }
    // Every topic a change has through an issue is the issue's.
    for change in &report.changes {
        for topic in &change.topics {
            for issue in &topic.from {
                let fixed = report.issues.iter().find(|i| i.number == *issue).unwrap();
                assert!(
                    fixed.topics.contains(&topic.name),
                    "#{} {}",
                    change.number,
                    topic.name
                );
                assert!(fixed.fixed_by.iter().any(|(n, _)| *n == change.number));
            }
        }
    }
    let text = report::text(&report);
    assert!(
        text.contains("topics (pull requests and issues): "),
        "{text}"
    );
    let kv = report
        .topics
        .iter()
        .find(|t| t.name == "model-abstraction/kv-cache")
        .unwrap();
    assert!(text.contains(&format!(
        "model-abstraction/kv-cache {} and {}",
        kv.changes, kv.issues
    )));
}

#[test]
fn filtered_to_core_training_every_tab_shows_only_its_work() {
    let (report, views) = views();
    let core = views
        .topics
        .iter()
        .find(|t| t.name == "core-training")
        .unwrap();
    let in_topic = |n: u64| {
        report
            .change(n)
            .is_some_and(|c| c.has_topic("core-training"))
    };
    // The work graph: only its PRs, the fused cluster and the conv pair
    // among them, and the issues they fix.
    let nodes: Vec<&views::Node> = core.graph.groups.iter().flat_map(|g| &g.nodes).collect();
    assert!(
        nodes
            .iter()
            .filter(|n| !n.issue)
            .all(|n| in_topic(n.number))
    );
    for number in [3526, 3613, 3724, 3823, 4059, 4079, 4082] {
        assert!(
            nodes.iter().any(|n| !n.issue && n.number == number),
            "#{number}"
        );
    }
    assert!(nodes.iter().any(|n| n.issue && n.number == 2168));
    let grouped = nodes.iter().filter(|n| !n.issue).count();
    assert_eq!(grouped + core.graph.independent, core.changes);
    // The tree: every one of its PRs once, and no other.
    let mut in_tree: Vec<u64> = core.tree.iter().flat_map(TreeNode::numbers).collect();
    in_tree.sort_unstable();
    let mut expected: Vec<u64> = report
        .changes
        .iter()
        .filter(|c| c.has_topic("core-training"))
        .map(|c| c.number)
        .collect();
    expected.sort_unstable();
    assert_eq!(in_tree, expected);
    // The tables: each row, cluster, series and issue says the topics it
    // is shown under, for the page's filter.
    let html = report::html(&report, &views).unwrap();
    assert!(row(&html, 4082).starts_with("<tr id=\"pr-4082\" data-topics=\"core-training "));
    assert!(row(&html, 3458).contains("data-topics=\"add-model "));
    assert!(
        problem_of(&html, 2168).starts_with("<tbody class=\"problem\" data-topics=\"core-training")
    );
    let cluster = report.change(4079).unwrap().cluster.unwrap();
    let entry = format!("<h4 id=\"cluster-{}\">", cluster + 1);
    let before = &html[..html.find(&entry).unwrap()];
    let entry_start = before.rfind("<div class=\"entry\"").unwrap();
    assert!(before[entry_start..].contains("core-training"));
}

#[test]
fn the_page_opens_on_what_to_do_then_the_topics() {
    let (mut report, views) = views();
    // A topic only issues have: no bar beside its 0.
    report.topics.push(TopicCount {
        name: "wishes".into(),
        changes: 0,
        issues: 2,
    });
    let html = report::html(&report, &views).unwrap();
    // Tabs, in order, each a section of the page.
    let nav = &html[html.find("<nav class=\"tabs\"").unwrap()..html.find("</nav>").unwrap()];
    let tabs: Vec<&str> = nav
        .split("<a href=\"#")
        .skip(1)
        .map(|a| &a[..a.find('"').unwrap()])
        .collect();
    assert_eq!(
        tabs,
        [
            "overview",
            "review",
            "together",
            "checks",
            "graph",
            "duplicates",
            "stacks",
            "reach",
            "issues",
            "dependencies",
            "repeats"
        ]
    );
    let mut at = 0;
    for tab in &tabs {
        let found = html
            .find(&format!("<section id=\"{tab}\" class=\"tab\">"))
            .unwrap();
        assert!(found > at, "{tab}");
        at = found;
    }
    // The overview opens on what to do, then counts the topics, the
    // largest first, and links each to its review order; what has no topic
    // is counted last.
    let overview = &html[html.find("<section id=\"overview\"").unwrap()
        ..html.find("<section id=\"review\"").unwrap()];
    assert!(overview.starts_with(
        "<section id=\"overview\" class=\"tab\">\n<h2>Overview</h2>\n<div class=\"todo\">\n\
         <h3>What to do</h3>"
    ));
    assert!(
        overview.find("<h3>Topics</h3>").unwrap() > overview.find("<h4>May close</h4>").unwrap()
    );
    // Each topic's name and count of pull requests, row by row: the count
    // follows a bar, which a topic only issues have lacks.
    let table = &overview[overview.find("<table class=\"topics\">").unwrap()..];
    let table = &table[..table.find("</table>").unwrap()];
    let rows: Vec<(&str, usize)> = table
        .split("<tr")
        .filter(|row| row.contains(" data-topic=\""))
        .map(|row| {
            let name = &row[row.find(" data-topic=\"").unwrap() + 13..];
            let name = &name[..name.find('"').unwrap()];
            let cell = &row[row.find("</th><td>").unwrap() + 9..];
            let cell = cell.find("</span>").map_or(cell, |end| &cell[end + 7..]);
            (name, cell[..cell.find('<').unwrap()].parse().unwrap())
        })
        .collect();
    assert_eq!(rows.len(), report.topics.len());
    assert!(rows.contains(&("wishes", 0)));
    assert!(overview.contains("data-topic=\"wishes\">wishes</a></th><td>0</td><td>2</td>"));
    // The largest topic first, each followed by its subtopics, the largest
    // first.
    let top: Vec<usize> = rows
        .iter()
        .filter(|(name, _)| topics::parent(name).is_none())
        .map(|(_, count)| *count)
        .collect();
    assert!(top.windows(2).all(|w| w[0] >= w[1]), "{rows:?}");
    for pair in rows.windows(2) {
        let [(a, a_count), (b, b_count)] = pair else {
            unreachable!()
        };
        if let Some(parent) = topics::parent(b) {
            assert!(topics::parent(a).unwrap_or(a) == parent, "{rows:?}");
            if topics::parent(a).is_some() {
                assert!(a_count >= b_count, "{rows:?}");
            }
        }
    }
    assert!(rows.iter().any(|(name, _)| topics::parent(name).is_some()));
    assert!(
        overview.contains(
            "<a href=\"#tab=review&amp;topic=core-training\" data-topic=\"core-training\">"
        )
    );
    assert!(overview.contains(&format!(
        "<tr class=\"none\"><th scope=\"row\">no topic</th><td>{}</td>",
        report.no_topic.changes
    )));
    // Issues are those with fixes waiting on merge, said so, and counted
    // with the pull requests that fix them: #4110 fixes three.
    assert!(html.contains("<h2>Issues with fixes waiting on merge: "));
    let fixing: std::collections::BTreeSet<u64> = report
        .issues
        .iter()
        .flat_map(|i| i.fixed_by.iter().map(|(n, _)| *n))
        .collect();
    let edges: usize = report.issues.iter().map(|i| i.fixed_by.len()).sum();
    assert!(fixing.len() < edges);
    assert!(overview.contains(&format!(
        "{} open issues</a> ({} problems) have a fix waiting on merge, in {} pull requests;",
        report.issues.len(),
        report.problems.len(),
        fixing.len()
    )));
    assert!(overview.contains(&format!(
        "<a href=\"#dependencies\">{} dependencies bumped</a>, 1 of them by several pull \
         requests</li>",
        report.bumped.len()
    )));
    // Reported pull requests can be closed: they are not said to be open.
    assert!(html.contains(&format!(
        "{} pull requests and {} open issues with fixes",
        report.changes.len(),
        report.issues.len()
    )));
}

#[test]
fn an_issue_is_not_shown_under_another_issues_topic() {
    // #4110 fixes #1810 ("Vulkan support"), #3272 and #3985. A topic only
    // #1810 has passes to #4110, and from it to no other issue.
    let (report, views) = built_with(
        &[],
        "[[topics.vulkan-wish]]\nkind = \"issue\"\ntitle = '^Vulkan support$'\n",
    );
    let tag = report
        .change(4110)
        .unwrap()
        .topics
        .iter()
        .find(|t| t.name == "vulkan-wish")
        .unwrap();
    assert_eq!(tag.from, [1810]);
    let shown = |number: u64| {
        let issue = report.issues.iter().find(|i| i.number == number).unwrap();
        report.issue_topics(issue).contains("vulkan-wish")
    };
    assert!(shown(1810));
    assert!(!shown(3272) && !shown(3985));
    let count = report
        .topics
        .iter()
        .find(|t| t.name == "vulkan-wish")
        .unwrap();
    assert_eq!((count.changes, count.issues), (1, 1));
    assert!(
        !views.issues[&3272]
            .topics
            .contains(&"vulkan-wish".to_string())
    );
    // Its work graph has the one issue too, though #4110 fixes three.
    let topic = views
        .topics
        .iter()
        .find(|t| t.name == "vulkan-wish")
        .unwrap();
    let issues: Vec<u64> = topic
        .graph
        .groups
        .iter()
        .flat_map(|g| &g.nodes)
        .filter(|n| n.issue)
        .map(|n| n.number)
        .collect();
    assert_eq!(issues, [1810]);
    // The topics #4110 has of its own still pass to every issue it fixes.
    let issue = report.issues.iter().find(|i| i.number == 3272).unwrap();
    let passed: Vec<&str> = report
        .change(4110)
        .unwrap()
        .topics
        .iter()
        .filter(|t| t.from.is_empty() && !issue.topics.contains(&t.name))
        .map(|t| t.name.as_str())
        .collect();
    assert!(!passed.is_empty());
    for topic in passed {
        assert!(report.issue_topics(issue).contains(topic), "{topic}");
    }
}

#[test]
fn an_issue_shows_its_fixes_smallest_first_with_their_sizes() {
    let (report, views) = views();
    let html = report::html(&report, &views).unwrap();
    // #3515, stale flash-attention kernels, has three fixes.
    let problem = problem_of(&html, 3515);
    let fix = &problem[problem.find("<td class=\"fix\">").unwrap()..];
    let order: Vec<u64> = fix
        .split("<a href=\"#pr-")
        .skip(1)
        .map(|a| a[..a.find('"').unwrap()].parse().unwrap())
        .collect();
    let mut by_size = vec![3520, 3521, 3576];
    by_size.sort_by(|a, b| {
        let size = |n: u64| report.change(n).unwrap().size.effective;
        size(*a).total_cmp(&size(*b))
    });
    assert_eq!(order, by_size);
    assert!(fix.starts_with("<td class=\"fix\">\n<p><span class=\"tag\">smallest</span> "));
    for number in by_size {
        let change = report.change(number).unwrap();
        assert!(
            fix.contains(&format!("<small>{:.0} lines, ", change.size.effective)),
            "#{number}"
        );
    }
    // #3576 updates vendored kernels, which count for nothing: its lines
    // as changed say how much it is.
    let vendored = report.change(3576).unwrap();
    assert_eq!(vendored.size.effective, 0.0);
    assert!(fix.contains(&format!(
        "0 lines, 1 min (+{} -{}: generated ",
        vendored.additions, vendored.deletions
    )));
    // #3520 is all source: its size is its lines.
    let qwen = report.change(3520).unwrap();
    assert!(qwen.size.classes.keys().all(|c| *c == "source"));
    let note = &fix[fix.find("#pr-3520").unwrap()..];
    let note = &note[note.find("<small>").unwrap()..note.find("</small>").unwrap()];
    assert!(note.starts_with(&format!("<small>{:.0} lines, ", qwen.size.effective)));
    assert!(!note.contains("(+"), "{note}");
}

#[test]
fn issues_that_are_one_problem_are_grouped() {
    let (mut report, views) = views();
    // #4110 fixes three issues asking for Vulkan: one problem, by the word
    // their titles share.
    let vulkan = report.issues.iter().find(|i| i.number == 1810).unwrap();
    let problem = &report.problems[vulkan.problem];
    assert_eq!(problem.issues, [1810, 3272, 3985]);
    assert_eq!(problem.words, ["vulkan"]);
    assert_eq!(report.solves(4110).len(), 1);
    // Every other issue is a problem of its own here.
    assert_eq!(report.problems.len(), report.issues.len() - 2);
    let html = report::html(&report, &views).unwrap();
    // Problems with the most thumbs-up first: #344's 37, then Vulkan's 36.
    let thumbs = |p: &contribution_impact_ranking::problems::Problem| -> u64 {
        p.issues
            .iter()
            .map(|n| report.issues.iter().find(|i| i.number == *n).unwrap().votes)
            .sum()
    };
    let order: Vec<u64> = html
        .split("<p id=\"issue-")
        .skip(1)
        .map(|p| p[..p.find('"').unwrap()].parse().unwrap())
        .collect();
    let firsts: Vec<u64> = order
        .iter()
        .copied()
        .filter(|n| report.problems.iter().any(|p| p.issues[0] == *n))
        .collect();
    assert_eq!(firsts[..2], [344, 1810]);
    let in_order: Vec<u64> = firsts
        .iter()
        .map(|n| thumbs(report.problems.iter().find(|p| p.issues[0] == *n).unwrap()))
        .collect();
    assert!(in_order.windows(2).all(|w| w[0] >= w[1]), "{in_order:?}");
    let shown = problem_of(&html, 3272);
    // Each issue says its topics, so that a problem counts as its issues
    // of the topic chosen.
    for number in [1810, 3272, 3985] {
        let issue = report.issues.iter().find(|i| i.number == number).unwrap();
        let topics: Vec<&str> = report.issue_topics(issue).into_iter().collect();
        assert!(
            shown.contains(&format!(
                "<p id=\"issue-{number}\" data-issue-topics=\"{}\">",
                topics.join(" ")
            )),
            "#{number}"
        );
    }
    assert!(!shown.contains("data-weight"));
    assert!(shown.contains(
        "One problem of 3 issues, of which a topic shows only its own: their titles name \"vulkan\""
    ));
    assert!(shown.contains("fixes 3 issues of this one problem"));
    // More thumbs-up move a problem up: #3515, with 50, comes first.
    report
        .issues
        .iter_mut()
        .find(|i| i.number == 3515)
        .unwrap()
        .votes = 50;
    let html = report::html(&report, &views).unwrap();
    assert!(
        html.split("<p id=\"issue-")
            .nth(1)
            .unwrap()
            .starts_with("3515\"")
    );
    // A fix of two problems that fixes several issues of one says both.
    let wgpu = report.issues.iter_mut().find(|i| i.number == 344).unwrap();
    wgpu.fixed_by
        .push((4110, contribution_impact_ranking::fixes::How::Body));
    let html = report::html(&report, &views).unwrap();
    let vulkan = problem_of(&html, 1810);
    let fix = &vulkan[vulkan.find("#pr-4110").unwrap()..];
    let note = &fix[..fix.find("</small>").unwrap()];
    assert!(
        note.ends_with(
            "solves 2 problems: this one and <a href=\"#issue-344\">#344</a>; fixes 3 issues of \
             this one problem"
        ),
        "{note}"
    );
    let text = report::text(&report);
    assert!(text.contains(&format!(
        "problems: {} issues in {} problems; 1 pull request solves more than one",
        report.issues.len(),
        report.problems.len()
    )));
}

#[test]
fn bumps_of_the_same_dependency_are_one_group() {
    let (report, views) = views();
    // Dependabot's #4036 and #4137 both take minijinja from 2 to 3; #4137
    // also changes the code that needs it.
    let minijinja = report
        .bumped
        .iter()
        .find(|b| b.name == "minijinja")
        .unwrap();
    // Those bumped by several come first.
    assert_eq!(report.bumped[0].name, "minijinja");
    assert!(report.bumped.len() > 1);
    let mut numbers = minijinja.changes.clone();
    numbers.sort_unstable();
    assert_eq!(numbers, [4036, 4137]);
    for number in [4036, 4137] {
        let change = report.change(number).unwrap();
        let bump = change.bumps.iter().find(|b| b.name == "minijinja").unwrap();
        assert_eq!((bump.from.as_str(), bump.to.as_str()), ("2", "3"));
        assert_eq!(bump.now.as_deref(), Some("2"));
        assert_eq!(bump.manifests.len(), 2);
    }
    assert_eq!(report.change(4036).unwrap().beyond_manifests, 0);
    assert!(report.change(4137).unwrap().beyond_manifests > 0);
    let html = report::html(&report, &views).unwrap();
    let entry = part(&html, "<h4 id=\"dep-minijinja\">minijinja</h4>");
    let rows: Vec<&str> = entry.split("<tr>").skip(2).collect();
    assert_eq!(rows.len(), 2, "{entry}");
    let row_of = |n: u64| {
        *rows
            .iter()
            .find(|r| r.contains(&format!("#pr-{n}\"")))
            .unwrap()
    };
    assert!(row_of(4036).contains("<td>nothing</td>"));
    assert!(row_of(4137).contains(&format!(
        "<td>{} files</td>",
        report.change(4137).unwrap().beyond_manifests
    )));
    assert!(row_of(4036).contains("2 to 3 <small>in 2 manifests; main has 2</small>"));
    // Both bump it in the same two manifests, so they conflict.
    assert_eq!(
        report.bumped[0].conflicts,
        [
            "candle-examples/Cargo.toml",
            "candle-wasm-examples/chat-template/Cargo.toml"
        ]
    );
    assert!(entry.contains(
        "<p class=\"note\">They conflict: more than one bumps it in \
         <code>candle-examples/Cargo.toml</code>, \
         <code>candle-wasm-examples/chat-template/Cargo.toml</code>.</p>"
    ));
    // Each part of the tab counts its own.
    assert!(html.contains("Bumped by several pull requests: <span class=\"shown\">"));
    let text = report::text(&report);
    assert!(
        text.contains("bumped by several: minijinja (#4036, #4137; conflict in 2 manifests)"),
        "{text}"
    );
    assert!(report::csv(&report).contains("minijinja 2 to 3 in 2 manifests (main has 2)"));
}

#[test]
fn bumps_in_different_manifests_are_said_not_to_conflict() {
    let (mut report, views) = views();
    report.bumped[0].conflicts.clear();
    let html = report::html(&report, &views).unwrap();
    let entry = part(&html, "<h4 id=\"dep-minijinja\">minijinja</h4>");
    assert!(
        entry.contains("<p class=\"note\">No conflict: each bumps it in a different manifest.</p>")
    );
    assert!(report::text(&report).contains("minijinja (#4036, #4137; no conflict)"));
}

#[test]
fn one_issue_is_one_problem() {
    let (mut report, views) = views();
    report.issues.retain(|i| i.number == 344);
    report.issues[0].problem = 0;
    report.problems = vec![contribution_impact_ranking::problems::Problem {
        issues: vec![344],
        words: Vec::new(),
    }];
    let html = report::html(&report, &views).unwrap();
    assert!(html.contains(
        "<p>In all, 1 issue is 1 problem, which 1 pull request fixes; 0 solve more than one \
         problem.</p>"
    ));
}

/// The pull requests a list under "What to do" holds, after `heading`, each
/// with whether it is hidden until the topic filter shows it.
fn todo_list(html: &str, heading: &str) -> Vec<(u64, bool)> {
    let at = html.find(heading).unwrap_or_else(|| panic!("no {heading}"));
    let start = at + html[at..].find("<ul class=\"todo-list\"").unwrap();
    let end = start + html[start..].find("</ul>").unwrap();
    html[start..end]
        .split("<li")
        .skip(1)
        .filter(|li| !li.starts_with(" class=\"empty\""))
        .map(|li| {
            let n = &li[li.find("href=\"#pr-").unwrap() + 10..];
            let n: u64 = n[..n.find('"').unwrap()].parse().unwrap();
            (n, li[..li.find('>').unwrap()].ends_with(" hidden"))
        })
        .collect()
}

/// Of `held`, which must keep the order of `all`, the first `first` are
/// shown and the rest hidden, and it holds the first `first` of every topic.
fn holds_the_first_of_each_topic(report: &Report, all: &[u64], held: &[(u64, bool)], first: usize) {
    let shown: Vec<u64> = held.iter().filter(|(_, h)| !h).map(|(n, _)| *n).collect();
    assert_eq!(shown, all.iter().copied().take(first).collect::<Vec<_>>());
    let numbers: Vec<u64> = held.iter().map(|(n, _)| *n).collect();
    let mut place = all.iter().map(|n| numbers.iter().position(|m| m == n));
    let mut last = None;
    for at in place.by_ref().flatten() {
        assert!(Some(at) > last || last.is_none(), "out of order");
        last = Some(at);
    }
    for topic in &report.topics {
        let of_topic = all.iter().filter(|n| {
            report
                .change(**n)
                .unwrap()
                .topics
                .iter()
                .any(|t| t.name == topic.name)
        });
        for n in of_topic.take(first) {
            assert!(numbers.contains(n), "#{n} of {}", topic.name);
        }
    }
}

/// The changes that break any of `checks`, in review order.
fn breaking(report: &Report, checks: &[&str]) -> Vec<u64> {
    let mut changes: Vec<_> = report
        .changes
        .iter()
        .filter(|c| c.checks.iter().any(|k| checks.contains(&k.name())))
        .collect();
    changes.sort_by_key(|c| (c.lane, c.rank));
    changes.iter().map(|c| c.number).collect()
}

#[test]
fn what_to_do_names_the_next_reviews_and_whom_to_ask() {
    let (report, views) = views();
    let html = report::html(&report, &views).unwrap();
    let todo =
        &html[html.find("<div class=\"todo\">").unwrap()..html.find("<h3>Topics</h3>").unwrap()];
    // The terms the lists use are explained before them, and linked to the
    // glossary, where each has an id.
    let lists = todo.find("<h4>Review next</h4>").unwrap();
    for term in [
        "term-lane",
        "term-tier",
        "term-reach",
        "term-votes",
        "term-effective-lines",
    ] {
        assert!(
            todo.find(&format!("<a href=\"#{term}\">")).unwrap() < lists,
            "{term}"
        );
    }
    for term in [
        "lane",
        "reach",
        "effective-lines",
        "tier",
        "types",
        "checks",
        "votes",
        "work-graph",
    ] {
        assert!(html.contains(&format!("<dt id=\"term-{term}\">")), "{term}");
    }
    // The glossary follows the lists, and comes before the topics.
    let glossary = todo.find("<details id=\"glossary\"").unwrap();
    assert!(glossary > todo.find("<h4>May close</h4>").unwrap());
    assert!(todo.contains(&format!(" at {:.0} an hour.", report.lines_per_hour)));
    // Each lane's next three, in its order, with their size and votes.
    for lane in Lane::REVIEW {
        let name = lane.name();
        let heading = format!("<h5>{}{} lane", name[..1].to_uppercase(), &name[1..]);
        let held = todo_list(todo, &heading);
        holds_the_first_of_each_topic(&report, &report.lanes[&lane], &held, 3);
    }
    let first = report.lanes[&Lane::Careful][0];
    let change = report.change(first).unwrap();
    assert!(todo.contains(&format!(
        "<small>place 1; {} effective line{}, about ",
        change.size.effective.round(),
        if change.size.effective.round() == 1.0 {
            ""
        } else {
            "s"
        }
    )));
    // Whom to ask to split their work, and what may close, in review order.
    let split = breaking(&report, &["too-large", "edits-others"]);
    holds_the_first_of_each_topic(&report, &split, &todo_list(todo, "<h4>Ask the authors"), 5);
    assert!(todo.contains(&format!(
        "<span class=\"tally\" data-all=\"{}\"",
        split.len()
    )));
    let close = breaking(&report, &["duplicates", "fixes-closed"]);
    assert!(!close.is_empty());
    holds_the_first_of_each_topic(&report, &close, &todo_list(todo, "<h4>May close</h4>"), 5);
    // #3458 is too large, and adds Qwen3-Embedding and edits Gemma 4.
    if split.iter().take(5).any(|n| *n == 3458) {
        assert!(todo.contains("adds "));
    }
}

#[test]
fn a_tally_counts_each_topic() {
    let (report, views) = views();
    let html = report::html(&report, &views).unwrap();
    let close = breaking(&report, &["duplicates", "fixes-closed"]);
    let at = html.find("<h4>May close</h4>").unwrap();
    let tally = &html[at + html[at..].find("data-by-topic=\"").unwrap() + 15..];
    let tally = &tally[..tally.find('"').unwrap()];
    for pair in tally.split(' ') {
        let (topic, count) = pair.rsplit_once('=').unwrap();
        let of_topic = close
            .iter()
            .filter(|n| {
                report
                    .change(**n)
                    .unwrap()
                    .topics
                    .iter()
                    .any(|t| t.name == topic)
            })
            .count();
        assert_eq!(count.parse::<usize>().unwrap(), of_topic, "{topic}");
    }
}

#[test]
fn each_row_links_to_itself_and_says_why_it_is_at_its_place() {
    let (report, views) = views();
    let html = report::html(&report, &views).unwrap();
    // The columns say what they hold.
    for (name, gloss) in [
        ("Place", "in the lane, and why"),
        ("Reach", "end points +added ~edited, and blast radius"),
        ("Size", "effective lines"),
        ("Risk", "tier H, M or L, and why"),
    ] {
        assert!(html.contains(&format!(
            "<th scope=\"col\">{name}<small>{gloss}</small></th>"
        )));
    }
    for change in &report.changes {
        let row = row(&html, change.number);
        assert!(
            row.contains(&format!(
                "<td><a class=\"place\" href=\"#pr-{0}\" title=\"A link to this row\">{1}</a><small>",
                change.number, change.rank
            )),
            "#{}",
            change.number
        );
    }
    // #3379 has its own 2 votes and #344's 37, over its review time.
    let rated = report.change(3379).unwrap();
    assert_eq!(rated.score, 40.0 * 40.0 / rated.size.hours);
    let shown = if rated.score < 9.95 {
        format!("{:.1}", rated.score)
    } else {
        format!("{:.0}", rated.score)
    };
    assert!(row(&html, 3379).contains(&format!(
        "<small>score {shown}: (1 + 39 votes)<sup>2</sup> over "
    )));
    // A medium pull request says why it isn't low.
    for (number, why) in [
        (3458, "edits 2 end points"),
        (
            3664,
            "edits shared source; edits one of the backends, which other code runs on",
        ),
    ] {
        assert!(
            row(&html, number).contains(&format!("<b>M</b> medium</span>: {why}<small>")),
            "#{number}"
        );
    }
    assert!(
        report
            .changes
            .iter()
            .filter(|c| c.risk.tier == Tier::Medium)
            .all(|c| !c.risk.reasons.is_empty())
    );
    // #3668 comes after those of its bases in its lane.
    let head = report.change(3668).unwrap();
    let bases: Vec<u64> = [3664, 3665, 3666, 3667]
        .into_iter()
        .filter(|n| report.change(*n).unwrap().lane == head.lane)
        .collect();
    assert!(!bases.is_empty());
    let after: Vec<String> = bases.iter().map(|n| link(*n)).collect();
    assert!(row(&html, 3668).contains(&format!(
        "; after {}, its base{}",
        after.join(", "),
        if bases.len() == 1 { "" } else { "s" }
    )));
    // The fused backward passes follow the first of them in their lane.
    let fused = [3526, 3613, 3724, 3823, 4059];
    let lane = report.change(4059).unwrap().lane;
    let first = fused
        .into_iter()
        .filter(|n| report.change(*n).unwrap().lane == lane)
        .min_by_key(|n| report.change(*n).unwrap().rank)
        .unwrap();
    for n in fused
        .into_iter()
        .filter(|n| report.change(*n).unwrap().lane == lane)
    {
        let says = format!("follows {}, first in the lane of its ", link(first));
        assert_eq!(row(&html, n).contains(&says), n != first, "#{n}");
    }
}

#[test]
fn adding_an_end_point_and_editing_others_is_a_reason_to_split() {
    // #3458 is too large, and adds Qwen3-Embedding and edits Gemma 4: as
    // only the second, it is still one to ask about.
    let (mut report, views) = views();
    let stray = report
        .changes
        .iter_mut()
        .find(|c| c.number == 3458)
        .unwrap();
    stray.checks.retain(|c| c.name() != "too-large");
    assert!(!stray.checks.is_empty());
    let html = report::html(&report, &views).unwrap();
    let split = breaking(&report, &["too-large", "edits-others"]);
    assert!(split.contains(&3458));
    let held = todo_list(&html, "<h4>Ask the authors");
    holds_the_first_of_each_topic(&report, &split, &held, 5);
    assert!(html.contains(&format!(
        "<span class=\"tally\" data-all=\"{}\"",
        split.len()
    )));
}

#[test]
fn the_text_spells_names_from_the_source_in_ascii() {
    // A path or a name past ASCII, in a field the text prints.
    let (mut report, _) = views();
    let change = report
        .changes
        .iter_mut()
        .find(|c| c.number == 3668)
        .unwrap();
    change.bumps.push(BumpReport {
        name: "caf\u{e9}".into(),
        from: "1".into(),
        to: "2".into(),
        now: None,
        manifests: vec!["d\u{e9}j\u{e0}/Cargo.toml".into()],
    });
    let text = report::text(&report);
    assert!(text.is_ascii());
    assert!(text.contains("caf? 1 to 2 in d?j?/Cargo.toml"), "{text}");
}

#[test]
fn a_stacked_changes_lines_are_those_of_its_own_commits() {
    // #3668 is stacked on four others; as one that bumps a dependency, the
    // dependencies tab gives its size and lines.
    let (mut report, views) = views();
    let stack = report.stack(3668).unwrap().clone();
    let change = report
        .changes
        .iter_mut()
        .find(|c| c.number == 3668)
        .unwrap();
    assert!(change.own_commits);
    assert_ne!(change.additions, stack.additions);
    change.bumps.push(BumpReport {
        name: "rand".into(),
        from: "0.8".into(),
        to: "0.9".into(),
        now: None,
        manifests: vec!["Cargo.toml".into()],
    });
    report.bumped.push(Bumped {
        name: "rand".into(),
        changes: vec![3668],
        conflicts: Vec::new(),
    });
    let html = report::html(&report, &views).unwrap();
    let lines = format!(
        "(+{} -{} in its own commits: ",
        stack.additions, stack.deletions
    );
    assert!(html.contains(&lines), "{lines}");
}

#[test]
fn a_draft_says_after_those_ready_only_when_it_is() {
    // A base of #3668 in its lane, and the last two changes of that lane.
    let report = report();
    let lane = report.change(3668).unwrap().lane;
    let base = [3664, 3665, 3666, 3667]
        .into_iter()
        .find(|n| report.change(*n).unwrap().lane == lane)
        .unwrap();
    let last: Vec<u64> = report.lanes[&lane].iter().rev().take(2).copied().collect();
    assert!(!report.change(3668).unwrap().draft);
    // As drafts, #3668 still takes its base ahead of the ready ones after
    // it, and the last two are after every ready one, one before the other.
    // A base reported alone says the same, though #3668 and the ready ones
    // aren't reported.
    let drafts = |items: &mut Vec<Item>, _: &mut GitFixture| {
        for item in items.iter_mut() {
            if item.number == base || last.contains(&item.number) {
                item.change.as_mut().unwrap().draft = true;
            }
        }
    };
    let config = candle_config();
    for numbers in [&[][..], &[base]] {
        let (report, views) = built_editing(numbers, &config, drafts);
        let html = report::html(&report, &views).unwrap();
        let base_row = row(&html, base);
        assert!(
            base_row.contains(&format!("; a draft; before {}, stacked on it", link(3668))),
            "{base_row}"
        );
        assert!(!base_row.contains("after those ready"), "{base_row}");
        if numbers.is_empty() {
            let mut at_end: Vec<u64> = report.lanes[&lane].iter().rev().take(2).copied().collect();
            at_end.sort_unstable();
            let mut sorted = last.clone();
            sorted.sort_unstable();
            assert_eq!(at_end, sorted);
            for n in &last {
                assert!(
                    row(&html, *n).contains("; a draft, so after those ready"),
                    "#{n}"
                );
            }
        }
    }
}

#[test]
fn a_cluster_member_reported_alone_follows_the_first() {
    // The fused backward passes: one reported alone still names the first
    // of them in its lane, which isn't reported.
    let fused = [3526, 3613, 3724, 3823, 4059];
    let report = report();
    let lane = &report.lanes[&report.change(4059).unwrap().lane];
    let mut in_lane = lane.iter().filter(|n| fused.contains(n));
    let (first, next) = (*in_lane.next().unwrap(), *in_lane.next().unwrap());
    let (alone, views) = built(&[next]);
    let html = report::html(&alone, &views).unwrap();
    let says = format!("follows {}, first in the lane of its ", link(first));
    assert!(row(&html, next).contains(&says), "{}", row(&html, next));
}

#[test]
fn a_base_first_in_its_cluster_is_said_once() {
    // #3668 and a base of it in one cluster: the base is first, and said as
    // its base, not again as its cluster's first.
    let (mut report, views) = views();
    let lane = report.change(3668).unwrap().lane;
    let base = [3664, 3665, 3666, 3667]
        .into_iter()
        .find(|n| report.change(*n).unwrap().lane == lane)
        .unwrap();
    report.clusters.push(vec![base, 3668]);
    let cluster = report.clusters.len() - 1;
    for change in report.changes.iter_mut() {
        if change.number == base || change.number == 3668 {
            change.cluster = Some(cluster);
        }
    }
    let html = report::html(&report, &views).unwrap();
    let row = row(&html, 3668);
    assert!(row.contains(&link(base)), "{row}");
    assert!(!row.contains("first in the lane of its"), "{row}");
}

#[test]
fn the_glossary_states_the_targets_rules() {
    let (report, views) = views();
    let html = report::html(&report, &views).unwrap();
    let glossary = &html[html.find("<details id=\"glossary\"").unwrap()..];
    let glossary = &glossary[..glossary.find("</details>").unwrap()];
    // Candle's careful files, low-risk types and the type never batched.
    assert!(glossary.contains("candle-core/src/backprop.rs"));
    assert!(glossary.contains("candle-core/src/*_backend/device.rs)"));
    assert!(glossary.contains("has only the types docs and infra and at most 50 lines"));
    assert!(glossary.contains("the low-risk changes of type cpu-perf, which are never batched"));
    assert!(glossary.contains("edits at least 10% of a kind&#39;s end points"));
    assert!(glossary.contains(
        "or edits at most one end point, not one of the backends, which other code runs on, \
         and no shared source. Otherwise medium: it edits shared source, more than one end \
         point, or one of the backends, as each row says. Shared source is code other code \
         depends on: source in no end point, in one of the backends, or in a careful file."
    ));
    for name in ["model-add", "model-change", "op-kernel", "cpu-perf", "docs"] {
        assert!(glossary.contains(name), "{name}");
    }
    assert!(glossary.contains(&format!(
        "Review time assumes {:.0} effective lines an hour",
        report.lines_per_hour
    )));
}

#[test]
fn a_days_counts_are_the_reports() {
    let report = report();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixture = Fixture::load(&root.join("tests/fixtures/huggingface-candle.json")).unwrap();
    let row = history::counts(&report).unwrap();
    let columns: Vec<&str> = row.iter().map(|(column, _)| column.as_str()).collect();
    assert_eq!(
        columns,
        [
            "date",
            "commit",
            "pull_requests",
            "issues",
            "fast",
            "standard",
            "careful",
            "fixes_closed",
            "duplicates",
            "edits_others",
            "copies_code",
            "too_large"
        ]
    );
    let value = |name: &str| {
        row.iter()
            .find(|(column, _)| column == name)
            .unwrap()
            .1
            .clone()
    };
    // The day the fixtures were recorded, in UTC.
    assert_eq!(value("date"), "2026-11-30");
    assert_eq!(value("commit"), report.commit);
    // 46 open pull requests, and 9 open issues: closed #3582 isn't one.
    assert_eq!(value("pull_requests"), "46");
    assert_eq!(value("issues"), "9");
    // Every open issue, as the report counts them for the site's root, not
    // only those an open pull request fixes.
    let open = (fixture.items.iter())
        .filter(|item| item.kind == ItemKind::Issue && item.state == ItemState::Open)
        .count();
    assert_eq!(report.open_issues, open);
    assert!(report.issues.len() < open, "{}", report.issues.len());
    for lane in Lane::REVIEW {
        assert_eq!(value(lane.name()), report.lanes[&lane].len().to_string());
    }
    // #3582 is closed, and three open pull requests still fix it.
    assert_eq!(value("fixes_closed"), "3");
    for name in ["duplicates", "edits-others", "copies-code", "too-large"] {
        let breaking = report
            .changes
            .iter()
            .filter(|change| change.checks.iter().any(|check| check.name() == name))
            .count();
        assert!(breaking > 0, "{name}");
        assert_eq!(value(&name.replace('-', "_")), breaking.to_string());
    }
    // A snapshot not known to be up to date has no day to count.
    let unsynced = Report {
        synced_at: None,
        ..report
    };
    assert!(history::counts(&unsynced).is_err());
}

/// The kind of each relation, as JSON names it, which is its `kind()`.
fn kinds(relations: &[Relation]) -> Vec<String> {
    relations
        .iter()
        .map(|r| {
            let named = serde_json::to_value(r).unwrap()["kind"]
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(named, r.kind());
            named
        })
        .collect()
}

#[test]
fn a_related_change_the_report_doesnt_hold_comes_after_one_that_waits() {
    let text = format!("{}\n[lanes.waiting]\nlabels = [\"WIP\"]\n", candle_config());
    let (report, views) = built_editing(&[3668, 3664], &text, |items, _| {
        for item in items
            .iter_mut()
            .filter(|item| [3664, 3236].contains(&item.number))
        {
            item.labels.push("WIP".into());
        }
    });
    assert_eq!(report.change(3664).unwrap().lane, Lane::Waiting);
    assert!(report.change(3665).is_none());
    // The page counts the waiting among those it reports, as it counts
    // those open, though the lanes place every open change.
    assert_eq!(report.lanes[&Lane::Waiting].len(), 2);
    let html = report::html(&report, &views).unwrap();
    assert!(html.contains("2 pull requests are open."));
    assert!(html.contains("Of the open pull requests, 1 wait,"));
    // #3668's four bases relate to it alike; those the report doesn't
    // hold come after the one it places, in the last lane.
    let relations = Relations::new(&report);
    let of: Vec<u64> = relations
        .of(3668, &report)
        .iter()
        .map(|&(n, _)| n)
        .collect();
    assert_eq!(of[..4], [3664, 3665, 3666, 3667]);
}

#[test]
fn relations_say_how_each_pair_of_open_changes_relates() {
    let report = report();
    let relations = Relations::new(&report);
    // #3668 holds the commits of four, which merge first: they come first.
    let of = relations.of(3668, &report);
    let stacked: BTreeSet<u64> = of[..4].iter().map(|&(n, _)| n).collect();
    assert_eq!(stacked, BTreeSet::from([3664, 3665, 3666, 3667]));
    assert!(of[..4].iter().all(|(_, r)| *r == [Relation::StackedOn]));
    assert_eq!(relations.between(3664, 3668), [Relation::BaseOf]);
    // Weightiest first: the same work, then where they conflict.
    assert_eq!(
        kinds(relations.between(4082, 4079)),
        [
            "duplicates",
            "conflicts",
            "fix-same-issues",
            "change-same-items"
        ]
    );
    assert_eq!(
        relations.between(3520, 3521),
        [Relation::FixSameIssues { issues: vec![3515] }]
    );
    // Bumps in the same manifests change the same line.
    let Some(Relation::BumpSameDependency { name, manifests }) =
        relations.between(4036, 4137).last()
    else {
        panic!("{:?}", relations.between(4036, 4137));
    };
    assert_eq!(name, "minijinja");
    assert!(manifests.contains(&"candle-examples/Cargo.toml".to_string()));
    // One relation per dependency, though a change takes it to one
    // version in one manifest and another in the next.
    let (split, _) = built_editing(&[], &candle_config(), |_, git| {
        let facts = git.facts.iter_mut().find(|f| f.number == 4137).unwrap();
        let file = facts
            .files
            .iter_mut()
            .find(|f| f.path == "candle-wasm-examples/chat-template/Cargo.toml")
            .unwrap();
        file.bumps[0].to = "4".into();
    });
    assert_eq!(split.change(4137).unwrap().bumps.len(), 2);
    let bumps: Vec<Relation> = Relations::new(&split)
        .between(4036, 4137)
        .iter()
        .filter(|r| r.kind() == "bump-same-dependency")
        .cloned()
        .collect();
    assert_eq!(
        bumps,
        [Relation::BumpSameDependency {
            name: "minijinja".into(),
            manifests: vec![
                "candle-examples/Cargo.toml".into(),
                "candle-wasm-examples/chat-template/Cargo.toml".into()
            ]
        }]
    );
    assert!(relations.between(3668, 3612).is_empty());
    // Each relation is seen from both sides.
    for change in &report.changes {
        for (other, from_here) in relations.of(change.number, &report) {
            assert_ne!(other, change.number);
            let mirrored: Vec<Relation> = relations
                .between(other, change.number)
                .iter()
                .map(|r| match r {
                    Relation::StackedOn => Relation::BaseOf,
                    Relation::BaseOf => Relation::StackedOn,
                    r => r.clone(),
                })
                .collect();
            let mut from_here = from_here.to_vec();
            let weight = |r: &Relation| kinds(std::slice::from_ref(r));
            from_here.sort_by_key(weight);
            let mut mirrored = mirrored;
            mirrored.sort_by_key(weight);
            assert_eq!(from_here, mirrored, "#{} and #{other}", change.number);
        }
    }

    // As text: where it stands, then each it relates to, with how.
    let related = Related::new(&report, &relations, &[4082], None);
    let text = report::related_text(&related, &report);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("#4082 Add backward pass for conv_transpose1d "));
    assert!(lines[1].starts_with("  lane "), "{text}");
    assert!(text.contains("\n    #4079 Add backward pass for conv_transpose1d, and fix"));
    assert!(
        text.contains(" open pull requests relate to it: 1 may be the same work, 1 conflict with it, 1 fix the same issues, "),
        "{text}"
    );
    assert!(
        text.contains("\n      the same work? both close #4064"),
        "{text}"
    );
    assert!(text.contains("\n      conflicts with this in candle-core/src/backprop.rs"));
    assert!(text.contains("\n      also fixes #4064\n"));
    let stacked = report::related_text(&Related::new(&report, &relations, &[3664], None), &report);
    assert!(
        stacked.contains("\n      it is stacked on this\n"),
        "{stacked}"
    );
    let bumps = report::related_text(&Related::new(&report, &relations, &[4137], None), &report);
    assert!(
        bumps.contains("\n      also bumps minijinja, in candle-examples/Cargo.toml"),
        "{bumps}"
    );
}

/// The fixtures with open pull request `number` checked as a branch is: as
/// #0, with its commits and files, opened when it was, and `proposal` for
/// its title and body.
fn as_branch(number: u64, proposal: Proposal) -> impl Fn(&mut Vec<Item>, &mut GitFixture) {
    move |items, git| {
        let at = items.iter().position(|i| i.number == number).unwrap();
        let item = items.remove(at);
        let change = item.change.unwrap();
        let swap = |n: u64| if n == number { proposed::NUMBER } else { n };
        let facts = git.facts.iter_mut().find(|f| f.number == number).unwrap();
        let branch = Branch {
            base: facts.base.clone(),
            commits: change
                .commits
                .iter()
                .map(|c| BranchCommit {
                    sha: c.sha.clone(),
                    subject: c.headline.clone(),
                    body: String::new(),
                    authored_at: c.authored_at,
                })
                .collect(),
            files: change.files.clone(),
        };
        let at = item.created_at;
        items.push(proposed::item(
            "huggingface/candle",
            "upstream/main",
            "topic",
            None,
            &branch,
            &proposal,
            at,
        ));
        facts.number = proposed::NUMBER;
        for conflict in &mut git.conflicts.pairs {
            let (a, b) = (swap(conflict.pair.0), swap(conflict.pair.1));
            conflict.pair = (a.min(b), a.max(b));
        }
        git.conflicts.pairs.sort_by_key(|c| c.pair);
        for n in &mut git.conflicts.with_rev {
            *n = swap(*n);
        }
        git.conflicts.with_rev.sort_unstable();
        for radius in &mut git.graph.changes {
            radius.number = swap(radius.number);
        }
        for copies in &mut git.repeats.changes {
            copies.number = swap(copies.number);
        }
    }
}

#[test]
fn a_branch_relates_to_open_work_as_the_pull_request_it_would_open() {
    let config = candle_config();
    let pr = report();
    let at_pr = Relations::new(&pr);
    let swap = |n: u64| if n == 4082 { proposed::NUMBER } else { n };
    let seen = |relations: &Relations, report: &Report, n: u64| -> Vec<(u64, Vec<Relation>)> {
        relations
            .of(n, report)
            .into_iter()
            .map(|(other, r)| (swap(other), r.to_vec()))
            .collect()
    };
    // With the pull request's title and body, it is that pull request.
    let item = Fixture::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/huggingface-candle.json"),
    )
    .unwrap()
    .item(4082)
    .unwrap()
    .clone();
    let proposal = Proposal {
        title: Some(item.title.clone()),
        body: Some(item.body.clone()),
    };
    let (branch, _) = built_editing(&[], &config, as_branch(4082, proposal));
    let at_branch = Relations::new(&branch);
    assert_eq!(seen(&at_branch, &branch, 0), seen(&at_pr, &pr, 4082));
    let change = branch.change(proposed::NUMBER).unwrap();
    let reach = |c: &report::ChangeReport| format!("{:?}", c.reach);
    assert_eq!(reach(change), reach(pr.change(4082).unwrap()));
    assert!(change.checks.iter().any(|c| c.name() == "duplicates"));

    // From its commits alone, before a description is written, it is
    // still the same work as #4079, though it says no issue it fixes.
    let (bare, _) = built_editing(&[], &config, as_branch(4082, Proposal::default()));
    let relations = Relations::new(&bare);
    assert_eq!(
        kinds(relations.between(0, 4079)),
        ["duplicates", "conflicts", "change-same-items"]
    );
    let named = relations::Branch {
        name: "topic".into(),
        head: "abc".into(),
        commits: 1,
        in_place_of: None,
    };
    let related = Related::new(&bare, &relations, &[proposed::NUMBER], Some(&named));
    let text = report::related_text(&related, &bare);
    assert!(
        text.starts_with(&format!(
            "topic as a pull request against upstream/main ({}), 1 commit: ",
            bare.short_commit()
        )),
        "{text}"
    );
    assert!(text.contains("\n  check: duplicates an open pull request: #4079"));
    let json = to_ascii_json(&related).unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["branch"]["name"], "topic");
    assert_eq!(value["changes"][0]["change"]["number"], 0);
    let first = &value["changes"][0]["related"][0];
    assert_eq!(first["number"], 4079);
    assert_eq!(first["relations"][0]["kind"], "duplicates");
}

/// Whether two of a plan's changes can't both be merged: they conflict, or
/// look like the same work.
fn exclusive(relations: &Relations, a: u64, b: u64) -> bool {
    relations
        .between(a, b)
        .iter()
        .any(|r| matches!(r, Relation::Conflicts { .. } | Relation::Duplicates { .. }))
}

fn why(plan: &Plan, number: u64) -> Option<Why> {
    plan.left_out
        .iter()
        .find(|l| l.number == number)
        .map(|l| l.why.clone())
}

#[test]
fn a_lanes_plan_merges_the_set_worth_most_and_says_why_of_the_rest() {
    let report = report();
    let relations = Relations::new(&report);
    let plan = together::plan(&report, &relations, &Scope::Lane(Lane::Standard, 12));
    assert_eq!(plan.scope, "standard lane");
    assert_eq!(plan.considered, report.lanes[&Lane::Standard][..12]);
    assert_eq!(plan.merge, [3082, 3724, 3526, 4113, 4082]);
    // #3724, #3823 and #4059 look like the same work: the one worth most
    // is merged.
    assert_eq!(why(&plan, 3823), Some(Why::SameWork { with: 3724 }));
    assert_eq!(why(&plan, 4059), Some(Why::SameWork { with: 3724 }));
    assert_eq!(why(&plan, 4079), Some(Why::SameWork { with: 4082 }));
    let score = |n: u64| report.change(n).unwrap().score;
    assert!(score(3724) > score(3823) && score(3724) > score(4059));
    assert_eq!(
        why(&plan, 3612),
        Some(Why::Conflicts {
            with: 3724,
            files: vec!["candle-nn/tests/ops.rs".into()]
        })
    );
    assert_eq!(why(&plan, 3613), Some(Why::ConflictsWithRev));
    // Each change considered is merged or left out, once, and the left out
    // are in the order considered.
    let mut all: Vec<u64> = plan.merge.clone();
    all.extend(plan.left_out.iter().map(|l| l.number));
    all.sort_unstable();
    let mut considered = plan.considered.clone();
    considered.sort_unstable();
    assert_eq!(all, considered);
    let out: Vec<u64> = plan.left_out.iter().map(|l| l.number).collect();
    let mut in_order = out.clone();
    in_order.sort_by_key(|n| plan.considered.iter().position(|c| c == n));
    assert_eq!(out, in_order);
    for (i, &a) in plan.merge.iter().enumerate() {
        for &b in &plan.merge[i + 1..] {
            assert!(!exclusive(&relations, a, b), "#{a} and #{b}");
        }
    }
    assert!(!plan.merged);
    // Its edges join changes considered.
    assert!(plan.edges.contains(&together::Edge {
        from: 3612,
        to: 3724,
        kind: "conflicts"
    }));
    for edge in &plan.edges {
        assert!(plan.considered.contains(&edge.from) && plan.considered.contains(&edge.to));
    }
    for kind in ["duplicates", "change-same-items"] {
        assert!(plan.edges.contains(&together::Edge {
            from: 3724,
            to: 3823,
            kind
        }));
    }
    // The first few only.
    let plan = together::plan(&report, &relations, &Scope::Lane(Lane::Standard, 3));
    assert_eq!(plan.considered, [3082, 3724, 3526]);
    // Each lane that holds changes is planned.
    let mut emptied = report_of(&[]);
    assert_eq!(together::lanes(&emptied, 5).len(), 3);
    emptied.lanes.insert(Lane::Careful, Vec::new());
    assert_eq!(
        together::lanes(&emptied, 5),
        [Scope::Lane(Lane::Fast, 5), Scope::Lane(Lane::Standard, 5)]
    );
    // The same work isn't merged twice, even where it merges cleanly.
    let (report, _) = built_editing(&[], &candle_config(), |_, git| {
        git.conflicts
            .pairs
            .retain(|c| ![3823, 4059].contains(&c.pair.0) && ![3823, 4059].contains(&c.pair.1));
    });
    let relations = Relations::new(&report);
    assert!(
        !relations
            .between(3724, 3823)
            .iter()
            .any(|r| matches!(r, Relation::Conflicts { .. }))
    );
    let plan = together::plan(&report, &relations, &Scope::Lane(Lane::Standard, 12));
    assert_eq!(why(&plan, 3823), Some(Why::SameWork { with: 3724 }));
    assert_eq!(why(&plan, 4059), Some(Why::SameWork { with: 3724 }));
}

#[test]
fn a_topics_plan_takes_its_first_in_review_order_with_drafts_last() {
    let report = report();
    let relations = Relations::new(&report);
    let topic = "model-abstraction/kv-cache";
    let plan = together::plan(&report, &relations, &Scope::Topic(topic.into(), 12));
    assert_eq!(plan.scope, format!("topic {topic}"));
    assert_eq!(plan.considered, [3236, 4113, 3684, 3665, 3768]);
    assert!(report.change(3768).unwrap().draft);
    assert_eq!(why(&plan, 3768), Some(Why::Draft));
    assert_eq!(plan.merge, [3236, 4113, 3665]);
    // Changes with a subtopic have the topic too, and a draft comes after
    // the ready ones of later lanes.
    let plan = together::plan(
        &report,
        &relations,
        &Scope::Topic("model-abstraction".into(), 40),
    );
    assert_eq!(report.change(3768).unwrap().lane, Lane::Standard);
    assert_eq!(report.change(4110).unwrap().lane, Lane::Careful);
    assert!(plan.considered.contains(&4110));
    assert_eq!(plan.considered.last(), Some(&3768));
    // Chosen ones are considered once each.
    let plan = together::plan(&report, &relations, &Scope::Chosen(vec![3082, 3724, 3082]));
    assert_eq!(plan.considered, [3082, 3724]);
    assert_eq!(plan.merge, [3082, 3724]);
}

#[test]
fn a_plan_says_which_open_changes_then_need_a_rebase() {
    let report = report();
    let relations = Relations::new(&report);
    let plan = together::plan(&report, &relations, &Scope::Topic("performance".into(), 12));
    assert!(plan.merge.contains(&3823) && plan.merge.contains(&3612));
    // #3724 isn't of the topic, and conflicts with two to merge.
    assert!(!plan.considered.contains(&3724));
    let numbers: Vec<(u64, Vec<u64>)> = plan
        .rebase
        .iter()
        .map(|r| (r.number, r.with.iter().map(|w| w.number).collect()))
        .collect();
    assert_eq!(numbers, [(3724, vec![3823, 3612])]);
    for rebase in &plan.rebase {
        for with in &rebase.with {
            let pair = (
                rebase.number.min(with.number),
                rebase.number.max(with.number),
            );
            let conflict = report
                .conflicts
                .pairs
                .iter()
                .find(|c| c.pair == pair)
                .unwrap();
            assert_eq!(with.files, conflict.files);
        }
    }
    // Of the lane, none.
    let plan = together::plan(&report, &relations, &Scope::Lane(Lane::Standard, 12));
    assert!(plan.rebase.is_empty());
}

#[test]
fn a_change_stacked_on_others_is_merged_after_them_or_left_out() {
    // The #3668 stack, as if it merged onto the revision.
    let (report, _) = built_editing(&[], &candle_config(), |_, git| {
        git.conflicts
            .with_rev
            .retain(|n| !(3664..=3668).contains(n));
    });
    let relations = Relations::new(&report);
    let chosen = vec![3668, 3667, 3666, 3665, 3664];
    let plan = together::plan(&report, &relations, &Scope::Chosen(chosen.clone()));
    assert_eq!(plan.considered, chosen);
    assert_eq!(plan.merge.len(), 5);
    assert_eq!(plan.merge.last(), Some(&3668));
    for base in [3664, 3665, 3666, 3667] {
        assert!(plan.edges.contains(&together::Edge {
            from: 3668,
            to: base,
            kind: "stacked-on"
        }));
    }
    // Without all its bases it can't be merged.
    let plan = together::plan(&report, &relations, &Scope::Chosen(vec![3668, 3666]));
    assert_eq!(plan.merge, [3666]);
    assert_eq!(why(&plan, 3668), Some(Why::StackedOn { base: 3664 }));
    // Nor with a base that doesn't merge onto the revision.
    let report = report_of(&[]);
    let relations = Relations::new(&report);
    let plan = together::plan(&report, &relations, &Scope::Chosen(chosen));
    assert_eq!(why(&plan, 3667), Some(Why::ConflictsWithRev));
    assert_eq!(why(&plan, 3668), Some(Why::ConflictsWithRev));
    let plan = together::plan(&report, &relations, &Scope::Chosen(vec![3666, 3667]));
    assert_eq!(plan.merge, [3666]);
}

/// Runs git in `dir` with the user's config hidden.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn a_plan_is_merged_with_git_one_change_at_a_time() {
    let report = report();
    let relations = Relations::new(&report);
    let mut plan = together::plan(&report, &relations, &Scope::Lane(Lane::Standard, 12));
    assert_eq!(plan.merge, [3082, 3724, 3526, 4113, 4082]);
    // A repository where #3724 and #3526 edit the same line, and #4113's
    // head isn't known.
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    let file = |edit: Option<(usize, &str)>| -> String {
        (1..=12)
            .map(|n| match edit {
                Some((at, text)) if at == n => format!("line {n} {text}\n"),
                _ => format!("line {n}\n"),
            })
            .collect()
    };
    let commit = |name: &str, edit: Option<(usize, &str)>| {
        if name != "main" {
            git(&source, &["checkout", "-q", "-B", name, "main"]);
        }
        std::fs::write(source.join("a.txt"), file(edit)).unwrap();
        git(&source, &["add", "-A"]);
        git(&source, &["commit", "-q", "--no-verify", "-m", name]);
        git(&source, &["rev-parse", "HEAD"])
    };
    let main = commit("main", None);
    let heads: HashMap<u64, String> = [
        (3082, commit("a", Some((1, "a")))),
        (3724, commit("b", Some((4, "b")))),
        (3526, commit("c", Some((4, "c")))),
        (4082, commit("d", Some((10, "d")))),
    ]
    .into();
    let work = WorkClone::open(&dir.path().join("work.git"), &source).unwrap();
    let merges = work.merges().unwrap();
    plan.merge_with(&report, &relations, &merges, &main, &heads)
        .unwrap();
    assert!(plan.merged);
    assert_eq!(plan.merge, [3082, 3724, 4082]);
    assert_eq!(
        why(&plan, 3526),
        Some(Why::Together {
            files: vec!["a.txt".into()]
        })
    );
    assert_eq!(why(&plan, 4113), Some(Why::Unread));
    // What was left out before is still, in the order considered.
    assert_eq!(why(&plan, 3823), Some(Why::SameWork { with: 3724 }));
    let out: Vec<u64> = plan.left_out.iter().map(|l| l.number).collect();
    let mut in_order = out.clone();
    in_order.sort_by_key(|n| plan.considered.iter().position(|c| c == n));
    assert_eq!(out, in_order);
    assert_eq!(out.len() + plan.merge.len(), plan.considered.len());
    // Left out by git, #3823 no longer keeps out #4059, the same work, and
    // what then needs a rebase is said again.
    let mut plan = together::plan(&report, &relations, &Scope::Topic("performance".into(), 12));
    assert_eq!(plan.merge, [3666, 3823, 3612, 3722, 3665]);
    assert_eq!(why(&plan, 4059), Some(Why::SameWork { with: 3823 }));
    assert_eq!(plan.rebase.len(), 1);
    let heads: HashMap<u64, String> = [
        (3666, commit("e", Some((1, "e")))),
        (3612, commit("f", Some((4, "f")))),
        (3722, commit("g", Some((7, "g")))),
        (3665, commit("h", Some((10, "h")))),
        (4059, commit("i", Some((12, "i")))),
    ]
    .into();
    let work = WorkClone::open(&dir.path().join("work.git"), &source).unwrap();
    let merges = work.merges().unwrap();
    plan.merge_with(&report, &relations, &merges, &main, &heads)
        .unwrap();
    assert_eq!(why(&plan, 3823), Some(Why::Unread));
    assert_eq!(plan.merge, [3666, 4059, 3612, 3722, 3665]);
    assert_eq!(why(&plan, 4059), None);
    // Every reason names a change merged.
    for left in &plan.left_out {
        match &left.why {
            Why::SameWork { with } | Why::Conflicts { with, .. } => {
                assert!(plan.merge.contains(with), "{left:?}")
            }
            Why::StackedOn { base } => assert!(!plan.merge.contains(base), "{left:?}"),
            _ => {}
        }
    }
    let rebase: Vec<(u64, Vec<u64>)> = plan
        .rebase
        .iter()
        .map(|r| (r.number, r.with.iter().map(|w| w.number).collect()))
        .collect();
    // #3526 conflicts with #4059 too.
    assert_eq!(rebase, [(3724, vec![4059, 3612]), (3526, vec![4059])]);
    // The page's plans: each lane's, and each topic's with two or more
    // changes, all merged.
    let plans = together::plans(&report, &merges, &main, &HashMap::new()).unwrap();
    let mut scopes = vec![
        "fast lane".to_string(),
        "standard lane".into(),
        "careful lane".into(),
    ];
    scopes.extend(
        report
            .topics
            .iter()
            .filter(|t| t.changes >= 2)
            .map(|t| format!("topic {}", t.name)),
    );
    assert!(scopes.len() > 3 && report.topics.iter().any(|t| t.changes == 1));
    assert_eq!(
        plans.iter().map(|p| p.scope.clone()).collect::<Vec<_>>(),
        scopes
    );
    // Put in the report; and if git fails, as on a head it can't read, a
    // warning instead.
    let mut with_plans = report_of(&[]);
    let warnings = with_plans.warnings.len();
    together::put_in(&mut with_plans, &work, &HashMap::new());
    assert_eq!(with_plans.together.len(), plans.len());
    assert_eq!(with_plans.warnings.len(), warnings);
    let unreadable: HashMap<u64, String> = [(3082, "0".repeat(40))].into();
    together::put_in(&mut with_plans, &work, &unreadable);
    assert_eq!(with_plans.together.len(), plans.len());
    assert_eq!(with_plans.warnings.len(), warnings + 1);
    assert!(
        with_plans.warnings[warnings]
            .starts_with("which pull requests to merge together wasn't found: ")
    );
    for plan in &plans {
        assert!(plan.merged && plan.merge.is_empty(), "{}", plan.scope);
        assert_eq!(plan.considered.len().min(12), plan.considered.len());
    }
}

#[test]
fn the_merge_together_tab_lists_each_plan() {
    let (mut report, _) = views();
    let html = report::html(&report, &views().1).unwrap();
    assert!(html.contains("<section id=\"together\" class=\"tab\">"));
    assert!(html.contains("No plans"));
    let relations = Relations::new(&report);
    report.together = vec![
        together::plan(&report, &relations, &Scope::Lane(Lane::Standard, 12)),
        together::plan(
            &report,
            &relations,
            &Scope::Topic("model-abstraction/kv-cache".into(), 12),
        ),
    ];
    let views = views_of(&report);
    assert_eq!(views.together, report.together);
    assert_eq!(
        views.prs[&3724].score,
        (report.change(3724).unwrap().score * 100.0).round() / 100.0
    );
    let html = report::html(&report, &views).unwrap();
    let start = html
        .find("<div class=\"plan entry\" data-plan=\"standard lane\">")
        .unwrap();
    let plan = &html[start..start + html[start..].find("</div>").unwrap()];
    assert!(plan.contains("<h3>Standard lane: merge 5 of its first 12</h3>"));
    assert!(plan.contains("; not merged with git"));
    // Merged in order, each linked.
    let merge = &plan[plan.find("<ol class=\"merge\">").unwrap()..plan.find("</ol>").unwrap()];
    let at: Vec<usize> = [3082, 3724, 3526, 4113, 4082]
        .iter()
        .map(|n| {
            merge
                .find(&format!("<a href=\"#pr-{n}\">#{n}</a>"))
                .unwrap()
        })
        .collect();
    assert!(at.windows(2).all(|w| w[0] < w[1]));
    assert!(plan.contains("; the same work as <a href=\"#pr-3724\">#3724</a></small>"));
    assert!(plan.contains(
        "; conflicts with <a href=\"#pr-3724\">#3724</a> in <code>candle-nn/tests/ops.rs</code>"
    ));
    assert!(html.contains("data-plan=\"topic model-abstraction/kv-cache\""));
    assert!(html.contains("<h3>Topic model-abstraction/kv-cache: merge 3 of its first 5</h3>"));
    assert!(html.contains("; a draft</small>"));
    assert!(!html.contains("No plans"));
}

#[test]
fn a_lane_s_set_built_shows_with_its_plan() {
    let (mut report, _) = views();
    let relations = Relations::new(&report);
    report.together = [Lane::Fast, Lane::Standard]
        .map(|lane| together::plan(&report, &relations, &Scope::Lane(lane, 12)))
        .to_vec();
    let plain = report::html(&report, &views_of(&report)).unwrap();
    assert!(!plain.contains("<h4>Built</h4>"));
    assert!(!plain.contains("built and tested too"));
    let step = |name: &str, passed: bool, seconds: u64, output: &str| fork::StepRun {
        name: name.into(),
        passed,
        seconds,
        output: output.into(),
    };
    let passes = fork::Run {
        steps: vec![step("check", true, 95, ""), step("test", true, 3725, "")],
    };
    let failed = step("test", false, 610, "error: <b>no</b>\n  \u{2192} here");
    let mut picked = fork::Picked {
        scope: "standard lane".into(),
        branch: "picks-standard".into(),
        revision: report.commit.clone(),
        tip: "abc".into(),
        merged: vec![3082, 3724],
        built: fork::Built {
            merged: vec![3082, 3724],
            tip: "abc".into(),
            run: passes,
            left_out: vec![
                fork::Broken {
                    number: 3526,
                    why: fork::Breaks::Fails {
                        step: failed.clone(),
                    },
                },
                fork::Broken {
                    number: 4113,
                    why: fork::Breaks::StackedOn { on: 3526 },
                },
                fork::Broken {
                    number: 4082,
                    why: fork::Breaks::Conflicts,
                },
            ],
            revision: None,
            stopped: false,
        },
    };
    // The plan's own block, which the page's script shows alone.
    let plan_of = |report: &Report| {
        let html = report::html(report, &views_of(report)).unwrap();
        let start = html
            .find("<div class=\"plan entry\" data-plan=\"standard lane\">")
            .unwrap();
        let end = start + html[start..].find("\n</div>\n").unwrap();
        (html[start..end].to_string(), html)
    };
    report.built = vec![picked.clone()];
    let (plan, html) = plan_of(&report);
    assert!(html.is_ascii());
    // Only the lanes built are said to be.
    assert!(html.contains(" The set of the standard lane is built and tested too, sandboxed"));
    assert!(plan.contains(
        "<h4>Built</h4>\n<p>As the branch <code>picks-standard</code>, merging 2 of them: \
         <a href=\"#pr-3082\">#3082</a>, <a href=\"#pr-3724\">#3724</a>.</p>"
    ));
    assert!(plan.contains("<h4>Left out once built</h4>"));
    assert!(plan.contains(
        "; fails test, twice, once merged after those before it, which pass it; after 10 min, \
         2 lines of what it printed</small><pre class=\"printed\">error: &lt;b&gt;no&lt;/b&gt;\n  \
         &#x2192; here</pre></li>"
    ));
    assert!(plan.contains("; stacked on <a href=\"#pr-3526\">#3526</a>, which fails</small>"));
    assert!(plan.contains("; its merge conflicts with those before it, without those above"));
    assert!(plan.contains("<p>It passes check in 95 s, test in 62 min.</p>"));
    // A revision that fails too, on a revision not the plan's.
    picked.built.left_out.clear();
    picked.built.run = fork::Run {
        steps: vec![step("check", true, 5, ""), failed.clone()],
    };
    picked.built.revision = Some(fork::Run {
        steps: vec![step("check", false, 7, "it fails")],
    });
    picked.revision = "0123456789abcdef".into();
    report.built = vec![picked.clone()];
    let (plan, _) = plan_of(&report);
    assert!(plan.contains(", on 0123456789ab rather than the plan's revision, merging 2"));
    assert!(!plan.contains("Left out once built"));
    assert!(plan.contains(&format!(
        "<p>The branch fails test, and {} (0123456789ab) itself fails check, a step before \
         it, twice, so which merge fails the branch's step isn't known, and none is left out \
         for it; after 7 s, 1 line of what it printed:</p>\n<pre class=\"printed\">it \
         fails</pre>",
        report.rev
    )));
    // Stopped at the time it was given: finding which merge fails, or
    // before the branch as it stands was run.
    picked.revision = report.commit.clone();
    picked.built.revision = None;
    picked.built.stopped = true;
    report.built = vec![picked.clone()];
    let (plan, _) = plan_of(&report);
    assert!(plan.contains(
        "<p>The branch fails test; after 10 min, 2 lines of what it printed:</p>\n\
         <pre class=\"printed\">error: &lt;b&gt;no&lt;/b&gt;\n  &#x2192; here</pre>\n\
         <p>The build was stopped at the time it was given, before the merge that fails it was \
         found.</p>"
    ));
    let text = report::built_text(&picked.built, &report);
    assert!(
        text.starts_with("The branch fails test; after 10 min, 2 lines"),
        "{text}"
    );
    assert!(
        text.ends_with("before the merge that fails it was found.\n"),
        "{text}"
    );
    picked.built.run = fork::Run::default();
    report.built = vec![picked.clone()];
    let (plan, _) = plan_of(&report);
    assert!(plan.contains(
        "merging 2 of them: <a href=\"#pr-3082\">#3082</a>, <a href=\"#pr-3724\">#3724</a>.</p>\n\
         <p>The build was stopped at the time it was given, before the branch as it stands passed \
         or failed its steps.</p>"
    ));
    assert!(!plan.contains("It passes"));
    assert_eq!(
        report::built_text(&picked.built, &report),
        "The build was stopped at the time it was given, before the branch as it stands passed or \
         failed its steps.\n"
    );
    // Of another plan's scope, it isn't shown with this one; of both, the
    // intro names both.
    let mut fast = picked.clone();
    fast.scope = "fast lane".into();
    report.built = vec![fast.clone()];
    let (plan, _) = plan_of(&report);
    assert!(!plan.contains("<h4>Built</h4>"));
    report.built = vec![picked.clone(), fast];
    let (_, html) = plan_of(&report);
    assert!(html.contains(" The sets of the fast lane and the standard lane are built and tested"));
    // One whose plan the report hasn't is warned of, and shown nowhere.
    let mut careful = picked;
    careful.scope = "careful lane".into();
    careful.branch = "picks-careful".into();
    together::put_built(&mut report, vec![careful]);
    assert!(report.warnings.iter().any(|w| w
        == "the set built as picks-careful is of the plan \"careful lane\", which the report \
            hasn't, so it isn't shown"));
    let html = report::html(&report, &views_of(&report)).unwrap();
    assert!(!html.contains("<h4>Built</h4>") && !html.contains("built and tested too"));
}

#[test]
fn together_says_a_plan_in_text_and_json() {
    let report = report();
    let relations = Relations::new(&report);
    let plan = together::plan(&report, &relations, &Scope::Topic("performance".into(), 12));
    let text = report::together_text(std::slice::from_ref(&plan), &report);
    assert!(text.is_ascii());
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[0].starts_with("Topic performance, its first 12: merge 5, in this order (score ")
    );
    let first = report.change(plan.merge[0]).unwrap();
    assert_eq!(
        lines[1],
        format!(
            "   1. #{} {} #{}, score {:.2}: {}",
            first.number,
            first.lane.name(),
            first.rank,
            first.score,
            first.title
        )
    );
    assert!(text.contains(&format!(
        "\n    #4059 standard #{}: the same work as #3823\n",
        report.change(4059).unwrap().rank
    )));
    assert!(
        text.contains(
            "  Then needing a rebase, 1:\n    #3724 standard #2: conflicts with #3823 in "
        )
    );
    assert!(text.ends_with("  Not merged with git: chosen from the conflicts of each pair.\n"));
    let json: serde_json::Value = serde_json::from_str(&to_ascii_json(&plan).unwrap()).unwrap();
    let left = json["left_out"].as_array().unwrap();
    let same = left.iter().find(|l| l["number"] == 4059).unwrap();
    assert_eq!(
        same["why"],
        serde_json::json!({"kind": "same-work", "with": 3823})
    );
    assert_eq!(json["rebase"][0]["with"][0]["number"], 3823);
}

#[test]
fn a_branch_s_merge_commit_names_its_pull_request_without_linking_it() {
    let mut report = report();
    let change = report
        .changes
        .iter_mut()
        .find(|c| c.number == 3823)
        .unwrap();
    change.title = "Fuse the backward pass \u{2014} faster (fixes #2168, a/b#3, GH-4, \
                    https://x.org/y and http://z, # 5, C#, GH-x)"
        .into();
    assert_eq!(
        report::merge_message(&report, 3823),
        "Merge pull request 3823: Fuse the backward pass - faster (fixes number 2168, \
         a/bnumber 3, GH 4, x.org/y and z, # 5, C#, GH-x)\n"
    );
    assert_eq!(report::merge_message(&report, 1), "Merge pull request 1\n");
}

#[test]
fn a_branch_merges_its_set_by_number_each_after_its_bases() {
    // #3 is stacked on #7, opened after it, as a stack of its own may be.
    let mut report = report();
    let mut stack = report.stacks[0].clone();
    stack.number = 3;
    stack.bases = vec![7];
    report.stacks.push(stack);
    let order = together::branch_order(&report, &[9, 3, 1, 7, 5]);
    assert_eq!(order, [1, 5, 7, 3, 9]);
}

#[test]
fn a_branch_built_says_what_it_passes_and_what_was_left_out() {
    let report = report();
    let step = |name: &str, passed: bool, seconds: u64, output: &str| fork::StepRun {
        name: name.into(),
        passed,
        seconds,
        output: output.into(),
    };
    let passes = fork::Run {
        steps: vec![
            step("check", true, 95, ""),
            step("test", true, 3725, ""),
            step("doc-test", true, 10790, ""),
        ],
    };
    let failed = step(
        "test",
        false,
        610,
        "error[E0308]: mismatched types\n  \u{2192} here",
    );
    let mut built = fork::Built {
        merged: vec![4194],
        tip: "abc".into(),
        run: passes,
        left_out: vec![
            fork::Broken {
                number: 3666,
                why: fork::Breaks::Fails {
                    step: failed.clone(),
                },
            },
            fork::Broken {
                number: 3668,
                why: fork::Breaks::StackedOn { on: 3666 },
            },
            fork::Broken {
                number: 3667,
                why: fork::Breaks::Conflicts,
            },
        ],
        revision: None,
        stopped: false,
    };
    let place = |n: u64| {
        let c = report.change(n).unwrap();
        format!("#{n} {} #{}", c.lane.name(), c.rank)
    };
    let text = report::built_text(&built, &report);
    assert!(text.is_ascii());
    assert_eq!(
        text,
        format!(
            "Left out once built, 3:\n  {}: fails test, twice, once merged after those before \
             it, which pass it; after 10 min, 2 lines of what it printed:\n      \
             | error[E0308]: mismatched types\n      |   -> here\n  {}: stacked on #3666, \
             which fails\n  {}: its merge conflicts with those before it, without those \
             above\nBuilt: it passes check in 95 s, test in 62 min, doc-test in 3 h 0 min.\n",
            place(3666),
            place(3668),
            place(3667)
        )
    );
    // A revision that fails too.
    built.left_out.clear();
    built.run = fork::Run {
        steps: vec![step("check", true, 5, ""), failed.clone()],
    };
    built.revision = Some(fork::Run {
        steps: vec![
            step("check", true, 5, ""),
            step("test", false, 30, "it fails"),
        ],
    });
    assert_eq!(
        report::built_text(&built, &report),
        format!(
            "The branch fails test, and so does {} ({}) itself, twice, so which merge fails \
             the branch's step isn't known, and none is left out for it; after 30 s, 1 line \
             of what it printed:\n      | it fails\n",
            report.rev,
            report.short_commit()
        )
    );
    // A revision that fails a step before it.
    built.revision = Some(fork::Run {
        steps: vec![step("check", false, 7, "it fails\nto check")],
    });
    assert_eq!(
        report::built_text(&built, &report),
        format!(
            "The branch fails test, and {} ({}) itself fails check, a step before it, twice, \
             so which merge fails the branch's step isn't known, and none is left out for it; \
             after 7 s, 2 lines of what it printed:\n      | it fails\n      \
             | to check\n",
            report.rev,
            report.short_commit()
        )
    );
}

/// The report of every open pull request, with each of `landing` landing
/// on its branch.
#[test]
fn the_page_names_the_target_s_own_kinds_of_end_point() {
    let (report, views) = built(&[]);
    let html = report::html(&report, &views).unwrap();
    for wording in [
        "edit many <a href=\"#term-reach\">end points</a> (backends, examples or models); the",
        "The code's end points (backends, examples and models) by directory",
        "End points are the units the code is counted in (backends, examples and models).",
    ] {
        assert!(html.contains(wording), "{wording}");
    }
    // Candle's names appear in its own data, but not in what the page says.
    for candle in ["change to Tensor::matmul", "such as a model", "by crate"] {
        assert!(!html.contains(candle), "{candle}");
    }
    // Named as a target's config names them.
    let mut lean = report;
    lean.endpoints = [("areas".to_string(), 40)].into();
    let html = report::html(&lean, &views).unwrap();
    assert!(html.contains("The code's end points (areas) by directory"));
    lean.endpoints.clear();
    let html = report::html(&lean, &views).unwrap();
    assert!(html.contains("The code's end points by directory"));
}

fn landing_on(landing: &[(u64, &str)]) -> (Report, Views) {
    built_landing(&[], &candle_config(), |_, _| {}, &[], landing)
}

#[test]
fn duplicates_on_another_branch_are_found_among_its_changes_alone() {
    // #3666 and #3667 each carry #3664's commits, as two backports of it
    // would: on main both are stacked on it, and share only its work.
    let carry = |_: &mut Vec<Item>, git: &mut GitFixture| {
        let base = (git.facts.iter())
            .find(|f| f.number == 3664)
            .unwrap()
            .commits
            .clone();
        for facts in (git.facts.iter_mut()).filter(|f| [3666, 3667].contains(&f.number)) {
            facts.commits.splice(0..0, base.iter().cloned());
        }
    };
    let built =
        |landing: &[(u64, &str)]| built_landing(&[], &candle_config(), carry, &[], landing).0;
    let pair = |report: &Report| {
        (report.duplicates.iter())
            .find(|d| d.pair == (3666, 3667))
            .map(|d| d.evidence.clone())
    };
    let on_main = built(&[]);
    assert_eq!(on_main.stack(3666).unwrap().bases, [3664]);
    assert_eq!(on_main.stack(3667).unwrap().bases, [3664]);
    assert_eq!(pair(&on_main), None);
    // On a release line without #3664, they carry the same commits.
    let on_release = built(&[(3666, "release"), (3667, "release")]);
    assert_eq!(pair(&on_release), Some(vec![Evidence::SharedCommits(4)]));
}

#[test]
fn changes_on_another_branch_are_compared_only_with_changes_there() {
    let (on_main, _) = landing_on(&[]);
    let touching = |report: &Report, n: u64| {
        let duplicates = (report.duplicates.iter()).filter(|d| [d.pair.0, d.pair.1].contains(&n));
        let overlaps = (report.overlaps.iter()).filter(|o| [o.pair.0, o.pair.1].contains(&n));
        (duplicates.count(), overlaps.count())
    };
    let (duplicates, overlaps) = touching(&on_main, 4082);
    assert!(duplicates > 0 && overlaps > 0);
    assert!(on_main.stack(3668).is_some());

    // #4082 lands on a release line, as #4079, its duplicate, doesn't;
    // #3668 does too, without the four it is stacked on.
    let (mut report, views) = landing_on(&[(4082, "release"), (3668, "release")]);
    assert_eq!(touching(&report, 4082), (0, 0));
    assert!(report.stack(3668).is_none());
    assert!(!report.change(3664).unwrap().base_of.contains(&3668));
    let change = report.change(4082).unwrap();
    assert_eq!(change.branch.as_deref(), Some("release"));
    assert_eq!(report.change(4079).unwrap().branch, None);
    let html = report::html(&report, &views).unwrap();
    assert!(html.contains(
        "lands on <code>release</code>, so it is compared with that branch, not \
         <code>upstream/main</code>"
    ));
    assert!(report::text(&report).contains("lands on release, so it is compared with it"));
    // A plan merges onto the revision, so leaves it out.
    let relations = Relations::new(&report);
    let plan = together::plan(&report, &relations, &Scope::Chosen(vec![4079, 4082]));
    assert_eq!(
        why(&plan, 4082),
        Some(Why::OtherBranch {
            branch: "release".into()
        })
    );
    assert!(!plan.left_out.iter().any(|l| l.number == 4079));
    // A branch's name is text on the page: git allows < and &.
    let mut odd = plan.clone();
    for left in &mut odd.left_out {
        if let Why::OtherBranch { branch } = &mut left.why {
            *branch = "x<b>&y".into();
        }
    }
    report.together = vec![odd];
    let html = report::html(&report, &views).unwrap();
    assert!(html.contains("lands on <code>x&lt;b&gt;&amp;y</code>, not the revision"));
    assert!(!html.contains("x<b>"));

    // On one branch, they are compared again.
    let all: Vec<(u64, &str)> = [4079, 4082, 3664, 3665, 3666, 3667, 3668]
        .into_iter()
        .map(|n| (n, "release"))
        .collect();
    let (together_on, _) = landing_on(&all);
    assert!(
        together_on
            .duplicates
            .iter()
            .any(|d| d.pair == (4079, 4082))
    );
    assert_eq!(together_on.stack(3668).unwrap().bases.len(), 4);
}

#[test]
fn changes_not_ready_wait_apart_and_descriptions_declare_stacks() {
    let text = format!(
        "{}\n[lanes.waiting]\ndrafts = true\nlabels = [\"awaiting-author\", \"WIP\"]\n\
         [stacks]\nphrases = [\"depends on\"]\n",
        candle_config()
    );
    let edit = |items: &mut Vec<Item>, _: &mut GitFixture| {
        for item in items.iter_mut() {
            match item.number {
                // Built on the draft, #3458 comes after it.
                3458 => {
                    item.labels.push("awaiting-author".into());
                    item.body = format!("{}\n- [ ] depends on: #3768", item.body);
                }
                // Built on #3724, #3823 is no longer the same work.
                3823 => item.body = format!("{}\n- [ ] Depends on #3724", item.body),
                // Sharing no commits with #3236, #3520 overlaps it.
                3520 => item.body = format!("{}\n- [ ] depends on #3236", item.body),
                // #4160 shares no commits with #3082, and is built on it;
                // #3216 is merged, its box ticked.
                4160 => {
                    item.body = format!(
                        "{}\n\n- [ ] depends on: #3082\n- [x] depends on: #3216",
                        item.body
                    )
                }
                _ => {}
            }
        }
    };
    let (report, views) = built_editing(&[], &text, edit);
    let change = |n: u64| report.change(n).unwrap();

    // #3768 is the fixture's one draft; ahead of #3458, it is ahead of
    // none ready.
    assert_eq!(report.lanes[&Lane::Waiting], [3768, 3458]);
    assert_eq!(change(3458).waiting, ["awaiting-author"]);
    assert_eq!(change(3768).waiting, ["draft"]);
    assert_eq!((change(3768).lane, change(3768).rank), (Lane::Waiting, 1));
    assert!(!change(3768).ahead_of_ready);
    assert_eq!(report.stack(3458).unwrap().bases, [3768]);
    assert!(report.stack(3823).unwrap().bases.contains(&3724));
    assert!(!report.duplicates_of(3823).any(|(n, _)| n == 3724));
    // Nor does it conflict with #3724, stacked on it; nor does #3520
    // overlap #3236.
    assert!(!report.conflicts.of(3823).any(|(n, _)| n == 3724));
    assert!(!change(3823).conflicts.contains(&3724));
    assert_eq!(report.stack(3520).unwrap().bases, [3236]);
    assert!(!report.overlaps_of(3520).any(|(n, _)| n == 3236));
    for lane in Lane::REVIEW {
        let numbers = report.lanes.get(&lane).map_or(&[][..], Vec::as_slice);
        assert!(!numbers.contains(&3458) && !numbers.contains(&3768));
    }
    assert!(
        report
            .changes
            .iter()
            .all(|c| c.waiting.is_empty() == (c.lane != Lane::Waiting))
    );
    assert_eq!(report.lanes_shown(), Lane::ALL);

    // #4160 is stacked on #3082 alone; holding none of its commits, its
    // size is its own diff, as before.
    let stack = report.stack(4160).unwrap();
    assert_eq!(stack.bases, [3082]);
    assert!(!change(4160).own_commits);
    assert_eq!(change(3082).base_of, [4160]);
    assert!(report.stack(3216).is_none() && change(3216).base_of.is_empty());
    assert!(report.series.contains(&vec![3082, 4160]));
    if change(3082).lane == change(4160).lane {
        assert!(change(3082).rank < change(4160).rank);
    }

    let text_report = report::text(&report);
    assert!(text_report.contains(
        "waiting: a draft, or one labeled awaiting-author or WIP isn't ready for review, and \
         goes to the waiting lane"
    ));
    assert!(text_report.contains("lane waiting, 1 of 2, score"));
    assert!(text_report.contains("; waiting: awaiting-author\n"));
    let lanes_line = text_report
        .lines()
        .find(|l| l.starts_with("lanes: "))
        .unwrap();
    assert!(lanes_line.ends_with(", waiting 2"), "{lanes_line}");

    let csv = report::csv(&report);
    let header = fields(csv.lines().next().unwrap());
    let at = |name: &str| header.iter().position(|c| c == name).unwrap();
    let line = csv
        .lines()
        .find(|l| fields(l)[at("number")] == "3458")
        .unwrap();
    assert_eq!(fields(line)[at("lane")], "waiting");
    assert_eq!(fields(line)[at("waiting")], "awaiting-author");

    let html = report::html(&report, &views).unwrap();
    assert!(html.contains("<section id=\"lane-waiting\" class=\"lane\">"));
    assert!(html.contains(
        " A draft, or one labeled awaiting-author or WIP isn&#39;t ready for review, and goes to \
         the waiting lane whatever its risk."
    ));
    assert!(html.contains("Of the open pull requests, 2 wait, and the lanes below hold the rest."));
    assert!(html.contains("Three queues, each reviewed from the top, and a waiting lane apart."));
    assert!(html.contains("open. Each one ready for review is in one of three"));
    assert!(row(&html, 3458).contains("<span class=\"tag\">awaiting-author</span>"));
    assert!(row(&html, 3458).contains("waiting (awaiting-author), so in the waiting lane"));
    assert!(row(&html, 3768).contains("waiting (draft), so in the waiting lane; a draft"));
    assert!(html.contains("on a line that starts with &quot;depends on&quot;, its box unticked"));
    // No "review next" list for the waiting lane.
    let todo = part(&html, "<h4>Review next</h4>");
    assert!(!todo.contains("Waiting lane"));
    assert_eq!(views.lanes[&Lane::Waiting], 2);
    assert_eq!(views.prs[&3458].waiting, ["awaiting-author"]);

    let counts = history::counts(&report).unwrap();
    assert!(counts.contains(&("waiting".to_string(), "2".to_string())));
    assert!(
        together::lanes(&report, 5)
            .iter()
            .all(|scope| !matches!(scope, Scope::Lane(Lane::Waiting, _)))
    );
    // A topic's plan considers none that waits, as the page says; one
    // chosen that waits is left out, with why, as a draft is.
    let relations = Relations::new(&report);
    let topic = Scope::Topic("model-abstraction/kv-cache".into(), 12);
    let plan = together::plan(&report, &relations, &topic);
    assert_eq!(plan.considered, [3236, 4113, 3684, 3665]);
    let plan = together::plan(&report, &relations, &Scope::Chosen(vec![3236, 3458]));
    assert_eq!(
        why(&plan, 3458),
        Some(Why::Waiting {
            reasons: vec!["awaiting-author".into()]
        })
    );
    assert!(html.contains("comes after them. Those in the waiting lane aren't considered."));
    let json = report.json().unwrap();
    assert!(json.contains("\"waiting\": [\n        \"awaiting-author\"\n      ]"));

    // Without `[lanes.waiting]`, no lane waits, and none is shown.
    let (plain, plain_views) = built_editing(&[], &candle_config(), edit);
    assert!(plain.changes.iter().all(|c| c.waiting.is_empty()));
    assert_eq!(plain.lanes_shown(), Lane::REVIEW);
    assert!(!plain.lanes.contains_key(&Lane::Waiting));
    assert!(!plain_views.lanes.contains_key(&Lane::Waiting));
    let html = report::html(&plain, &plain_views).unwrap();
    assert!(!html.contains("lane-waiting") && !html.contains("waiting lane"));
    let relations = Relations::new(&plain);
    let topic = Scope::Topic("model-abstraction/kv-cache".into(), 12);
    let plan = together::plan(&plain, &relations, &topic);
    assert_eq!(plan.considered, [3236, 4113, 3684, 3665, 3768]);
    assert!(!html.contains("&quot;depends on&quot;"));
    assert!(!report::text(&plain).contains("waiting"));
    assert!(!plain.json().unwrap().contains("\"waiting\""));
    assert!(
        !history::counts(&plain)
            .unwrap()
            .iter()
            .any(|(c, _)| c == "waiting")
    );
    assert!(plain.duplicates_of(3823).any(|(n, _)| n == 3724));
    assert!(plain.conflicts.of(3823).any(|(n, _)| n == 3724));
    assert!(plain.change(3823).unwrap().conflicts.contains(&3724));
    assert!(plain.overlaps_of(3520).any(|(n, _)| n == 3236));
    // Nor is #4160 stacked, with no phrase to declare it by.
    assert!(plain.stack(4160).is_none());
    assert_eq!(plain.change(4160).unwrap().size, change(4160).size);

    // A target that says what makes a change wait shows the lane, though
    // none waits.
    let none_wait = format!("{}\n[lanes.waiting]\nlabels = [\"WIP\"]\n", candle_config());
    let (quiet, quiet_views) = built_editing(&[], &none_wait, |_, _| {});
    assert_eq!(quiet.lanes_shown(), Lane::ALL);
    assert!(!quiet.lanes.contains_key(&Lane::Waiting));
    assert_eq!(quiet_views.lanes[&Lane::Waiting], 0);
    let html = report::html(&quiet, &quiet_views).unwrap();
    assert!(html.contains("<section id=\"lane-waiting\" class=\"lane\">"));
}
