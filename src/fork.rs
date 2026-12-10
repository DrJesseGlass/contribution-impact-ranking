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
use serde::Serialize;

use crate::config::Step;
use crate::repo::git;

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
    /// How the revision did, when it fails a step the branch fails too:
    /// then that step can't tell which merge fails it, and none is left
    /// out for it.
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
    /// Merged after those before it, it fails `step`, which they pass.
    Fails { step: StepRun },
    /// It is stacked on `on`, directly or not, which fails a step.
    StackedOn { on: u64 },
}

/// Builds the branch of `merge`, the pull requests to merge in order,
/// each after those it is stacked on (by `bases`, each one's direct
/// bases): `make` makes the branch of a set, its commits in order, a
/// merge each, and `run` runs the steps on a commit. Each commit runs
/// once, and the commits before the merge left out are the same commits
/// when the branch is made again, so they don't run again.
pub fn build(
    mut merge: Vec<u64>,
    bases: &HashMap<u64, Vec<u64>>,
    rev: &str,
    mut make: impl FnMut(&[u64]) -> Result<Vec<String>>,
    mut run: impl FnMut(&str) -> Result<Run>,
) -> Result<Built> {
    let mut runs: HashMap<String, Run> = HashMap::new();
    let mut ran = |commit: &str| -> Result<Run> {
        if let Some(done) = runs.get(commit) {
            return Ok(done.clone());
        }
        let done = run(commit)?;
        runs.insert(commit.to_string(), done.clone());
        Ok(done)
    };
    let mut left_out = Vec::new();
    loop {
        let commits = make(&merge)?;
        let tip = commits.last().map_or(rev, String::as_str).to_string();
        let last = ran(&tip)?;
        if last.failed().is_none() {
            return Ok(Built {
                merged: merge,
                tip,
                run: last,
                left_out,
                revision: None,
            });
        }
        let revision = ran(rev)?;
        if revision.failed().is_some() {
            return Ok(Built {
                merged: merge,
                tip,
                run: last,
                left_out,
                revision: Some(revision),
            });
        }
        // The revision passes, and the branch's last commit fails: the
        // first that fails is one of its commits, 1 the first.
        let at = |i: usize| &commits[i - 1];
        let first = first_failing(commits.len(), |i| Ok(ran(at(i))?.failed().is_some()))?;
        let number = merge[first - 1];
        let step = ran(at(first))?.failed().cloned();
        let step = step.context("a run that failed has a step that failed")?;
        left_out.push(Broken {
            number,
            why: Breaks::Fails { step },
        });
        let out = stacked_on(number, &merge, bases);
        left_out.extend(
            merge
                .iter()
                .filter(|n| out.contains(n) && **n != number)
                .map(|&n| Broken {
                    number: n,
                    why: Breaks::StackedOn { on: number },
                }),
        );
        merge.retain(|n| !out.contains(n));
    }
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
    /// it isn't there.
    pub fn open(clone: &Path, dir: &Path) -> Result<Self> {
        let common = |repo: &Path| -> Result<PathBuf> {
            let at = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
            let at = String::from_utf8(git(repo, &at)?)?;
            Ok(PathBuf::from(at.trim()).canonicalize()?)
        };
        if dir.join(".git").exists() {
            if common(dir)? != common(clone)? {
                bail!(
                    "{} is a checkout of another clone than {}; remove it, and it is made again",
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
        }
        Ok(Checkout {
            dir: dir.to_path_buf(),
            log: PathBuf::from(format!("{}.log", dir.display())),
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
                    false => tail(&self.log, LINES)?,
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
        let limit = step.minutes.map(|m| self.minute * m as u32);
        let started = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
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
    #[cfg(unix)]
    {
        // The group is gone already if all of it has finished.
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    child.wait()?;
    Ok(())
}

/// The last `lines` lines of the file at `path`.
fn tail(path: &Path, lines: usize) -> Result<String> {
    let text = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8_lossy(&text);
    let all: Vec<&str> = text.lines().collect();
    Ok(all[all.len().saturating_sub(lines)..].join("\n"))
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
    fn made(rev: &str) -> impl FnMut(&[u64]) -> Result<Vec<String>> {
        move |set: &[u64]| {
            Ok((1..=set.len())
                .map(|i| {
                    let merged: Vec<String> = set[..i].iter().map(u64::to_string).collect();
                    format!("{rev},{}", merged.join(","))
                })
                .collect())
        }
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
        let why: Vec<(u64, String)> = (built.left_out.iter())
            .map(|b| match &b.why {
                Breaks::Fails { step } => (b.number, step.output.clone()),
                Breaks::StackedOn { on } => (b.number, format!("on {on}")),
            })
            .collect();
        assert_eq!(
            why,
            [
                (4, "rev,1,2,3,4 fails".to_string()),
                (5, "on 4".into()),
                (6, "on 4".into()),
                (7, "rev,1,2,3,7 fails".into()),
            ]
        );
        assert_eq!(made_sets.len(), 3);
        // No commit runs twice.
        let once: BTreeSet<&String> = ran.iter().collect();
        assert_eq!(once.len(), ran.len(), "{ran:?}");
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
        // Of a long output, the end.
        let long = step("long", &["sh", "-c", "seq 1 50; exit 1"], None);
        let run = checkout.run(&good, &[long]).unwrap();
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
        assert!(format!("{error:#}").contains("another clone"), "{error:#}");
    }
}
