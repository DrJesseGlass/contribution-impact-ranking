//! M1 step 4 against the recorded Candle fixtures: stacks, machines and
//! rename sources, from facts the local clone gave for the fixture's pull
//! requests. To re-record them, at the revision the tree fixture names:
//!
//!   cargo run -- record-facts --target targets/huggingface-candle.toml \
//!     --repo ../candle --rev upstream/main \
//!     --fixture tests/fixtures/huggingface-candle.json \
//!     --out tests/fixtures/huggingface-candle-git.json

use std::path::Path;

use contribution_impact_ranking::classify::{Classifier, Touch};
use contribution_impact_ranking::config::Config;
use contribution_impact_ranking::fixtures::{Fixture, GitFixture};
use contribution_impact_ranking::repo::Tree;
use contribution_impact_ranking::workgraph::{self, Stack};

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

struct Candle {
    classifier: Classifier,
    items: Fixture,
    git: GitFixture,
    /// The revision the tree fixture was listed at.
    tree_rev: String,
}

impl Candle {
    fn load() -> Self {
        let config = Config::load(&root().join("targets/huggingface-candle.toml")).unwrap();
        let listing =
            std::fs::read_to_string(root().join("tests/fixtures/huggingface-candle-tree.txt"))
                .unwrap();
        // `# owner/name <rev>: git ls-tree ...`
        let header = listing.lines().next().unwrap();
        let tree_rev = header.split(' ').nth(2).unwrap().trim_end_matches(':');
        let tree = Tree::from_files(listing.lines().filter(|line| !line.starts_with('#')));
        Self {
            classifier: Classifier::new(&config, tree).unwrap(),
            items: Fixture::load(&root().join("tests/fixtures/huggingface-candle.json")).unwrap(),
            git: GitFixture::load(&root().join("tests/fixtures/huggingface-candle-git.json"))
                .unwrap(),
            tree_rev: tree_rev.to_string(),
        }
    }

    fn machines(&self, number: u64) -> Vec<String> {
        self.classifier.machines(self.git.facts(number).unwrap())
    }
}

#[test]
fn the_git_fixture_matches_the_item_and_tree_fixtures() {
    let candle = Candle::load();
    assert_eq!(candle.git.repository, candle.items.repository);
    assert_eq!(candle.git.rev, candle.tree_rev);
    let changes: Vec<_> = candle
        .items
        .items
        .iter()
        .filter_map(|item| Some((item.number, item.change.as_ref()?)))
        .collect();
    assert_eq!(candle.git.facts.len(), changes.len());
    for (number, change) in changes {
        let facts = candle.git.facts(number).unwrap();
        assert_eq!(facts.head, change.head_sha, "#{number}");
    }
}

#[test]
fn the_cpu_series_and_the_wasm_pair_are_the_only_stacks() {
    let candle = Candle::load();
    let stacks = workgraph::stacks(&candle.git.facts);
    // Each stack's own lines by path add up to its own commits'.
    for stack in &stacks {
        let lines: u64 = stack.files.values().sum();
        assert_eq!(
            lines,
            stack.additions + stack.deletions,
            "#{}",
            stack.number
        );
    }
    let without_files: Vec<Stack> = stacks
        .iter()
        .map(|stack| Stack {
            files: Default::default(),
            ..stack.clone()
        })
        .collect();
    assert_eq!(
        without_files,
        [
            // #3667 gained 2 commits after #3668 was cut, and #3666 one.
            Stack {
                number: 3668,
                bases: vec![3664, 3665, 3666, 3667],
                new_commits: 8,
                new_merges: 3,
                additions: 293,
                deletions: 139,
                files: Default::default(),
            },
            Stack {
                number: 3684,
                bases: vec![3682],
                new_commits: 6,
                new_merges: 0,
                additions: 413,
                deletions: 140,
                files: Default::default(),
            },
        ]
    );
    assert_eq!(
        workgraph::series(&stacks),
        [vec![3664, 3665, 3666, 3667, 3668], vec![3682, 3684]]
    );
}

#[test]
fn the_wasm_simd_fix_is_not_stacked_though_it_repeats_a_change() {
    // #3741 makes the same candle-core/src/cpu/mod.rs change as #3682, from
    // commits of its own and with the arguments of `any(...)` in another
    // order; that is a duplicate (step 5), not a stack.
    let candle = Candle::load();
    let stacks = workgraph::stacks(&candle.git.facts);
    assert!(
        stacks
            .iter()
            .all(|s| s.number != 3741 && !s.bases.contains(&3741))
    );
    // Its one Rust file names avx2, neon and simd128 together, a dispatch,
    // so it is specific to no machine; only its title says wasm32.
    assert!(candle.machines(3741).is_empty());
}

#[test]
fn neon_kernels_are_aarch64() {
    let candle = Candle::load();
    for number in [3722, 3723] {
        assert_eq!(candle.machines(number), ["aarch64"], "#{number}");
    }
    // Parallel elementwise ops are for every CPU.
    assert!(candle.machines(3664).is_empty());
    // The wasm work also edits the SIMD dispatch in cpu/mod.rs, which names
    // every architecture, so only its wasm files count.
    assert_eq!(candle.machines(3682), ["wasm32"]);
    // The Q6K packed type adds arms to the CUDA and Metal quantized backends.
    assert_eq!(candle.machines(3667), ["aarch64", "cuda", "metal"]);
}

#[test]
fn moving_gemma_into_a_module_edits_the_models_it_moves() {
    let candle = Candle::load();
    let item = candle.items.item(3325).unwrap();
    let with = candle
        .classifier
        .classify_with(item, candle.git.facts(3325));
    let models = &with.reach.endpoints["models"];
    assert_eq!(models["candle-transformers/src/models/gemma"], Touch::Adds);
    for moved in ["gemma.rs", "gemma2.rs", "gemma3.rs", "quantized_gemma3.rs"] {
        let path = format!("candle-transformers/src/models/{moved}");
        assert_eq!(models.get(&path), Some(&Touch::Edits), "{path}");
    }
    let without = candle.classifier.classify(item);
    assert!(
        !without.reach.endpoints["models"].contains_key("candle-transformers/src/models/gemma.rs")
    );
}

#[test]
fn facts_never_change_types() {
    let candle = Candle::load();
    for facts in &candle.git.facts {
        let item = candle.items.item(facts.number).unwrap();
        assert_eq!(
            candle.classifier.classify_with(item, Some(facts)).types,
            candle.classifier.classify(item).types,
            "#{}",
            facts.number
        );
    }
}
