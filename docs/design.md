# Design

Status: draft, 2026-11-25. Grounded in
[prior art](research/prior-art.md) and the
[Candle snapshot](research/candle-snapshot-2026-11-25.md).

## Principles

1. **Impact is both risk and value.** A change that reaches 58 models is risky
   to review *and* valuable if it makes all 58 faster. Report both sides, never
   one blended number.
2. **Explain every ranking.** PRioritizer's users asked *why* a PR ranked where
   it did. Every score comes with its components and the evidence behind them
   (which functions, which models, which benchmarks).
3. **Read-only first.** The first target is a repository we don't maintain.
   Everything must work with public data plus a local clone, with no bot
   installed on the target.
4. **Deterministic first, LLM last.** Paths, commits, diffs and code references
   produce reproducible results. An LLM only handles what those can't
   (ambiguous types, perf claims written as prose).
5. **Repository knowledge lives in config, not code.** Each target repository
   gets a TOML file. This is what lets the tool generalize.
6. **Rust throughout.**

## Inputs

| Source | Data |
|---|---|
| GitHub GraphQL | PRs and issues: title, body, author, dates, state, labels, reactions, comment counts; PR files (path, status, line counts), commits, head/base refs, closing-issue references. GitHub lists at most 250 commits per PR, so the true counts are kept too |
| Local clone of the target | Code at the base commit for the dependency graph; PR diffs (with rename detection), full commit lists, blame and ancestry |
| PR bodies and comments | Benchmark blocks (format below), `Fixes` / `Closes` references |
| Target config | Where the end points are (models, backends, examples), type rules, machine classes, weights |

Ingestion is incremental. Each kind (pull requests, issues) keeps a
watermark: the latest `updatedAt` seen, once a listing has seen one. A kind
with nothing to list (no open issues, or issues turned off) is still synced,
without a watermark. A later run lists items in every
state, newest update first, and stops at the first one older than the
watermark, so it fetches only what changed, including items that closed or
merged. The watermark is the latest update actually seen rather than the time
of the run, so an item updated mid-run is caught next time instead of lost.
`snapshot --full` lists every open item again, re-checks tracked items that
left the open list, and drops the ones GitHub no longer has (deleted,
transferred, or converted to a discussion), which incremental runs never see.
It keeps the old watermark, since listing only open items misses updates to
tracked items that had already closed. Run it now and then: whether a new
reaction changes an item's `updatedAt` is also unverified, and votes feed the
value score. GitHub's listing cursors hold the last item's sort key, not a
position (verified by decoding one), so items closing or updating mid-run
can't make a listing skip or repeat others. Every run also fetches, by
number, the issues open PRs close that closed before the snapshot tracked
them, since a PR that fixes a closed issue breaks a check; once stored, they
are tracked like the rest.

## Two graphs

### 1. Code dependency graph

Answers: *if this hunk changes, what depends on it?* Built in levels, each
replacing the previous one's guesses with facts:

| Level | Method | Precision |
|---|---|---|
| L0 | Path rules from config (`candle-transformers/src/models/*` = a model) | Coarse |
| L1 | Crate graph from each `Cargo.toml` at the revision: the workspace crates each depends on, by path or through `[workspace.dependencies]` | Crate-level |
| L2 | Parse every Rust file at the revision with `syn` into items (fn, method, type, macro call), each with the paths, method calls and macros its code writes; resolve the paths through modules, imports, re-exports and crates, and a method call to the methods of its name of the types in the item's scope | Function-level, approximate |
| L3 | rust-analyzer SCIP index: exact definitions and references across crates | Function-level, exact |

**End points** are nodes the config declares as meaningful units: models,
examples, device backends. A PR's **blast radius** is the set of end points
reachable from its changed items, reported per kind, e.g. "models 58/128,
backends 2/6, examples 41/120". In labels, use buckets as nixpkgs does
(`reach-models: 51-100`).

Other languages: Lean comes first (M4), where L1 is the module graph its
`import` lines give exactly, then Python (M6), because most of the Hugging
Face backlog is Python. SCIP indexers exist for several languages, and
tree-sitter can stand in for `syn` at L2.

### 2. Work graph

Nodes are PRs and issues. Edges:

| Edge | Detected by |
|---|---|
| `fixes` | GraphQL `closingIssuesReferences`; a fixing keyword (fix, close, resolve, address, toward, part of, implement, requested) before an issue's number in the same sentence of the body or a commit headline, unless a negation near them says otherwise; a keyword in a heading or label over a list of references; an issue named in the title. On Candle the text alone finds all 101 of GitHub's closing references, and 28 more edges to open issues, one of them wrong |
| `stacked-on` | PR B holds PR A's commits, matched by exact SHA **or** `git patch-id` (survives rebases), and has commits of its own. A base keeps moving after a stack is cut (#3668 holds 8 of #3667's 10 commits), so B may hold just half of A's commits, if that is at least two. If each holds the other this way, they only share history. Base branches are not compared: on Candle every stack targets `main` from a fork |
| `overlaps` | Both PRs change the same item: a function, method, type or macro call, from parsing both sides of each Rust file's diff with `syn` (L2); or a Lean declaration, from finding each side's commands where they start (M4 step 7). PRs that share commits are not compared, since the same commits merge cleanly; nor are two PRs stacked on one base, whose own work may still overlap (Candle has none). Predicts merge conflicts: of sampled Candle pairs that each merge cleanly onto `main`, 17 of 65 sharing an item conflict with each other, against 3 of 63 sharing only a Rust file and 2 of 25 sharing only other files, so a shared file alone (L0) is not an overlap |
| `duplicates` | Both hold the same commits, by SHA or `patch-id`, with neither stacked on the other and besides those of an open PR both are stacked on (the same fix submitted twice); both close the same issue (#4079 and #4082 close #4064); both add the same item (#3526 and #4059 add `RmsNorm`'s `bwd`); both make the same change to a file, compared line by line with each line's words sorted (#3741 repeats #3682's `cpu/mod.rs` change with `any(...)` reordered); or alike titles over a rare item: IDF-weighted word overlap of at least 0.25, and a shared item at most 4 open PRs change. For these and for overlaps, a renamed file is at both its old path, where a PR that edits it in place has it (#3325 moves `quantized_gemma3.rs` and adds the `clear_kv_cache` that #3363, #3439 and #3709 add in place), and its new one, where a PR that adds the file has it. Titles alone pair template titles ("candle-onnx: Implement X operator") over the ONNX dispatch function; bodies and embeddings are left for later |
| `supersedes` | A's changed items are a superset of B's, with tests at least as complete |
| `series` | Connected components of `stacked-on`. Author and branch prefix are not required: 4 of Candle's 13 stacks are built on another contributor's PR |

Clusters are connected components over `duplicates`. Overlaps don't join
them: through one CPU kernel both edit, the fused backward passes would join
the pinned-memory work, and through `Tensor::backward` 25 PRs would join. A
cluster is a family of shared work rather than one PR and its copies: on
Candle, the conv_transpose1d pair sits in a cluster of six with three PRs
that each make the same non-contiguous kernel fix in `conv1d`.

## Scores

Each score is shown with its parts. Weights are config values, and M8
calibrates them against measured regression history.

**Effective size.** Lines changed, weighted by the class of their file:
source 1.0, tests 0.25, examples 0.5, docs 0.25, generated or vendored code
0; a file in several classes takes the lowest weight. For a stacked PR, only
its own commits count, the lines they change summed per file. That turns
#3668 from 2,538 effective lines into 338. Shown with an estimated review
time, as gitStream shows one, at a configured rate (400 effective lines an
hour, a first guess).

**Risk.** Blast radius x effective size in shared code x coverage gaps x
regression history of the touched area. Shown as a tier (low / medium / high)
plus its parts. M1 has L0 reach, effective size and tests; coverage gaps
(M7) and regression history (M8) join later. *Shared source* is source in no
end point (except an addition's registration), in an end point other code
runs on (Candle's backends), or in a careful file. A test is any change to
a file under the tests class's paths, or to a Rust item in a `tests`
module. The rules, judged like size on a stacked PR's own commits (whose
renames and test modules are left out, since facts describe the whole
diff):

- *High:* changes a careful file (autograd core, device dispatch, a
  backend's device layer), or edits at least 10% of a kind's end points and
  at least three. Renaming a file out of an end point edits it.
- *Medium, lowered from high:* the nixpkgs criticism applies, so a small,
  well-tested fix to widely used code isn't high just because of where it
  is: with tests and at most 50 effective lines of shared source, high
  becomes medium.
- *Low:* only adds end points (a new model and its registration); or has
  only infra and docs types and at most 50 effective lines of shared
  source; or edits at most one end point and no shared source.
- *Medium:* everything else. On Candle that is two thirds of the backlog,
  because L0 can't tell widely used shared code from rarely used; M2's
  reach can.

**Value.**

- *Measured performance:* the sum over benchmark entries of speedup x the
  models it reaches. For performance PRs, the blast radius is the value.
- *Demand:* thumbs-up on the PR plus those of the open issues it fixes
  (M1). Later, across duplicate issues and with age decay, which needs when
  each thumbs-up was given; the snapshot has counts.
- *Unblocking:* number of PRs stacked on it and issues it closes.

**Coverage.** A matrix of machine classes the PR touches (from paths and `cfg`
attributes in the diff, e.g. `target_arch = "aarch64"`) against the classes
that have benchmark or test evidence. A gap is a class that is touched but not
measured.

## Review order

1. **Collapse clusters.** Each duplicate cluster becomes one item with its
   duplicate pairs and their evidence. Within a pair, one PR is chosen
   (superset of changed items, best tests, most recent activity) and the
   other is listed as "fold into" or "superseded by".
2. **Order stacks.** Topological order: bases first; heads show the
   incremental size.
3. **Assign lanes,** following bors rollups and nixpkgs `staging`:
   - *Fast lane:* low risk (new models, infra, docs). Can be reviewed in
     batches.
   - *Standard lane.*
   - *Careful lane:* high risk (new backends, autograd core, dispatch).
   - Performance PRs are never batched, because they need isolated
     measurements.
4. **Within a lane,** sort by a score: value over review time.

M1 (step 7) does all of this except choosing within a pair: a cluster's
members are listed together in each lane, after the first of them, with the
evidence a reviewer needs to choose. Value per minute is votes, own and
inherited, per hour of estimated review, counting at least a minute; equal
value goes to the quicker review, then the older PR, and drafts go after
ready PRs unless a rule below takes them ahead. A PR comes after its bases
in the same lane, so a valued head pulls its bases forward, and a base says
which PR it comes before. Types in `[lanes] unbatched` (Candle's `cpu-perf`) never go to the
fast lane. On Candle 402 of the 467 open PRs have no votes, so most of each
lane is ordered by review time, quick reviews first; and a PR with one vote
and a minute of review (#3851, a Metal buffer cap) comes before one with 16
votes and four hours (#2745, DeepSeek V3), as value per minute says.

M3 step 6 replaces value per minute with a score, `(1 + votes)^a x (1 +
conflicts)^b / hours^c`, the exponents in the target's `[rank]` (1 by
default; Candle squares votes). Conflicts are the open changes a change
conflicts with, by `git merge-tree`: a small change that many others
conflict with is reviewed early, since merging it settles what they share.
One is added to each count, so a change with no votes is no longer last:
measured 2026-12-04 on Candle, the first places of the standard lane went
to fixes of a few minutes that conflict with 9 to 12 others (ONNX ops,
convolutions and their backward passes), and voted changes of an hour or
more moved down. M2 step 2 adds a third factor, `(1 + copies replaced)^d`:
the copies of repeated code a change replaces with a shared version, so an
extraction such as #2346's `masked_fill` (11 copies) is reviewed early, as
merging it leaves less to keep in step.

M4 step 6 adds a fourth lane, *waiting*, for a target that says what makes a
change not ready for review (`[lanes.waiting]`): a draft, or a label such as
Mathlib's `awaiting-author` or `blocked-by-other-PR`. A waiting change goes
there whatever its risk, and its row says why, so the other three lanes
hold only what can be reviewed now. A target that says nothing has no
waiting lane, and drafts go last in their lanes as before.

## Type taxonomy (Candle config)

Assigned by rules in the target config. A PR can have several types; the LLM
only breaks ties the rules leave open, and only above a confidence threshold,
as VS Code's classifier does. Each type is a list of rules and applies when
any of them matches. A rule sets one or more conditions, all of which must
hold: changed files matching `paths` (`any` or `all` of them, optionally only
new or only existing files), `adds` (the PR adds an end point of a kind: one
the base tree lacks), and `title` (a regular expression).

`adds` turns "a new model" and "a new backend" into one rule each. It also
reports what else the PR changes besides the addition and its registration,
which is how #3458 shows up as a model-add that edits Gemma 4.

| Type | Rule |
|---|---|
| `model-add` | Adds a model end point; may also edit `models/mod.rs` (registration). Anything else is reported as also changed |
| `model-change` | Every file is an existing file under `candle-transformers/src/models/**` or `candle-examples/examples/**` |
| `backend` | Adds a backend end point: a new `candle-core/src/*_backend` directory |
| `op-kernel` | Any file in `candle-core/src/{op.rs,cpu,*_backend,quantized}`, `candle-kernels`, `candle-metal-kernels`, `candle-flash-attn*`, `candle-nn/src/ops.rs` or `candle-nn/src/attention/cpu_flash` |
| `cpu-perf` | Any CPU kernel file, and a title that claims a speedup or names an optimization (`1.9x`, `14%`, `faster`, `optimize`). Bodies are not read: PRs of every type quote benchmark numbers there. [Machines](#machines) (aarch64, x86_64, wasm32, cuda, metal, ...) show beside the types |
| `autograd-training` | Any of `candle-core/src/backprop.rs`, `candle-nn/src/{optim,var_map}.rs`; or `backward` in the title, since backward passes for fused ops live in shared files such as `ops.rs`. A rule on function names in the diff was measured and is not needed: of the 38 open PRs whose non-test code changes a `bwd`, `backward` or `*_grad` function, these rules already catch 34; the rest are three backends implementing the trait and a cumsum op |
| `onnx` | Any file in `candle-onnx/**` |
| `datasets` | Every file in `candle-datasets/**` |
| `infra` | Every file in `.github/**` or a `Cargo.toml`; or a `Cargo.toml` change titled as a bump (`Bump ...`, `(deps)`) |
| `docs` | Every file in `candle-book/**` or a `*.md` |

Types describe the area a PR touches, not its intent: "build fix", "refactor"
and "memory" are not types. On Candle's open backlog 22% of PRs get no type;
nearly all are small changes to core tensor code, `candle-nn` layers or
example helpers, which go to the standard lane.

## Topics

Types drive the mechanics (risk, lanes); **topics** are for people. A topic
is a tag such as "add-model", "model-bug" or "core-training" that someone
follows, and the report counts PRs and issues per topic first and filters
every tab to the topic chosen. An item can have several topics, and issues
have them as well as PRs, so a filter shows the problems in an area next to
the work on them.

Topics are rules in the target config, like types: a topic applies when any
of its rules matches, and a rule's conditions must all hold. Conditions:
`kind` (`change` or `issue`), `types` and `machines` (a PR has one of
them), `paths` (a PR changes a matching file), `title` and `title_not`
(regular expressions), `labels` and `authors` (in any case), and
`mentions` (the title names an end point of a kind as its path ends,
written in any of the usual ways: "Qwen3 VL", "qwen3-vl" and "qwen3_vl" all
name `models/qwen3_vl`, and "whisper-large-v3" names `models/whisper`.
Words part at dashes, as checkpoints are named, but not at `_`, which joins
an identifier (`qwen3_5` is Qwen3.5, and `clip_grad_norm` is no CLIP), nor
at a dot ("llama.cpp", another project, names nothing)).
`mentions_not` passes over end points named for an ordinary word: Candle
has a model called Based, but titles say "Red Hat based". That is how an
issue about one model is found without labels: "qwen3: causal_mask ..." is
a model bug. Words in titles carry intent, which paths can't: a
fix, a refactor, a speedup.

**A PR has the topics of the open issues it fixes**, as it has their votes,
and says where each came from ("model-bug (from #3505)"). An issue counts,
and is shown, under its own topics and those of the PRs that fix it, so
filtering to a topic shows the issues its work fixes.

A target with no topics gets one per type. Topics no item matches drop out
of the counts, so a config can list topics ahead of the work. Candle has
almost no labels on open items (5 `dependencies`, 5 `help wanted`, 1
`bug`), so its topics come from types, paths, titles and authors; a
repository that labels its work can map labels to topics instead. Proposing
topics from the data (labels in use, recurring title words, clusters and
series such as "f16 KV") comes with other repositories, from M4 on.

Candle's 17 topics, from the areas its maintainers and contributors work in
(measured 2026-11-29 on 467 open PRs and the 107 issues they fix; PRs and
issues):

| Topic | What | PRs | Issues |
|---|---|---|---|
| `tensor-ops` | The tensor and its ops on the CPU: most untyped changes | 188 | 55 |
| `gpu-backends` | CUDA, Metal, ROCm, WebGPU, Vulkan; new backends | 140 | 32 |
| `quantization` | Quantized types, GGUF and GGML, by title: nearly every op change also touches `quantized/` | 79 | 19 |
| `nn-layers` | `candle-nn`'s layers, activations and attention | 69 | 18 |
| `model-abstraction` | What models share: generation, sampling, KV caches, var builders, MoE, AutoModel | 68 | 17 |
| `core-training` | Gradients, backward passes, optimizers, losses, datasets | 51 | 11 |
| `performance` | Speed and memory on any machine | 51 | 10 |
| `weight-formats` | Reading and writing weights: safetensors, GGUF, pickle, npy | 47 | 13 |
| `model-bug` | A model change that fixes something, or a title naming a model and a fault; an issue naming a model | 44 | 19 |
| `robustness` | Panics, overflow, unsound APIs, untrusted input | 42 | 14 |
| `add-model` | A PR that adds a model; an issue asking for one | 41 | 14 |
| `onnx` | `candle-onnx` | 33 | 13 |
| `build-and-ci` | Workflows, builds, linking | 26 | 10 |
| `wasm` | WebAssembly | 20 | 6 |
| `docs` | Docs, the book, typos | 15 | 4 |
| `dependencies` | Dependabot and other bumps | 9 | 0 |
| `code-structure` | How the code is organized: refactors, moves, renames | 6 | 0 |

19 PRs and 3 issues have none: model changes that neither add nor fix
(`MistralConfig from json`), example fixes, and a few helpers.

## Machines

A machine is what code can be specific to: an architecture or an
accelerator. The target config defines each one (`[machines.<name>]`) by cfg
predicates and paths. A PR is specific to a machine when it changes a file
under one of the paths, or a Rust file whose added or removed lines name the
machine's predicates (outside `not(...)`) and no other machine's. A file
that names several machines selects between them, as device selection and
SIMD dispatch do, and that code is for all of them. This needs the diff, so
it comes from the local clone.

Candle's machines are `aarch64`, `x86_64` and `wasm32`, by `target_arch`,
`target_feature` and the per-architecture files (`cpu/neon.rs`,
`quantized/avx.rs`, ...); `cuda` and `metal`, by feature and by backend and
kernel paths; and `rocm` and `wgpu`, by feature alone, since main has no
such backend yet. `mkl` and `accelerate` are not machines: they choose a
BLAS, and every example names both. The rule misses intent that only the
title states: #3741 fixes the wasm32 build by gating kernels on `avx2` and
`neon`, and so names no single machine. Finer classes (`x86_64-avx512`) can
be separate machines when the coverage matrix needs them.

## Machine coverage and benchmark blocks

The config maps concrete machines (e.g. "MacBook Air M1") to a
[machine](#machines), so benchmark results land in the coverage matrix.

Benchmark evidence comes from a fenced block in the PR body or a comment, so
the coverage matrix doesn't depend on parsing prose:

````markdown
```impact-bench
[[bench]]
model = "Qwen3-0.6B Q4_K_M"
machine = "MacBook Air M1 8GB"
backend = "cpu"
threads = 4
metric = "prefill tok/s, 512 tokens"
before = 100.0   # illustrative numbers
after = 120.0
```
````

Until projects adopt the block, an optional LLM pass pulls claims from prose
("prefill up to 1.9x") into the same structure, marked as *extracted* rather
than *declared*.

## Bugs raised

1. **Declared:** `Fixes #N` / `Fixes: <sha>` in merged PRs and commits.
2. **Inferred (SZZ):** for each merged bug-fix PR (closes an issue labelled as
   a bug, or classified as a fix), `git blame` the lines it changed at its
   parent commit. Map the commits that introduced them to their PRs.

Outputs:

- regression rate per area and type, which calibrates the risk weights;
- per PR, "touches code with N prior fixes" (hotspots, as CodeScene does).

## Graphical interface

Tables rank the backlog; pictures show how it hangs together. The page is a
row of tabs at the top, one subject each, rather than one long scroll:

| Tab | Holds |
|---|---|
| Overview | The PRs and issues of each topic, largest first, each linking to its review order; lanes, risk, stacks and duplicates at a glance; how to read the report. Fits one screen |
| Review order | A table per lane, one lane at a time |
| Checks | Each principle check with the PRs that break it, in review order, and the evidence: fixes a closed issue, duplicates an open PR opened before it, adds an end point and edits others, copies existing code (each item it adds, linked to the code it is like, and that code's family and shared version), too large for one review |
| Work graph | View 1 below |
| Duplicates | The overlap of a cluster or pair (view 2), and every cluster with its evidence |
| Stacks | The dependency tree (view 3), and the series |
| Reach map | View 4 |
| Issues | Open issues with fixes waiting on merge as problems: the issues on the left and the PRs that fix them on the right, smallest first, each with its size, lane and place |
| Dependencies | Every dependency an open PR bumps in a Cargo manifest, those bumped by several PRs first, with what main requires now |

Under the tabs, the topic filter applies to every tab at once: the tables
show only the topic's rows, clusters, series and issues, with "12 of 102"
counts, and the views show the topic's work graph and tree, built in Rust
for each topic. A PR chosen in any tab, or found by number or title, stays
chosen in the others; choosing one outside the topic drops the filter. The
tab, topic, lane and PR are kept in the URL
(`#tab=graph&topic=core-training&pr=3668`), so a view can be linked from an
issue or a chat. A link to a row (`#pr-3668`, `#issue-4064`) or a cluster
opens its tab, and step 8's `#pr=3668&view=tree` still works. Without
script, the tabs are sections of one page.

The filter takes one topic at a time. Several at once would need the folds
of every combination, or folding in the page, and the views' folds are
decided in Rust, where they are tested.

**Issues are counted as problems.** Several issues can report one problem:
#1810, #3272 and #3985 all ask for Vulkan, and #4110 fixes the three. Issues
are one problem when a PR fixes both and their titles share a word that at
most one title in a hundred holds (at least three, among few titles):
`vulkan`, or `maxpool`. Words any title might use ("the", "fails",
"error") never count, since among few titles counts can't tell them
from rare ones. A word every area uses (`cuda`, `support`) only says
two issues are near each other, and one PR can close issues that are not
one problem: #3615 fixes a missing slice step and a shape check, two. So
"fixes 3 issues of this one problem" and "solves 2 problems" say what a
PR is worth, and the issues tab counts issues: with a topic chosen, a
problem shows and counts only its issues of that topic, so the counts
agree with the overview's. A problem's fixes are listed smallest first, by effective
size; when some lines count for less than source, the raw `+322 -232` and
the classes come along, since "0 lines" alone would hide a vendored kernel
update.

**Dependency bumps can conflict.** Two PRs that bump a dependency in the
same manifest change the same line, so one is merged and the others
rebased or closed; in different manifests both can merge, though the
manifests may then ask for different versions. Each group says which:
#4166 and #2838 bump rand in different manifests, so they don't conflict.
Bumps come from the manifests themselves, a `Cargo.toml` at the merge base
and at the head, so a person's bump counts as Dependabot's does: #4036
(Dependabot) and #4137 both take minijinja from 2 to 3, and #4137 changes
two files besides the manifests, the code the new version needs. Main's
requirement now says whether a bump is still needed ("main has 0.19.10,
past this already"), in the bump's direction: a downgrade is past only
when main is older still.

**Checks say what to ask the author.** Each is a principle a contribution
guide asks for, with its evidence, and each row lists the ones its PR
breaks. A PR that says it fixes a closed issue may no longer be needed:
#3610, #3624 and #3646 all close #3582, closed as completed after they were
opened, and #3503 closes #920, closed two years before it was opened. Only
the later of a duplicate pair is flagged, as the earlier had nothing to
duplicate when it was opened. An addition that edits other end points shows
them: #3458 adds Qwen3-Embedding and edits Gemma 4's model and example.

**Ellipsis is how each view stays readable.** Candle has 467 open PRs, and
most have no edges at all. Every view collapses what is uninteresting into a
labeled ellipsis node that says what it hides ("... 4 PRs", "+12 more, 3
high risk", "... 117 untouched models") and expands in place on click. The
collapsed state is the default, sized to fit one screen; nothing is ever
dropped, only folded.

**1. Work graph (DAG flow).** Nodes are PRs and issues that have at least
one edge. Directed edges only: `stacked-on` (base to head), `series` and
`fixes` (PR to issue). Laid out in layers from left to right in merge order,
so bases come first and issues sit in the last column, where their
thumbs-up visibly flow back along `fixes` edges. A node shows its types, risk
tier (color plus a letter, never color alone), incremental size and votes;
a `stacked-on` edge is labeled with the head's new work ("+8 commits").
`overlaps` and `duplicates` are symmetric, so they are not edges here, which
keeps the graph acyclic: a cluster is drawn as a box around its members. The
layout still breaks cycles, in case bad data creates one. Ellipses:

- a chain of more than three PRs, each with one base and one head, folds
  to its two ends and "... N PRs";
- a node with more than five children shows the five most valuable (the
  most votes, then the earliest in review order) and "+N more", which also
  holds the PRs stacked only on those it folds and counts the high-risk
  ones it hides ("+12 more, 3 high risk");
- a cluster shows its members that have other edges, or else its most
  valuable member, and the rest fold into "+N in the cluster"; choosing the
  PR to keep is left to a reviewer;
- connected groups are shown largest first, until about 40 nodes; the
  rest fold into "... N more groups of connected work";
- PRs without edges are one node, "... N independent PRs", that opens the
  tables.

On Candle, folded, that is six groups and 40 nodes of the 302 PRs and
issues with edges.

**2. Overlap (Venn, then UpSet).** For a cluster, and for each duplicate
pair in a larger cluster; later, any PRs selected together. Each PR is a
set; the elements are files at L0, then hunks once diffs are fetched and
functions from M2. Two or three PRs are an area-proportional Venn (Euler)
diagram: each circle's area is the lines its PR changes, and each pair of
circles overlaps by the lines they change in common (in each shared file,
the fewer of the two). Two circles overlap exactly; three as nearly as the
pairwise distances allow. Past three sets a Venn is unreadable and can't be
area-proportional, so four or more become an UpSet plot: a matrix of the
intersections, those of several PRs first, then by size, with a bar for
each. Clicking a region or a column lists its files, with the lines each
PR changes in them and links to the diffs. Intersections past the first
ten fold into "... N more intersections".

**3. Dependency tree.** The whole backlog as one indented, collapsible
tree, like a file explorer or `git log --graph`: every open PR appears
exactly once. Roots are PRs with no open base, grouped by lane in review
order; children are the PRs stacked on them; the issues a PR fixes are tags
on its row. A tree can't draw several parents, so a PR stacked on several
bases (#3668 on four) sits under the one reviewed last, in its own lane if
it can, with "also on #3664, #3665, #3666". Subtrees deeper than three or
wider than five fold. Review order already puts the most valuable first, so
the first five stay visible, and the fold counts the high-risk rows it
holds ("+319 more, 1 high risk").

**4. Reach map.** The code as a tree: crate, directory, end point. A
selected PR marks the end points it adds (+) and edits (~); from M2, also
those it reaches through code (>), each with the way: "Block::forward uses
LayerNorm::forward, which uses layer_norm". End points the base tree lacks, those
the PR adds and those it edits that the base has since removed or renamed,
are placed in the tree for it. Untouched subtrees fold ("... 117
untouched models"), so a PR's blast radius reads at a glance: "models 58/123"
is 58 marked leaves in an otherwise folded tree.

**How it is built.** `report` writes `report.json` (items with types,
topics, reach, size, votes, tier, lane and place; edges with their
evidence; clusters; stacks; counts per topic), `report.csv`, and
`index.html`. Step 7's tables are rendered in Rust, so they need no script
and are the views' table equivalent; each row says the topics it is shown
under, and the script hides the rest. What each view holds and folds is
decided in Rust too (`views`), from the report, for the whole backlog and
for each topic, and tested against the fixtures. The page carries that as
JSON,
and a script in the page draws it as SVG and lists. A page opened from disk
can't fetch a file beside it or load an ES module, so the data and the
script are both in the page, and the views open from disk, from Pages or
offline. The views use only the report, so they work unchanged for every
target and source, including mailing-list series (M10). There is no server,
no build step and no library: the layered layout is drawn by hand (layers
by longest path, long edges routed through a slot in each layer they cross,
order within a layer by the mean place of each node's neighbours), as are
Venn, UpSet and the trees. elkjs, the candidate for layout, was not needed
at Candle's size, where a folded group has at most a dozen nodes. Text
from the source only ever becomes text in the page, never markup. Each view
has a table or list equivalent for screen readers, and it respects the
system's dark mode.

In stage 2 the same data feeds PR comments: GitHub renders Mermaid diagrams
in comments, so a comment can show the PR's own stack and overlaps as a small
graph without hosting an image.

## GitHub integration

| Stage | Runs where | Output | Needs |
|---|---|---|---|
| 0 | Local CLI | SQLite snapshot, static HTML report, CSV/JSON | A token with public read access |
| 1 | Scheduled GitHub Actions workflow in this repo | Report on GitHub Pages; a Projects v2 board on your account with custom fields (Lane, Place, Risk tier, Votes, Review hours, Types, Topics, Checks, Cluster, Stack, Machines) | A personal access token or GitHub App token stored as a secret; the default `GITHUB_TOKEN` can't write to projects |
| 2 | GitHub App installed by the target's maintainers (opt-in) | One updated comment per PR (reach, overlaps, stack position, coverage gaps, the principle checks it breaks); labels; a check run | A webhook endpoint |

Projects v2 accepts PRs and issues from other organizations through the
`addProjectV2ItemById` mutation, so stage 1 works without any access to the
target repository.

**Decision: no Lambda or server until stage 2.** Polling is the only option
anyway: webhooks need something installed on the target, which we don't have.
A cron workflow in GitHub Actions is the poller and costs nothing for public
repositories. It also suits the heavy step (cloning and indexing Candle with
rust-analyzer) better than a function with a 15-minute limit. Stage 2 needs an
HTTP endpoint; in Rust that is an `axum` service, deployable as a container or
via `cargo-lambda`.

**Gotcha:** GitHub disables scheduled workflows in public repositories after
60 days without repository activity. The snapshot and the work clone (42 MB
on Candle, compressed, since the work clone keeps only what its heads reach
beyond main; 62 MB while it copied the clone's objects) are kept in the
Actions cache rather than committed: binary and daily, they would grow the
repository without bound. Committing the day's counts instead keeps the
workflow alive and gives a history of the backlog (M3 step 4).

## Related work

The report answers for the backlog as a whole. An author, or an agent
about to open a pull request, needs one answer quickly: what open work
does this touch? `related` gives it, for a branch of a local clone or for
open pull requests, as text or as JSON (`--json`).

A branch is checked as the pull request it would open: its commits since
the merge base with the revision, and its diff, are a change numbered 0
that goes through the report like any other. So it is placed in a lane,
scored, given a risk tier, checked, and compared with every open pull
request for conflicts (`git merge-tree`), duplicates, overlaps and reach.
Its title and body are what GitHub fills in: the commit's subject, or for
several commits the branch's name, and the commit messages, where
"Fixes #12" links #12 as GitHub would; `--title` and `--body` give the ones
it will have. A branch whose head is already an open pull request's is that
pull request. A pull request's own branch with commits on top of its head
(the same name, and its head in the branch's history), or one given a new
title or body, is checked in that pull request's place, so its own pull
request isn't other work to it: it is that pull request but for its
commits, with its title, body and age unless given, its author, labels,
votes and draft state, and the issues GitHub links it to unless given a
body. The heads of the pull requests it may be are fetched first, as the
report would, if the work clone lacks them.
A branch is no pull request, so its facts and merges aren't cached in the
snapshot.

Every relation is already in the report; `relations` puts them by pair,
weightiest first: one is stacked on the other, they look like the same
work (with the evidence), they conflict (in which files), they fix the
same issue, they change the same items, or they bump the same dependency
(in the same manifest, which conflicts). For each change asked about,
`related` says where it would be placed and what it would be told (its
checks, size, reach and blast radius), then each open pull request it
relates to, those it relates to most weightily first and then in review
order, with its lane, place, votes and review time.

`--instead-of N` checks #N's head as if #N weren't open yet: opened when
#N was, titled from its branch as GitHub would, and without #N's title,
body, votes, labels or links, what its author would have been told before
opening it. That is
how the command is measured on the backlog's duplicates.

## Merging together

A maintainer with an hour to merge needs more than an order: which pull
requests can go in together, and in what order, without opening each.
`together` says it for a lane's first few pull requests (`--lane`, 12 by
default, `--first N`), a topic's first few in review order (`--topic`),
or chosen ones, as text or JSON; with none of these it plans each lane.
The report's page holds a plan for each lane and each topic with two or
more pull requests, in the "Merge together" tab; neither considers a pull
request in the waiting lane (M4 step 6).

A plan considers the pull requests and keeps out those that can't merge:
drafts, those that wait (chosen by number, or with `--lane waiting`), and
those that conflict with the revision, which need a rebase first. Of the rest it chooses the set whose scores sum highest, so that it
holds the most value per hour of review as the order does, such that no
two in it conflict or look like the same work, and one stacked on others
is in it only with all of them. The set is found by branch and bound,
highest score first, so the first set found is the greedy one; past
200,000 steps the best found so far is kept, filled out with any that
still fit. The set is ordered for merging: each pull request after those
it is stacked on, and otherwise in review order.

Pairs that each merge cleanly can still conflict three at a time, so the
set is then merged with `git merge-tree` onto the revision, one pull
request at a time in its order, each into the merge of those before it,
as a merge commit of both, so that one stacked on another merges from it.
One that conflicts is left out with the files, as is any stacked on it,
and one whose head isn't in the work clone is left out unmerged; then the
set is chosen again without them, as one they kept out may now fit, until
it merges. If the plans can't be made, as with git older than 2.38, the
report warns and the rest of it stands. Every pull
request left out says why: a draft, conflicts with the revision, the same
work as one merged (named), conflicts with one merged (named, with the
files), stacked on one not merged, conflicts once merged with those
before it, or not fetched. Last, the open pull requests not considered
that conflict with one in the set, with the files, then need a rebase.

The tab draws the plan chosen: the set in merge order on the left and the
rest on the right, each node as large as its score, with an edge for each
relation between them: conflicts, the same work, stacked on (an arrow from
the base), and changing the same items, which is drawn only for the pull
request chosen, since such pairs merge cleanly and there can be many. Below
the drawing, the plan is written out, as it is without script.

With `--branch NAME`, `together` makes its plan's set a branch of the
clone, a merge commit per pull request, by number, each after those it
is stacked on: what a fork of the target holds (M5 step 1). With
`--build`, the branch must pass the target's `[fork]` steps, and a pull
request whose merge first fails one is left out (M5 step 2), and with
`--sandbox`, the steps run in containers (M5 step 3). For a target with
a sandbox, the daily workflow builds each lane's plan so, and `report
--built` shows how each built with its plan (M5 step 4).

## LLM use (optional, last)

- Only where rules can't decide: ambiguous types, perf claims written as
  prose, one-paragraph cluster summaries.
- Called over HTTP from Rust; provider chosen later.
- Results cached by (item, head SHA), so a PR is processed again only when it
  changes.
- Every LLM-derived field is marked as such in the output.

## Rust architecture

Start as one crate with modules. Split into a workspace when boundaries
settle.

| Module | Responsibility |
|---|---|
| `config` | Load and validate the target's TOML. Fail if a configured path doesn't exist in the repository, as Rust's `tidy` checks `triagebot.toml` |
| `model` | `Item`: the source-neutral record every later stage reads |
| `github` | GitHub GraphQL, paginated and incremental; converts to `Item` and keeps its raw shapes private. A mailing-list source (M10) sits beside it |
| `fixtures` | Frozen `Item`s for tests, written as ASCII-only JSON |
| `store` | SQLite snapshot: items, labels, files, commits, closing references, sync watermarks, and a cache of facts and merges from the work clone; later edges and scores. Items are normalized, so they can be queried directly |
| `snapshot` | Incremental sync from the source into `store`, and the closed issues open changes close |
| `repo` | Git: the base tree, and the work clone (a bare repository beside the snapshot that PR heads are fetched into, so the user's clone is only read; it borrows the clone's objects through git alternates, but keeps in one pack of its own what its refs reach beyond the revision, so that a head built on a branch rewritten since keeps its history; it drops closed PRs' heads, and refs that reach what no clone has, to fetch them again). Facts per PR: commits with `patch-id` and line counts per file, files with rename sources and a fingerprint of their change, the items each Rust file's diff changes and adds, cfg predicates, and the bumps of each Cargo manifest with what the revision compared with requires now. Later blame |
| `manifest` | Cargo manifests: the version each dependency is required at, in every dependency table, and the bumps between two manifests |
| `items` | Rust items and their line spans, from `syn`: what each changed line belongs to; and each item's tokens, names replaced, for `repeats` |
| `repeats` | Repeated code at the revision: families of items that are near-copies in different files, grouped by type, with the shared version where there is one; and what each open change does to it, the copies it adds and those it replaces |
| `local` | Facts for a set of PRs: fetches the heads the work clone lacks, and the tip of each other branch PRs land on, each run; reads each PR's facts from the branch it lands on, in parallel, and caches them by head and the commit compared with, carrying them to a later commit of the branch while their merge base and the manifests they read there stay the same |
| `classify` | Types from the config's rules; L0 reach: which end points a PR's files fall in, and which of them it adds (with facts, also the end points renamed files leave); machines |
| `topics` | Topics from the config's rules, for PRs and issues: tags people follow and filter the report by |
| `codegraph` | Levels L1 and L2 at the revision: the crates from the manifests, each item and the items its code names; each change's blast radius, the end points reached from the items it edits, each with its way. L3 (SCIP) later. A tree with a lakefile at its root is Lean's, and goes to `leangraph` |
| `leangraph` | Level L1 for Lean: each `.lean` file a module, which imports the modules its header names, tests left out; a change's blast radius, the end points of the modules that import those it edits, directly or not, each with its way, and how many modules those are |
| `workgraph` | Edges: stacks (with each stack's own commits and lines per file) and series; overlaps, duplicates with their evidence, and clusters |
| `fixes` | `fixes` edges: closing references from the source, and what titles, bodies and commit headlines say |
| `problems` | Issues that are one problem: they share a fix and a rare word in their titles |
| `scores` | Each with its parts: votes, own and through `fixes`; effective size; the risk tier. Later value and coverage |
| `order` | Lanes from the risk tier; review order within each lane: a score of votes, conflicts and copies replaced over review hours, bases first, clusters together |
| `conflicts` | `git merge-tree` of each change onto the revision (or the branch it lands on) and of pairs that land on one branch and change a file in common where the lines they change touch (the rest merge cleanly: found by sweeping each file's changed line ranges, from the diff git's merges use), in a temporary object directory, cached in the snapshot by what each merge depends on (a change's head and merge base, what the revision holds where it works, and the revision itself where it lacks a path the change's base has, since git looks for where it went), so a revision that moves on merges again only where it meets a change |
| `checks` | Principle checks per open change, each with its evidence: fixes a closed issue, duplicates an open change opened before it, adds an end point and edits others, copies existing code, too large for one review |
| `report` | The report, built once: text for `analyze`; static HTML, CSV and JSON for `report` |
| `project` | Projects v2 sync: each open PR of the report as an item on a board, with its fields; creates the fields the board lacks, adds and archives items, and writes only what changed |
| `views` | What the page's views show and fold: work graph groups, Venn and UpSet regions, the dependency tree and the code tree for the reach map; the graph and tree again for each topic |
| `site` | The targets the daily workflow runs once each, and the site it publishes: each target's report in a folder of its own, and a page listing them at the root |
| `history` | The backlog's history: a day's counts of open PRs and issues, each lane and each check, as a row of a CSV |
| `relations` | The report's edges by pair, weightiest first, and what `related` says of each change asked about |
| `proposed` | A branch of a local clone as the pull request it would open, numbered 0, or in place of the open pull request it updates |
| `together` | Which open PRs to merge together: the set of a lane's, a topic's or chosen PRs worth most that keeps conflicts, duplicates and stacks apart, its merge order, merged with `git merge-tree` one at a time, why each other is left out, and what then needs a rebase |

CLI subcommands: `check-config`, `record-fixtures`, `record-facts`,
`snapshot`, `analyze`, `report`, `count`, `sync-project`, `related`,
`together`.

Dependencies. Chosen ones are marked; the rest are candidates.

| Need | Crates |
|---|---|
| CLI | `clap` (chosen) |
| GitHub | `ureq` + hand-written queries deserialized with `serde` (chosen). GitHub asks clients to send requests one at a time, so there is no async runtime |
| Time | `jiff` (chosen) |
| Path globs | `globset` (chosen) |
| Storage | `rusqlite` with bundled SQLite (chosen) |
| Git | the `git` CLI (chosen): `patch-id`, rename detection and the built-in Rust diff driver come with it. Spawning processes is the cost, so heads are listed with one `for-each-ref` and facts are cached; `gix` if that stops being enough |
| Rust code graph | `syn` and `toml` (chosen: the manifests and files are read from the revision, so nothing is built); later `scip` (reads rust-analyzer's SCIP output) |
| Other languages (later) | `tree-sitter` |
| Serialization | `serde`, `serde_json`, `toml` (chosen) |
| HTML report | `askama` or `maud` |
| Stage 2 server | `axum` |

## Target config

Configs for repositories we don't maintain live in this repo under
`targets/<owner>-<name>.toml`. A maintainer who adopts the tool can move theirs
into their own repo.

The Candle config is
[`targets/huggingface-candle.toml`](../targets/huggingface-candle.toml), and
its comments document the schema: `[repository]` with `owner`, `name` and
`branch`, `[board]` with `url`, `[endpoints.<kind>]` with
`paths` and `exclude`, `[[types.<name>]]` rules with `match`, `paths`,
`files`, `adds`, `allow_edits` and `title`, `[[topics.<name>]]` rules with
`kind`, `types`, `title`, `title_not`, `labels`, `authors` and `mentions`,
`[machines.<name>]` with `cfg` and `paths`, `[size]` with
`lines_per_hour`, `one_review` and a `weight` and `paths` per class,
`[risk]` with `careful`, `wide`, `small`, `low_types` and `depended_on`,
`[lanes]` with `unbatched`, `[lanes.waiting]` with `drafts` and `labels`,
`[stacks]` with `phrases`, `[rank]` with the exponents `votes`,
`conflicts`, `replaced` and `hours`, and `[repeats]` with `skip`, `similarity` and
`min_tokens`. `check-config` validates it
against a revision of a local clone:

```sh
cargo run -- check-config targets/huggingface-candle.toml \
    --repo ../candle --rev upstream/main
```

Sections still to come, added by the step that first reads them:

```toml
[hardware]       # M7: concrete machines, each mapped to a [machines] name
"MacBook Air M1 8GB" = "aarch64"

[fork]           # M4, M5: the target's fork; its `keep` and `steps` are
                 # read since M5 step 2, `[fork.sandbox]` since step 3
                 # (see Candle's TOML)
repository = "owner/lean4"
fixes = "fix/{issue}"    # M4: its fix branches, which run each issue's example
branch = "next"          # M5: the branch the set the report chooses is merged into

[issues]         # M4: issues to fix go by (1 + votes)^a x w
votes = 1        # a, the exponent on votes
priority = { "P-medium" = 1.0, "P-low" = 0.5 }   # w, a weight per label
```

## Milestones

Order: get Candle right, give it an interface people use, then widen: to
Lean, a second language whose backlog is larger than any Hugging Face
repository's; then forks made from what the report chooses (M5), Candle's
first; then to the rest of Hugging Face and PyTorch. Everything
after M6 applies to every configured target. The long-term goal is the
Linux kernel (M10), which needs a mailing-list source instead of GitHub.

| # | Milestone | Done when |
|---|---|---|
| M1 | **Read-only Candle report.** Ingest all open PRs and issues with files, commits, reactions and closing references into SQLite. Path-rule types, file-level reach, stacks via SHA and `patch-id`, overlap clusters, votes carried through `fixes` edges. Static HTML + CSV, with graph views. | It finds, unaided, every fixture in the [Candle snapshot](research/candle-snapshot-2026-11-25.md): the fused-backward cluster, the conv_transpose1d pair, the #3668 stack, the #3723/#3667 overlap, the #3458 stray edits |
| M2 | Function-level code graph (`syn`, then SCIP), behind a language-neutral interface so M4 and M6 can add Lean and Python | Blast radius for the snapshot PRs matches a manual check |
| M3 | **Interface.** Scheduled Action + Pages + Projects v2 sync | Board updates daily without intervention, and a Candle maintainer can act on the report without an explanation from us |
| M4 | **Lean** (see [below](#m4-lean)): Mathlib's pull requests, then Lean's issues | Mathlib runs daily from a new TOML file plus a Lean backend (its imports and declarations), and the stacks it finds agree with Mathlib's `blocked-by-other-PR` labels on a sample; of 20 open Lean bugs the report says no longer happen on the latest toolchain, checked by hand, at least 18 are right; a fork's fix branch shows its issue's example failing on nightly and passing on the branch, with what `related` says of it; of the first 20 issues the fixer's order lists, checked by hand, each still fails on nightly with no fix in progress; Batteries works with only a new TOML file |
| M5 | **Forks** (see [below](#m5-forks)): a fork of a target, made each day as its revision with the set of open pull requests the report chooses merged in, built and tested | Candle's fork is made daily by the workflow, builds, passes its tests, and its page says what is in it and why |
| M6 | **Hugging Face and PyTorch** (see [below](#m6-hugging-face-and-pytorch)) | A Rust repository works with only a new TOML file; `transformers` works with a new TOML file plus a Python code-graph backend; PyTorch's MPS pull requests are ranked with their `ghstack` stacks found |
| M7 | Benchmark blocks and coverage matrix | The f16 KV series shows per-machine evidence |
| M8 | Bugs raised (declared + SZZ); risk weights calibrated | Regression rate per area published for every target |
| M9 | Opt-in GitHub App (stage 2) | One maintainer-run installation |
| M10 | **Linux kernel** (long term; see [below](#m10-linux-kernel-long-term)) | Ranks one subsystem's open patch series from lore.kernel.org |

### M1 steps

Each step is one PR and leaves `cargo test` green.

**Fixtures are frozen.** The snapshot describes live data, and PRs merge and
close over time. `record-fixtures` fetches the snapshot's items once,
converts them to `Item`s and commits them as ASCII-only JSON under
`tests/fixtures/`. Tests never call GitHub. Live runs produce the report;
they are not tests.

| Step | Scope | Done when |
|---|---|---|
| 1 (done) | CLI skeleton; `config` module; `targets/huggingface-candle.toml`; `check-config`, which validates every path pattern against a git revision of a local clone, as `tidy` does for `triagebot.toml` | Passes on Candle `main` and prints endpoint counts; a config with a misspelled path or unknown key fails and names every problem |
| 2a (done) | `model`: the source-neutral `Item`; `github`: GraphQL client (batched by number, nested pages followed, retries); `record-fixtures` | The snapshot's 47 items are in `tests/fixtures/huggingface-candle.json`, and tests check the snapshot's facts against it offline |
| 2b (done) | `store` + `snapshot`: list open PRs and issues into SQLite, incremental by `updatedAt` | A full Candle snapshot fits in the hourly rate limit; a second run fetches only changed items. Measured 2026-11-26: 467 PRs and 547 issues for 44 points in 96 s; the next run fetched 4 items for 2 points |
| 3 (done) | Path-rule types; file-to-end-point mapping (L0 reach); `analyze` | Types match the hand-labeled set in the snapshot (after correcting the guesses); #3458 is flagged as a model-add that edits another model. Corrections and new findings are in the snapshot doc |
| 4 (done) | `repo`: fetch PR heads, commit ancestry, `patch-id`; `stacked-on` and `series` edges; incremental size. Diff signals: machines from `cfg` predicates and paths, rename sources in reach. A function-name rule for backward passes was measured and dropped (see `autograd-training`) | #3668 is stacked on #3664-#3667 with 8 new commits; #3723 and #3722 are `cpu-perf` aarch64. Measured 2026-11-27 on 467 open PRs: 13 stacks in 13 series; #3668 has 8 commits of its own (3 merges), +293 -139, and #3684 6 on #3682. Fetching every head took about 50 s and 27 MB, reading their facts 25 s on 8 threads; a run with nothing new takes under a second |
| 5 (done) | `items`: changed and added Rust items from `syn`; per-file change fingerprints; `overlaps`, `duplicates` with evidence, clusters | The fused-backward cluster, without the six backend and pinned-memory PRs that also edit `ops.rs`; the conv_transpose1d pair; the #3723/#3667 overlap. Measured 2026-11-27 on 467 open PRs: 2,366 Rust files parsed, none failing; 1,620 overlapping pairs and 79 duplicate pairs in 36 clusters; reading every head's facts took 17 s on 8 threads |
| 6 (done) | `fixes`: edges from closing references and from what titles, bodies and commits say; `scores`: votes, own and through `fixes`, effective size (a stack's own commits) and the risk tier with its parts | Every snapshot PR shows its own and inherited thumbs-up and a tier with its parts. Measured 2026-11-28 on 467 open PRs: 121 `fixes` edges to open issues, 28 of them in text GitHub doesn't link; 25 PRs inherit votes, #3379 37 through #344 and #4110 36 through #1810 and #3985; 41 high, 324 medium (15 lowered from high) and 102 low; #3668 is 338 effective lines in its own commits |
| 7 (done) | `order`: lanes and review order; `report`: one report for `analyze` and for static HTML, CSV and JSON | The report shows every M1 fixture. Measured 2026-11-28 on 467 open PRs: fast lane 102, standard 324, careful 41; the fused-backward cluster at 111-115 of the standard lane, #3668 at 274 right after its bases, the conv_transpose1d cluster at 135-138; `index.html` 827 KB, `report.csv` 118 KB, `report.json` 1.7 MB, written in a second from cached facts |
| 8 (done) | [Graphical interface](#graphical-interface): `views`, and the work graph, overlap, dependency tree and reach map drawn in the report's page, with ellipsis folding | From the fixture data: the #3668 stack shows four bases and "+8 commits", and #3684 sits on #3682; the conv_transpose1d pair is a two-set Venn of three shared files, both closing #4064; #3723 and #3667 are a Venn of three shared files; the fused-backward cluster is an UpSet without the backend PRs. Folded, the whole open backlog fits one screen, and every PR can be reached by expanding. Measured 2026-11-29 on 467 open PRs: the folded graph shows 6 of 111 groups in 40 nodes, with "... 105 more groups" and "... 272 independent PRs"; the folded tree shows 7 rows a lane; `index.html` is 1.48 MB, 630 KB of it the views' data, written in a second from cached facts |
| 9 (done) | [Topics](#topics) and tabs: `topics` from config rules on PRs and issues; counts per topic first; one topic filter over every tab; the page as tabs at the top | From the fixture data: #3458 is "add-model"; the fused backward passes, the conv_transpose1d pair and issue #2168 are "core-training"; #4137 is "dependencies"; a PR has the topics of the issues it fixes. Filtered to core-training, every tab shows only that work, the fused cluster and the conv pair included. The overview fits one screen. Measured 2026-11-29 on 467 open PRs: 17 topics, 19 PRs and 3 issues without one; filtered to core-training, 51 PRs and 11 issues, the graph 9 groups and 33 independent PRs; `index.html` is 1.73 MB, 169 KB of it the topics' graphs and trees |
| 10 (done) | Issues with fixes waiting on merge, and dependency bumps. Each issue on the left and the PRs that fix it on the right, with their size, in two shaded columns; issues that are one problem grouped, and how many each PR solves; votes worded plainly. A dependabot tab: each dependency bump with the other PRs that bump the same dependency | #3515 shows its three fixes with their sizes; #4036 (dependabot, minijinja 2 to 3) and #4137 (minijinja 3 with the code changes it needs) are one group, #4137 doing more. Measured 2026-11-29 on 467 open PRs: 107 issues are 103 problems, which 115 PRs fix, 2 of them solving two problems; 13 issues have more than one fix; 15 PRs bump 23 dependencies, 6 of them bumped by several PRs; `index.html` is 1.78 MB, 58 KB of it the issues tab and 14 KB the dependencies tab |
| 11 (done) | Principle checks per PR, shown in the report: too large for one review, duplicates an open PR, fixes an issue already closed, adds an end point and edits others. These become the stage 2 comment | Each check fires on a fixture that breaks it (#3458 for stray edits) and on none that doesn't. Measured 2026-11-30 on 488 open PRs: 158 break a check, 202 checks in all; 8 fix a closed issue, 6 issues that `snapshot` now fetches (#3503 closes #920, closed two years before it was opened); 59 duplicate an open PR opened before them; 23 add an end point and edit others; 112 are over 400 effective lines. The checks tab is 58 KB of `index.html`'s 1.99 MB |

### M2 steps

Each step is one PR. M2 reads the code at the revision, not only what
changes touch, starting with what is written more than once.

| Step | Scope | Done when |
|---|---|---|
| 1 (done) | Repeated code (the DRY map): code written in several files that one shared version could replace, such as the `RotaryEmbedding` Candle's models each define. `repeats` parses each Rust file at the revision with `syn` into items, named as `items` names them, and compares each item of at least `min_tokens` tokens with the items of other files. Two are copies when they share at least `similarity` of their sequences of 8 tokens, with the names of variables and fields, and literals, replaced, and keywords, type names (UpperCamelCase) and the names of what they call kept, since those say what the code does. Test code isn't compared: a test function, or a test module (`#[cfg(test)]`, `#[cfg(all(test, ..))]`), inline or in a file of its own, with the modules that file declares. Copies joined by similarity are a family, and families are grouped by the type they belong to (`RotaryEmbedding::new` and its apply under `RotaryEmbedding`), the most lines one version would replace first. A copy in no end point is a shared version the others could call. Each family lists the open PRs that edit a copy. `[repeats]` names the file classes not compared (Candle's tests and examples, written to stand alone) and the two numbers. The map is a tab of the page, and in the text and JSON; the parsing is language-neutral where it ends, an item's name, lines and tokens, so M4 can add Lean | The map lists RoPE's copies: `RotaryEmbedding::new` and its apply, each in more than 20 model files; `rotate_half` in model files and `candle-nn`'s as the shared version; and `repeat_kv` only in llama2_c and its quantized copy, since the other models' call the shared one. Of 20 families sampled across the order, checked by hand, at least 18 are copies of one piece of code. Measured: families, copies and lines, and the time. Measured 2026-12-06 at `upstream/main` (27c71477): 3,920 items of 379 files compared, 344 families of 1,200 copies in 162 pieces, which one version of each would replace 15,443 lines; 9 families have a shared version, and open PRs edit 93. The most lines are in `Attention` (2,012), the models' `Model` (1,635, mostly `prepare_decoder_attention_mask` in 22 files), `DecoderLayer` (1,148) and `RotaryEmbedding` (995: `new` in 30 model files, its apply in 23); #1880, open, extracts RoPE. The map adds 0.5 s to a report from cached facts (0.83 s, the median of five, against main's 0.33 s), and 0.5 MB to the page. Of 20 families sampled evenly across the order, checked with the code by a reader given only the copies and the repository: 19 are the same code, and one, a five-line residual block over two different attentions, isn't worth sharing. Of the 19, one shared version could replace 9 as they are (an MLP, a patch embedding, `masked_fill`); 6 are a model and its quantized copy, alike in text but over different types (`Linear` and `QMatMul`), so their one version would be generic over its weights; 1 is in files that copy a whole model (granite's and llama's), so the module is the copy; and 3 share only part (an attention with a cache and one without, embeddings that number positions differently, a parquet reader of gray and color images). The page says so: alike in text, copies may differ in the types their names stand for |
| 2 (done) | Changes and repeated code: a check on a change that adds a copy of repeated or shared code, saying what it copies; a change that replaces copies with a shared version says how many, as a factor of the score with its exponent in `[rank]`. At each open change's head, `repeats` reads the Rust files it adds items to or edits compared items in (one `git cat-file --batch` for all of them), and compares each item it adds with the revision's items in other files; a file the change renames, or the revision moved since it branched (`a.rs` to `a/mod.rs`), is the same file. For each piece of code, a family or an item no family has, it finds the copies the change adds, those it *cuts* (removes from a file it keeps, or leaves with half the lines it had at the change's base or fewer, since the revision may have grown it since), and those *gone* with a file it deletes. Each copy removed pairs with an item added, a move: first a cut with an item added in its own file, then a gone copy, then any other cut, the most alike first. An item added to a test, or to a file not compared (read when the change edits compared code), can only be such a move. Items added and left unpaired break *copies existing code*, whose evidence is each item, the code it is most like (linked), and that code's family and shared version. Cut copies of a family left unpaired are *copies replaced*: a factor `(1 + replaced)^d` of the score, `d` in `[rank] replaced` (1 by default; 0 to 10). Each row lists the copies it replaces, each place shows the factor, and the history counts the check | The check fires on the fixtures that copy code and on none that move it; a change that extracts a shared version counts the copies it replaces. In the fixture, 6 of 46 PRs copy code, each read by hand: wgpu copies Metal's `quantize_onto`, both ROCm PRs CUDA's storage methods and `Map` traits, Granite and #4110's model the rotary embeddings and decoder layers, and Qwen3-Embedding the quantized Qwen3 model at 100%; #3684, which moves `from_gguf` into a new function of its own file, replaces none. Measured 2026-12-06 at `upstream/main` (27c71477) on 496 open PRs: 47 add 311 copies (32 add a model, 12 change a kernel, 4 a backend), alike by 0.86 at the median, 138 of them identical; 4 replace copies. #2346, `masked_fill` under `Tensor`, replaces 11 of 18 and moves from 149th to 6th of the standard lane; #1880, which extracts RoPE, replaces 16 of four families and moves from 317th to 184th; #3447 (2) keeps its place, and #3608 (2) is a draft, so stays among the drafts. The other 276 places that change move by one, as those two pass them. Reading and comparing the changes' files takes a report from cached facts from 0.83 s to about 4.5 s: on a machine under load, 4.6 s (the median of five) against 3.7 s without reading the changes' bases and the files not compared. Most of it is parsing 2,696 files, each change's at its head and base; parsing bases only where a cut is possible, or caching what changes do by head, would save most of that |
| 3 (done) | The function-level code graph, and blast radius through references. `codegraph` reads every Rust file and `Cargo.toml` at the revision: the crates (L1) from the manifests, by path and through `[workspace.dependencies]`; each item (L2), as `items` names it, with the paths, method calls and macros its code writes and the types its signature names. A path resolves as Rust resolves it, approximately: its own file, its imports, a crate, a module and that module's re-exports, then the one item of its name in the crate. A method call doesn't say its type, so it names the methods of its name of the types in the item's scope: those it names, its own type's fields', those the signatures of the code it calls name (what `build` returns; the `Tensor` that `Func::new` hands its closure), the types an alias stands for, and the traits they implement. Calling a trait's method through generic code (`xs.apply(&self.fc)`) uses the impl of each type in scope. A change's blast radius is the end points of other files reached from the items it edits, through what refers to them; a type or a trait's declaration reached that way passes nothing on, since what holds or names a type runs none of its code. Each kind's radius, edited and reached, is in each row of the text, CSV and page; the reach map marks reached end points `>`, each with its way ("main uses BertModel::forward, which uses ..."). The risk tier is unchanged: it is measured below | The milestone's. Two samples of 15 PRs across the range of radii, each way read by a reader given only the ways and the repository: the first found 65 of 73 hops real and named the false patterns (every method of a trait's impl, a type's holders, variant names, and a path's crate prefix ignored, so `with_tracing`'s `candle_nn::LayerNorm` was its own), all fixed; the second, on the final graph, 81 of 85 hops real, 24 of 28 ways real at every hop, and each false hop's end point reached by another real path. Recall: #3613's `layer_norm` reaches all 90 models whose code has a path to it (27 more than the first graph: wrappers, closures, a function named like its module), of which about a third only through a branch their config never takes (`RmsNorm`'s fallback, norms without a bias), as every path counts; `rotary_emb::rope` every caller grep finds but flux, which defines its own, and five models through others; `with_tracing`'s `Linear` all 44 importers, and two through others. Missed: blanket impls (`impl<M: Module> ModuleT for M`) and values whose type no signature says. Measured 2026-12-07 at `upstream/main` (27c71477): 635 files, 11,180 items, 63,500 edges; 58,074 of 91,130 references name an item of the workspace (the rest are std's and other crates'). 298 of 496 PRs reach end points through code; models reached per PR: none 326, 1 to 10 44, 11 to 50 30, 51 to 100 13, over 100 83, the changes to core and the backends. A report from cached facts takes 5.3 s against main's 5.4 s (medians of five, interleaved, on a machine under load); the page grows from 3.1 to 4.0 MB and `report.json` from 3.1 to 8.6 MB, mostly the ways. Were `wide` to count reached end points, 77 PRs would move from medium to high and the careful lane from 43 to 120; at a weight of 0.25 on reached end points, 54; at 0.1, 4. Reach is bimodal, as a change to core reaches nearly every model, so a weight doesn't tune it; that is left for a later step. L3 (SCIP) would make the resolution exact |

### M3 steps

Each step is one PR. The workflow runs the commands a local run does;
nothing in the tool knows it runs in Actions. The repository is private
until it is public, and a free plan serves Pages only from a public one, so
deploying waits on a repository variable.

| Step | Scope | Done when |
|---|---|---|
| 1 (done) | `.github/workflows/report.yml`: daily and by hand, it builds the tool, clones Candle, checks the config, brings the snapshot up to date (with `--full` once a week) and writes the report. The snapshot and the work clone are kept between runs in the Actions cache; each run's report is kept as an artifact for 14 days, and deployed from main to Pages when the repository variable `PAGES` is `true`. A change to the workflow runs it on its pull request, without deploying | A run from an empty cache and a run from a warm one both write the report, the same as a local run's. Measured 2026-11-30 on GitHub's runner, from an empty cache: 5 min 52 s in all, of which building took 2 min 56 s, `snapshot` 1 min 49 s for 46 points (`GITHUB_TOKEN` had 4,964 left), and `report` 34 s, fetching 472 heads; the cache entry is 62 MB, and the report's artifact 0.3 MB. From the next run's cache: 1 min 15 s, building 40 s from Rust's cache, `snapshot` 3 s for 2 points and `report` under a second, with no heads to fetch |
| 2 (done) | Projects v2 sync: `sync-project` puts each open PR on a board named by its URL, with the fields Lane and Risk tier (single selects, to group by), Place, Votes and Review hours (numbers, to sort by), and Types, Topics, Checks, Cluster, Stack and Machines (text: a PR can have several, and Projects v2 has no multi-select). It creates the fields the board lacks, adds PRs with `addProjectV2ItemById`, writes a field only when it changed, archives the items of PRs that closed and brings back those reopened; other items and fields are left alone, and `--dry-run` says what would change. It refuses to archive more than half the board's open items, when that is more than 10, unless given `--allow-archive`: a report with few PRs open is likelier broken (an empty snapshot, a renamed repository) than true. `--minutes` stops it sending changes after that long, and the next sync plans from the board as it then is. The workflow runs it last, when the repository variable `PROJECT` names a board, with the secret `PROJECT_TOKEN`, since `GITHUB_TOKEN` can't write to projects (without the secret it warns and skips); off main, as a dry run. It gives the sync 30 minutes, since a first sync of Candle takes 45 and the job has an hour, and a cold build and snapshot take 6 | Every open Candle PR is on the board with its fields, and a second run with nothing changed writes nothing. Measured 2026-12-02 on 492 open PRs, on a public board ([users/DrJesseGlass/projects/2](https://github.com/users/DrJesseGlass/projects/2)): the first sync created 11 fields, added 492 PRs and wrote 3,767 values in 870 requests and 45 minutes, without a retry; the second found nothing to change, in 5 reads and 10 s. A project mutation takes about 0.6 s on GitHub's side (an add 0.8 s), so a request of 25 ran past GitHub's limit of about 10 s and failed with HTTP 502; on a first board, 39 of 491 adds made that way never showed. Requests of 5 take about 3 s. The board's list of items lags the adds: during GitHub's incident of 2026-12-02 it showed none of them until the sync's end. A day's sync is small: on 2026-12-03 one new PR moved 74 others' places, and the sync wrote 83 values in 24 requests and a minute |
| 3 (done) | Readable without us: the page opens on what to do, the next reviews in each lane, the PRs to ask to split and those that may close (duplicates of earlier work, fixes of closed issues); every term (lane, effective lines, reach, tier) explained where it first appears; each PR's row has a link of its own, which its board item points to. "What to do" shows the first three of each lane and the first five to ask about or that may close, in review order; each list also holds the first of every topic, hidden, so the topic filter shows the right ones, with counts of the topic. Its intro explains the terms it uses and links each to a glossary under it, which states the target's own rules: its careful files, low-risk and unbatched types, thresholds and types. Each row's place links to the row and says why it is there: its votes over its review time and per hour, a draft, after its bases, or following the first of its cluster. `sync-project --page` writes a Report field linking each item to its row; the workflow asks Pages for the page's URL, so a custom domain's is right too. A medium tier says what keeps it from low: shared source, several end points, or an end point other code runs on | Someone who hasn't seen the project, given only the page, says what to review next in each lane, which PRs to ask their authors about, and why a PR they pick ranks where it does. Checked 2026-12-03 with a reader given only the page and the three questions (an agent with no other context, told to use nothing else): it named each lane's next three; PRs to ask about with their evidence (#3551, too large and like #3506; #3838; three fixes of the closed #3582); and why #2745 is second in the careful lane (16 votes over 4.3 h) and #3801 37th (no votes and 45 h, after the first of its cluster). What it found unclear was then fixed: careful files, batches and types unexplained, a rule stated that the config doesn't have, no votes per hour, medium risk without a reason. Two things it questioned are the model's, not the page's: a performance change to a model is low risk and in the fast lane (only `cpu-perf` is never batched), and a cluster pulls its members ahead of PRs with more votes. On the board, the first sync with `--page` created the Report field and wrote its 493 links in 105 requests and 6 minutes; GitHub shows each as a link, which opens the page at its row |
| 4 | Public: the repository public and Pages on, and the schedule kept alive by a commit of each day's counts (open PRs and issues, each lane, each check), which is also the backlog's history. The repository went public with Pages on 2026-12-01. `count --history <csv>` sets the day's row of a CSV: the day the snapshot was brought up to date (UTC), the commit compared with, open PRs and issues, each lane and each check; a row of the same day is replaced, a column added later is empty in the rows before it, and a snapshot not known to be up to date has no row. The workflow sets the row in the history as main has it when the row is counted, in a step of its own, so that a history it can't read stops only the count, not the page or the board. It keeps the history as an artifact, and a job of its own commits it to main as `github-actions[bot]`: the only job whose token can push, and it runs nothing but git. That job commits on the commit the row was set on and rebases onto main, so a row committed since (by an older run re-run) is kept, or the job stops at the conflict. GitHub turns off a public repository's schedule after 60 days without activity, and the daily commit is that activity | The page is served at its public URL and updated daily, the board updates daily for a week without intervention, and the link goes to Candle's maintainers |
| 5 (done) | Subtopics: a topic's parts people follow on their own, named for it (`model-abstraction/kv-cache`), listed under it and filtered by like any topic; an item with a subtopic has its topic too, so a topic still shows all its work. A topic rule can match the body, for what titles rarely say. On Candle: KV caches, speculative decoding and RoPE within `model-abstraction`; wrong or missing gradients within `core-training`; and `numerics`, floating-point accuracy (NaN and infinities, precision lost in f16 and bf16, accumulating in f32, rounding, stable forms), where the recent loss and gradient fixes are | The topic filter narrows to each subtopic, and choosing its topic still shows its work; each new topic's members, checked by hand against the snapshot, are about it. Measured 2026-12-04 on 496 open PRs: KV caches 22 PRs and 3 issues, speculative decoding 5 PRs (all by description; #2773 only names it as future work), RoPE 12 and 4, wrong gradients 20 and 5, numerics 23 and 8. By path, KV caches and RoPE took every new backend, which touches `kv_cache.rs` and `rotary_emb.rs` in passing, so they go by title |
| 6 (done) | A composite rank. Within a lane, changes go by a product of factors, each shown with its value: `(1 + votes)^a x (1 + conflicts)^b / hours^c`, with the exponents in the target's `[rank]`, so a target tunes the order without a blended risk (the tier keeps setting the lane). *Conflicts* counts the open changes it conflicts with: each change is merged onto the revision with `git merge-tree`, and each pair that both merge cleanly and change a file in common, as merged onto the revision (so a file the revision renamed since one branched is at its new path), is merged together, so a small change that many others conflict with is reviewed early, and merging it settles what they share. A change isn't merged with one it is stacked on, which merging the base first settles; two that share commits otherwise, as two stacked on one base do, are merged each with its history, as a merge of the revision and its head, so that the commits they share are in their merge base and only their own work can conflict. A change that doesn't merge cleanly onto the revision says so, and counts no conflicts. Only open changes are compared, so naming a closed one moves no open one. Each change merged onto the revision is a commit on it, so pairs merge with it as their base, which needs git 2.38; if conflicts can't be found, the report warns and counts none. The merges' objects go in a temporary directory, not the work clone, and the results are cached in the snapshot by revision and heads. Exponents are from 0 to 10. Each place shows its factors; each row lists the changes it conflicts with and the files | Each row's place shows its factors, and the order follows their product. Every conflict a row lists is one `git merge-tree` finds, and a change that conflicts with the revision says so. The order's change is measured: which PRs move most, and why. Measured 2026-12-04 on 496 open PRs: 155 conflict with main (16 of 16 checked agree with GitHub's mergeable state), and 309 pairs of the rest conflict, half only in test files where each appends its tests. From an empty cache the merges take 17.5 s, from the cache 0.45 s. With votes squared (`votes = 2`: at 1, one vote only doubles a score, and the median voted PR sat at 171 of the standard lane's 348; at 2, at 101), 31 of 496 PRs keep their place: small changes many others conflict with move up (#4167 from 168 to 34, with 12 conflicts), and those with a vote or two and an hour or more of review move down (#3462 from 55 to 310), which before went ahead of every unvoted PR |
| 7 (done) | [Related work](#related-work) for authors and agents: `related` checks a branch of a local clone as the pull request it would open, or open pull requests, and says the open work each relates to and how, with the evidence: stacked on or under, the same work, conflicts (by file), the same issues fixed, the same items changed, the same dependency bumped. For a branch, also where the report would place it and the checks it breaks, so its author can join or split work before opening it. Text, or JSON for agents. `relations` puts the report's edges by pair, for step 8 too | On Candle's backlog, of the duplicate pairs the report finds, checking the later one's head in place of it (`--instead-of`), from its commits alone, finds the earlier; a check from a snapshot whose facts are cached takes a few seconds. Measured 2026-12-07 at `upstream/main` (27c71477) on 496 open pull requests: of the 89 duplicate pairs, the later one's commits and branch name, without its title or body, find the earlier as the same work in 86, and break the duplicates check in the same 86, which names the earlier in each and never a pull request opened after the later one; the other 3 were alike by their pull requests' titles (2) or a "Fixes #N" in the body (1), which the commits don't say, and each still finds the earlier as changing the same items. 11 of the 13 pairs alike only by title are found by the commits' subjects. A check takes 5.7 s for a branch and 5.4 s for an open pull request (medians of five), about what the report takes, as it builds the report. Two local branches of open pull requests, one a commit behind its pull request and one amended since, are each checked in their pull request's place |
| 8 (done) | [Merging together](#merging-together): several pull requests at once: a topic's, a lane's first N, or chosen ones, drawn as nodes sized by their score, with edges by relation (conflicts, the same items, stacked, the same work), and the set of most value that merges without conflicts, in the order to merge it, with what then needs a rebase. `together` says it as text or JSON; `report` puts a plan for each lane and each topic in the page's "Merge together" tab | A maintainer reads from it which pull requests to merge together, and in what order, without opening each. Measured 2026-12-07 at `upstream/main` (27c71477) on 496 open pull requests: the page holds 25 plans, 3 lanes and 22 topics, of 282 pull requests considered, 185 to merge. Of the 97 left out, 41 conflict with the revision, 27 are the same work as one merged, 25 conflict with one merged, 3 are drafts and 1 is stacked on one not merged. Every set whose pull requests merge in pairs also merged as a whole, and in all 25 the set worth most is the greedy one: no pull request there conflicts with several worth more together. The fast lane merges 7 of its first 12 (4 are the same work as one merged, and 1 conflicts in `README.md`), after which 5 need a rebase; the standard lane merges 8, leaving out 3 that conflict with #4182 in `candle-onnx/tests/ops.rs`, after which 30 need a rebase; the careful lane merges 6, as 4 of its first 12 conflict with the revision. `together` for the three lanes takes 4.8 to 5.8 s, of which building the report is 4.2 to 4.3 s. The plans' merges run in parallel and add about a second to `report` (6.0 to 7.0 s, from 4.7 to 5.5 s), and 179 KB to its page (4.06 MB to 4.25 MB) |

### M4: Lean

Lean comes before the rest of Hugging Face. It is a second language whose
module imports give L1 exactly; Mathlib's backlog is larger than any
Hugging Face repository's, and held up by what the work graph is for,
conflicts and pull requests waiting on others; and Lean itself takes no
pull requests from outside, so its issues are where outside help counts.

Open backlog on 2026-12-07 (search `total_count`):

| Repository | Language | Open PRs | Open issues |
|---|---|---|---|
| leanprover-community/mathlib4 | Lean | 2,989 (760 drafts) | 292 |
| leanprover/lean4 | Lean, C++ | 769 (424 drafts) | 1,288 |
| leanprover-community/batteries | Lean | 52 | 25 |
| leanprover/vscode-lean4 | TypeScript | 13 | 52 |

Plan:

1. **Shared fixes first.** The next-targets research of 2026-12-05 found
   what any second target needs before its features, and Mathlib needs
   each: comparing a PR with its own base branch rather than always
   `--rev` (step 1, below); a workflow with a page, history and board per
   target, not one wired to Candle (step 2); and scale (step 3): merges
   were cached by revision, so every pair was merged again whenever main
   moved, and the work clone copied the whole object store. Merges are now
   cached by heads and by what the revision holds where each change works,
   and the work clone borrows the clone's objects through git alternates,
   keeping only what its heads reach beyond the revision.
   That alone wouldn't carry Mathlib: on 2026-12-08 its 3,006 open pull
   requests made 722,347 pairs that share a file, and 671,308 of them
   share only `Mathlib.lean`, the list of imports that 1,171 of them edit
   and that master changes most days, so each such pair would be merged
   again daily. So pairs are merged only where the lines they change touch
   (step 4): git's merge conflicts there and nowhere else, so the rest
   merge cleanly. Of Mathlib's 220,120 pairs that share a file but no
   commits and merge onto master on 2026-12-09, 218,940 change lines
   apart.
2. **Mathlib next: the order of its pull requests.** Its labels say where
   the backlog is stuck: of the open PRs, 1,264 are labeled
   `merge-conflict`, 707 `awaiting-author`, 561 `blocked-by-other-PR` and
   335 `WIP` (a PR may have several). It takes pull requests from anyone,
   and its CI already does part of the work, so the first step is reading
   what it has: a bot labels a PR `blocked-by-other-PR` from the
   "- [ ] depends on: #N" lines in its description (`dependent-issues.yml`),
   another labels a PR that conflicts with master (`PR_summary.yml`), and
   others report the declarations a PR changes and duplicate declarations
   (`decls-diff.yml`, `duplicate_decls_report.yml`). The community's
   `queueboard` lists PRs by review state. What the report adds is how open
   PRs relate to each other (conflicts between them, not only with master;
   the same work twice; `related` for authors), reach, and an order. Votes
   are rare on its PRs, as on every target the research measured (131 of
   2,989 have any reaction), so the order runs on conflicts and review time
   until another value signal joins, such as approvals. It needs:
   - a Lean backend for L1: the module graph from each file's `import`
     lines (`import Mathlib.Algebra.Group.Basic` is
     `Mathlib/Algebra/Group/Basic.lean`), exact and cheap. A change's reach
     is the modules that import its files, directly or not: what it makes
     Mathlib rebuild, a cost Mathlib watches. End points are its areas, the
     directories its `t-*` labels name, so reach is counted per area as
     Candle's is per kind. Done in step 5: of Mathlib's open pull requests
     that edit a module, half have 581 or more of its 8,940 modules
     downstream, and 593 have 5,000 or more;
   - L2: declarations (`theorem`, `lemma`, `def`, `instance`, `structure`,
     `class`, `inductive`, `abbrev`) under their namespaces, found by their
     keywords, for overlaps and duplicates. Lean's syntax is extensible, so
     L3 is Lean's own: the `.ilean` files a build writes, which hold each
     declaration's references (to evaluate). Done in step 7: Mathlib's
     9,387 files hold 281,905 declarations, and of its open pull requests
     on 2026-12-09, 10,473 pairs change the same declaration, where none
     overlapped before, and 248 more pairs look like the same work;
   - stacks from its "depends on" lines as well as from shared commits, and
     lanes that leave out PRs waiting on their author or on another PR.
     Done in step 6: of 2,988 open pull requests on 2026-12-09, 2,206 wait
     (762 drafts, 1,290 labeled `merge-conflict`, 713 `awaiting-author`,
     561 `blocked-by-other-PR`; many have several), so the review lanes hold
     782; and 230 stacks are added, 225 of them labeled
     `blocked-by-other-PR`;
   - scale: six times Candle's open PRs, and 300 times its pairs that
     share a file, 93% of them only through `Mathlib.lean`, which a pull
     request that adds a file edits. Done in step 4: a pair is merged only
     where the lines its changes change overlap or touch, found file by
     file, and a full report runs in 10 minutes, a day's move of master in
     3, on a laptop.
3. **Lean's issues then.** lean4 takes pull requests only from the Lean
   FRO and a small set of regular contributors; others are closed
   automatically, and its guide asks for an issue instead. Of its 1,288
   open issues, 736 are labeled `bug` and 177 `RFC`; 972 have a priority
   (51 `P-high`, 528 `P-medium`, 393 `P-low`) and 146 no label. Its bug
   template asks for a minimal, self-contained example, with no dependency
   on Mathlib or Batteries and tested on the latest nightly, and asks
   readers to add a thumbs-up to the issues that matter to them, which is
   what votes count: unlike PRs, 483 of its open issues have a reaction
   (286 of the 736 bugs). So for each open issue, the report says:
   - **whether it still happens, and whether a fix works.** Each bug's
     Lean code blocks run on the latest release and nightly toolchains
     (`elan`), and on each fix branch of a fork (the target's `[fork]`),
     each in a sandbox (no network, a directory of its own, limits on time
     and memory), since an example can run anything through `#eval`. A fix
     branch is named for its issue (`fix/4321`), and read as `related`
     reads a branch. Its commits don't name the issue: GitHub shows a
     commit that names an issue on the issue's timeline each time it is
     pushed, forks included, and a branch rebased onto each release would
     show there every month. It is built into a toolchain once per head and
     linked with `elan toolchain link`, and each result is cached by the
     example and the toolchain's commit.
     Each result goes beside what the issue says happens: it fails as
     described, it passes, or it can't run on its own (it needs Mathlib, a
     file or a project). Together they say what to do: passing on nightly,
     it is fixed already (to confirm, then close); failing on nightly and
     passing on a branch, a fix to offer; failing on both, still open.
     Every runnable example also runs on every branch, so a branch that
     changes another issue's result says so: a duplicate it fixes too, or a
     regression. Nothing is posted: a contributor checks each one and
     comments once, with the nightly it fails on, the cause, and the branch
     and its test;
   - for each fix branch, what `related` says of it against lean4's open
     pull requests: the FRO's work it conflicts with or changes the same
     declarations as, and its lane and risk, where a change to the kernel
     (`src/kernel`) is careful. A branch that adds no test says so, and the
     tests it adds run on nightly too, where they should fail (to check
     against lean4's test layout);
   - its duplicates among the issues, by title and by the declarations,
     tactics and options it names;
   - the open or merged pull requests that fix it, from closing references;
   - its place in an order by votes, with its priority label shown.

   That order is the maintainers'. A fixer's is another: the issues an
   outside fix is most worth making. An issue is a candidate when it is a
   bug whose example runs on its own and still fails on nightly, no open
   pull request closes it and no fix branch is offered for it, and the
   triage team has labeled it `P-medium` or `P-low`, one the FRO may not
   or doesn't plan to work on, where an outside fix adds most. `P-high`
   issues are the FRO's to fix, and an issue not yet triaged waits for its
   label. Candidates go by `(1 + votes)^a x w`, where votes are its
   thumbs-up and its duplicates', `a` is `votes` in the target's
   `[issues]`, and `w` is its label's weight in `priority` there;
   `P-medium` weighs more than `P-low`, as the guide says an outside fix's
   priority generally follows the label's.
   Each place shows its parts. A fixer takes candidates from the top, and
   an issue leaves the list once a branch fixes it.
4. **Batteries** then needs only a new TOML file, as a Lean repository
   should after Mathlib.

#### M4 steps

Each step is one PR.

| Step | Scope | Done when |
|---|---|---|
| 1 (done) | Base branches. A pull request is compared with the branch it lands on: the one it targets, or for one that targets the branch of another open pull request in the repository (a stack), the branch that one lands on. `[repository] branch` names the revision's branch (`main` unless given), on which most land, and they are compared with `--rev` as before. A branch other than that, such as a release line, has its tip fetched into the work clone's `refs/branches/`, each run (at first only when the copy there lacked a base commit the snapshot recorded, which missed a branch that moved on without its pull requests: fixed in step 2). A pull request that lands on it has as facts its own commits since their merge base with that tip, is merged onto that tip, and is compared, for conflicts, stacks, duplicates and overlaps, only with the pull requests that land there too: a backport holds the patches of the change it backports and fixes the same issue, but is neither stacked on it nor the same work. Duplicates are found on each branch by itself, so a pull request on another is no common base of two there, and counts neither in how rare an item is nor in how common a title's word is. A branch `related` checks as a pull request is compared with the revision, and so is one stacked on it. Its row says where it lands, and that it conflicts with that branch when it does; a merge plan leaves it out; a branch that can't be fetched is a warning, and its pull requests have no facts. Merges onto other branches aren't cached, as the cache keeps one revision's. A branch's copy is kept under one name, its `/` written `%2F`, as git can't keep `release` beside `release/v1`. When no open pull request lands on `[repository] branch` but some target others, as when a repository's default is `master` and the key is left out, the report warns. A pull request that targets a branch an open one merges elsewhere, such as a release line merged back into `main`, lands where that one does, as a stack's does: nothing in the snapshot tells a branch that stays from one made for a pull request. Stacks named by base branch need no rule of their own while shared commits find them; ghstack's share no commits, and wait for PyTorch | Each pull request on another branch is compared with that branch and the pull requests on it alone. Measured 2026-12-08 on tokenizers (140 open pull requests, with the research's draft config, not shipped): 20 target a branch other than `main`. 15 are stacks that land on `main`, each on the branch of an open pull request, and shared commits find all 18 stacks the names declare. 5 land elsewhere: #2741 and #2787 on `release/v0.23.3`, #2055 on `v0.23-release`, and #2622, with #2623 stacked on it, on `feat/cpp-bindings`, the branch of #2375, closed. Compared with `main`, all 5 conflicted with it, and #2622, #2741, #2787 and #2055 held 18, 19, 22 and 5 commits; compared with their branches, none conflicts with its branch, and they hold 1, 1, 4 and 2, as GitHub counts them. #2741 and #2787 now conflict, in `bpe/model.rs` and `bpe/serialization.rs`, and are no longer the same work by the release line's 18 commits; #2622 and #2623 are no longer the same work as #2814, the C bindings, by the modules both seemed to add; 19 overlaps across branches are gone. 29 places change, most by one; #2814, a draft that conflicts with `main`, followed #2622 at 47th of the standard lane as the first of their cluster, and is now 69th, last of the drafts. On Candle, whose 496 open pull requests all target `main`, the report is the same but for each row's `branch`, none. A report from cached facts takes 2.1 to 2.3 s on tokenizers, against main's 1.9 s, as the pull requests on other branches are merged again each run, and 6.3 to 6.7 s on Candle, against 6.6 to 7.1 s (three runs each, interleaved) |
| 2 (done) | A workflow per target. The daily workflow builds the tool once, and `targets` lists `targets/*.toml` as JSON: each one's TOML, slug (`owner-name`), repository, branch and board. A job per target, in a matrix that goes on past one target's failure, clones the target, checks its config against `origin/<branch>`, brings its snapshot (cached by slug) up to date, writes its report, counts the day into `history/<slug>.csv`, and syncs the board its TOML's `[board] url` names, where the repository variable `PROJECT` named Candle's, linking each item to its row in the target's folder. `site` puts the reports together: each in `<slug>/`, and at the root a page listing them, each with its open pull requests and issues, the day and the commit compared with. A target without a report stops it, so the site stays as it was rather than lose a page. A link to the root with a fragment goes on to Candle's folder, as Candle's page was the whole site, so the links already shared keep working. A job per target commits its history, one at a time, so their pushes don't race. The page names the target's end point kinds, as its config does, where it named Candle's models, examples and backends | Adding a target is adding its TOML, and Candle's page, history and board carry on from their new places. Checked 2026-12-08 on Candle's report, served as Pages serves the site: the root lists Candle (496 pull requests and 551 issues open, all of them, as the history counts them), and a link to the root's `#pr-3664` opens #3664's row in `huggingface-candle/`. Without a report, `site` stops and writes nothing. The step's review found five faults in step 1, fixed here: a branch's tip is fetched each run, as a branch moves on without its pull requests and the snapshot records nothing of it; a closed pull request is compared with the revision, so a branch deleted since costs no fetch or warning; two pull requests based on each other's branches land each on the one it targets, where each had been compared with its own head; a branch whose conflicts can't be found costs only its own, with a warning naming it; and a git fixture keeps where its pull requests land |
| 3 (done) | Scale, for a revision that moves on. Facts compared with one commit are carried to a later commit of the same branch, rather than read again, when none of the commits between is the change's own, so the merge base is the same, and none changes a manifest the facts read at the revision. A change's merge onto the commit it is compared with, and each pair's, is cached under a key: the change's head and merge base, and what the revision holds where the change works: its content at each file the change changes, from its base or merged onto it (where the revision renamed it); what is at each directory above those files, a directory, a file or nothing; and the content of each directory the change removes, every file under it gone, since git takes such a directory as renamed, and a file the revision adds there with it. Where the revision lacks, or has as something else, a path the change's base has, git looks for where it went among all the revision adds, so the revision itself is in the key, and such a change is merged again each time the revision moves. The same key makes the same merge, so merges are kept across revisions, and those onto other branches are cached too; a revision that moves on merges again only the changes it meets, and their pairs, and a change closed since loses its merges. The work clone borrows the clone's objects (git alternates) rather than copying them, but for what its own refs, heads and other branches' tips, reach beyond the revision: each CI run's clone is new, and lacks what a branch rewritten or deleted since held, so a head built on one would lose its history. Each report keeps those objects in one pack of its own, marked kept, and drops every other pack and loose object, in place of `gc`; when the refs and revision are as they were, it does nothing. A ref that reaches what neither has, as a run that stopped before keeping leaves one, is dropped on open, with a warning, and fetched again; the clone's refs are copied with `update-ref`, since a fetch would stop at such a ref. Fetches leave out git's upkeep, which would run in the background. Each report says how many pull requests' facts it read and carried, and how many merges it made, of changes and of pairs. Files many pull requests edit, such as `Mathlib.lean`, are step 4's | A revision that moves on reads and merges again only the pull requests it meets, the report is the same as with no cache, and a head keeps its history when a branch it was built on is rewritten. Measured 2026-12-09 on a week of Candle's main, from e91e4659 (2026-11-25) to 27c71477 (2026-12-03): three commits, seven files, two of them dependency bumps. Of 496 open pull requests, the facts of 87 were read again and 409 carried: 54 change a manifest the commits change, and 34 had merged or rebased onto one of the commits, so their merge base moved (one is both). 93 changes were merged again: the 57 that change a file the commits change, those 34 (two are both), and 4 of the 8 the revision itself keys, whose base has a path main lacks; with 183 merged again for 1,059 of 3,237 pairs, as their merges aren't kept. The report is the same as main's at both commits, and as one with no facts or merges cached. The move took 28.2 s against main's 55.1 s (earlier samples 22.3 to 24.6 s against 45.1 to 93.5 s, before the work clone kept its own), and a run with nothing new 7.1 to 7.4 s against 7.9 to 10.4 s. Candle's work clone went from 212 MB (21,328 loose objects and 10 packs) to 39 MB, one kept pack of 24,255 objects, about 2,500 of them the clone's, reached from its other refs but not from main, which a later clone may lack. On tokenizers, four commits to 2026-12-07 that change 42 files: the facts of 8 of 135 were read again and 127 carried, with 90 merges of changes and 119 of 267 pairs, in 6.1 s against main's 12.0 s, the report the same as main's at both commits and as one with no cache; merges onto its release branches are cached too, so a run with nothing new merges none, in 2.5 to 3.6 s against 2.3 to 2.6 s, both fetching branch tips from GitHub each run; its work clone went from 32 MB to 4.8 MB, one kept pack |
| 4 (done) | Pairs by their lines. Two changes that each merge onto the revision, share no commits and change a file in common are merged together only where, in such a file, the lines they change overlap or touch: git's merge conflicts there and nowhere else, so the rest merge cleanly without a merge. A change's merge onto the revision keeps, beside its files, the revision's lines each of its changes replaces in each file it edits as text in place, as `[start, end)`, an insertion empty: from a histogram diff with no indent heuristic, as git's merges diff, and with context, since with none git first trims the lines both files end in and may place a change elsewhere (each checked against `git merge-tree`). A file one of them adds, removes, renames, changes the mode or type of, or that git takes as binary has no lines, and the pair is merged; so is one whose attributes name another merge than git's text merge, or have a diff take it as text whatever it holds, as `git check-attr` reads them in the work clone (bare, so the repository's own `.gitattributes` are read by neither; its own `*.rs diff=rust` names functions in hunk headers only), and `merge.default` is pinned to git's text merge. The pairs are found file by file: a file's ranges sorted by where they start, each touching those before it that end at or after its start, so a file a thousand changes edit, a line or two each, makes a few pairs, not half a million. Lines that touch may still merge (the same edit twice), so such pairs are merged, and cached, as before. The lines are cached with the merge, under its key, which holds the revision's content at each file, and now git's version too, as another git may merge otherwise (a merge cached as clean was otherwise corrected only when merged again for a pair); the snapshot goes to schema 6, which drops the merges and pairs cached before. A pair cached once whose lines are apart now is dropped from the cache. Each report says how many pairs share a file but no commits, and how many of those change lines apart. Mathlib is measured with a minimal TOML, its areas and tactics as end points, kept out of `targets/` until its step, as one there would add a daily run and a page | The report is the same as with every pair merged, and Mathlib's runs in full. Measured 2026-12-09, on an 8-core M1. Candle's week of main (as in step 3): of 2,613 pairs that share a file but no commits, 2,297 change lines apart; the move took 20.1 and 15.7 s against main's 32.9 and 26.8 s (two runs), with 81 merges of pairs against 1,059 and 142 of changes against 276, and the report is the same as main's at both commits and as one with nothing cached, which merges 316 pairs where main's merged 2,613. Mathlib at 89cf8dfb (2,988 open pull requests): the first run, fetching 2,975 heads into a work clone that kept 208 MB, took 602 s and 1.4 GB; of 220,120 pairs that share a file but no commits, 218,940 change lines apart, and 1,531 pairs were merged; a run with nothing new took 17 s. Of 3,000 of the pairs left unmerged, chosen at random, the 2,997 whose heads the check found as `refs/pull/N` (the others' are branches of the repository, which the clone has) all merge cleanly with git; of 301 sampled whose lines touch and share no commits, 274 conflict and 27 merge. A day of master, from 01e15a6a (49 commits that change 1,080 files, `Mathlib.lean` among them): at the older commit, nothing cached, 633 s, with 7,195 of 298,805 pairs merged; the move to 89cf8dfb read the facts of 91 pull requests again and carried 2,896, with 2,371 merges of changes and 1,460 of pairs, in 183 s, and its report is the same as the first run's but for the revision's name; then 14 s |
| 5 (done) | Lean's module graph (L1), and Mathlib as a target. A tree with a lakefile at its root (`lakefile.lean` or `lakefile.toml`) is Lean's: each `.lean` file at the revision is a module, which imports the modules its header names. The header is read as Lean reads it: `module` and `prelude`, then the imports, each an `import`, after `public`, `private` or `meta` if any and before `all` if any, naming one module, with comments anywhere between, as one of Mathlib's tests writes `import /- -/ Mathlib.Tactic`; the first other word ends it, so an `import` in a docstring isn't one. A module's file is its name's path from the root, as Lake finds Mathlib's (`Mathlib.Algebra.Group.Basic` is `Mathlib/Algebra/Group/Basic.lean`), and a name with no file there is another package's: Lean's, Batteries', Aesop's. The target's tests (`[size.tests]`) are left out, as Rust's are: a test imports code, but no code imports a test. A change reaches the modules that import those it edits, directly or not, and the end points they are in, each with its way, a chain of imports the reach map shows as "`X` imports `Y`, which imports `Z`"; the end points its own files are in are left out, as for Rust. Each row also says how many modules those are, `N modules downstream`: each is built after what it imports, so a build may build them again after the change, though a change that leaves what a module exports as it was may spare some, which its files don't say; a change to what every module is built with, `lean-toolchain`, the lakefile or `lake-manifest.json`, builds them all again, which isn't counted. Modules are found from the root only, so a package whose modules lie under a `srcDir`, as Lean's own do under `src/`, would resolve few imports, as the report's count of those that name a module of the repository would show. `targets/leanprover-community-mathlib4.toml` makes Mathlib a target, so the daily run writes its page and history (no board): its end points are its areas, the 36 directories its `t-*` labels name (`scripts/autolabel.lean`), each its own, so t-algebra has four; its topics are its `t-*` labels; `MathlibTest` and `DownstreamTest` hold tests, `Archive` and `Counterexamples` examples, and the import lists `lake exe mk_all` writes, such as `Mathlib.lean`, count as generated. For Mathlib's first run with nothing cached, the daily run's report job may take two and a half hours, and the report itself one and a half, so that a run too long for one job still saves its snapshot, with the heads fetched and the facts and merges finished, and the next day's carries on. With a second target that may fail on its own, a target without a report keeps the page the live site has for it, and one with none there yet, as a new target whose first run failed, is left out with a warning, where before any target without a report stopped the site: one target's failure no longer holds back another's page. The root forwards links to Candle's page only when it has one, as `site` takes no target it isn't given | Mathlib's page gives each pull request its reach by area and its modules downstream, as a separate count does. Measured 2026-12-09 at 89cf8dfb (2,988 open pull requests), on an 8-core M1: of 9,387 Lean files, 8,940 are modules outside tests, with 33,432 imports between them; of the 34,149 imports their headers write, 33,511 name a module of the repository. 2,894 pull requests edit a module the revision has: half have 581 or more modules downstream, 593 have 5,000 or more and 240 at least 8,000, while 47 have none; 356 reach more than 30 of the 36 areas, and 981 none beyond their own. One that only adds a module edits `Mathlib.lean`, which two scripts import, so it has 2. A separate count (a Python script that reads each header line by line and walks the imports) agrees on the modules downstream and the areas reached of all 2,985 whose heads hadn't moved since the snapshot, once it read `import /- -/ Mathlib.Tactic` as Lean does; the 3 others have no radius, as for Rust. The report is otherwise the same as main's with the same TOML, lanes and order included. With everything cached, it took 30.1 and 27.1 s against main's 28.5 and 27.2 s (two runs each); the page grew from 10.8 MB to 12.7 MB and the JSON from 7.5 MB to 15.4 MB, with each way. In CI, on this pull request, Mathlib's first run with nothing cached took 30 minutes on a 4-core runner: a snapshot of 902 s and 810 GraphQL points, then a report of 826 s, fetching 2,976 heads |
| 6 (done) | Declared stacks, and a waiting lane. `[stacks] phrases` names what a line of a description starts with, after a list mark and an unticked task box if any, before the changes it is built on, as Mathlib's template writes `- [ ] depends on: #123` and ticks the box once #123 is merged; a line in an HTML comment, prose ("This depends on #12") and a placeholder (`#abc`) aren't declarations. A change is stacked on each change compared with it that it declares, as on one whose commits it holds: shared commits find half of Mathlib's, as a change that holds most of its base's commits and few of its own holds the other as much as the other holds it, which the commits alone take for history both share, and the same work. A declaration the commits contradict, or that would close a cycle, is left out, read in number order; and a change's bases' bases are its own, through declarations or commits, so commits two changes share as work of a base one of theirs is built on are no evidence they are the same work. Nor do a change and one it is declared built on conflict or overlap, as was already so of a stack by commits: merging the base first settles what they share. A stacked change's size is of its own commits, each file at most what its diff changes, since summed its commits count a line each time a long-lived branch reworks it: both are at most its own work, the diff holding its bases' too; a file the diff doesn't list, its commits changed and changed back, unless the source listed only some. One whose bases hold none of its commits is sized by its diff. `[lanes.waiting]` says what makes a change not ready for review, `drafts` and `labels`: such a change goes to the waiting lane whatever its risk, its row, the CSV's new `waiting` column and the JSON say why, the page and the text state the rule, the page lists no next reviews for it, its plans consider none (one chosen by number is left out, with why, as a draft is), the history counts it, and the board's Lane field gains a `waiting` option, which a board made before needs only once an item waits. A target that sets neither has no waiting lane. Mathlib's TOML waits on drafts and on the 15 labels its review dashboard (`queueboard-core`) reads as not awaiting review, and declares with `depends on` | Mathlib's review lanes hold only what can be reviewed now, and its declared stacks are stacks. Measured 2026-12-09 at 89cf8dfb (2,988 open pull requests): 2,206 wait, 762 of them drafts and 1,290 labeled `merge-conflict`, 713 `awaiting-author`, 561 `blocked-by-other-PR` and 338 `WIP` (1,163 have more than one reason), so the lanes hold 782: fast 532, standard 199 and careful 51, where main's held 1,727, 926 and 335. Stacks went from 398 to 628, 225 of the 230 added labeled `blocked-by-other-PR`, and series from 205 to 322; of 948 duplicate pairs, 368 are gone, 352 of them one built on the other and 16 sharing only the commits of a base both are built on, and clusters went from 216 to 112; and 133 of the 1,219 pairs that conflict, each a change and one it declares it is built on, no longer count. With main's TOML, the sizes alone made 270 stacked changes smaller, from 1,550,862 effective lines to 205,648 in all, and 75 tiers lower, so the careful lane went from 335 to 298; and bases' bases took #44577 off #29533's direct bases, which it reaches through #26218 and #46021, and lowered the commits 9 duplicate pairs share. On Candle, 7 of its 14 stacks are smaller, #2920 from 193 effective lines to 77.5 and #3592 from 305 to 173.5, with no tier or lane changed and places within the standard lane moved; the report is otherwise the same as main's at both revisions, the CSV with an empty `waiting` column, and the same with nothing cached and after the move. From the cache, with git refused the network so that fetching the 3 heads that moved since the snapshot fails at once, a report of Mathlib takes 28 to 31 s, as main's takes 28 s, and 75 s of CPU, against 64 s with main's TOML and 68 s for main's binary; fetched from GitHub, those 3 heads made a report take from 31 s to 17 minutes, main's as well. Candle's report takes 36.9 s at the older revision, 17.5 s after the move and 7.1 s again, as main's takes 38.4, 15.7 and 7.4 s. |
| 7 | Lean's declarations (L2). A Lean file's items are its declarations, as a Rust file's are its functions, methods, types and macro calls: facts read both sides of each changed `.lean` file, a renamed one's both in the language of its new path, and keep the declarations its changed lines are in, and those it adds, so two changes that change the same declaration overlap, and two that add the same one, by its full name in the same file, look like the same work. Lean's syntax is extensible, so a file isn't parsed: its commands are found where they start, at a line's first column as Mathlib writes them, with a doc comment, an attribute, a modifier, a `#` command or a command's keyword, Lean's and Mathlib's, past comments and strings, raw strings (`r#"..."#`) too; a line that starts with anything else (a match arm, `where`, `deriving`, a proof that isn't indented) goes on with the command before it. A declaration (`theorem`, `lemma`, `def`, `instance`, `structure`, `class`, `inductive`, `abbrev`, `example`, `axiom`, `opaque`, `alias` and Mathlib's `irreducible_def` and `proof_wanted`) is named by its name under the namespaces open, each part of a dotted `namespace` a scope of its own that `end` closes, unless it starts with `_root_`; one without a name, an anonymous instance or an example, by its header up to `:=`, `where` or `\|`, its comments left out; and declarations of one name in a file, as examples of one statement are, by their order too, the second `name (2)`. It spans its doc comment, attributes and modifiers, and its lines up to the last with code before the next command, so blank lines and comments between declarations belong to none; a command that ends with `in`, as `open Foo in` does, is its first line. Other commands are no items. The page's glossary says overlaps change the same declarations on a Lean target. The facts' version goes up, so every change's facts are read again once | Mathlib's pull requests overlap, and add the same declarations. Measured 2026-12-10 on Mathlib at 89cf8dfb: its 9,387 files hold 281,905 declarations, 24,106 named by their header; within a file no two share a name but bare `example`s, in 3 files, and one spans more than 300 lines, a 376-line `partial def`. Of the 2,988 open pull requests, 10,473 pairs overlap, where none did, among 1,464 pull requests, 200 of them pairs of two ready for review; 248 more pairs look like the same work, 151 for the declarations both add alone, 70 for alike titles and a declaration both change that few others do, and 27 for both, none fewer, and 336 others gain evidence, so 148 pull requests gain the duplicates check and clusters go from 112 to 167. Reading the facts of 2,984 pull requests again takes 850 to 980 s of CPU once, 209 and 230 s in two runs and 18 minutes in a third; then a report takes 27 s, as main's takes 32 s. Candle has no Lean files, so its report is the same as main's at both revisions, with nothing cached and after the move; in two runs of each, it takes 37.9 and 39.9 s at the older revision, 15.4 and 16.1 s after the move and 7.2 to 7.5 s again, as main's takes 39.8 and 45.2 s, 16.4 and 23.9 s, and 7.3 to 9.5 s. |

### M5: Forks

Review is what holds a backlog up: a pull request ready to merge can wait
for months, and so can what it fixes. A fork that moves faster shows the
fixes work, and gives those who need them a way to use them now. The
report already chooses what such a fork would hold: `together` finds the
set of open pull requests worth most that merge together, that aren't
the same work, and that come with those they are stacked on (see
[Merging together](#merging-together)). So a fork is the target's
revision with that set merged in, made again each day by the workflow,
built and tested: upstream plus the best ready pull requests. Its
history is a merge commit per pull request, and the report's page is its
changelog, what is in it and why, and what is left out and why. The
choice is the public ranking's, not the fork keeper's; a fork that holds
its keeper's own pull requests, chosen by number, says so.

Lean is the exception that makes a fork more than faster. lean4 takes no
pull requests from outside (M4 plan item 3), so a fork is the only place
an outside fix can be merged at all. That fork is a target of its own:
outside contributors open pull requests against it, the report ranks them
as any target's, and each fix carries its evidence, Lean's own tests
passing on it and Mathlib building against it, for the issue it fixes to
link to. Using another toolchain costs users more than using a fork of a
Rust crate does (Mathlib's prebuilt cache is built for the official one),
so its readers are contributors and the FRO first.

Before a fork is published, it is the ranking's test. The plans the
report draws say which pull requests are ready to merge, together; a
build says whether they are: a pick that doesn't compile on the revision,
or fails its tests, is one the ranking got wrong. So the picks of each
lane are built daily, and what fails counts against its place; and each
day's picks are kept, to be scored against what the maintainers then
merge or close. Only then is a fork made of them.

Plan:

1. **A branch from a plan** (step 1): `together --branch NAME` makes its
   set a branch of the clone.
2. **Built and tested** (step 2). The target's `[fork]` steps say how to
   build and test it; a branch that fails one its revision passes is cut
   at the first merge that fails it, which is left out with why, with
   those stacked on it, and merged again without them.
3. **Sandboxed** (step 3). The steps run the pull requests' code, and the
   ranking's picks are anyone's, so with `--sandbox` each commit's steps
   run in a fresh container of the target's `[fork.sandbox]` image, made
   ready by the revision's build, with no access to the machine but the
   checkout, nor to what an earlier commit's steps did. A job that ran
   them unconfined on a GitHub runner, where its user has sudo, could take
   the runner's cache token and leave the next day's report job a
   snapshot of its own making, and that job holds the board's token.
4. **The picks, built daily.** The workflow builds each lane's plan,
   sandboxed, in a job of its own with no secrets, and keeps what it
   found; the page shows it with each lane's plan.
5. **Failures count.** A pull request whose merge fails a step its
   revision passes breaks a check that says which, with what it printed,
   and its place falls.
6. **Outcomes.** Each day's picks are kept, and scored against what the
   maintainers then merged or closed, beside orders such as oldest first
   or most reactions.
7. **Published.** The target's `[fork]` (whose `fixes` are M4's) names
   the fork's repository and its `branch`; the daily workflow pushes the
   branch there, with a token that can push to that fork alone, and the
   page says what the fork holds, what is left out, and how its build
   went.
8. **A fork's set.** Of more than one lane, the first few of each, or
   pull requests chosen in the config.
9. **Lean's fork**, a target of its own, as above.

#### M5 steps

Each step is one PR.

| Step | Scope | Done when |
|---|---|---|
| 1 | A branch from a plan. `together --branch NAME`, with a lane, a topic or pull requests, makes the plan's set a branch of the clone: the revision with each pull request merged in, as a merge commit of the branch so far and its head, by number, each after those it is stacked on, so that one stacked on another merges from it. Its commits are the tool's (`contribution-impact-ranking`), each dated as the later of its parents, and each message is the pull request's number and title, in ASCII, with nothing that moves with the backlog, such as its place or score: so the same set on the same revision makes the same branch, and a day without change has nothing to push. Nor does a message link the pull request, or any issue its title names, by a URL or `#` and its number: pushed to a fork, a commit that does shows on the issue's timeline, again each day the revision moves. The work clone makes the commits, and the clone fetches them, with the tool named in the branch's reflog. Made again each time, a branch of the name is replaced only if the tool set it last, to where it still is, as its reflog says: so never one someone made, even from the tool's, nor one they moved since; and the one checked out only if it is already there, since git won't move it. A name git doesn't take as it is, a set none of which merges, and no set at all are refused, before the report is built | Of the 21 open pull requests of this repository's author in Candle, at 27c71477 (2026-12-03), 11 merge together as a branch in 9 to 13 s, 46 files and 6,902 lines added: 8 left out conflict with the revision, one is a draft and one the same work as one merged. By number, its tree is the one merging them in the plan's order makes. Made again, the branch is the same commit, checked out or not; a branch of the author's own is refused before the report is built, and one checked out isn't moved |
| 2 | Built and tested. `together --branch NAME --build` runs the target's `[[fork.steps]]`, each a program and its arguments with a time limit, in a checkout of the branch: a worktree of the clone beside the snapshot (`<snapshot>.checks`, marked as the tool's in its own git directory, which neither cleaning nor checking out touches; anything else there, even a worktree of the clone someone added, with their work in it, is in the way, and said to be), kept between runs so that a build reuses what the last one built, and cleaned of what git doesn't ignore before each. `[fork] keep` names what git ignores that a run may reuse (Candle's `/target`); all else it ignores is removed as a run starts, so a `Cargo.lock` is resolved afresh each run, as CI resolves it, and kept to while bisecting. When the branch's last commit fails a step, its revision is run too, and again if it fails: if it fails that step, or one before it, which merge fails the branch's step can't be known, so the tool says so and leaves none out; a step it fails after that one hides nothing. Otherwise the first merge that fails is found by halves, as `git bisect` finds a commit, each commit run once, and the one found run again, so that a test that fails now and then isn't put down to a merge; its pull request is left out with the step and 40 lines of what it printed, from the first line the step's `quote_from` regex matches (Candle's: cargo's first error, or its tests' failures, which cargo's warnings may follow), or else its last, with those stacked on it, and the branch is made again without them, its commits before that merge the same, and run again. A merge that then conflicts, one that merged cleanly only after one left out, is left out too, with those stacked on it. A step stopped at its time limit is stopped with what it started (its process group); a program that isn't there is an error, not a failure of the branch's. With `--json`, the branch made and what building it found follow the plans. Candle's steps are what its CI runs on Linux: `cargo fmt --check`, `cargo check --workspace --all-targets`, clippy with `-D warnings`, the tests, and the doc tests. Building runs the pull requests' code, so `--build` is asked for, never implied, and is for sets one trusts, or a sandbox | In a scratch clone of Candle, the author's pull requests only: at today's main (27c71477) on rustc 1.94.1 the revision fails `check` itself (hf-hub 1.0 needs sysinfo 0.39.6, which needs rustc 1.95), and the tool says so and leaves none out. At main of 2026-08-23 (81f247a8), 10 of the author's 15 pull requests from before September merge together, and pass `check` in 86 s, the tests in 107 s and the doc tests in 15 s from nothing; with all five steps and the build kept, in 69 s. With a step added that fails once #3665's `RawInterleavedKvCacheF16` is in, #3665 is found by halves, #3668, stacked on it, is left out too, and the branch of the other 8 passes all six. On rustc 1.100.1, at today's main, 11 of the author's 21 merge together; #3450 and #3458 fail `check`, twice each, quoted from cargo's first error: their examples call `hf_hub::api::sync::Api`, which hf-hub 1.0, on main since they were opened, no longer has, though git merges them cleanly. The branch of the other 9 passes all five steps (with the build kept: fmt 1 s, check 14 s, clippy 15 s, tests 92 s, doc tests 18 s), and the JSON says so with the plan. A relative `--db`, from another directory, puts the checkout beside it |
| 3 | Sandboxed. `together --branch NAME --build --sandbox` runs each commit's steps with docker in a fresh container of an image made ready once a run, before any pull request's code has run: the target's `[fork.sandbox]` image, pulled afresh unless `pull = false`, with its `setup` commands run in it, then with the steps run on the revision, with the network, whatever they find, and saved as an image of the tool's, replacing the last run's. So each commit's container starts with what the revision's steps built and fetched outside the checkout (Candle's: cargo's home and its target, in `/cache`, which is `HOME`), and with nothing an earlier commit's steps did; its checkout is cleaned of all git ignores. The steps run as the checkout's owner, with the checkout at `/work`, no capabilities, nothing setuid, at most 4,096 processes, and the `env` it names: first the sandbox's `fetch` commands, with the network, then the steps, without it unless `network = true` (Candle's, as candle-datasets' tests download from the Hub). What a step prints goes to a file, so a process it left running can't hold it open; that process is stopped before the next step. A program the image lacks, docker failing, or the container stopping is an error, not the commit's failure. Sandboxed or not, the tool runs git on the checkout only by its git directory in the clone (`--git-dir`, `--work-tree`), found from the clone's own list of worktrees, whether git wrote the path there absolute or relative, so a `.git` that a step rewrote, as a repository whose hooks run what it likes, makes git run nothing; it sets `.git` right again after each commit, and if a step made something its owner can't change (`chmod 000`), makes it changeable again so the checkout can be cleaned. The plan's later steps are renumbered: the ranking's picks built daily (4), failures counting against a place (5), outcomes (6), then publishing (7) | Unit tests: a checkout whose `.git` is made a repository with the commits and a `post-checkout` hook runs the next commit with the hook unrun, and is set right, opened or run, even made unreadable; a step that locks a directory and the checkout itself leaves the next run clean; a worktree the clone names by a relative path is found; a container drops its capabilities and mounts a checkout whose path has commas and quotes. With docker (`CIR_SANDBOX_TMP`, `CIR_SANDBOX_IMAGE`): steps see the setup's file, `HOME`, the owner's id, what the revision's steps and the commit's fetch left, and no network; nothing an earlier commit's steps left, in the checkout or the container; a step's straggler holding its output doesn't hold the step, and is stopped; one past its limit is stopped, in the revision's build too; what a failing step printed is quoted; a missing program and a stopped container are errors; no container is left, and the last run's images are replaced. On Candle at main of 2026-08-23, in containers of `rust:1.94.1` (emulated on an arm64 Mac, through colima), with rustfmt added by the setup and the steps without the network: of #3664, #3665 and #3666, a step that fails once #3665 is in finds it by halves, twice, and the branch of the other two passes fmt and a step that sees no network, in a minute in all |
| 4 | The picks, built daily. `targets` lists, for each target with `[fork]` steps and a `[fork.sandbox]`, the review lanes (fast, standard, careful), and the daily workflow builds each lane's plan in a `picks` job of its own: the plan's set merged as the branch `picks-<lane>` of a fresh clone, at the revision the day's report compared with (the remote branch set back to it), from the snapshot the report job saved that run and no other, with `together --lane L --branch picks-L --build --sandbox --json`. The job holds no secrets, its token can only read, it saves no cache, and the pull requests' output it logs can issue no workflow commands (`::stop-commands::`); what it found, JSON, is kept as an artifact, only as data. A `page` job per target, apart from them, makes the report again from the same snapshot at the same revision, with `report --built` and what the lanes' jobs kept, and replaces the report job's page with it: in "Merge together", each lane's plan says how its set built (the branch, each pull request left out once built with the step it fails and what it printed, and the steps the branch passes with their times, or that the revision itself fails, twice), as `report.json` does; a target none of whose lanes was built keeps the report job's page. Candle's sandbox builds as its CI does on Linux, with nothing incremental and the tests linked with lld (added by the setup), and with no debug info, so the build fits a runner's disk, from which the job first removes toolchains it doesn't use. Two holes in step 3 are closed: what a step printed in a container went to a file in a directory the container can write, which a step could replace with a link to a file of the machine's, to have it quoted on the page, or a pipe, to hang the tool, and which a run's commits shared; now each step prints to a file of its own, named afresh in that directory, emptied of all an earlier step left, made the owner's to change again, and only a file there is read. And a failed step's output is read a line at a time, each cut at 500 bytes, and no further than the quote needs, so no amount of it can exhaust the tool's memory; and what a step printed in a container is opened only as a file, neither following a link nor waiting on a pipe, and checked once open, and of it only the first and last 32 MiB are kept, so no amount of it fills the machine's disk. `together --minutes M` gives the build a time: no step runs past it, one still running then stopped with all it started and the commit's run left unfinished, and the build stops with what it found, those left out so far, saying it stopped and what it hadn't done (the workflow gives each lane 300 of its job's 330). A lane whose plan in the day's report merges none isn't built, and is noticed. The pull requests' output goes to the job's log only, not its summary, where it would be read as Markdown; the summary says what was found from the JSON's numbers and the target's step names. The page job reads only its target's lanes, by name, and the page names the lanes built, and warns of a set built whose plan it hasn't | Unit tests: `targets` lists Candle's three lanes, and none for a target without a sandbox, or without steps; what `together --json` prints with a branch built is read back as it was, and one not built, of no plan or not JSON is refused; a quote cuts a long line, keeps a line without an end, and reads past nothing it needs; the page shows a lane's set built inside that lane's plan only, escaped into ASCII, with what a step printed, or the revision's failure, and says when it was built on another revision. With docker: a step that links its output file to a file of the machine's, or makes it a pipe and locks the directory, has neither read, and the next step's output is its own. On August Candle, with the author's pull requests, a branch built in containers by `together --json` is read by `report --built` and shown with the standard lane's plan, and in `report.json`. A build out of time stops with what it found, before the branch is run, while finding which merge fails, or once one is left out; another error is still one. A step still running at that time is stopped with what it started, though its own limit is far off, and none starts after, nor is its commit checked out. Of what a step printed, a link to a file of the machine's is unread, a pipe isn't waited on, a socket is said unreadable, and of a sparse file of 1 TiB 64 MiB are kept, its ends; the page says a stopped build, names only the lanes built, and warns of a set whose plan it hasn't. On Candle at 27c71477, `together --lane fast --branch picks-fast --build --minutes 0` makes the branch of 7, runs none of their code, and says it stopped before the branch was run, as the page made from it does |

### M6: Hugging Face and PyTorch

Open backlog on 2026-11-25 (GraphQL `totalCount`):

| Repository | Language | Open PRs | Open issues |
|---|---|---|---|
| transformers | Python | 769 | 391 |
| datasets | Python | 727 | 985 |
| lerobot | Python | 725 | 302 |
| diffusers | Python | 672 | 967 |
| candle | Rust | 465 | 547 |
| tokenizers | Rust | 128 | 85 |
| smolagents | Python | 123 | 457 |
| trl | Python | 122 | 156 |
| safetensors | Rust | 88 | 57 |
| text-embeddings-inference | Rust | 46 | 155 |
| peft | Python | 42 | 71 |

`text-generation-inference` is archived.

The large backlogs are all Python, so Python matters more than the next
Rust repository. Plan:

1. **`tokenizers` first.** Rust, so it tests whether the config schema
   generalizes without any new code. Its Python, Node and WASM bindings live
   in the same repository (`bindings/`), which makes it a first test of
   mixed-language end points.
2. **`transformers` next.** The largest PR backlog, and its layout
   (`src/transformers/models/*`, one directory per model) matches Candle's
   end-point model directly. It needs:
   - a Python code-graph backend: tree-sitter for L2 and `scip-python` for L3
     (to evaluate). L1 becomes the package/import graph instead of
     `cargo metadata`;
   - generated-code handling: `modeling_*.py` files generated from
     `modular_*.py`, and `# Copied from` blocks kept in sync by a script, are
     one logical change spread across many files. Weight the generated side as
     `generated` (0) and attribute reach to the source. Verify this in a
     snapshot before designing it.
3. **`diffusers`, then PyTorch, then `lerobot` and `datasets`.** Each one
   gets a snapshot like Candle's first, so its fixtures exist before its
   config does. PyTorch (4,317 open PRs and 14,908 open issues on
   2026-12-07) is scoped to one backend: MPS alone is Candle-sized, 123
   open PRs in the research. It needs stacks made with `ghstack`, whose
   PRs share no commits (each PR's base tree is the head tree of the one
   below it, in 64 of 64 sampled), diffs from the base commit, and a filter
   by path. Its reverts, each with a reason and a class, are the best
   ground truth found for M8.

### M10: Linux kernel (long term)

The kernel is the hardest test of running from outside, and the furthest from
Candle's shape:

- **No pull requests.** `torvalds/linux` on GitHub has no pull requests and
  no issues (checked 2026-11-26). Patches go to mailing lists, which are
  archived on lore.kernel.org and tracked per subsystem in patchwork. Ingest
  needs a mailing-list source next to `github`. A patch series becomes an
  `Item` of kind `change`, with a non-numeric id (the cover letter's
  Message-ID) in place of `number`. This is why nothing GitHub-shaped leaves
  `github.rs`.
- **Versions instead of force-pushes.** A resent series (v2, v3) replaces the
  previous one. `patch-id` links versions the same way it links rebased
  commits.
- **End points from `MAINTAINERS`.** Its `F:` patterns map paths to
  subsystems, so the target config can be generated rather than written by
  hand. Architectures (`arch/*`) are the machine-coverage axis.
- **Reach depends on the build config.** Whether code is compiled depends on
  Kconfig, so reach needs a set of reference configs. For L3, `scip-clang`
  (to evaluate) indexes from `compile_commands.json`.
- **Ground truth for bugs raised.** `Fixes:` trailers are standard (see
  [prior art](research/prior-art.md#linux-kernel-general-knowledge)), so M8
  has years of declared regressions to calibrate against.
- **Scale.** Far more traffic than any GitHub target. Ingest has to be
  incremental from the first run.

## Open questions

- **Name.** `contribution-impact-ranking` for now. Alternatives considered:
  `pull-request-impact-ranking` (leaves out issues), `review-queue-ranking`
  (leaves out impact), `change-impact-ranking`.
- **License.** Decided: dual MIT / Apache-2.0, matching Candle and most of
  the Rust ecosystem.
- **When to show Candle's maintainers.** Planned: once the page is public
  and reads without us (M3 steps 3 and 4), then ask what they would want
  from stage 2.
- **Benchmark block format.** TOML as above; YAML; or parse `llama-bench`
  style tables directly.
- **Choosing the PR to keep in a duplicate pair.** Rule only, or rule plus a
  human confirmation stored in the target config. Clusters are families
  (Candle's largest holds 9 PRs that add KV-cache methods to models), so
  one PR to keep per cluster doesn't fit.
- **Stray edits, or the model an addition builds on.** Of the 23 Candle
  additions that edit other end points, some are stray (#3458's Gemma 4
  files), but most edit the model they build on (#2813, Gemma 3 vision,
  edits `gemma3.rs`). M2's references can tell them apart: an edit to an
  end point the addition's code uses is part of it.
- **Text references to numbers the snapshot lacks.** `snapshot` fetches
  the issues GitHub says open PRs close, but not numbers only named in
  text, which may be PRs: on Candle 7, one a closed issue (#3028).
- **Demand decay.** Half-life for thumbs-up on old issues. Needs when each
  thumbs-up was given, which the snapshot doesn't fetch yet.
- **A composite rank.** M3 step 6 makes review order a product of
  weighted factors, `(1 + votes)^a x (1 + conflicts)^b / hours^c`, each
  factor shown beside the result (principle 2). Still open: reach, and
  unblocking (the PRs stacked on a change, the issues it closes). The
  thinking that led there: a product of weighted factors would let each
  target tune it, as `votes^a * reach^b / hours^c` with the exponents in
  the target's TOML. In a product, a
  constant multiplier on a factor changes no order, so the weights must be
  exponents, or factors of the form `1 + a * log(x)`. Principle 1 is the
  trade-off: reach is risk as well as value, so a product with reach in it
  is the blended number it rules out, unless the tier keeps setting the
  lane. Maintainers' feedback after M3 says which factors matter, and M2
  makes reach count functions. A factor suggested 2026-12-04: a small
  change that many others overlap is worth reviewing early, since merging
  it settles the lines they share and they rebase on it, as `1 + a *
  log(1 + n)` over the n changes it overlaps. It needs overlap by lines, not
  by function: on Candle, 352 of 496 open PRs overlap another by function,
  but the functions most shared are dispatch functions each op edits in
  its own arm (`simple_eval_` in 737 pairs, `Tensor::backward` in 377),
  so 45 PRs of at most 50 effective lines overlap 5 or more others, mostly
  through those two. Changed lines that overlap, or a conflict `git
  merge-tree` finds, say which pairs merging one first would settle. Step 6
  uses `git merge-tree`, which found that edits in those functions do
  conflict, though less than they overlap: of 2,453 pairs that change a
  file in common, both merging cleanly onto main, 309 conflict, and half
  of those only in test files where each appends its tests
  (`candle-onnx/tests/ops.rs` in 49 pairs). Whether such a conflict, easy
  to resolve, should count less (as a test line counts less in effective
  size) is for maintainers to say.
- **Graph layout in the browser or in Rust.** elkjs in the browser allows
  expanding ellipses in place. Layout in Rust would give static SVG that
  works without JavaScript and in PR comments, but refolding would mean
  regenerating it.
