# contribution-impact-ranking

Ranks a GitHub repository's open pull requests and issues by **impact**, so
maintainers can review in an order based on risk and value rather than age or
noise.

For every open contribution it answers four questions:

- **How far does this change reach?** Which functions it modifies, and how many
  models, backends and examples depend on them. This blast radius is also the
  risk.
- **What is it worth?** Measured speedups x models affected x machines
  measured, plus demand (thumbs-up reactions) carried over from the issues it fixes.
- **How does it relate to other open work?** Duplicates, PRs that edit the same
  code, stacked series, and the issues it closes.
- **What should be reviewed first?** Base PRs before the PRs stacked on them,
  one chosen PR per duplicate cluster, and a fast lane for low-impact changes
  such as a single new model.

The first target is [huggingface/candle](https://github.com/huggingface/candle).
The tool is meant to run against any repository, including ones you don't
maintain. Repository-specific knowledge lives in a config file, not in code.
Everything is built in Rust.

## Status

Milestone 1 is done. The development path (milestones, M1 steps, and the
plans for Lean, more of Hugging Face, PyTorch and the Linux kernel) is in
[docs/design.md](docs/design.md#milestones). Implemented so far: `check-config`
(M1 step 1), `record-fixtures` (step 2a), `snapshot` (step 2b), and
`analyze`, which shows types and reach (step 3) and, from PR heads fetched
into a work clone, machines and stacks (step 4; `record-facts` freezes those
facts for tests), overlapping and duplicate PRs with their clusters
(step 5), and for each PR its votes (its own and those of the issues it
fixes), effective size and risk tier (step 6). `report` writes the same
analysis as one HTML page, with each lane in review order, plus CSV and JSON
(step 7). The page also draws the work graph, the overlap of duplicate
PRs, the dependency tree and each PR's reach, folded to fit one screen
(step 8). It opens on an overview that counts the PRs and issues of each
topic, with a tab for each view, and a topic filter applies to every tab
(step 9); topics are rules in the target's TOML, and a subtopic such as
`model-abstraction/kv-cache` is part of its topic (M3 step 5). Within a
lane, pull requests go by a score of their votes and the open pull requests
they conflict with, by `git merge-tree`, over their review time, with
weights in the target's `[rank]` (M3 step 6). Issues with fixes waiting on
merge are grouped into problems, each with its fixes smallest first, and a
dependencies tab shows the PRs that bump the same dependency together, with
what main requires now (step 10). A checks tab lists the
PRs that break a principle, each with its evidence: they fix a closed issue,
duplicate an open PR opened before them, add an end point and edit others,
or are too large for one review (step 11). A repeated code tab maps the
code written in several files that one shared version could replace, such
as the `RotaryEmbedding` each model defines, with the open PRs that edit a
copy (M2 step 1). A PR that adds a copy of code in another file breaks a
check that names what it copies, and one that replaces copies with a shared
version scores higher for each copy it replaces (M2 step 2). Each PR's
blast radius counts the end points its edits reach through code, from a
graph of every Rust item at the revision and the items its code names: a
change to `candle-nn`'s `layer_norm` reaches the 90 of 123 models whose
code can run it, and the reach map shows the way to each (M2 step 3). It
needs no server, so it can be opened from disk:

```sh
cargo run --release -- report --target targets/huggingface-candle.toml \
    --repo ../candle --rev upstream/main
```

Milestone 3 puts the report in front of Candle's maintainers. A scheduled
workflow (`.github/workflows/report.yml`, M3 step 1) runs `snapshot` and
`report` daily, keeping the snapshot between runs in the Actions cache,
and deploys the page to GitHub Pages:
<https://drjesseglass.github.io/contribution-impact-ranking/huggingface-candle/>.
`sync-project` (step 2) puts every open PR on a GitHub project board, with
its lane, place, risk tier, votes, review hours, types, topics, checks,
cluster, stack and machines as fields to group, sort and filter by, writing
only what changed since the last run: Candle's is
<https://github.com/users/DrJesseGlass/projects/2>, as `[board]` in its
TOML says. The page opens on what
to do (step 3): the next reviews in each lane, the PRs to ask their authors
to split, and those that may close, with every term explained; each row
says why it is at its place, and each board item links to its row. Each
day's counts (open PRs and issues, each lane, each check) are committed to
[history/huggingface-candle.csv](history/huggingface-candle.csv) (step 4),
the backlog's history; `count --history <csv>` sets a day's row.

Before opening a pull request, `related` (step 7) says what open work a
branch touches: run in a clone with the branch checked out, it checks it as
the pull request it would open, and lists the open PRs it is stacked on,
duplicates, conflicts with, fixes the same issues as, or changes the same
items as, each with the evidence, and where the report would place it.
On a branch that is already a pull request, with new commits, it checks
the branch in that pull request's place. `--json` is for agents:

```sh
cargo run --release -- related --target targets/huggingface-candle.toml \
    --repo ../candle --rev upstream/main
```

To merge several at once, `together` (step 8) says which open PRs to merge
together, and in what order: of a lane's first 12, a topic's, or the ones
given, the set worth most in which none conflict or are the same work and
each comes with the PRs it is stacked on, merged with git one at a time.
It says why each of the rest is left out, and which open PRs then need a
rebase. The page's "Merge together" tab draws the plan of each lane and
each topic:

```sh
cargo run --release -- together --target targets/huggingface-candle.toml \
    --repo ../candle --rev upstream/main --lane fast
```

Milestone 4 widens the tool to Lean, after the fixes any second target
needs. The first (M4 step 1): a pull request that targets another branch,
such as a release line, or another pull request's branch that lands there,
is compared with that branch, and only with the pull requests that land
there too. `[repository] branch` in the target's TOML names the branch
`--rev` is. The second (step 2): the workflow runs once per TOML in
`targets/`, and publishes each target's page in a folder of its own, with
a page listing them at the
[site's root](https://drjesseglass.github.io/contribution-impact-ranking/),
a history per target, and the board its TOML names; adding a target is
adding its TOML. The third (step 3): a main branch that moves on no longer
redoes the work: facts and merges are cached by what they depend on, so
only the pull requests a new commit meets, by changing their files or
taking in their commits, are read and merged again; and the work clone
borrows the clone's objects rather than copying them, keeping only what
its pull requests' heads reach beyond the revision, which a later clone
may lack. Each run says how many it read and merged. The fourth (step 4):
two pull requests are merged together only where the lines they change
touch, as git's merge conflicts there and nowhere else; of the 220,120
pairs of Mathlib's open pull requests that share a file but no commits,
most through `Mathlib.lean`, 218,940 change lines apart, and a full
report of Mathlib takes 10 minutes. The fifth (step 5): Lean's module
graph, each file a module that imports what its header names, so a pull
request reaches the modules that import those it edits, directly or not,
and their areas; each row says how many modules that is, those a build
may build again. Mathlib is a target: its TOML,
[targets/leanprover-community-mathlib4.toml](targets/leanprover-community-mathlib4.toml),
makes its areas the directories its `t-*` labels name, and its topics
those labels. The sixth (step 6): a pull request not ready for review, a
draft or one labeled as waiting on its author or another pull request,
goes to a waiting lane apart, so the other lanes hold what can be reviewed
now: 782 of Mathlib's 2,988 open pull requests; and a description's
`- [ ] depends on: #123` makes a stack, as shared commits do. The seventh
(step 7): Lean's declarations, each `theorem`, `def` or `instance` by its
full name, found by where Lean's commands start, so two pull requests that
change the same declaration overlap, and two that add the same one look
like the same work, as Rust's items do: of Mathlib's open pull requests,
10,473 pairs overlap, where none did before.

Milestone 5 makes forks from what the report chooses: a target's revision
with the best ready pull requests merged in, made again each day, built
and tested, with the page as its changelog. The first (M5 step 1):
`together --branch NAME` makes its set a branch of the clone, a merge
commit per pull request saying which it merges, made the same way each
time, so the same set makes the same branch. It replaces a branch of that
name only if the tool set it last, to where it still is:

```sh
cargo run --release -- together --target targets/huggingface-candle.toml \
    --repo ../candle --rev upstream/main --branch next 4207 4194 3666
```

The second (step 2): with `--build`, the branch must pass the target's
`[fork]` steps, run in a checkout of it beside the snapshot. Candle's are
what its CI runs on Linux: format, check, clippy, tests and doc tests. A
pull request whose merge first fails one, twice, found by halves as `git
bisect` finds a commit, is left out with what the step printed, from its
first error, with those stacked on it, and the branch is made again
without them. A step the revision fails too leaves none out. The steps
run the pull requests' code: build only a set you trust, or in a sandbox.

The third (step 3) is that sandbox: with `--sandbox`, each commit's steps
run with docker in a fresh container, as the checkout's owner, with no
capabilities, and of the machine only the checkout. Its image is the one
the target's `[fork.sandbox]` names, made ready once a run, before any
pull request's code has run: by its setup (Candle's adds rustfmt and
clippy to the latest stable Rust), then by the steps run on the revision,
whose build each commit's container starts from, so nothing one pull
request's code does reaches another's run. The steps go without the
network once the sandbox's `fetch` is done, unless it says they keep it
(Candle's do: a test downloads from the Hub). And the tool runs git on the
checkout only by its git directory in the clone, so nothing a pull
request writes there, `.git` included, makes git run what it says. That is what lets the ranking's
picks, anyone's code, be built each day, as a test of the ranking: a pick
that fails to build is one it got wrong.

The fourth (step 4) builds them each day. For a target with a sandbox,
the daily workflow builds each lane's plan in a job of its own, with no
secrets: the set merged as a branch at the day's revision, the steps run
on it, and a pull request whose merge fails one left out, with what it
printed. A job apart then makes the report again with what they found
(`report --built`), so on the page each lane's plan in "Merge together"
says how its set built. `--minutes` gives a build a time, at which it
stops a step still running, starts no other, and says what it found:

```sh
cargo run --release -- together --target targets/huggingface-candle.toml \
    --repo ../candle --rev upstream/main --lane fast --branch picks-fast \
    --build --sandbox --minutes 300 --json > picks-fast.json
cargo run --release -- report --target targets/huggingface-candle.toml \
    --repo ../candle --rev upstream/main --built picks-fast.json
```

## Documents

| Document | Contents |
|---|---|
| [docs/design.md](docs/design.md) | The model (two graphs, separate scores), review ordering, GitHub integration, Rust architecture, milestones, open questions |
| [docs/research/prior-art.md](docs/research/prior-art.md) | What nixpkgs, Rust, Kubernetes, Linux, llama.cpp, VS Code, GitHub and others already do, and the gap this project fills |
| [docs/research/candle-snapshot-2026-11-25.md](docs/research/candle-snapshot-2026-11-25.md) | Evidence from Candle's open backlog: duplicate clusters, stacks, blast radius, votes |

## Why

On 2026-11-25 Candle had 468 open pull requests and 547 open issues. A few
queries showed:

- Five open PRs add backward passes to overlapping sets of fused ops
  (`rms_norm`, `layer_norm`, `softmax_last_dim`) in the same file,
  `candle-nn/src/ops.rs`. The related issue, #2168, is still open.
- One 2,770-line PR (#3668) is mostly four other open PRs: 18 of its 26 commits
  come from them.
- 388 of the 468 open PRs have no reactions at all, so voting can't order the
  review queue.
- `rms_norm` is referenced by 58 of 128 model entries. A one-file RoPE change
  in `quantized_qwen3.rs` reaches one model. Line counts don't show that
  difference.

## Contributing

The repo ships git hooks that reject non-ASCII text and Claude attribution in
commits. Enable them once per clone:

```sh
git config core.hooksPath .githooks
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
