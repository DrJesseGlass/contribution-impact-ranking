//! A target's fork (M5): a branch made from a plan (see `together
//! --branch`), built and tested. The target's `[fork]` steps run in a
//! checkout of the branch, a worktree of the clone kept between runs so
//! that each build reuses what the last one built. When the branch fails
//! a step its revision passes, the merge that first fails it is found by
//! halves, as `git bisect` finds a commit, and its pull request is left
//! out, with those stacked on it; the branch is made again without them,
//! and built again.
//!
//! The steps run the pull requests' code, their build scripts and tests:
//! a set of pull requests is built only where running them is safe.

use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::Serialize;

use crate::config::Step;
use crate::repo::{MADE_BY, git};

/// How many of its last lines a failed step's output is kept by.
pub const LINES: usize = 40;

/// How a commit did: each step run, in order, up to the first that
/// failed.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Run {
    pub steps: Vec<StepRun>,
}

/// How a commit did on one step.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StepRun {
    pub name: String,
    pub passed: bool,
    pub seconds: u64,
    /// The last [`LINES`] lines it printed, when it failed.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub output: String,
}

impl Run {
    /// The step it failed, if any.
    pub fn failed(&self) -> Option<&StepRun> {
        self.steps.iter().find(|step| !step.passed)
    }

    /// Where the step it failed is among the steps, if it failed one.
    pub fn failed_at(&self) -> Option<usize> {
        self.steps.iter().position(|step| !step.passed)
    }
}

/// What building a branch made from a plan came to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Built {
    /// The pull requests merged, in order.
    pub merged: Vec<u64>,
    /// The branch's last commit.
    pub tip: String,
    /// How its last commit did.
    pub run: Run,
    /// The pull requests left out, in the order they were.
    pub left_out: Vec<Broken>,
    /// How the revision did, when it fails the step the branch fails, or
    /// one before it, twice: then which merge fails the branch's step
    /// isn't known, and none is left out for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<Run>,
}

/// A pull request left out of a branch once it was built.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Broken {
    pub number: u64,
    pub why: Breaks,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Breaks {
    /// Merged after those before it, it fails `step`, which they pass,
    /// twice.
    Fails { step: StepRun },
    /// Its merge conflicts with those before it, once others are left out
    /// or in the branch's order.
    Conflicts,
    /// It is stacked on `on`, directly or not, which fails a step.
    StackedOn { on: u64 },
}

/// What making a branch of a set came to: its commits, a merge each, in
/// order; or the place in the set of the merge that conflicts with those
/// before it.
#[derive(Debug, Clone, PartialEq)]
pub enum Made {
    Commits(Vec<String>),
    Conflicts(usize),
}

/// Builds the branch of `merge`, the pull requests to merge in order,
/// each after those it is stacked on (by `bases`, each one's direct
/// bases): `make` makes the branch of a set, and `run` runs the steps on
/// a commit. A commit's run is kept: the commits before a merge left out
/// are the same commits when the branch is made again, so they don't run
/// again. A failure counts only if it happens again, so a failure of a
/// flaky test isn't put down to a merge.
pub fn build(
    mut merge: Vec<u64>,
    bases: &HashMap<u64, Vec<u64>>,
    rev: &str,
    mut make: impl FnMut(&[u64]) -> Result<Made>,
    mut run: impl FnMut(&str) -> Result<Run>,
) -> Result<Built> {
    let mut runs: HashMap<String, Run> = HashMap::new();
    // A commit's run, the one kept unless `again`.
    let mut ran = |commit: &str, again: bool| -> Result<Run> {
        if let Some(done) = runs.get(commit).filter(|_| !again) {
            return Ok(done.clone());
        }
        let done = run(commit)?;
        runs.insert(commit.to_string(), done.clone());
        Ok(done)
    };
    let mut left_out = Vec::new();
    let mut revision: Option<Run> = None;
    loop {
        let commits = match make(&merge)? {
            Made::Commits(commits) => commits,
            Made::Conflicts(place) => {
                let number = *merge
                    .get(place)
                    .context("a merge past the set's conflicts")?;
                leave_out(&mut merge, &mut left_out, number, Breaks::Conflicts, bases);
                continue;
            }
        };
        let tip = commits.last().map_or(rev, String::as_str).to_string();
        let last = ran(&tip, false)?;
        let Some(failing) = last.failed_at() else {
            return Ok(Built {
                merged: merge,
                tip,
                run: last,
                left_out,
                revision: None,
            });
        };
        // The steps before the first the revision fails, twice, can tell
        // which merge fails them; the rest can't.
        let revision = match &revision {
            Some(done) => done.clone(),
            None => {
                let mut done = ran(rev, false)?;
                if done.failed().is_some() {
                    done = ran(rev, true)?;
                }
                revision = Some(done.clone());
                done
            }
        };
        let passes = revision.failed_at().unwrap_or(usize::MAX);
        if passes <= failing {
            return Ok(Built {
                merged: merge,
                tip,
                run: last,
                left_out,
                revision: Some(revision),
            });
        }
        let fails = |run: &Run| run.failed_at().is_some_and(|at| at < passes);
        // The revision passes them, and the branch's last commit fails one:
        // the first that fails is one of its commits, 1 the first.
        let at = |i: usize| &commits[i - 1];
        let first = first_failing(commits.len(), |i| Ok(fails(&ran(at(i), false)?)))?;
        let again = ran(at(first), true)?;
        if !fails(&again) {
            continue;
        }
        let step = again.failed().cloned();
        let step = step.context("a run that failed has a step that failed")?;
        let number = merge[first - 1];
        leave_out(
            &mut merge,
            &mut left_out,
            number,
            Breaks::Fails { step },
            bases,
        );
    }
}

/// Leaves `number` out of `merge`, with why, and those stacked on it.
fn leave_out(
    merge: &mut Vec<u64>,
    left_out: &mut Vec<Broken>,
    number: u64,
    why: Breaks,
    bases: &HashMap<u64, Vec<u64>>,
) {
    let out = stacked_on(number, merge, bases);
    left_out.push(Broken { number, why });
    left_out.extend(
        (merge.iter())
            .filter(|n| out.contains(n) && **n != number)
            .map(|&n| Broken {
                number: n,
                why: Breaks::StackedOn { on: number },
            }),
    );
    merge.retain(|n| !out.contains(n));
}

/// Of a branch's commits after its revision, 0, the first that fails,
/// given that the revision passes and the last, `last`, fails: by halves,
/// so in as many runs as `last` halves.
pub fn first_failing(last: usize, mut fails: impl FnMut(usize) -> Result<bool>) -> Result<usize> {
    let (mut passes, mut failing) = (0, last);
    while failing - passes > 1 {
        let middle = passes + (failing - passes) / 2;
        match fails(middle)? {
            true => failing = middle,
            false => passes = middle,
        }
    }
    Ok(failing)
}

/// `number` and those of `merge` stacked on it, directly or not.
fn stacked_on(number: u64, merge: &[u64], bases: &HashMap<u64, Vec<u64>>) -> BTreeSet<u64> {
    let mut out = BTreeSet::from([number]);
    loop {
        let more: Vec<u64> = (merge.iter())
            .filter(|n| !out.contains(n))
            .filter(|n| {
                bases
                    .get(n)
                    .is_some_and(|b| b.iter().any(|b| out.contains(b)))
            })
            .copied()
            .collect();
        if more.is_empty() {
            return out;
        }
        out.extend(more);
    }
}

/// A checkout of the clone's commits that the steps run in: a worktree of
/// the clone, detached, kept between runs so that a build reuses what the
/// last one built, which git ignores.
pub struct Checkout {
    dir: PathBuf,
    /// Where a step's output goes while it runs.
    log: PathBuf,
    /// How long a step's minute is: a minute, but in tests.
    minute: Duration,
}

impl Checkout {
    /// The checkout at `dir`, a worktree of the clone at `clone`, added if
    /// it isn't there. One the tool didn't add, even of the clone, may hold
    /// someone's work, which a run's cleaning would remove: it is in the
    /// way. The tool's say so in their own git directory, which neither
    /// cleaning nor checking out touches.
    pub fn open(clone: &Path, dir: &Path) -> Result<Self> {
        // Absolute: git would put a relative one in the clone, and the steps
        // run where this is.
        let dir = std::path::absolute(dir)
            .with_context(|| format!("finding where {} is", dir.display()))?;
        let common = |repo: &Path| -> Result<PathBuf> {
            let at = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
            let at = String::from_utf8(git(repo, &at)?)?;
            Ok(PathBuf::from(at.trim()).canonicalize()?)
        };
        let mark = |dir: &Path| -> Result<PathBuf> {
            let at = String::from_utf8(git(dir, &["rev-parse", "--absolute-git-dir"])?)?;
            Ok(PathBuf::from(at.trim()).join(MADE_BY))
        };
        let theirs = common(clone)?;
        if dir.exists() {
            // Anything else there, such as a worktree someone added, a
            // checkout of a clone since removed, or one half made, is in
            // the way.
            let ours = dir.join(".git").exists()
                && common(&dir).ok() == Some(theirs)
                && mark(&dir).is_ok_and(|mark| mark.exists());
            if !ours {
                bail!(
                    "{} is not a checkout the tool added to {}; remove it, and it is made again",
                    dir.display(),
                    clone.display()
                );
            }
        } else {
            let path = dir.to_str().context("the checkout's path is not UTF-8")?;
            // One removed by hand is a worktree still, until pruned.
            git(clone, &["worktree", "prune"])?;
            git(
                clone,
                &["worktree", "add", "--quiet", "--detach", path, "HEAD"],
            )?;
            let mark = mark(&dir)?;
            std::fs::write(
                &mark,
                "Added by the tool to build branches in, cleaned each run.\n",
            )
            .with_context(|| format!("writing {}", mark.display()))?;
        }
        Ok(Checkout {
            log: PathBuf::from(format!("{}.log", dir.display())),
            dir,
            minute: Duration::from_secs(60),
        })
    }

    /// Where it is.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Starts a run: removes all git ignores but `keep`, what a build makes
    /// that the next reuses (see the target's `[fork] keep`).
    pub fn start(&self, keep: &[String]) -> Result<()> {
        let mut clean = vec!["clean", "-ffdxq"];
        for path in keep {
            clean.extend(["-e", path]);
        }
        git(&self.dir, &clean)?;
        Ok(())
    }

    /// Runs `steps` on `commit`, in order, up to the first that fails.
    pub fn run(&self, commit: &str, steps: &[Step]) -> Result<Run> {
        git(
            &self.dir,
            &["checkout", "--quiet", "--force", "--detach", commit],
        )?;
        // What a step left that git doesn't ignore, but not what it built.
        git(&self.dir, &["clean", "-ffdq"])?;
        let mut run = Run::default();
        for step in steps {
            let started = Instant::now();
            let passed = self.step(step)?;
            run.steps.push(StepRun {
                name: step.name.clone(),
                passed,
                seconds: started.elapsed().as_secs(),
                output: match passed {
                    true => String::new(),
                    false => quote(&self.log, step.quote_from.as_deref(), LINES)?,
                },
            });
            if !passed {
                break;
            }
        }
        Ok(run)
    }

    /// Runs `step`, its output to the log: whether it passed, or, stopped
    /// at its `minutes`, failed.
    fn step(&self, step: &Step) -> Result<bool> {
        let log =
            File::create(&self.log).with_context(|| format!("creating {}", self.log.display()))?;
        let (program, args) = step.run.split_first().context("a step runs a program")?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // Its own process group, so that one stopped stops with what it
        // started.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command
            .spawn()
            .with_context(|| format!("running {program}, for the step {}", step.name))?;
        let limit = (step.minutes)
            .map(|m| (self.minute).saturating_mul(u32::try_from(m).unwrap_or(u32::MAX)));
        let started = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                // What it left running stops with it, before the next step.
                stop_group(&child);
                return Ok(status.success());
            }
            if limit.is_some_and(|limit| started.elapsed() >= limit) {
                stop(&mut child)?;
                let mut log = OpenOptions::new().append(true).open(&self.log)?;
                let minutes = step.minutes.unwrap_or_default();
                let s = if minutes == 1 { "" } else { "s" };
                writeln!(log, "\nStopped after {minutes} minute{s}.")?;
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Stops `child`, and on Unix its process group: what it started too.
fn stop(child: &mut Child) -> Result<()> {
    stop_group(child);
    let _ = child.kill();
    child.wait()?;
    Ok(())
}

/// Stops what is left of `child`'s process group, on Unix.
fn stop_group(child: &Child) {
    #[cfg(unix)]
    {
        // The group is gone already if all of it has finished.
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stderr(Stdio::null())
            .status();
    }
}

/// `lines` lines of the file at `path`: from the first that `from`
/// matches, or else its last.
fn quote(path: &Path, from: Option<&str>, lines: usize) -> Result<String> {
    let text = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8_lossy(&text);
    let all: Vec<&str> = text.lines().collect();
    let from = from.map(Regex::new).transpose()?;
    let start = from
        .and_then(|from| all.iter().position(|line| from.is_match(line)))
        .unwrap_or(all.len().saturating_sub(lines));
    Ok(all[start..all.len().min(start + lines)].join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::testing::{commit, git, write};

    fn step(name: &str, run: &[&str], minutes: Option<u64>) -> Step {
        Step {
            name: name.into(),
            run: run.iter().map(|s| s.to_string()).collect(),
            minutes,
            quote_from: None,
        }
    }

    /// A commit, as `build` sees one, is the set merged up to it; it fails
    /// `check` once a number in `broken` is in it.
    fn fake(broken: &[u64]) -> impl FnMut(&str) -> Result<Run> {
        move |commit: &str| {
            let failed = commit
                .split(',')
                .filter_map(|n| n.parse::<u64>().ok())
                .any(|n| broken.contains(&n));
            Ok(Run {
                steps: vec![StepRun {
                    name: "check".into(),
                    passed: !failed,
                    seconds: 1,
                    output: if failed {
                        format!("{commit} fails")
                    } else {
                        String::new()
                    },
                }],
            })
        }
    }

    /// The branch of `set` on `rev`: each commit named by the set merged
    /// up to it.
    fn made(rev: &str) -> impl FnMut(&[u64]) -> Result<Made> {
        move |set: &[u64]| {
            Ok(Made::Commits(
                (1..=set.len())
                    .map(|i| {
                        let merged: Vec<String> = set[..i].iter().map(u64::to_string).collect();
                        format!("{rev},{}", merged.join(","))
                    })
                    .collect(),
            ))
        }
    }

    /// A run of `steps` in order until one fails: the one named `fails`.
    fn ran(steps: &[&str], fails: &str) -> Run {
        let mut run = Run { steps: Vec::new() };
        for &name in steps {
            let passed = name != fails;
            run.steps.push(StepRun {
                name: name.into(),
                passed,
                seconds: 1,
                output: if passed {
                    String::new()
                } else {
                    format!("{name} fails")
                },
            });
            if !passed {
                break;
            }
        }
        run
    }

    /// Whether a commit, named by what it merges, has `number` in it.
    fn has(commit: &str, number: &str) -> bool {
        commit.split(',').any(|n| n == number)
    }

    /// Each left out, and why, briefly.
    fn why(built: &Built) -> Vec<(u64, String)> {
        (built.left_out.iter())
            .map(|b| match &b.why {
                Breaks::Fails { step } => (b.number, step.output.clone()),
                Breaks::StackedOn { on } => (b.number, format!("on {on}")),
                Breaks::Conflicts => (b.number, "conflicts".into()),
            })
            .collect()
    }

    #[test]
    fn the_first_merge_that_fails_is_found_by_halves() {
        for last in 1..20 {
            for first in 1..=last {
                let mut runs = Vec::new();
                let found = first_failing(last, |i| {
                    runs.push(i);
                    Ok(i >= first)
                });
                assert_eq!(found.unwrap(), first);
                assert!(
                    runs.len() <= (last as f64).log2().ceil() as usize,
                    "{runs:?}"
                );
            }
        }
    }

    #[test]
    fn a_merge_that_fails_is_left_out_with_those_stacked_on_it() {
        // #4 fails; #5 is stacked on #4, and #6 on #5; #7 fails too, alone.
        let bases = HashMap::from([(5, vec![4]), (6, vec![5])]);
        let mut made_sets: Vec<Vec<u64>> = Vec::new();
        let mut ran: Vec<String> = Vec::new();
        let mut run = fake(&[4, 7]);
        let built = build(
            vec![1, 2, 3, 4, 5, 6, 7, 8],
            &bases,
            "rev",
            |set| {
                made_sets.push(set.to_vec());
                made("rev")(set)
            },
            |commit| {
                ran.push(commit.to_string());
                run(commit)
            },
        )
        .unwrap();
        assert_eq!(built.merged, [1, 2, 3, 8]);
        assert_eq!(built.tip, "rev,1,2,3,8");
        assert!(built.run.failed().is_none());
        assert_eq!(built.revision, None);
        assert_eq!(
            why(&built),
            [
                (4, "rev,1,2,3,4 fails".to_string()),
                (5, "on 4".into()),
                (6, "on 4".into()),
                (7, "rev,1,2,3,7 fails".into()),
            ]
        );
        assert_eq!(made_sets.len(), 3);
        // Only the commits a merge is left out for run twice, to be sure.
        let twice: BTreeSet<&String> = (ran.iter())
            .filter(|c| ran.iter().filter(|d| d == c).count() > 1)
            .collect();
        assert_eq!(
            twice,
            BTreeSet::from_iter(&["rev,1,2,3,4".to_string(), "rev,1,2,3,7".to_string()])
        );
    }

    #[test]
    fn a_failure_that_does_not_happen_again_is_put_down_to_no_merge() {
        // #5 fails; the commit that merges #3 fails the first time only.
        let mut times: HashMap<String, usize> = HashMap::new();
        let built = build(
            vec![1, 2, 3, 4, 5, 6],
            &HashMap::new(),
            "rev",
            made("rev"),
            |commit| {
                let time = times.entry(commit.to_string()).or_default();
                *time += 1;
                let fails = has(commit, "5") || (commit == "rev,1,2,3" && *time == 1);
                Ok(ran(&["check"], if fails { "check" } else { "" }))
            },
        )
        .unwrap();
        assert_eq!(built.merged, [1, 2, 3, 4, 6]);
        assert_eq!(why(&built), [(5, "check fails".to_string())]);
        assert_eq!(times["rev,1,2,3"], 2);
        // The branch's last commit, the first time only: none is left out.
        let mut times = 0;
        let built = build(vec![1, 2], &HashMap::new(), "rev", made("rev"), |commit| {
            times += usize::from(commit == "rev,1,2");
            let fails = commit == "rev,1,2" && times == 1;
            Ok(ran(&["check"], if fails { "check" } else { "" }))
        })
        .unwrap();
        assert_eq!(
            (built.merged, built.left_out, built.revision),
            (vec![1, 2], vec![], None)
        );
        assert!(built.run.failed().is_none());
        assert_eq!(times, 2);
        // The revision, the first time only: it doesn't hide #2's failing.
        let mut times = 0;
        let built = build(
            vec![1, 2, 3],
            &HashMap::new(),
            "rev",
            made("rev"),
            |commit| {
                times += usize::from(commit == "rev");
                let fails = has(commit, "2") || (commit == "rev" && times == 1);
                Ok(ran(&["check"], if fails { "check" } else { "" }))
            },
        )
        .unwrap();
        assert_eq!(built.merged, [1, 3]);
        assert_eq!(why(&built), [(2, "check fails".to_string())]);
        assert_eq!(times, 2);
    }

    #[test]
    fn a_step_the_revision_fails_hides_only_itself_and_those_after_it() {
        // The revision, and so each commit, fails doc; #2 fails check,
        // before it, and is left out for it.
        let built = build(
            vec![1, 2, 3],
            &HashMap::new(),
            "rev",
            made("rev"),
            |commit| {
                let fails = if has(commit, "2") { "check" } else { "doc" };
                Ok(ran(&["check", "doc"], fails))
            },
        )
        .unwrap();
        assert_eq!(built.merged, [1, 3]);
        assert_eq!(why(&built), [(2, "check fails".to_string())]);
        assert_eq!(built.run.failed().unwrap().name, "doc");
        assert_eq!(built.revision.unwrap().failed().unwrap().name, "doc");
        // The revision fails fmt, which #1 mends, before check, which #2
        // fails: which merge fails check isn't known.
        let mut revision = 0;
        let built = build(vec![1, 2], &HashMap::new(), "rev", made("rev"), |commit| {
            revision += usize::from(commit == "rev");
            let fails = match commit {
                "rev" => "fmt",
                _ if has(commit, "2") => "check",
                _ => "",
            };
            Ok(ran(&["fmt", "check"], fails))
        })
        .unwrap();
        assert_eq!(built.merged, [1, 2]);
        assert!(built.left_out.is_empty());
        assert_eq!(built.run.failed().unwrap().name, "check");
        assert_eq!(built.revision.unwrap().failed().unwrap().name, "fmt");
        assert_eq!(revision, 2);
    }

    #[test]
    fn a_merge_that_conflicts_once_others_are_left_out_is_left_out_too() {
        // #1 fails; #3 merges only after #1, and #4 is stacked on #3.
        let bases = HashMap::from([(4, vec![3])]);
        let built = build(
            vec![1, 2, 3, 4],
            &bases,
            "rev",
            |set: &[u64]| match set.iter().position(|&n| n == 3) {
                Some(place) if !set.contains(&1) => Ok(Made::Conflicts(place)),
                _ => made("rev")(set),
            },
            fake(&[1]),
        )
        .unwrap();
        assert_eq!(built.merged, [2]);
        assert_eq!(
            why(&built),
            [
                (1, "rev,1 fails".to_string()),
                (3, "conflicts".into()),
                (4, "on 3".into()),
            ]
        );
    }

    #[test]
    fn a_revision_that_fails_leaves_none_out() {
        let built = build(
            vec![1, 2],
            &HashMap::new(),
            "rev,9",
            made("rev,9"),
            fake(&[9]),
        )
        .unwrap();
        assert_eq!(built.merged, [1, 2]);
        assert!(built.left_out.is_empty());
        let revision = built.revision.unwrap();
        assert_eq!(revision.failed().unwrap().output, "rev,9 fails");
        // A branch that passes doesn't run its revision.
        let mut ran = Vec::new();
        let mut run = fake(&[]);
        let built = build(vec![1, 2], &HashMap::new(), "rev", made("rev"), |commit| {
            ran.push(commit.to_string());
            run(commit)
        });
        assert_eq!(built.unwrap().revision, None);
        assert_eq!(ran, ["rev,1,2"]);
    }

    #[test]
    fn steps_run_in_order_in_a_checkout_of_the_commit_until_one_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, ".gitignore", "built/\nresolved\n");
        write(&root, "a.txt", "fine\n");
        let good = commit(&root, "good");
        write(&root, "a.txt", "broken\n");
        let bad = commit(&root, "bad");
        let checks = dir.path().join("checks");
        let checkout = Checkout::open(&root, &checks).unwrap();
        // Opened again, it is the same checkout; removed by hand, a new one.
        Checkout::open(&root, checkout.dir()).unwrap();
        std::fs::remove_dir_all(&checks).unwrap();
        let mut checkout = Checkout::open(&root, &checks).unwrap();
        checkout.minute = Duration::from_millis(500);
        let steps = [
            step(
                "build",
                &[
                    "sh",
                    "-c",
                    "mkdir -p built && echo x >> built/log && touch stray && echo r >> resolved",
                ],
                None,
            ),
            step(
                "test",
                &[
                    "sh",
                    "-c",
                    "echo testing; ! grep -q broken a.txt || { echo a.txt is broken; exit 1; }",
                ],
                None,
            ),
            step("after", &["true"], None),
        ];
        let run = checkout.run(&good, &steps).unwrap();
        assert!(run.failed().is_none(), "{run:?}");
        assert_eq!(run.steps.len(), 3);
        let run = checkout.run(&bad, &steps).unwrap();
        let names: Vec<&str> = run.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["build", "test"]);
        let failed = run.failed().unwrap();
        assert_eq!(failed.name, "test");
        assert_eq!(failed.output, "testing\na.txt is broken");
        // What it built stays; what else it left doesn't.
        let built = std::fs::read_to_string(checks.join("built/log")).unwrap();
        assert_eq!(built, "x\nx\n");
        assert_eq!(git(&checks, &["status", "--porcelain"]), "?? stray");
        checkout.run(&good, &steps[2..]).unwrap();
        assert_eq!(git(&checks, &["status", "--porcelain"]), "");
        // A run starts with what it keeps alone of what git ignores.
        let resolved = std::fs::read_to_string(checks.join("resolved")).unwrap();
        assert_eq!(resolved, "r\nr\n");
        checkout.start(&["/built".to_string()]).unwrap();
        assert!(!checks.join("resolved").exists());
        assert!(checks.join("built/log").exists());
        // A step that takes too long is stopped, with what it started.
        let late = checks.join("late");
        let started = "(sleep 2; touch late) & sleep 600";
        let slow = step("slow", &["sh", "-c", started], Some(1));
        let started = Instant::now();
        let run = checkout.run(&good, &[slow]).unwrap();
        assert!(started.elapsed() < Duration::from_secs(30));
        assert_eq!(run.failed().unwrap().output, "\nStopped after 1 minute.");
        std::thread::sleep(Duration::from_secs(3));
        assert!(!late.exists());
        // What a step that passes started stops with it.
        let left = checks.join("left");
        let leaves = step(
            "leaves",
            &["sh", "-c", "(sleep 2; touch left) & exit 0"],
            None,
        );
        assert!(checkout.run(&good, &[leaves]).unwrap().failed().is_none());
        std::thread::sleep(Duration::from_secs(3));
        assert!(!left.exists());
        // A limit of more minutes than a Duration counts in is none.
        let long = step("long", &["sh", "-c", "sleep 1"], Some(1 << 32));
        assert!(checkout.run(&good, &[long]).unwrap().failed().is_none());
        // Of a long output, the end.
        let long = step("long", &["sh", "-c", "seq 1 50; exit 1"], None);
        let run = checkout.run(&good, &[long]).unwrap();
        let output: Vec<String> = (11..=50).map(|n| n.to_string()).collect();
        assert_eq!(run.failed().unwrap().output, output.join("\n"));
        // Or from where it says what failed, though more follows.
        let mut first = step(
            "first",
            &["sh", "-c", "seq 1 50; echo error: it; seq 1 50; exit 1"],
            None,
        );
        first.quote_from = Some("^error".into());
        let run = checkout.run(&good, &[first.clone()]).unwrap();
        let output: Vec<String> = (1..=39).map(|n| n.to_string()).collect();
        assert_eq!(
            run.failed().unwrap().output,
            format!("error: it\n{}", output.join("\n"))
        );
        first.quote_from = Some("^nothing".into());
        let run = checkout.run(&good, &[first]).unwrap();
        let output: Vec<String> = (11..=50).map(|n| n.to_string()).collect();
        assert_eq!(run.failed().unwrap().output, output.join("\n"));
        // A program that isn't there is no failure of the commit's.
        let none = step("none", &["no-such-program-anywhere"], None);
        assert!(checkout.run(&good, &[none]).is_err());
        // Nor is a checkout of another clone.
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-q", "-b", "main"]);
        let error = Checkout::open(&other, &checks).err().unwrap();
        assert!(
            format!("{error:#}").contains("is not a checkout the tool added to"),
            "{error:#}"
        );
        // Nor one of a clone since removed, or anything else in its place.
        let gone = dir.path().join("gone");
        git(
            dir.path(),
            &[
                "clone",
                "-q",
                root.to_str().unwrap(),
                gone.to_str().unwrap(),
            ],
        );
        let theirs = dir.path().join("theirs");
        Checkout::open(&gone, &theirs).unwrap();
        std::fs::remove_dir_all(&gone).unwrap();
        // In the clone's own work tree, git finds the clone from there.
        let half = root.join("half");
        std::fs::create_dir_all(&half).unwrap();
        write(&half, "left.txt", "left\n");
        // Nor a worktree of the clone someone added, with their work in it.
        let mine = dir.path().join("mine");
        let path = mine.to_str().unwrap();
        git(&root, &["worktree", "add", "-q", "-b", "mine", path, &good]);
        write(&mine, "a.txt", "my work\n");
        write(&mine, "new.txt", "mine too\n");
        for place in [&theirs, &half, &mine] {
            let error = Checkout::open(&root, place).err().unwrap();
            assert!(format!("{error:#}").contains("remove it"), "{error:#}");
        }
        assert_eq!(
            std::fs::read_to_string(mine.join("a.txt")).unwrap(),
            "my work\n"
        );
        assert!(mine.join("new.txt").exists());
        assert_eq!(git(&mine, &["branch", "--show-current"]), "mine");
    }
}
