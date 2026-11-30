# Candle backlog snapshot - 2026-11-25

Evidence gathered by hand from
[huggingface/candle](https://github.com/huggingface/candle) with the `gh` CLI
and a local checkout. Each finding below should become a **test fixture** for
the first milestone: the tool must rediscover it automatically.

## Backlog size

| | Open |
|---|---|
| Pull requests | 468 |
| Issues | 547 |

```sh
gh pr list -R huggingface/candle --state open --limit 500 --json number | jq length
gh issue list -R huggingface/candle --state open --limit 1000 --json number | jq length
```

## Overlap and duplicate clusters

Found by keyword search (`gh search prs --repo huggingface/candle "<term>"`),
then confirmed by comparing changed files
(`gh api repos/huggingface/candle/pulls/<n>/files`).

### Fused-op backward passes - `candle-nn/src/ops.rs`

Related issue: **#2168** "No backward pass for `RmsNorm` if tensor is
contiguous" (open).

| PR | Author | Changes | Files |
|---|---|---|---|
| #3526 | Gravirus | Fix RmsNorm backward (cites #2168) | `ops.rs` +40/-1, `layer_norm.rs` +1/-5 |
| #3613 | NahButch | Backward for fused layer_norm | `ops.rs` +44/-1, `tests/layer_norm.rs` +61 |
| #3724 | teddytennant | Backward for softmax_last_dim | `ops.rs` +10/-1, `tests/ops.rs` +42/-1 |
| #3823 | PCfVW | Analytic backward for softmax_last_dim and layer_norm | `ops.rs` +74/-2, `tests/fused_grad_tests.rs` +156 |
| #4059 | DrJesseGlass | Backward for rms_norm, layer_norm and softmax_last_dim, plus CUDA | `ops.rs` +266/-6, `layer_norm.rs` +4/-1, `candle-kernels/src/reduce.cu` +102/-50, `tests/ops_bwd.rs` +231 |

Also editing `ops.rs`: #4060 (gelu_tanh op with forward and backward; +252/-1
in `ops.rs`). Related by topic, files not checked: #3612 (backward for fused
RoPE kernels).

**What the tool should say:** one cluster, six PRs, all conflicting in one
file. #4059 covers all three ops and CUDA, so it is the candidate to keep; the
others become "superseded by" or "fold tests into" it. A maintainer reviews one
PR instead of five.

*Step 5 (below): five PRs, not six. #4060 adds a new op and merges cleanly
with each of the five; #3526 also merges cleanly with #3724 and #3823,
which change other ops. #4059 is the hub: each of the others adds a `bwd`
it adds too.*

### conv_transpose1d backward pass

| PR | Files |
|---|---|
| #4079 | `backprop.rs` +29/-3, `cpu_backend/mod.rs` +3/-2, `tests/conv_tests.rs` +138, `tests/matmul_tests.rs` +28 (also fixes a CPU matmul bug) |
| #4082 | `backprop.rs` +34/-3, `cpu_backend/mod.rs` +2/-2, `tests/conv_tests.rs` +83 |

Same three files, same feature. A textbook duplicate.

*Step 5 (below): the pair conflicts in `backprop.rs` and `conv_tests.rs`,
and sits in a cluster of six: #4082's `cpu_backend` change is the
non-contiguous kernel fix in `conv1d` that #3836 and #4150 also make.*

### New device backends

| Topic | Issues (+1) | PRs |
|---|---|---|
| AMD / ROCm | #346 (60) | #3424, #3801 (two competing backends) |
| Vulkan | #1810 (35), #3272, #3985 | #4110 (same author also has #4160, FP8 storage crate switch) |
| WebGPU / wgpu | #344 (37) | #3379 |
| Intel GPU / SYCL | - | #3974 |

These are the highest-demand items in the repository and also the highest
risk. Votes sit on the issues, and none of them reach the PRs.

### Overlap inside one author's PRs

#3723 (packed Q8_0 SDOT) and #3667 (lane=row Q4_K + packed Q6_K) both edit
`candle-core/src/quantized/mod.rs`, `candle-core/src/quantized/neon.rs` and
`candle-core/src/utils.rs`. #3664 also edits `candle-core/src/utils.rs`.
Whichever merges first will force rebases on the others. The tool should
surface "these conflict; suggested merge order" even when one person wrote
them all.

*Step 5 (below): #3723 and #3667 both add `vdot_laneq` and `par_chunks_mut`,
making the same `utils.rs` change, so they are duplicates as well as an
overlap. #3664 changes no item #3723 changes; sharing only a file rarely
means a conflict.*

## Stacked series - f16 KV cache (#3664-#3668)

#3668 ("wire f16kv changes to Qwen3 ... remove feature toggles for PR
3664-3667") is +2,770/-28 across 18 files. Comparing commit SHAs:

| Base PR | Commits in base | Same SHAs found in #3668 |
|---|---|---|
| #3664 parallel f32 elementwise | 4 | 4 |
| #3665 f16 KV cache in CPU flash attention | 2 | 2 |
| #3666 fused neox RoPE | 5 | 4 |
| #3667 lane=row Q4_K + packed Q6_K | 10 | 8 |
| **Total** | | **18 of #3668's 26** |

```sh
gh api "repos/huggingface/candle/pulls/<n>/commits?per_page=100" --jq '.[].sha'
comm -12 <(sort c3668.txt) <(sort c<n>.txt) | wc -l
```

**What the tool should say:** "#3668 is stacked on #3664, #3665, #3666 and
#3667. Review it after them; the new work is 8 commits." Showing reviewers
2,770 lines grossly overstates the review cost.

**Design note:** #3666 and #3667 match only partially. Branches were probably
amended after #3668 was cut, so exact SHA matching misses rebased commits.
Also compare `git patch-id` values, which stay stable across rebases.

## Blast radius - how many models reference each shared op

Counted over the 128 entries (files and directories) in
`candle-transformers/src/models`:

| Op / type | Model entries referencing it |
|---|---|
| `softmax_last_dim` | 85 |
| `layer_norm` / `LayerNorm` | 81 |
| `rms_norm` / `RmsNorm` | 58 |
| RoPE (`rotary_emb::rope`, `rope_i`, `rope_thd`) | 43 |
| `QMatMul` / `quantized_nn` | 28 |

```sh
M=candle-transformers/src/models
grep -rlE 'rms_norm|RmsNorm' $M | sed -E "s#$M/([^/.]+).*#\1#" | sort -u | wc -l
```

**Caveats:** this is a text match. It over-counts mentions in comments, and it
under-counts models that reach an op indirectly, e.g. through a shared wrapper
module. The symbol-level graph (see [design](../design.md)) replaces it.

The 128 entries come from a local feature branch's working tree. Upstream
`main` (e91e4659) has 125 entries. Excluding `mod.rs` and `with_tracing.rs`,
which aren't models, leaves 123 model end points, which is what
`check-config` reports.

**Contrast:** #3666 (fused RoPE, one file, `quantized_qwen3.rs`) reaches one
model. #4059 edits code that 58 or more models reference.

## Size alone misleads

- **#3741** (wasm32 + simd128 build fix) is only +38/-76, but it touches 15
  files across `candle-core`, `candle-transformers`, `tensor-tools` and 10
  examples. Most of the example edits are mechanical.
- **#3458** (Add Qwen3-Embedding) looks like a self-contained model addition,
  but it also edits five `gemma4/` files (`audio.rs`, `config.rs`, `mod.rs`,
  `text.rs`, `vision.rs`) and `examples/gemma4/main.rs`. These are probably
  leftover commits from another branch. The tool should flag "model-add PR
  edits a different model".

## Votes

Open issues by +1 count:

| Issue | +1 | Opened | Title |
|---|---|---|---|
| #346 | 60 | 2023-08-08 | AMD hardware support for training and Inference |
| #344 | 37 | 2023-08-08 | WebGPU support |
| #1810 | 35 | 2024-03-07 | Vulkan support |
| #1177 | 9 | 2023-10-25 | Model Wishlist |
| #2609 | 8 | 2024-11-11 | Model support: wav2vec2 |

Open PRs by +1 count:

| PR | +1 | Opened | Title |
|---|---|---|---|
| #2745 | 16 | 2025-01-27 | Implement DeepSeek V3/R1 |
| #2998 | 3 | 2025-06-20 | GLU activation variants |
| #3082 | 3 | 2025-09-10 | 2 ONNX operators and constant mode to Pad |
| #3216 | 3 | 2025-11-27 | Pinned memory |
| #3379 | 2 | 2026-02-19 | Experimental wgpu backend |

**388 of the 468 open PRs have zero reactions.**

```sh
gh api -X GET search/issues -f q='repo:huggingface/candle is:issue is:open' \
  -f sort=reactions-+1 -f order=desc --jq '.items[] | [.number, .reactions["+1"], .title]'
gh api -X GET search/issues -f q='repo:huggingface/candle is:pr is:open reactions:0' --jq .total_count
```

## Keyword search doesn't find series

Searching open PRs for "speculative" returned loosely related PRs (#4113 KV
cache truncate, #3768 paged KV cache, #3797 Metal MoE dispatch, #3236 Qwen2 KV
cache management, ...). A speculative-decoding series has to be found through
structure (shared commits, `fixes` links, the same functions edited, the same
author's branch prefix) rather than words.

## A labeled set to test against: DrJesseGlass's open PRs

These are PRs whose intent is known first-hand, which makes them a good
hand-labeled set for checking the type classifier and the cluster detection.
"Proposed type" is a first guess to be corrected.

| PR | Title (short) | +/- | Files | Opened | Proposed type |
|---|---|---|---|---|---|
| #4137 | Bump minijinja to 3 | +6/-6 | 4 | 2026-11-18 | infra/deps |
| #4060 | gelu_tanh op, forward + backward | +341/-1 | 3 | 2026-10-22 | op + autograd |
| #4059 | Backward for fused rms_norm, layer_norm, softmax | +603/-57 | 4 | 2026-10-22 | autograd |
| #3741 | Fix wasm32+simd128 build | +38/-76 | 15 | 2026-07-15 | build fix (wasm) |
| #3723 | aarch64 packed Q8_0 SDOT gemm/gemv | +439/-0 | 4 | 2026-07-07 | cpu-perf (aarch64) |
| #3722 | Vectorized tanh-GELU for aarch64 | +133/-0 | 1 | 2026-07-07 | cpu-perf (aarch64) |
| #3684 | Quantized Qwen3/SmolLM3 resident memory 1.7->0.6 GB | +626/-151 | 16 | 2026-06-29 | model memory |
| #3682 | WASM Qwen3-0.6B 3.5x decode | +284/-82 | 14 | 2026-06-29 | wasm perf |
| #3668 | Wire f16 KV into Qwen3 (series head) | +2770/-28 | 18 | 2026-06-27 | series head |
| #3667 | lane=row Q4_K + packed Q6_K | +1594/-0 | 9 | 2026-06-27 | cpu-perf (aarch64), series |
| #3666 | Fused CPU neox RoPE for decode | +133/-0 | 1 | 2026-06-27 | model perf, series |
| #3665 | f16 KV cache in CPU flash attention | +728/-2 | 5 | 2026-06-27 | cpu-perf, series |
| #3664 | Parallel contiguous f32 elementwise | +208/-10 | 3 | 2026-06-27 | cpu-perf, series |
| #3482 | GradAccumulator for optimizer | +296/-5 | 2 | 2026-04-20 | training |
| #3466 | candle-datasets helpers | +844/-0 | 5 | 2026-04-15 | datasets |
| #3458 | Qwen3-Embedding | +818/-63 | 9 | 2026-04-09 | model-add (+ stray gemma4 edits) |
| #3450 | Granite Docling + Granite Vision 4 | +3304/-15 | 15 | 2026-04-07 | model-add |
| #3325 | TranslateGemma + Gemma module reorg | +1100/-3 | 8 | 2026-01-23 | model-add + refactor |

## Recorded fixture (2026-11-26)

Every item named above is frozen in
[`tests/fixtures/huggingface-candle.json`](../../tests/fixtures/huggingface-candle.json),
and `tests/candle_fixture.rs` checks the facts in this document against it.
To re-record the same items:

```sh
cargo run -- record-fixtures --target targets/huggingface-candle.toml \
    --out tests/fixtures/huggingface-candle.json
```

Recording all 47 items cost 17 GraphQL points of the hourly 5,000. All of
the numbers above matched. Recording also turned up three things that
manual searching missed:

- **`ops.rs` is edited by 12 of the recorded PRs, not 6.** Besides the
  fused-backward cluster, the backend PRs (#3379 wgpu, #3424 and #3801 ROCm,
  #3974 SYCL, #4110 Vulkan) and #3216 (pinned memory) edit it too. Clustering
  by file would merge new backends into the fused-backward cluster, so step 5
  has to compare hunks or functions.
- **#4079 and #4082 both close #4064.** A shared closing reference is direct
  evidence of a duplicate, cheaper than comparing text.
- **GitHub lists at most 250 commits per PR.** #4110 has 287. The fixture
  keeps the true count (`commit_count`), and the local clone (step 4)
  provides the full list.

## Full backlog (2026-11-26)

`snapshot` stores every open item (467 PRs, 547 issues) in
`data/huggingface-candle.sqlite`, which is not committed. Querying it shows
that shared closing references are common: 97 open PRs declare one, and 10
issues are each claimed by two or three open PRs (21 PRs in all), for
example #3582 by #3610, #3624 and #3646. These are duplicate candidates for
step 5 that cost nothing to find. The query:

```sql
SELECT target_number, group_concat(number, ' ')
FROM closes JOIN items USING (repo, number)
WHERE state = 'open'
GROUP BY target_repo, target_number HAVING count(*) > 1;
```

## Types (M1 step 3, 2026-11-26)

`analyze` assigns types with the rules in
[`targets/huggingface-candle.toml`](../../targets/huggingface-candle.toml),
comparing each PR with Candle main at `e91e46595c4c`. The labeled set,
corrected:

| PR | Guess | Rules | Why they differ |
|---|---|---|---|
| #4137 | infra/deps | infra | |
| #4060 | op + autograd | autograd-training, op-kernel | |
| #4059 | autograd | autograd-training, op-kernel | It also changes CUDA and CPU kernels |
| #3741 | build fix (wasm) | op-kernel | Types are areas, not intents; it gates kernels by target feature |
| #3723 | cpu-perf (aarch64) | cpu-perf, op-kernel | The arch subtype needs the diff (step 4) |
| #3722 | cpu-perf (aarch64) | cpu-perf, op-kernel | Same |
| #3684 | model memory | cpu-perf, op-kernel | A memory claim in the title of a kernel change; "memory" is not a type |
| #3682 | wasm perf | cpu-perf, op-kernel | wasm32 is a CPU target, and a subtype |
| #3668 | series head | cpu-perf, op-kernel | Series are edges (step 4), not types |
| #3667 | cpu-perf (aarch64), series | cpu-perf, op-kernel | Same |
| #3666 | model perf, series | model-change | It changes one model file, and its title claims no speedup |
| #3665 | cpu-perf, series | cpu-perf, op-kernel | |
| #3664 | cpu-perf, series | cpu-perf, op-kernel | |
| #3482 | training | autograd-training | |
| #3466 | datasets | datasets | |
| #3458 | model-add (+ stray gemma4 edits) | model-add, also changes 6 Gemma 4 files | |
| #3450 | model-add | model-add, also changes 3 files | See below |
| #3325 | model-add + refactor | model-add, also changes 4 files | The refactor shows as files moved into the new `models/gemma` |

`tests/candle_types.rs` pins this table. What the rules found that the
guesses missed:

- **#3450 also edits two existing models**, `granitemoehybrid.rs` and
  `siglip.rs`, plus `candle-datasets/src/hub.rs`.
- **The Vulkan backend (#4110) also adds a model**,
  `quantized_muse_glimmer.rs`, and edits `backprop.rs`.
- **#3325 moves four existing files into `models/gemma/`**, most likely
  main's `gemma.rs`, `gemma2.rs`, `gemma3.rs` and `quantized_gemma3.rs`,
  which match their new names. GitHub's GraphQL API doesn't report a
  rename's old path, so confirming that, and that those four end points go
  away, waits for the local clone (step 4). Confirmed in step 4, below.
- **Perf claims in bodies are too noisy to use.** Backend PRs (#3801), the
  backward-pass PRs (#4059, #4060) and others quote benchmark numbers, and
  one quotes a CPU model ("7700X"). Titles state the claim when it is the
  point of the PR, so `cpu-perf` reads titles only.
- **Two stack candidates for step 4.** All 11 commits of #3682 are in #3684,
  so #3684 is stacked on #3682 with 6 new commits. Both also carry #3741's
  change to `candle-core/src/cpu/mod.rs` (+8/-40) without sharing its
  commits, which `patch-id` should match. It doesn't; see step 4, below.

Across the whole open backlog (467 PRs): op-kernel 190, model-change 65,
model-add 41, autograd-training 39, onnx 33, infra 14, docs 11, cpu-perf 10,
backend 5, datasets 2, no type 104 (22%). The untyped PRs are mostly small
fixes in core tensor code (45), `candle-transformers` outside `models/`
(33), `candle-nn` layers (28) and example helpers (26).

## Stacks and machines (M1 step 4, 2026-11-27)

`analyze` now fetches every open PR's head into a work clone beside the
snapshot and reads each one's commits, `patch-id`s and diff against main at
`e91e46595c4c`. `tests/candle_stacks.rs` pins the fixture's part of this,
from `tests/fixtures/huggingface-candle-git.json`.

**The f16 KV series.** #3668 holds all of #3664's 4 commits and #3665's 2,
4 of #3666's 5 and 8 of #3667's 10: both bases gained commits after the
stack was cut. Its own work is 8 commits, 3 of them merges, +293 -139. The
four bases share no commits with each other. #3684 holds all 11 of #3682's
commits and adds 6 (+413 -140).

**13 stacks across the backlog**, each its own series:

| Stack | On | Own commits | Same author |
|---|---|---|---|
| #2920 ONNX LRN | #2981 ONNX EyeLike | 9 | no |
| #3027 VarMap overhaul | #2998 GLU variants | 2 | yes |
| #3577 INT8 KV cache | #3576 flash-attn kernel bump | 1 | yes |
| #3592 ONNX DequantizeLinear | #3571 ONNX NonZero | 9 | yes |
| #3606 flash-attn v3 causal fix | #3597 flash-attn v3 LSE fix | 2 | yes |
| #3668 f16 KV model core | #3664-#3667 | 8 | yes |
| #3681 ONNX device propagation | #3680 GELU precision | 2 | yes |
| #3684 smaller wasm footprint | #3682 wasm browser perf | 6 | yes |
| #3805 conv2d 3x3 fast path | #3804 conv2d strides | 1 | yes |
| #3895 CUDA F8E4M3 fixes | #3911 F8E4M3 kernel names | 7 | no |
| #3906 gated-DeltaNet scan | #3897 gated-DeltaNet decode | 2 | yes |
| #4069 LFM2-VL | #4026 LFM2.5 | 2 | no |
| #4156 Metal q4_0/q8_0 tiles | #3898 Metal batch mat-vec | 2 | no |

Four are built on another contributor's open PR, so `series` doesn't
require the same author. No stack is deeper than one level apart from
#3668's four bases.

**#3741 is the same fix as part of #3682, written separately.** Their
changes to `candle-core/src/cpu/mod.rs` are line for line the same except
the order inside `any(...)`: `target_feature = "neon", target_feature =
"avx2"` in one, the reverse in the other. Neither SHA nor `patch-id` can
see that, and #3741's commits each mix it with clippy fixes elsewhere. It
is a `duplicates` case for step 5, not a stack.

**Machines** (open backlog): metal 70, cuda 70, wasm32 18, aarch64 14,
x86_64 3, rocm 2, wgpu 1. #3722 and #3723 are aarch64 only. #3667 adds its
new quantized type to the CUDA and Metal backends as well as NEON. Two
rules came from this data:

- *A file that names several machines is for all of them.* Taking every
  predicate at face value tagged the ROCm backend (#3801) as Metal and
  aarch64, through device-selection code such as
  `#[cfg(all(feature = "cuda", not(feature = "metal")))]`, and the wasm
  PRs (#3682, #3684) as x86_64 and aarch64, through the SIMD dispatch in
  `cpu/mod.rs`. Dropping feature predicates instead lost true tags:
  Metal-only tests (#3704, #4055) and a Metal-gated block in a model
  (#4148). Judged per file, the ROCm PRs (#3424, #3801) are `rocm` and the
  wasm PRs `wasm32`, and the Metal tests keep `metal`. This is why `rocm`
  and `wgpu` are machines though main has neither backend: naming them
  lets device selection read as dispatch.
- *A predicate inside `not(...)` doesn't count*: `#[cfg(not(any(feature =
  "metal", ...)))]` marks code for everything else.

What the rules can't see: #3741 fixes the wasm32 build by gating f16 and
bf16 kernels on `avx2` and `neon`, so its one Rust file names three
machines and it gets none. Only its title says wasm32. `mkl` (51 PRs) and
`accelerate` (47) are the most common predicates, because every example
names both; they choose a BLAS and are not machines.

**Rename sources.** Only 2 open PRs rename files. #3325 moves `gemma.rs`,
`gemma2.rs`, `gemma3.rs` and `quantized_gemma3.rs` into `models/gemma/`, so
its reach now edits those four model end points as well as adding
`models/gemma`. #3521's renames are git pairing look-alike generated
flash-attention kernels, one deleted and one added.

**Backward passes by function name.** 38 open PRs change a `bwd`,
`backward` or `*_grad` function outside tests. The path and title rules
already make 34 of them `autograd-training`. The other four are three
backends implementing the op trait (#1466, #3379, #3467) and a cumsum op
(#3700), so a function-name rule would add noise, not recall.

## Overlaps, duplicates and clusters (M1 step 5, 2026-11-27)

Facts now hold, for each Rust file a PR changes, the items its added and
removed lines fall in (functions, methods, types, constants, macro calls),
found by parsing both sides of the diff with `syn`, and which of them the
base lacks. All 2,366 changed Rust files in the 467 open PRs parse. Impl,
trait and module blocks own no lines of their own, only the items inside
them do: adding a method at the end of an impl moves its closing brace in
the diff, which would make the impl itself a changed item.
Macro calls are named by their first argument: `test_device!(conv1d)`.
Named only `test_device!`, every new test in `conv_tests.rs` was the same
item, which 17 PRs changed.

**Hub items.** Changed by the most open PRs: the ONNX `simple_eval_` (28),
`Tensor::backward` (25), `QStorage::from_data` (12), `Tensor`'s `Display`
(11). These are why overlaps can't form clusters: through one of them, any
two PRs would join.

**Do overlaps predict conflicts?** Each sampled PR was merged onto `main`
with `git merge-tree`, and the two results merged with `main` as the base,
so that a PR cut from an older `main` doesn't count main's later changes.
124 of the 320 PRs sampled already conflict with `main` on their own and
were left out.

| Pairs (no shared commits) | All | Tried | Conflict |
|---|---|---|---|
| Share a changed item | 1,945 | 65 | 17 (26%) |
| Share a Rust file, no item | 4,180 | 63 | 3 (5%) |
| Share only other files | 1,237 | 25 | 2 (8%) |

So `overlaps` is a shared item, and a shared file alone isn't one. The
sample used the old `test_device!` naming; naming calls by test cut the
item pairs to 1,620. Conflicts with `main` are common enough to report on
their own, and cheap: one `merge-tree` per PR.

**Duplicate signals.** A PR and one it is stacked on are a stack's
business and are left out. Over the rest:

| Signal | Pairs | Most PRs on one key |
|---|---|---|
| Both hold the same commits, neither stacked on the other | 3 | 3 |
| Both add the same item | 46 | 3 |
| The same change to a file (lines compared with their words sorted) | 16 | 4 |
| Both close the same issue | 11 | 3 |
| Alike titles over a rare item | 10 more | - |

Titles alone don't work: with IDF-weighted word overlap, template titles
("candle-onnx: Implement LRN operator", "... layer normalization
operator") over the ONNX dispatch function score 0.44, while real duplicates (#4054 and #4105,
the Metal quantized matmul input offset) score 0.32. Requiring a shared
item that at most 4 open PRs change, and a score of at least 0.25, adds 10
pairs, each the same fix or rival work by title and items: #4071 and
#4120 (NaN order in the CPU argsort), #4088 and #4100 (fused softmax in
BERT), #2679 and #2783 (the basics example), #3484 with the Qwen3
causal-mask fixes, #2536 and #3395 (aarch64 SDOT).

A containment rule (the shared part must be at least half of one PR) was
tried and dropped: tests dilute every ratio, so the fused backward passes
scored 0.25 to 0.33 and fell apart.

Shared commits without a stack: #3741 and #3757 carry the same commit, and
#2982 is built on a commit #2920 and #2981 also hold (#2920 is stacked on
#2981). Overlaps still leave out every pair that shares a commit, since the
same commits merge cleanly.

**Clusters.** 79 duplicate pairs form 36 clusters. They are families of
shared work, not one PR and its copies:

| Cluster | What they share |
|---|---|
| #3526, #3613, #3724, #3823, #4059 | Fused-op backward passes; each adds a `bwd` #4059 adds. The four duplicate pairs that can be tested (#3613 conflicts with `main`) all conflict in `ops.rs` |
| #3836, #3895, #3920, #4079, #4082, #4150 | #3836, #4082 and #4150 make the same non-contiguous kernel fix in `conv1d`; #3836, #3895 and #4150 add the same test; #3895 and #3920 close #3884; #4079 and #4082 close #4064 |
| #3484, #3610, #3611, #3624, #3646, #3780 | Six fixes of the Qwen3 causal mask for batch size > 1 (#3582) |
| #2983, #3311, #3363, #3439, #3447, #3709, #3784, #4010, #4113 | KV-cache methods added to the same models; #3311 and #3439 are both AutoModel (#3120) |
| #3427, #3433, #3521, #3576, #3577 | TurboQuant twice, and the same flash-attention kernel update three times |
| #3379, #3682, #3684, #3741, #3757 | The same `cpu/mod.rs` SIMD gating, which the wgpu backend carries too; #3757 holds #3741's commit |
| #3391, #3555, #3797, #3899 | MXFP4 and Metal MoE matmul |
| #3424, #3801 | Two ROCm backends: 105 shared added items and 5 identical file changes |
| #3419, #4110, #4160 | The Vulkan backend carries the preallocated KV cache and the FP8 crate switch |
| #3667, #3668, #3723 | The packed aarch64 kernels' shared helpers |

The SYCL backend (#3974) and the pinned-memory work (#3216) are in no
cluster; #3216 overlaps #4059 through the softmax CPU kernel both edit.

**Reading facts.** Items need both sides of each changed Rust file, read in
one `git cat-file --batch` per PR. A cold read of all 467 heads took 17 s
on 8 threads, and the facts cache grew to 1.5 MB.

## Fixes, votes, effective size and risk (M1 step 6, 2026-11-28)

**`fixes` edges.** GitHub links 101 closing references from open PRs, 93
of them to open issues. Contributors also write "This fixes issue <url>",
"Closes the kernel-vendoring portion of #3515", "Toward #3708",
"huggingface/candle#975", a heading "Related issues fixed with this PR"
over a list of links, or the number in the title. The rule: a fixing
keyword (fix, close, resolve, solve, address, toward, part of, implement,
requested) at most 60 characters before a reference in the same sentence,
with no negation within three words before the keyword, between it and the
reference, or two words after; a keyword in a heading or a label covers
the references a list under it starts its items with; and any issue the
title names. "close" and "address" count only right before a reference
("close to the approach in #2168" is no fix), and a paragraph's wrapped
lines are read as one. Measured on the 467 open PRs:

| Check | Result |
|---|---|
| GitHub's closing references, found from the text alone | 101 of 101 |
| Further edges to open issues | 28: 26 from bodies, 2 from titles, none from commit headlines |
| Of those, wrong | 1: #3406 describes #3823 "addressing issue #3011" |
| Votes inherited through GitHub's links | 40 |
| Votes inherited through the further edges | 101 |
| PRs that inherit votes | 25 |

The two largest are the ones GitHub doesn't link: #3379 (wgpu) inherits
#344's 37 through "fixes (#344)", and #4110 (Vulkan) inherits #1810's 35
and #3985's 1 through its heading. #3469 and #3470 each inherit the model
wishlist's 9 ("Requested in model wishlist #1177").

Measured and dropped:

- "reported": "Reported by @oetiker in #3863" is the bug being fixed, but
  "Reported separately in #3603" is a known limitation left alone.
- "Related issue: #N", about a dozen references: half are the request the
  PR implements (the ONNX operator requests), half context ("Related:
  #4063 (separate underflow in conv_transpose1d, not touched here)").
- Negation only before the keyword: "A fix for #3534 would not address it"
  negates after the reference. Negation anywhere in the sentence goes too
  far the other way: "This fixes issue #12 where f16 weights don't load".
  Neither changes an edge on Candle; the words-near rule handles both.

Not reached: the most-voted issue, #346 (AMD support, 60), is named by
neither ROCm PR (#3424, #3801), and the fused backward passes say "This
was raised in #2168, #2977, and #3011", with no keyword. Both need
matching by meaning. Age decay is left out too: the snapshot has thumbs-up
counts, not when each was given.

**Effective size.** Lines changed, weighted by class: tests and benches
0.25, examples 0.5, docs 0.25, vendored flash-attention kernels and
generated Python stubs 0, everything else 1. The median open PR is 83
effective lines, the 90th percentile 1,111, and 251 of 467 are under 100.
A stack head is sized by its own commits: #3668 is 338 effective lines
(245 of source, 187 of examples) where its diff is 2,538, and #3684 is
350. That needs line counts per file for every commit, which grew the git
fixture from 924 KB to 1.4 MB, mostly for #4110's 287 commits. The review
time uses 400 effective lines an hour, a first guess.

**Risk.** Careful files, and how many open PRs change each:

| File | PRs |
|---|---|
| `candle-core/src/backprop.rs` (autograd) | 25 |
| `candle-core/src/*_backend/device.rs` (each backend's buffers) | 19 |
| `candle-core/src/storage.rs` (device dispatch) | 16 |
| `candle-core/src/device.rs` | 11 |
| `candle-core/src/backend.rs` (the backend traits) | 9 |
| `candle-core/src/variable.rs` | 2 |
| A backend's `mod.rs`, where its ops are (left out) | 60 |

Backends are end points, but every model runs on one, so their lines count
as shared source: without that, 15 PRs that change one backend's kernels
(#2648, a CPU kernel; #4030, a Metal one) were low risk. A careful file
counts as shared source wherever it is, so a large change to a backend's
`device.rs` isn't lowered for having no shared source.

| Tier | PRs | Set by |
|---|---|---|
| High | 41 | A careful file (38); editing all three backends (6), 29 to 56 models (3) or 26 examples (1); a PR can have several |
| Medium, lowered from high | 15 | Tests and at most 50 effective lines of shared source, e.g. the conv_transpose1d backward arm (#4079, #4082) |
| Medium | 309 | Everything else |
| Low | 102 | Edits at most one end point and no shared source (71); only adds models (11); only infra (11); only docs (9) |

Medium is two thirds of the backlog, because L0 can't tell widely used
shared code from rarely used: #3723's aarch64 kernel and a change to
`Tensor::matmul` are both "shared source". The code graph (M2) gives that
reach.

The labeled set:

| PR | Tier | Why | Effective size |
|---|---|---|---|
| #4137 | low | only infra | 6 |
| #4060 | medium | 285 lines of shared source, tests | 299 |
| #4059 | medium | 429 lines of shared source, tests | 487 |
| #3741 | medium | 54 lines of shared source, no tests | 88 |
| #3723 | medium | 439 lines of shared source, no tests | 439 |
| #3722 | medium | 133 lines of shared source, tests | 133 |
| #3684 | medium | 22 lines of shared source in its own commits, no tests | 350 |
| #3682 | medium | 240 lines of shared source, no tests | 314 |
| #3668 | medium | 65 lines of shared source in its own commits, no tests | 338 |
| #3667 | medium | 1,396 lines of shared source, tests | 1,491 |
| #3666 | low | edits one model (`quantized_qwen3`) | 133 |
| #3665 | medium | 611 lines of shared source, tests | 641 |
| #3664 | medium | 218 lines of shared source, tests | 218 |
| #3482 | medium | 301 lines of shared source, tests | 301 |
| #3466 | medium | 844 lines of shared source (`candle-datasets`), tests | 844 |
| #3458 | medium | edits a second end point, the stray `gemma4` model and example | 726 |
| #3450 | medium | edits two other models and `candle-datasets` | 2,709 |
| #3325 | medium | moves four models (`gemma`, `gemma2`, `gemma3`, `quantized_gemma3`) into a new `gemma` module, which edits each | 760 |

The four backends (#3379, #3424, #3801, #3974) and the pinned-memory work
(#3216) are high through `device.rs` and `storage.rs`.

## Report and review order (M1 step 7, 2026-11-28)

`report` writes the analysis of the 467 open PRs as `index.html` (827 KB),
`report.csv` (118 KB) and `report.json` (1.7 MB), in a second once the facts
are cached. Each lane lists its PRs in review order:

| Lane | PRs | With votes | Drafts |
|---|---|---|---|
| Fast (low risk) | 102 | 14 | 8 |
| Standard | 324 | 41 | 14 |
| Careful (high risk) | 41 | 10 | 5 |

No low-risk PR is a `cpu-perf` change, so `unbatched` moves none of them
today.

Within a lane the order is votes per hour of review. Most PRs have no votes,
so most of each lane goes by review time, quick reviews first. At the top:

- Fast: #3406, a one-line docs change with one vote (its own), then #3517
  and #3506, each one vote, and #3506's cluster (#3518, #3914, #3551: three
  Qwen3-VL mask and cache fixes) right after it.
- Standard: #4053 and #3742, two CUDA kernel build fixes, each one vote and
  a minute or two of review.
- Careful: #3851 (a Metal buffer cap, one vote, 11 minutes) before #2745
  (DeepSeek V3, 16 votes, 4.3 hours), which value per minute puts second.

Where the M1 fixtures land:

| Fixture | In the report |
|---|---|
| Fused backward passes | Cluster 21, at 111-115 of the standard lane, with the evidence for each pair |
| conv_transpose1d pair | Cluster 31: #4150, #3836, #4082 and #4079 at 135-138 of the standard lane; #3920 and #3895, high risk, at 18 and 19 of the careful lane |
| #3668 stack | At 274, right after #3665, #3667 and #3723 (#3667's duplicate); #3664 is at 246 on its own, and #3666, low risk, is in the fast lane. The row says "stacked on #3664, #3665, #3666, #3667: 8 commits of its own (3 merges), +293 -139" |
| #3723 and #3667 | Duplicates (both add `vdot_laneq` and `par_chunks_mut`, the same change to `utils.rs`), and their overlap lists the three files both change |
| #3458 stray edits | "model-add also changes 6 files: candle-transformers/src/models/gemma4 (5 files), candle-examples/examples/gemma4" |

Eight titles have characters past ASCII (an ellipsis where GitHub cut a
long commit subject, em dashes, word joiners around one title). The HTML
writes them as character references and the JSON as `\u` escapes, so
neither loses them; the CSV spells them in ASCII.

## Views (M1 step 8, 2026-11-29)

The report's page now draws four views from the same 467 open PRs: the
work graph, overlap, dependency tree and reach map. Each one is folded to
about a screen by default.

**Work graph.** 195 PRs and 107 open issues have an edge: a stack, or a
`fixes` edge to an open issue. Together with duplicate clusters they form
111 connected groups:

- 65 groups are one PR fixing one issue;
- the largest group has 9 PRs;
- 272 PRs have no edge at all.

Folded, the graph shows the six largest groups in 40 nodes, then "... 105
more groups of connected work" and "... 272 independent PRs". Each fold
expands in place. In the first six:

- the conv_transpose1d work (7 PRs, 4 issues), with #3895 stacked on
  #3911 ("+7 commits");
- the fused backward passes (6 PRs with #3406, 3 issues);
- the #3668 stack: four edges, each "+8 commits", from #3664 to #3667,
  with #3723 folded into its cluster with #3667 and #3668.

The #3682 to #3684 stack ("+6 commits") is in the seventh group, one click
away.

**Overlap.** 92 views: one per cluster (36), and one per duplicate pair
inside a larger cluster.

- The fused-backward cluster is an UpSet of five. Its first intersection is
  `ops.rs`, which all five change, then `layer_norm.rs` (#3526 and #4059).
- The conv_transpose1d cluster is an UpSet of six. Its pair #4079 and #4082
  is a two-set Venn of `backprop.rs`, `cpu_backend/mod.rs` and
  `conv_tests.rs`, both closing #4064.
- #3667 and #3723 are a Venn of `quantized/mod.rs`, `neon.rs` and
  `utils.rs`.

**Dependency tree.** Folded, it shows the first five roots of each lane and
a fold: "+98 more" (fast), "+319 more, 1 high risk" (standard), "+35 more,
35 high risk" (careful). #3668 sits under #3667, the base reviewed last,
"also on #3664, #3665, #3666".

**Reach map.** The base tree's 237 end points (backends 3, examples 111,
models 123) fold into one line a crate until a PR is selected. Then only
the directories it reaches open: #3458 marks `gemma4` edited and
`qwen3-embedding` and `quantized_qwen3_embed.rs` added, with "... 110
untouched examples" and "... 122 untouched models" folded.

**Size and speed.** `index.html` grows from 827 KB to 1.48 MB:

- 630 KB is the views' data, embedded so the page opens from disk;
- 319 KB of that is the overlap views' file lists, most of them from the
  large backend PRs (#3419, #4110) in a cluster and its pairs.

Writing the report still takes about a second from cached facts.

## Topics and tabs (M1 step 9, 2026-11-29)

Topics are tags people filter the report by, from rules in
`targets/huggingface-candle.toml`. The rules were written against the whole
open backlog, 467 PRs and 547 issues, then checked by reading what each
topic caught and what no topic did.

**Labels can't carry them.** Open items have 11 labels between them (5
`dependencies`, 5 `help wanted`, 1 `bug`), so topics come from types,
paths, machines, titles and authors. Titles carry intent paths can't: of
the 104 PRs with no type, nearly all are named for what they do ("Fix flip
on non-contiguous tensors", "Reject oversized Long1 in pickle reader").

**Issues need `mentions`.** An issue has no files, and the ones about a
model name it in any spelling: "qwen3: causal_mask ...", "Qwen3 VL forward
pass ...", "DeBERTa-v2 models fail to run at F16". Matching the base tree's
model names against a title's words, alone or up to three run together
with separators dropped, finds them without a list of spellings. Whole
words only: `vit` is not in "activation", nor `phi` in "graphics".
Words also part at dashes, as checkpoints are named: of the 547 open
issues, that finds the model in 8 more ("Mistral-7b ...",
"mlx-community/gemma-2-2b-it-4bit ...", "MetaVoice-1B: fix degradation
..."). Parting at `_` as well would find 21 more, but it also made
`qwen3_5` (Qwen3.5) name Qwen3, which tagged #3837 a model bug; and at a
dot it would read "llama.cpp" and "mistral.rs", other projects, as
models. One model is named for a word: "Based" tagged #1844 ("Red Hat based
distributions") and #1918 ("based off examples") until the rules passed
over it with `mentions_not`.

**Model requests are narrow.** "support" in a title is mostly support for
a backend, an op or a dtype ("WebGPU support", "Support Conv3D"). A request
for a model ends in "support", or says "model support" or "wishlist", and
names no backend, op or dtype. Of the 107 issues the report holds, all 10
it tags this way are model requests (#1177 Model Wishlist, #2609 wav2vec2,
#2799 Siglip2, #3393 Qwen3.5, ...).

**Paths that every op touches are left out.** Adding a dtype or an op
touches `candle-core/src/quantized/`, so a path rule for quantization
caught 111 PRs, among them a string-formatting cleanup; by title it is 79.

**Inherited topics.** A PR has the topics of the issues it fixes. On
Candle that is mostly a fix whose title doesn't say what it fixes:
#3474, "fix: update broken candle-examples to rubato 2.0 API", is a
model-bug through the whisper issue it fixes. It can also mislead: #3406,
which adds a line to the README's list of libraries, says in its body that
it fixes #3011, a LayerNorm gradient issue, so it is core-training "(from
#3011)". The page says where each inherited topic came from.

**Counts.** 17 topics; the largest are `tensor-ops` (188 PRs), then
`gpu-backends` (140). 19 PRs and 3 issues have none: model changes that
neither add nor fix (`MistralConfig from json`, `Musicgen forward
implementation`), example fixes (`fix basics example`), and a few helpers.

**The page.** Seven tabs: overview, review order (one lane at a time),
work graph, duplicates, stacks, reach map, and issues with fixes waiting on
merge. Filtered to `core-training`, the review order shows 1, 33 and 17 PRs
in the fast, standard and careful lanes, the graph 9 groups and "... 33
independent PRs", duplicates 6 of 36 clusters, and issues 11 of 107.
`index.html` grows from 1.48 MB to 1.73 MB, 169 KB of it each topic's
graph and tree.

## Issues and dependency bumps (M1 step 10, 2026-11-29)

**Issues as problems.** The 107 open issues with a fix waiting on merge
are 103 problems. Three groups hold more than one issue: #1810, #3272 and
#3985 ask for Vulkan and #4110 fixes all three; #2181 and #2361 are
`sort_last_dim` on CUDA, fixed by #3955; #2255 and #2497 are ONNX MaxPool
padding, fixed by #3673. A shared fix alone isn't enough: #3615 fixes
#3095 (a slice step) and #3534 (a shape check), and #3895 fixes #3884 (a
kernel name lost in an error) and #3886 (F8E4M3 kernels unreachable), so
each solves two problems. What tells them apart is a title word few
issues use: `vulkan` and `maxpool` are each in 3 of the 547 open titles,
while `cuda`, which #3884 and #3886 share, is in 42 and `support` in 87.

**Several fixes for one issue.** 13 issues have more than one fix, often
of very different sizes: #3425 (TurboQuant) has fixes of 311 and 4,392
effective lines, #3816 of 27 and 204. #3515, Candle's vendored
flash-attention kernels being 13 months stale, has three: #3520 (21 lines,
build qwen2's RoPE tables in fp32), #3521 (361 lines, update the kernels)
and #3576 (+322 -232, also an update of the kernels, all of it vendored so
0 effective lines). Two of the three are the same update; the issues tab
puts them side by side.

**Dependency bumps.** 15 open PRs change a dependency's required version
in a Cargo manifest, 23 dependencies in all; 5 are Dependabot's. Six
dependencies are bumped by more than one PR. Four of those pairs conflict,
bumping it in the same manifest; rand's and web-sys's are in different
manifests, so both of each pair can merge:

| Dependency | PRs | Conflict in | Main now |
|---|---|---|---|
| minijinja | #4036 (Dependabot, manifests only), #4137 (2 more files) | `candle-examples`, `chat-template` | 2: both still needed |
| cudarc | #3083 (0.16.3 to 0.17.3), #3895 (0.19.8 to 0.19.9) | the workspace's | 0.19.10: past both |
| getrandom | #2857, #3379 (0.2 to 0.3) | `candle-wasm-examples/bert` | 0.2; 0.3 already in `candle-wasm-tests` |
| rubato | #2838 (0.15.0 to 0.16.1), #3474 (1 to 2) | `candle-examples` | 5: past both |
| rand | #4166 (Dependabot, 0.9.0 to 0.10.4), #2838 (0.8.5 to 0.9.0) | none | 0.9.0 in one manifest, 0.9.2 in another |
| web-sys | #4085 (Dependabot, =0.3.104 to =0.3.107), #3379 (0.3.70 to 0.3.74) | none | as before: both still needed |

#2838, "Refresh cargo dependencies", bumps 14 dependencies, and main has
since caught up with or passed 12 of them; of the others, main requires
thiserror `2` where the PR asks for `2.0.12`, and no longer lists `metal`
at all. #3738 takes symphonia from 0.6.0 down to 0.5.4, a downgrade, which the
tab names as one.

## Principle checks (M1 step 11, 2026-11-30)

Four checks, each a principle a contribution guide asks for, with the
evidence to put to the author: what a stage 2 comment will say. The
fixtures gained closed issue #3582 and the three open PRs that still say
they close it (#3610, #3624, #3646); re-recording changed nothing already
recorded. Measured on 488 open PRs, the snapshot brought up to date (22
PRs opened since 2026-11-26):

| Check | PRs |
|---|---|
| Fixes a closed issue | 8 |
| Duplicates an open PR opened before it | 59 |
| Adds an end point and edits others | 23 |
| Too large for one review (over 400 effective lines) | 112 |
| Any of them | 158, with 202 checks in all |

**Fixes a closed issue.** The snapshot held only open issues, so a PR's
closing reference to a closed one went nowhere. `snapshot` now fetches the
issues open PRs close that it lacks: 6 on Candle, with the rest of the
sync for 4 points. Eight PRs close one of them. #3610, #3624 and #3646
close #3582 (Qwen3's causal mask at batch size > 1), closed as completed on
2026-07-30, after all three were opened. #3503 closes #920, closed two
years before it was opened, and #3419 closes #2950, closed ten months
before. Numbers only named in text are not fetched, since they may be PRs:
7 such numbers are missing from the snapshot, and only one is a closed
issue (#3028, named in #3030's body); five are PRs, and one no longer
exists.

**Duplicates.** Only the later of a pair is flagged: the earlier had
nothing to duplicate when it was opened. In the fused-backward cluster,
#4059 duplicates #3526, #3613, #3724 and #3823, and #3526 nothing. Of the 81
pairs, 35 rest on an item both add, 11 on alike titles over a rare item, 10
on the same change to a file, 8 on a closing reference, 3 on shared commits,
and 14 on more than one. Some are partial: #3682, #3684 and #3741 (wasm) make
the change to `candle-core/src/cpu/mod.rs` that #3379 (wgpu) makes, so one
would conflict with the other, though the rest of each is different work;
the evidence says which file.

**Adds an end point and edits others.** 23 additions edit end points they
don't add. #3458 is the stray kind: Qwen3-Embedding with five Gemma 4 files
and its example. #3325 moves four Gemma models into a new module, which
edits each; #3379 (wgpu) and #4110 (Vulkan) edit other backends, models and
examples, and #4110 adds a model too. Most of the others edit the model
they build on, which the addition may need: #2813 (Gemma 3 vision) edits
`gemma3.rs`, and #2996 (Idefics3) `llama.rs`. File paths can't tell the
two apart; M2's references can.

**Too large for one review.** 400 effective lines, an hour at the review
rate: SmartBear's study of Cisco's reviews found reviewers find fewer
defects past 200 to 400 lines at a time. The median open PR is 78 effective
lines; 112 are over 400, 67 over 800 and 27 over 2,000. 39 of the 112 add a
model, 27 are in the fast lane. A stack head counts its own commits:
#3668 (338) is not too large, and its base #3667 (1,491) is.

On the fixtures, each check fires on exactly the PRs read as breaking it
(`tests/candle_checks.rs`). The checks tab is 58 KB of `index.html`'s
1.99 MB, written in 28 s with 25 new heads fetched.
