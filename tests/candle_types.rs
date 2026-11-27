//! M1 step 3 against the recorded Candle fixture: the types the rules in
//! targets/huggingface-candle.toml assign, and L0 reach. The labeled set is
//! the one in docs/research/candle-snapshot-2026-11-25.md, with its guesses
//! corrected; change the doc and this test together.
//!
//! The base tree is Candle's main at the revision named on the first line of
//! tests/fixtures/huggingface-candle-tree.txt. To re-record it:
//!
//!   REV=$(git -C ../candle rev-parse upstream/main)
//!   { echo "# huggingface/candle $REV: git ls-tree -r --name-only --full-tree"
//!     git -C ../candle ls-tree -r --name-only --full-tree "$REV"
//!   } > tests/fixtures/huggingface-candle-tree.txt

use std::path::Path;

use contribution_impact_ranking::classify::{Classification, Classifier, Touch};
use contribution_impact_ranking::config::Config;
use contribution_impact_ranking::fixtures::Fixture;
use contribution_impact_ranking::repo::Tree;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

struct Candle {
    classifier: Classifier,
    fixture: Fixture,
}

impl Candle {
    fn load() -> Self {
        let config = Config::load(&root().join("targets/huggingface-candle.toml")).unwrap();
        let listing =
            std::fs::read_to_string(root().join("tests/fixtures/huggingface-candle-tree.txt"))
                .unwrap();
        let tree = Tree::from_files(listing.lines().filter(|line| !line.starts_with('#')));
        Self {
            classifier: Classifier::new(&config, tree).unwrap(),
            fixture: Fixture::load(&root().join("tests/fixtures/huggingface-candle.json")).unwrap(),
        }
    }

    fn classify(&self, number: u64) -> Classification {
        let item = self
            .fixture
            .item(number)
            .unwrap_or_else(|| panic!("#{number} missing"));
        self.classifier.classify(item)
    }

    /// The types `number` would get under another title.
    fn types_titled(&self, number: u64, title: &str) -> Vec<String> {
        let mut item = self.fixture.item(number).unwrap().clone();
        item.title = title.to_string();
        let c = self.classifier.classify(&item);
        c.types.into_iter().map(|t| t.name).collect()
    }

    fn types(&self, number: u64) -> Vec<String> {
        self.classify(number)
            .types
            .into_iter()
            .map(|t| t.name)
            .collect()
    }

    fn also_changes(&self, number: u64, name: &str) -> Vec<String> {
        let c = self.classify(number);
        let t = c.types.iter().find(|t| t.name == name);
        t.unwrap_or_else(|| panic!("#{number} is not {name}"))
            .also_changes
            .clone()
    }
}

/// The labeled set, corrected. Types are listed by name. What moved from
/// the guesses, and why, is in the snapshot doc.
const LABELED: [(u64, &[&str]); 18] = [
    (4137, &["infra"]),
    (4060, &["autograd-training", "op-kernel"]),
    (4059, &["autograd-training", "op-kernel"]),
    (3741, &["op-kernel"]),
    (3723, &["cpu-perf", "op-kernel"]),
    (3722, &["cpu-perf", "op-kernel"]),
    (3684, &["cpu-perf", "op-kernel"]),
    (3682, &["cpu-perf", "op-kernel"]),
    (3668, &["cpu-perf", "op-kernel"]),
    (3667, &["cpu-perf", "op-kernel"]),
    (3666, &["model-change"]),
    (3665, &["cpu-perf", "op-kernel"]),
    (3664, &["cpu-perf", "op-kernel"]),
    (3482, &["autograd-training"]),
    (3466, &["datasets"]),
    (3458, &["model-add"]),
    (3450, &["model-add"]),
    (3325, &["model-add"]),
];

#[test]
fn the_config_fits_the_base_tree() {
    let candle = Candle::load();
    let counts = candle.classifier.counts();
    assert_eq!(
        (counts["models"], counts["examples"], counts["backends"]),
        (123, 111, 3)
    );
}

#[test]
fn types_match_the_labeled_set() {
    let candle = Candle::load();
    let wrong: Vec<String> = LABELED
        .iter()
        .filter_map(|&(number, expected)| {
            let got = candle.types(number);
            (got != expected).then(|| format!("#{number}: {got:?}, expected {expected:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn qwen3_embedding_is_a_model_add_that_edits_gemma4() {
    let candle = Candle::load();
    let reach = candle.classify(3458).reach;
    let models = &reach.endpoints["models"];
    assert_eq!(
        models["candle-transformers/src/models/quantized_qwen3_embed.rs"],
        Touch::Adds
    );
    assert_eq!(
        models["candle-transformers/src/models/gemma4"],
        Touch::Edits
    );
    assert_eq!(
        reach.endpoints["examples"]["candle-examples/examples/gemma4"],
        Touch::Edits
    );
    // Everything it changes beside the addition and its registration.
    let also = candle.also_changes(3458, "model-add");
    assert_eq!(also.len(), 6, "{also:?}");
    assert!(
        also.iter().all(|path| path.contains("/gemma4/")),
        "{also:?}"
    );
}

#[test]
fn other_model_adds_report_what_else_they_change() {
    let candle = Candle::load();
    // Granite edits two existing models and a datasets helper.
    assert_eq!(
        candle.also_changes(3450, "model-add"),
        [
            "candle-datasets/src/hub.rs",
            "candle-transformers/src/models/granitemoehybrid.rs",
            "candle-transformers/src/models/siglip.rs",
        ]
    );
    // TranslateGemma moves four existing Gemma files into a new module.
    let moved = candle.also_changes(3325, "model-add");
    assert_eq!(moved.len(), 4, "{moved:?}");
    assert!(
        moved
            .iter()
            .all(|path| path.starts_with("candle-transformers/src/models/gemma/")),
        "{moved:?}"
    );
}

#[test]
fn new_backends_are_backends() {
    let candle = Candle::load();
    for number in [3379, 3424, 3801, 3974, 4110] {
        assert!(
            candle.types(number).contains(&"backend".to_string()),
            "#{number}"
        );
    }
    // Pinned memory adds a file to the existing CUDA backend.
    let pinned = candle.classify(3216);
    assert!(!pinned.has("backend"));
    assert_eq!(
        pinned.reach.endpoints["backends"]["candle-core/src/cuda_backend"],
        Touch::Edits
    );
    // The Vulkan PR also adds a model.
    let vulkan = candle.classify(4110).reach;
    let added: Vec<&str> = vulkan.touching("models", Touch::Adds).collect();
    assert_eq!(
        added,
        ["candle-transformers/src/models/quantized_muse_glimmer.rs"]
    );
}

#[test]
fn backward_passes_are_autograd_wherever_they_live() {
    let candle = Candle::load();
    // The fused-backward cluster and the conv_transpose1d pair; most of them
    // change only candle-nn/src/ops.rs or the backends, plus tests.
    for number in [3526, 3613, 3724, 3823, 4059, 4079, 4082] {
        assert!(
            candle.classify(number).has("autograd-training"),
            "#{number}"
        );
    }
    // Title rules apply to issues too.
    assert_eq!(candle.types(2168), ["autograd-training"]);
    assert!(candle.types(346).is_empty());
}

#[test]
fn title_rules_need_a_claim_not_just_a_word() {
    let candle = Candle::load();
    // #3723 changes quantized kernels.
    let kernel = |title| candle.types_titled(3723, title);
    assert_eq!(
        kernel("Fix quantized matmul producing NaN for 100% sparse weights"),
        ["op-kernel"]
    );
    assert_eq!(
        kernel("Cut resident memory 1.7GB -> 0.6GB"),
        ["cpu-perf", "op-kernel"]
    );
    // #3466 changes only candle-datasets.
    assert_eq!(
        candle.types_titled(3466, "Keep backward compatibility in the loader"),
        ["datasets"]
    );
    assert_eq!(
        candle.types_titled(3466, "Add backward-compatible defaults"),
        ["datasets"]
    );
}

#[test]
fn excluded_helpers_stay_excluded_as_directories() {
    let candle = Candle::load();
    for path in [
        "candle-transformers/src/models/with_tracing.rs",
        "candle-transformers/src/models/with_tracing/mod.rs",
        "candle-transformers/src/models/mod.rs",
    ] {
        assert_eq!(candle.classifier.endpoint_of(path), None, "{path}");
    }
}
