//! M1 step 5 against the recorded Candle fixtures: overlaps, duplicates and
//! clusters, from the items each pull request changes and adds. See
//! `tests/candle_stacks.rs` for re-recording the git fixture.

use std::collections::BTreeSet;
use std::path::Path;

use contribution_impact_ranking::fixtures::{Fixture, GitFixture};
use contribution_impact_ranking::model::ItemRef;
use contribution_impact_ranking::workgraph::{self, Duplicate, Evidence, FileItem, Overlap, Work};

struct Edges {
    overlaps: Vec<Overlap>,
    duplicates: Vec<Duplicate>,
    clusters: Vec<Vec<u64>>,
}

impl Edges {
    fn load() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let items = Fixture::load(&root.join("tests/fixtures/huggingface-candle.json")).unwrap();
        let git =
            GitFixture::load(&root.join("tests/fixtures/huggingface-candle-git.json")).unwrap();
        let works: Vec<Work> = git
            .facts
            .iter()
            .map(|facts| {
                let item = items.item(facts.number).unwrap();
                Work {
                    facts,
                    title: &item.title,
                    closes: &item.change.as_ref().unwrap().closes,
                    declares: &[],
                }
            })
            .collect();
        let duplicates = workgraph::duplicates(&works);
        Self {
            overlaps: workgraph::overlaps(&git.facts),
            clusters: workgraph::clusters(&duplicates),
            duplicates,
        }
    }

    fn overlap(&self, pair: (u64, u64)) -> Option<&Overlap> {
        self.overlaps.iter().find(|o| o.pair == pair)
    }

    fn evidence(&self, pair: (u64, u64)) -> &[Evidence] {
        let found = self.duplicates.iter().find(|d| d.pair == pair);
        found.map_or(&[], |d| &d.evidence)
    }

    fn cluster_of(&self, number: u64) -> Option<&Vec<u64>> {
        self.clusters.iter().find(|c| c.contains(&number))
    }
}

fn at(path: &str, item: &str) -> FileItem {
    FileItem {
        path: path.into(),
        item: item.into(),
    }
}

const OPS: &str = "candle-nn/src/ops.rs";

#[test]
fn the_fused_backward_passes_are_one_cluster_without_the_backends() {
    let edges = Edges::load();
    let fused = vec![3526, 3613, 3724, 3823, 4059];
    assert_eq!(edges.cluster_of(4059), Some(&fused));
    // Each adds a `bwd` that #4059 adds too.
    let bwd = |op: &str| Evidence::Adds(at(OPS, &format!("<{op}>::bwd")));
    assert_eq!(edges.evidence((3526, 4059)), [bwd("RmsNorm as CustomOp2")]);
    assert!(
        edges
            .evidence((3613, 4059))
            .contains(&bwd("LayerNorm as CustomOp3"))
    );
    assert!(
        edges
            .evidence((3724, 4059))
            .contains(&bwd("SoftmaxLastDim as CustomOp1"))
    );

    // The pinned-memory work edits a CPU kernel #4059 edits too: an overlap,
    // which doesn't join a cluster.
    assert_eq!(
        edges.overlap((3216, 4059)).unwrap().items,
        [at(OPS, "<SoftmaxLastDim as CustomOp1>::cpu_fwd")]
    );
    // The backends add their own `*_fwd` to the same ops, and none of them
    // edits what the backward passes do.
    for number in [3216, 3379, 3424, 3801, 3974, 4110] {
        assert!(!fused.contains(&number), "#{number}");
        for &other in &fused {
            let pair = (number.min(other), number.max(other));
            let ops = edges.overlap(pair).map_or(0, |o| {
                o.items
                    .iter()
                    .filter(|i| i.path == OPS && i.item.ends_with("::bwd"))
                    .count()
            });
            assert_eq!(ops, 0, "#{number} and #{other}");
        }
    }
    // The GELU and RoPE backward passes are other work on the same issue.
    for number in [3612, 4060] {
        assert!(edges.cluster_of(number).is_none(), "#{number}");
    }
}

#[test]
fn the_conv_transpose1d_pair_closes_one_issue() {
    let edges = Edges::load();
    let evidence = edges.evidence((4079, 4082));
    assert_eq!(
        evidence[..3],
        [
            Evidence::Closes(ItemRef {
                repo: "huggingface/candle".into(),
                number: 4064,
            }),
            Evidence::Adds(at(
                "candle-core/tests/conv_tests.rs",
                "conv_transpose1d_grad"
            )),
            Evidence::Adds(at(
                "candle-core/tests/conv_tests.rs",
                "test_device!(conv_transpose1d_grad)"
            )),
        ]
    );
    assert_eq!(edges.cluster_of(4079), Some(&vec![4079, 4082]));
    // Both add the backward arm to `Tensor::backward`.
    let overlap = edges.overlap((4079, 4082)).unwrap();
    assert!(
        overlap
            .items
            .contains(&at("candle-core/src/backprop.rs", "Tensor::backward"))
    );
}

#[test]
fn the_packed_neon_gemm_overlaps_the_cpu_series() {
    let edges = Edges::load();
    // The three files the snapshot found both change.
    let overlap = edges.overlap((3667, 3723)).unwrap();
    let files: BTreeSet<&str> = overlap.items.iter().map(|i| i.path.as_str()).collect();
    assert_eq!(
        files,
        BTreeSet::from([
            "candle-core/src/quantized/mod.rs",
            "candle-core/src/quantized/neon.rs",
            "candle-core/src/utils.rs",
        ])
    );
    // Both add the same two helpers, the same way in utils.rs.
    assert_eq!(
        edges.evidence((3667, 3723)),
        [
            Evidence::Adds(at("candle-core/src/quantized/neon.rs", "vdot_laneq")),
            Evidence::Adds(at("candle-core/src/utils.rs", "par_chunks_mut")),
            Evidence::SameChange("candle-core/src/utils.rs".into()),
        ]
    );
    // #3668 holds #3667's commits, so it carries the same helpers.
    assert_eq!(edges.cluster_of(3723), Some(&vec![3667, 3668, 3723]));
}

#[test]
fn the_wasm_simd_fix_repeats_a_change() {
    let edges = Edges::load();
    let same = [Evidence::SameChange("candle-core/src/cpu/mod.rs".into())];
    // #3684 is stacked on #3682 and the wgpu backend carries the fix too.
    for pair in [(3682, 3741), (3684, 3741), (3379, 3741), (3379, 3682)] {
        assert_eq!(edges.evidence(pair), same, "{pair:?}");
    }
    assert_eq!(edges.cluster_of(3741), Some(&vec![3379, 3682, 3684, 3741]));
}

#[test]
fn rival_backends_and_the_work_a_backend_carries_are_duplicates() {
    let edges = Edges::load();
    // Two ROCm backends add the same methods to the custom ops.
    let rocm = edges.evidence((3424, 3801));
    assert!(rocm.contains(&Evidence::Adds(at(
        "candle-core/src/custom_op.rs",
        "CustomOp1::rocm_fwd"
    ))));
    // The Vulkan backend carries the FP8 crate switch.
    assert!(
        edges
            .evidence((4110, 4160))
            .contains(&Evidence::SameChange("candle-core/src/npy.rs".into()))
    );
    assert_eq!(edges.cluster_of(3974), None);
}

#[test]
fn stacked_changes_are_neither_overlaps_nor_duplicates() {
    let edges = Edges::load();
    let series = [3664, 3665, 3666, 3667, 3668];
    for (a, b) in [(3667, 3668), (3682, 3684)].into_iter().chain(
        series
            .iter()
            .map(|&base| (base, 3668))
            .filter(|(a, b)| a != b),
    ) {
        assert!(edges.overlap((a, b)).is_none(), "#{a} #{b}");
        assert!(edges.evidence((a, b)).is_empty(), "#{a} #{b}");
    }
}
