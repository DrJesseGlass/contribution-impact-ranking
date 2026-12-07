//! M1 step 11 against the recorded Candle fixtures: each principle check
//! fires on the fixtures that break it and on none that don't, and every
//! format of the report shows it with its evidence.

use std::collections::BTreeMap;
use std::path::Path;

use contribution_impact_ranking::checks::{Check, ClosedIssue, Edited, NAMES};
use contribution_impact_ranking::classify::Classifier;
use contribution_impact_ranking::config::Config;
use contribution_impact_ranking::fixes::How;
use contribution_impact_ranking::fixtures::{Fixture, GitFixture};
use contribution_impact_ranking::local::Gathered;
use contribution_impact_ranking::model::Item;
use contribution_impact_ranking::repo::Tree;
use contribution_impact_ranking::report::{self, Inputs, Report};
use contribution_impact_ranking::scores::Scorer;
use contribution_impact_ranking::topics::Topics;
use contribution_impact_ranking::views::Views;

/// The report of every open pull request in the fixtures, and its views.
fn built() -> (Report, Views) {
    built_with(|_| {})
}

/// As [`built`], with the fixture's items changed by `change` first.
fn built_with(change: impl FnOnce(&mut [Item])) -> (Report, Views) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = Config::load(&root.join("targets/huggingface-candle.toml")).unwrap();
    let listing =
        std::fs::read_to_string(root.join("tests/fixtures/huggingface-candle-tree.txt")).unwrap();
    let tree = Tree::from_files(listing.lines().filter(|line| !line.starts_with('#')));
    let classifier = Classifier::new(&config, tree).unwrap();
    let scorer = Scorer::new(&config).unwrap();
    let topics = Topics::new(&config, &classifier).unwrap();
    let mut items = Fixture::load(&root.join("tests/fixtures/huggingface-candle.json")).unwrap();
    change(&mut items.items);
    let git = GitFixture::load(&root.join("tests/fixtures/huggingface-candle-git.json")).unwrap();
    let gathered = Gathered {
        facts: git.facts,
        unfetched: Vec::new(),
        fetch_error: None,
        moved: Vec::new(),
        unrelated: Vec::new(),
        conflicts: git.conflicts,
        conflicts_error: None,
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
        rank: &config.rank,
        items: &items.items,
        numbers: &[],
        gathered: &gathered,
        repeats: &git.repeats,
        graph: &git.graph,
    });
    let views = Views::build(&report, &items.items, &classifier);
    (report, views)
}

fn report() -> Report {
    built().0
}

/// The checks `number` breaks.
fn checks(report: &Report, number: u64) -> &[Check] {
    &report.change(number).unwrap().checks
}

/// The check named `name` that `number` breaks.
fn check<'a>(report: &'a Report, number: u64, name: &str) -> Option<&'a Check> {
    checks(report, number).iter().find(|c| c.name() == name)
}

#[test]
fn each_check_fires_on_the_fixtures_that_break_it_and_no_others() {
    let report = report();
    let mut breaking: BTreeMap<&str, Vec<u64>> = NAMES.iter().map(|n| (*n, Vec::new())).collect();
    let mut changes: Vec<_> = report.changes.iter().collect();
    changes.sort_by_key(|c| c.number);
    for change in changes {
        for check in &change.checks {
            breaking.get_mut(check.name()).unwrap().push(change.number);
        }
    }
    // Each list was read pull request by pull request.
    let expected: BTreeMap<&str, Vec<u64>> = [
        // All three say they close #3582, closed on 2026-07-30.
        ("fixes-closed", vec![3610, 3624, 3646]),
        // The later of each duplicate pair: #3576 updates the vendored
        // kernels #3521 updates; #3624 and #3646 fix what #3610 fixes;
        // #3682, #3684 and #3741 make the change to the CPU kernels'
        // module that #3379 makes; #3723 adds helpers #3667 and #3668 add;
        // #3801 is ROCm after #3424; the fused backward passes after
        // #3526; #4082 adds the backward pass #4079 adds; and #4160 is
        // the FP8 storage change #4110 holds too.
        (
            "duplicates",
            vec![
                3576, 3624, 3646, 3682, 3684, 3723, 3741, 3801, 3823, 4059, 4082, 4160,
            ],
        ),
        // Additions that edit other end points: #3325 moves four Gemma
        // models into a new module, #3379 and #4110 edit other backends,
        // models and examples, #3450 two other models, #3458 Gemma 4, and
        // #3974 the quantized Qwen3 model.
        ("edits-others", vec![3325, 3379, 3450, 3458, 3974, 4110]),
        // Additions that copy code at the revision: wgpu copies Metal's
        // quantize_onto, ROCm in #3424 and #3801 copies CUDA's storage
        // methods and Map traits, Granite and #4110's model copy rotary
        // embeddings and decoder layers, and Qwen3-Embedding copies the
        // quantized Qwen3 model it builds on.
        ("copies-code", vec![3379, 3424, 3450, 3458, 3801, 4110]),
        // Over 400 effective lines.
        (
            "too-large",
            vec![
                2745, 3216, 3325, 3379, 3424, 3450, 3458, 3466, 3665, 3667, 3723, 3768, 3797, 3801,
                3974, 4059, 4110,
            ],
        ),
    ]
    .into();
    assert_eq!(breaking, expected);
}

#[test]
fn qwen3_embedding_adds_a_model_and_edits_gemma_4() {
    let report = report();
    let Some(Check::EditsOthers { adds, edits }) = check(&report, 3458, "edits-others") else {
        panic!("#3458 has no stray edits");
    };
    assert_eq!(
        adds,
        &[
            "candle-examples/examples/qwen3-embedding",
            "candle-transformers/src/models/quantized_qwen3_embed.rs"
        ]
    );
    let gemma4 = |dir: &str, files: &[&str]| Edited {
        kind: if dir.starts_with("candle-examples") {
            "examples"
        } else {
            "models"
        }
        .into(),
        endpoint: dir.into(),
        files: files.iter().map(|f| format!("{dir}/{f}")).collect(),
    };
    assert_eq!(
        edits,
        &[
            gemma4("candle-examples/examples/gemma4", &["main.rs"]),
            gemma4(
                "candle-transformers/src/models/gemma4",
                &["audio.rs", "config.rs", "mod.rs", "text.rs", "vision.rs"]
            ),
        ]
    );
    // A model added alone breaks no such check.
    assert!(check(&report, 2745, "edits-others").is_none());
}

#[test]
fn three_open_fixes_of_a_closed_issue_and_only_the_first_is_no_duplicate() {
    let report = report();
    let closed = ClosedIssue {
        number: 3582,
        title: "Qwen3: causal_mask shaped (b, 1, tgt, tgt) from a b-independent buffer \u{2192} \
                wrong output for batch size > 1"
            .into(),
        url: "https://github.com/huggingface/candle/issues/3582".into(),
        closed_at: Some("2026-07-30T06:00:10Z".parse().unwrap()),
        reason: Some("completed".into()),
        how: How::Closes,
    };
    let fixes_closed = Check::FixesClosed {
        issues: vec![closed],
    };
    assert_eq!(checks(&report, 3610), std::slice::from_ref(&fixes_closed));
    assert_eq!(
        checks(&report, 3624),
        [
            fixes_closed.clone(),
            Check::Duplicates {
                earlier: vec![3610]
            }
        ]
    );
    assert_eq!(
        checks(&report, 3646),
        [
            fixes_closed,
            Check::Duplicates {
                earlier: vec![3610, 3624]
            }
        ]
    );
    // An open issue, and one the snapshot lacks, are not closed: #4079
    // closes #4064, which the fixtures don't hold.
    assert!(check(&report, 3576, "fixes-closed").is_none());
    assert!(check(&report, 4079, "fixes-closed").is_none());
}

#[test]
fn a_title_that_only_names_a_closed_issue_claims_nothing() {
    let titled = |title: &'static str| {
        let (report, _) = built_with(|items| {
            let item = items.iter_mut().find(|i| i.number == 3666).unwrap();
            item.title = title.into();
        });
        check(&report, 3666, "fixes-closed").is_some()
    };
    assert!(!titled("Follow-up to #3582: fused CPU neox RoPE"));
    assert!(titled("Fix #3582 in the fused CPU neox RoPE"));
}

#[test]
fn the_first_of_a_cluster_duplicates_nothing() {
    let report = report();
    let earlier = |number| match check(&report, number, "duplicates") {
        Some(Check::Duplicates { earlier }) => earlier.clone(),
        _ => Vec::new(),
    };
    assert_eq!(earlier(3526), [] as [u64; 0]);
    assert_eq!(earlier(3613), [] as [u64; 0]);
    assert_eq!(earlier(4059), [3526, 3613, 3724, 3823]);
    assert_eq!(earlier(4079), [] as [u64; 0]);
    assert_eq!(earlier(4082), [4079]);
}

#[test]
fn a_stack_head_is_sized_by_its_own_commits() {
    let report = report();
    // #3668's diff is 2,538 effective lines, its own commits 338.
    assert!(check(&report, 3668, "too-large").is_none());
    let Some(Check::TooLarge {
        effective,
        one_review,
        ..
    }) = check(&report, 3667, "too-large")
    else {
        panic!("#3667 is not too large");
    };
    assert_eq!((*effective, *one_review), (1491.25, 400.0));
}

/// A change's row in the HTML.
fn row(html: &str, number: u64) -> &str {
    let start = html.find(&format!("<tr id=\"pr-{number}\" ")).unwrap();
    let end = start + html[start..].find("</tr>").unwrap();
    &html[start..end]
}

#[test]
fn every_format_shows_the_checks_with_their_evidence() {
    let (report, views) = built();
    let html = report::html(&report, &views).unwrap();
    // A tab of the checks, each with the pull requests that break it.
    let tab = &html[html.find("<section id=\"checks\"").unwrap()..];
    let tab = &tab[..tab.find("<section id=\"graph\"").unwrap()];
    let mut at = 0;
    for (name, title, count) in [
        ("fixes-closed", "Fixes a closed issue", 3),
        ("duplicates", "Duplicates an open pull request", 12),
        ("edits-others", "Adds an end point and edits others", 6),
        ("too-large", "Too large for one review", 17),
    ] {
        let heading = format!(
            "<section id=\"check-{name}\" class=\"part\">\n<h3>{title}: \
             <span class=\"shown\">{count}</span></h3>"
        );
        let found = tab.find(&heading).unwrap_or_else(|| panic!("{heading}"));
        assert!(found > at, "{name} out of order");
        at = found;
    }
    let entry = |number: u64| {
        let start = tab
            .find(&format!("<a href=\"#pr-{number}\">#{number}</a> "))
            .unwrap();
        let start = tab[..start].rfind("<li").unwrap();
        &tab[start..start + tab[start..].find("</li>").unwrap()]
    };
    assert!(
        entry(3458).contains(" data-topics=\"add-model"),
        "{}",
        entry(3458)
    );
    assert!(entry(3610).contains(
        "<a href=\"https://github.com/huggingface/candle/issues/3582\">#3582</a> Qwen3: \
         causal_mask shaped (b, 1, tgt, tgt) from a b-independent buffer &#x2192; wrong output \
         for batch size &gt; 1, closed 2026-07-30 as completed, after this was opened"
    ));
    // The size check's text says the limit the target sets.
    let mut limited = built().0;
    limited.one_review = 250.0;
    let page = report::html(&limited, &views).unwrap();
    assert!(page.contains("than one review covers, 250 here: "));
    // The nav counts every check broken.
    assert!(html.contains("<a href=\"#checks\">Checks <span class=\"count\">44</span></a>"));
    // Each row lists its checks.
    assert!(row(&html, 3458).contains(
        "<li><a href=\"#check-edits-others\">adds an end point and edits others</a>: adds \
         candle-examples/examples/qwen3-embedding, \
         candle-transformers/src/models/quantized_qwen3_embed.rs; edits \
         candle-examples/examples/gemma4 (1 file), candle-transformers/src/models/gemma4 (5 \
         files)</li>"
    ));
    assert!(row(&html, 3646).contains(
        "<li><a href=\"#check-duplicates\">duplicates an open pull request</a>: \
         <a href=\"#pr-3610\">#3610</a> (both close #3582; alike titles (1.00), both changing \
         Model::causal_mask); <a href=\"#pr-3624\">#3624</a>"
    ));
    assert!(row(&html, 3610).contains("<a href=\"#check-fixes-closed\">"));
    assert!(!row(&html, 3610).contains("<a href=\"#check-duplicates\">"));
    assert!(!row(&html, 3666).contains("class=\"checks\""));
    // The overview counts them.
    assert!(html.contains(
        "<li><a href=\"#checks\">44 principle checks broken</a> by 27 pull requests: \
         <a href=\"#check-fixes-closed\">fixes a closed issue</a> 3, "
    ));

    let text = report::text(&report);
    assert!(text.contains(
        "       check: fixes a closed issue: #3582, closed 2026-07-30 as completed, after this \
         was opened\n"
    ));
    assert!(text.contains(
        "       check: too large for one review: 1491 effective lines, about 3.7 h; one review \
         covers 400\n"
    ));
    assert!(text.contains(
        "checks: fixes a closed issue 3, duplicates an open pull request 12, adds an end point \
         and edits others 6, copies existing code 6, too large for one review 17; 27 pull requests \
         break one or more\n"
    ));

    let csv = report::csv(&report);
    let header: Vec<&str> = csv.lines().next().unwrap().split(',').collect();
    let column = |name: &str| header.iter().position(|h| *h == name).unwrap();
    let line = csv.lines().find(|l| l.contains(",3646,")).unwrap();
    assert!(
        line.contains(",\"fixes-closed, duplicates\",\"fixes a closed issue: #3582, closed"),
        "{line}"
    );
    assert_eq!(column("check_evidence"), column("checks") + 1);
    // Checks are kept apart by a separator their evidence doesn't use.
    assert!(
        line.contains(" was opened | duplicates an open pull request: #3610 ("),
        "{line}"
    );

    // An issue closed before the pull request was opened says so.
    let mut later = report;
    let change = later.changes.iter_mut().find(|c| c.number == 3610).unwrap();
    change.created_at = "2026-08-01T00:00:00Z".parse().unwrap();
    assert!(report::text(&later).contains(
        "       check: fixes a closed issue: #3582, closed 2026-07-30 as completed, before this \
         was opened\n"
    ));
    let report = later;

    let json = report.json().unwrap();
    assert!(json.contains("\"checks\": [\n        {\n          \"check\": \"fixes-closed\","));
}
