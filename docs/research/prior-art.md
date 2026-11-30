# Prior art

Research done 2026-11-25. Each section covers what a project does, which part
of this design it overlaps with, and what to borrow.

Items marked *(general knowledge)* were not re-checked against a source during
this research. Verify them before depending on them.

## Summary

| Project | What it does | Which axis it covers |
|---|---|---|
| nixpkgs | Labels each PR with how many packages it rebuilds, per platform; routes mass rebuilds to a batched `staging` branch | Blast radius, per-platform split, risk-based merge lanes |
| Rust (rust-lang/rust) | triagebot labels and assigns reviewers by path; bors batches small PRs into rollups; rustc-perf benchmarks on request; crater tests against the whole crates.io ecosystem | Type, low-risk batching, perf evidence, measured blast radius |
| Kubernetes (Prow) | Size labels; `kind/` and `area/` labels; OWNERS files scope approval to directories | Size, type, path-scoped approval |
| Linux kernel | Path-to-maintainer mapping; `Fixes:` trailers name the commit that introduced a bug; a bot reports per-machine perf regressions | Bugs raised, per-machine perf |
| llama.cpp | Backend labels by path; perf PRs include `llama-bench` tables | Backend coverage, perf evidence |
| VS Code | Feature requests need 20 upvotes in 60 days to reach the backlog; ML classifier for labels and assignees | Votes as a gate |
| GitHub | Duplicate suggestions when filing an issue (preview); structured issue fields; Projects v2 custom fields | Duplicates (issues only), metadata, display |
| gitStream, CodeScene, Graphite | Risk tiers and auto-approval; hotspots and change coupling; stacked PRs | Risk tiers, stacks |
| PRioritizer (MSR 2015) | Learned ranking of open PRs plus pairwise conflict detection | Review order |

**The gap.** Each piece exists somewhere, almost always as a tool the
maintainers run on their own repository. Nothing found combines:

1. function-level blast radius inside a library,
2. a value score from measured speedups x models reached x machines measured,
3. duplicate and stack clustering turned into a review order,
4. running from outside, against a repository you don't control.

---

## nixpkgs (NixOS)

**What it does.** Every Nix package is a node in an exact dependency graph, so
evaluating a PR says precisely which packages would rebuild. CI labels each PR
with that count per platform, in buckets: `10.rebuild-linux: 1-10`,
`10.rebuild-darwin: 0`, up to `5001+`. Extra labels mark changes to the
standard build environment (`10.rebuild-*-stdenv`) and PRs that rebuild NixOS
tests (`10.rebuild-nixos-tests`). Labeling originally came from the ofborg bot
and now runs in nixpkgs' own GitHub Actions eval workflow.

PRs that cause mass rebuilds target `staging`, where changes are batched (slow
lane), instead of `master` (fast lane). PRs that rebuild NixOS tests target
`staging-nixos`, merged about once a week. A 2026 conference talk summarises
the routing as `5001+` -> staging and `1-10` -> master. The official thresholds
were not confirmed.

**Criticism.** A NixOS Discourse thread argues that the rule misfires on small
security fixes to widely used packages: the count says "huge" while the actual
risk is small.

- **Covers:** blast radius, per-platform split, merge lanes by impact.
- **Missing:** impact inside a library at function level, value, duplicates,
  stacks, review order.
- **Borrow:**
  - bucketed labels (ranges, not raw counts);
  - separate lanes by impact;
  - the lesson from the criticism: blast radius alone overstates the risk of
    small, well-tested changes to widely used code, so combine it with change
    size and test coverage.

The key difference from Candle: Nix gets its dependency graph for free. For a
Rust library, building that graph (crate -> module -> function -> model) is the
main engineering work.

Sources:
- [rebuild label bucketing commit](https://code.ornl.gov/nix/nixpkgs/-/commit/8e47d9eee184fb4783dda7a2024c36eb0b310ce3)
- [eval workflow (mirror)](https://tangled.org/tjh.dev/nixpkgs/blob/staging/.github/workflows/eval.yml)
- [Tracking nixpkgs merged pull requests (SCaLE 2026)](https://www.socallinuxexpo.org/sites/default/files/2026-03/tracking-nixpkgs-merged-pull-requests.pdf)
- [PSA: staging-nixos](https://discourse.nixos.org/t/psa-new-branch-staging-nixos/70657)
- [Security fixes should bypass staging](https://discourse.nixos.org/t/security-fixes-should-bypass-staging-unbound-cve-batch-as-a-case-study/78147)

## Rust (rust-lang/rust)

**triagebot.** `triagebot.toml` defines labels applied automatically when a PR
touches listed paths (`trigger_files`), with `exclude_labels` to skip PRs that
already have one. `[assign.owners]` maps paths to reviewer teams. A `tidy`
check fails CI if a `trigger_files` path no longer exists, which keeps the
config honest as the code moves.

**bors rollups.** Approved PRs carry a rollup level: `always`, `maybe`, `iffy`
or `never`. Small, safe PRs get batched into one rollup PR that is tested and
merged together. Guidance for a good rollup: one or two `iffy`, a set of
`maybe`, and a large pile of `always`. Perf-sensitive PRs are marked
`rollup=never`, because mixing many changes muddies the perf signal. A failed
rollup is bisected to the offending PR, which is then unapproved.

**rustc-perf and crater** *(general knowledge)*. Reviewers can request a
benchmark run on a try build; the bot posts a comparison against the base
commit, and regressions are labelled. Crater builds and tests a compiler change
against the crates.io ecosystem, which measures blast radius by experiment
instead of by static analysis.

- **Covers:** type (path labels), a fast lane for small PRs, perf evidence,
  measured blast radius.
- **Borrow:**
  - rollups as the model for a fast lane;
  - **perf PRs are never batched**, since they need isolated measurements.
    This applies directly to Candle's CPU-optimization PRs;
  - validating the config against the repository, as `tidy` does.

Sources:
- [Rust Forge: rollups](https://forge.rust-lang.org/release/rollups.html)
- [rollup=never/always guidance](https://internals.rust-lang.org/t/rollup-never-always-guidance/11827)
- [Rust Forge: triagebot autolabels](https://forge.rust-lang.org/triagebot/autolabels.html)
- [rust-lang/rust triagebot.toml](https://rust.googlesource.com/rust/+/HEAD/triagebot.toml)
- [tidy triagebot check](https://doc.rust-lang.org/nightly/nightly-rustc/src/tidy/triagebot.rs.html)

## Kubernetes (Prow) *(general knowledge)*

**What it does.** Size labels by lines changed (`size/XS` through `size/XXL`).
`/kind`, `/area` and `/priority` commands set labels. Each directory can have
an OWNERS file listing its reviewers and approvers, and `/approve` only counts
for the directories an approver owns. The merge bot merges when the required
labels are present.

- **Covers:** size, type, approval scoped by path.
- **Borrow:**
  - size buckets;
  - directory-scoped approval as the model for "low-impact changes can be
    approved by more people".

## Linux kernel *(general knowledge)*

**What it does.**

- `scripts/get_maintainer.pl` maps changed paths to maintainers using the
  `MAINTAINERS` file.
- The `Fixes: <sha> ("subject")` trailer names the commit that introduced a
  bug. It drives stable backports and is direct data on which changes later
  needed fixing.
- Intel's 0-day kernel test robot runs performance tests on many machines and
  emails regressions with the percentage change and the responsible commit.

- **Covers:** bugs raised, per-machine performance evidence.
- **Borrow:**
  - `Fixes:` trailers as cheap ground truth for tracing bugs to the change
    that caused them, before falling back to inference (SZZ, below);
  - per-machine regression reports as the shape of the machine-coverage output.

## llama.cpp *(general knowledge)*

**What it does.** A labeler action tags PRs by the backend paths they touch
(e.g. Vulkan, CUDA, Apple Metal, ggml). PRs that claim speedups conventionally
include `llama-bench` tables, and `scripts/compare-llama-bench.py` compares
commits.

- **Covers:** backend coverage, perf evidence in a consistent format.
- **Borrow:** backend labels as the machine-coverage axis; a standard benchmark
  output that tools can parse. This is the community closest to Candle's CPU
  performance work.

## VS Code

**What it does.**

- When an issue is labelled `feature-request`, a bot moves it to the "Backlog
  Candidates" milestone and comments to explain the process.
- If it gets 20 upvotes within 60 days, it is promoted to "Backlog".
- An ML classifier assigns labels and assignees. Per-category confidence
  thresholds live in `.github/classifier.json`.
- The actions are published in `microsoft/vscode-github-triage-actions`, and
  many are not VS Code-specific.

- **Covers:** votes used as a gate with a time window; automatic labeling.
- **Borrow:**
  - votes decide whether an item gets attention, not the review order;
  - only auto-label when confidence is above a per-category threshold.

Sources:
- [Automated Issue Triaging](https://www.github.com/microsoft/vscode/wiki/Automated-Issue-Triaging)
- [vscode-github-triage-actions](https://www.github.com/microsoft/vscode-github-triage-actions)

## GitHub itself

**What it does.**

- **Duplicate detection (public preview, June 2026):** while an issue is being
  filed, up to three possible duplicates appear inline. It is for issues only,
  at creation time, so it doesn't cluster existing PRs.
- **Issue fields (generally available, July 2026):** structured metadata on
  issues, configured per organization. That makes them unusable on a
  repository whose organization you don't control.
- **Projects v2:** custom fields (text, number, single-select, iteration).
  Projects accept issues and PRs from other organizations through the
  `addProjectV2ItemById` GraphQL mutation. Automating a project needs a
  personal access token or GitHub App token; the default Actions
  `GITHUB_TOKEN` can't access projects.
- **Reactions:** search can sort by +1 count (`sort:reactions-+1-desc`).

- **Borrow:** a Projects v2 board on your own account as the GitHub-native
  display, with custom fields for Type, Risk, Value, Cluster, Stack and
  Machines.

Sources:
- [Detecting duplicate issues (preview)](https://github.blog/changelog/2026-06-18-duplicate-detection-and-issue-fields-mcp-support-for-github-issues)
- [Issue fields GA](https://github.blog/changelog/2026-07-02-issue-fields-are-now-generally-available)
- [Adding items to your project](https://docs.github.com/en/enterprise-server@3.18/issues/planning-and-tracking-with-projects/managing-items-in-your-project/adding-items-to-your-project)
- [Projects: cross-org items (Feb 2023)](https://github.blog/changelog/2023-02-23-github-issues-projects-february-23rd-update)
- [Automating Projects using Actions](https://docs.github.com/en/issues/planning-and-tracking-with-projects/automating-your-project/automating-projects-using-actions)

## Commercial tools

**gitStream (LinearB).** Rules live in a `.cm` file. It can split PRs into
risk tiers and auto-approve low-risk categories (docs, dependency bumps, test
additions), and it labels PRs with an estimated review time from an ML model
(`"{{ calc.etr }} min review"`).

**CodeScene** *(general knowledge)*. Hotspots (files with high churn and
complexity) and change coupling (files that tend to change together).

**Graphite, Aviator** *(general knowledge)*. Tooling for stacked PRs.

- **Borrow:**
  - estimated review time as a reviewer-friendly way to present size;
  - auto-approvable categories;
  - hotspot history as an input to risk.

Sources:
- [linear-b/gitstream](https://github.com/linear-b/gitstream)
- [estimated review time labels](https://linearb.io/blog/how-to-add-estimated-review-time)

## Research

**PRioritizer** (van der Veen, Gousios, Zaidman, MSR 2015). A "priority inbox"
for pull requests. It used a model trained on the heuristics maintainers apply
by hand, plus pairwise conflict detection between PRs and sorting by size. In
its user study, people wanted to understand *why* a PR ranked where it did.

- **Borrow:** explainability. Show the risk, value and coverage components
  separately, never one opaque number.

**SZZ** (Sliwerski, Zimmermann, Zeller, 2005) *(general knowledge)*. Finds the
commits that introduced bugs by running `git blame` on the lines that fix
commits changed. It has many later refinements.

- **Borrow:** measured regression rate per area and type, used to calibrate
  risk weights instead of guessing them.

**Review size** (SmartBear's study of code review at Cisco, Cohen, *Best
Kept Secrets of Peer Code Review*, 2006) *(general knowledge)*. Across 2,500
reviews, reviewers found fewer defects past 200 to 400 lines at a time,
faster than about 500 lines an hour, or after 60 to 90 minutes.

- **Borrow:** a size past which a change is too large for one review (400
  effective lines, an hour at the review rate), and the review rate itself.

**Follow-up, not yet reviewed:** the literature on detecting duplicate pull
requests on GitHub (e.g. the MSR 2018 dataset of duplicate pull requests).

Sources:
- [Automatically Prioritizing Pull Requests](https://flosshub.org/node/1764)
- [TU Delft record](https://pure.tudelft.nl/portal/en/publications/automatically-prioritizing-pull-requests(23c6619a-b974-466f-befb-3dd67d2168ea).html)

---

## Why not just +1 like Reddit?

GitHub already supports this: thumbs-up reactions, sortable in search. On Candle
(numbers in [the Candle snapshot](candle-snapshot-2026-11-25.md)):

- The top open issues are AMD support (60 thumbs-up), WebGPU (37) and Vulkan (35).
- The top open PR is DeepSeek V3/R1 (16). No other open PR has more than 3.
- **388 of the 468 open PRs have zero reactions.**

Votes alone don't solve the problem:

1. **Votes measure demand, not cost.** The three most-voted issues are all new
   backends, which are the riskiest and largest reviews in the repo. Reddit
   ranking works because reading a post is free. Merging costs reviewer time,
   plus maintenance forever.
2. **People vote on features (issues), not implementations (PRs).** Votes
   can't order the PR queue, and the PR queue is where maintainers are stuck.
3. **Votes get split across duplicates.** The 35 votes on Vulkan issue #1810
   don't reach the Vulkan PR (#4110) or the other two Vulkan issues (#3272,
   #3985). AMD's 60 votes don't reach the two ROCm PRs (#3424, #3801).
4. **Old items pile up votes.** Every top issue dates from 2023-2024.

**Conclusion:** reactions are a free input to the value score, not a
replacement for it. Once the work graph links issues to the PRs that fix them,
votes can flow through those links, with decay for age. VS Code uses votes the
right way: as a gate on which requests get attention.
