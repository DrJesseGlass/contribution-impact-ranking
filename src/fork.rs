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
//! a set of pull requests is built only where running them is safe, or
//! sandboxed, each commit's steps in a container of an image the target
//! names (see [`Checkout::sandbox`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::config::{Sandbox, Step};
use crate::repo::{MADE_BY, git};

/// How many of its last lines a failed step's output is kept by.
pub const LINES: usize = 40;

/// How many bytes of a line of a failed step's output are kept.
pub const WIDE: usize = 500;

/// How many bytes of what a step printed in a container are kept, at most:
/// the first half of them and the last.
pub const PRINTED: u64 = 64 << 20;

/// How a commit did: each step run, in order, up to the first that
/// failed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub steps: Vec<StepRun>,
}

/// How a commit did on one step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepRun {
    pub name: String,
    pub passed: bool,
    pub seconds: u64,
    /// The last [`LINES`] lines it printed, when it failed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Run>,
    /// Stopped at the time it was given, before it was done: those left
    /// out so far were found, and the branch as it stands fails the step
    /// its last commit's run says, or, with no steps run, wasn't run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
}

/// What running a commit says once the time the build was given is up
/// (see [`Checkout::until`]), for [`build`] to stop with what it found.
#[derive(Debug)]
pub struct OutOfTime;

impl std::fmt::Display for OutOfTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the build is out of the time it was given")
    }
}

impl std::error::Error for OutOfTime {}

/// `together --json` with a branch: the plans, and the branch made.
#[derive(Serialize)]
pub struct Together<'a> {
    pub plans: &'a [crate::together::Plan],
    pub branch: Option<BranchMade<'a>>,
}

/// A branch made of a plan's set, as `together --json` says it.
#[derive(Serialize)]
pub struct BranchMade<'a> {
    pub name: &'a str,
    pub revision: &'a str,
    pub tip: &'a str,
    /// What it merges, in its order: once built, without those left out.
    pub merged: &'a [u64],
    /// What building it found, with `--build`.
    pub built: Option<&'a Built>,
}

/// A plan's set built, as `together --json --branch NAME --build` says it:
/// the plan's scope, such as `fast lane`, and the branch made of it, on
/// what revision, with what building it found. The report's page shows it
/// with the plan of that scope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Picked {
    pub scope: String,
    pub branch: String,
    pub revision: String,
    pub tip: String,
    pub merged: Vec<u64>,
    pub built: Built,
}

impl Picked {
    /// What `together` printed to `path`, as JSON with a branch built.
    pub fn read(path: &Path) -> Result<Picked> {
        #[derive(Deserialize)]
        struct Said {
            plans: Vec<Scoped>,
            branch: Option<Branch>,
        }
        #[derive(Deserialize)]
        struct Scoped {
            scope: String,
        }
        #[derive(Deserialize)]
        struct Branch {
            name: String,
            revision: String,
            tip: String,
            merged: Vec<u64>,
            built: Option<Built>,
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let said: Said = serde_json::from_str(&text)
            .with_context(|| format!("{} isn't what together --json says", path.display()))?;
        let (Some(plan), Some(branch)) = (said.plans.into_iter().next(), said.branch) else {
            bail!("{} has no plan made a branch", path.display());
        };
        let Some(built) = branch.built else {
            bail!(
                "{}: the branch {} wasn't built",
                path.display(),
                branch.name
            );
        };
        Ok(Picked {
            scope: plan.scope,
            branch: branch.name,
            revision: branch.revision,
            tip: branch.tip,
            merged: branch.merged,
            built,
        })
    }
}

/// A pull request left out of a branch once it was built.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Broken {
    pub number: u64,
    pub why: Breaks,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
/// flaky test isn't put down to a merge. If `run` says [`OutOfTime`], the
/// build stops with what it found.
pub fn build(
    merge: Vec<u64>,
    bases: &HashMap<u64, Vec<u64>>,
    rev: &str,
    make: impl FnMut(&[u64]) -> Result<Made>,
    run: impl FnMut(&str) -> Result<Run>,
) -> Result<Built> {
    let mut so_far = Built {
        merged: merge,
        tip: rev.to_string(),
        run: Run::default(),
        left_out: Vec::new(),
        revision: None,
        stopped: false,
    };
    match building(&mut so_far, bases, rev, make, run) {
        Ok(()) => Ok(so_far),
        Err(error) if error.is::<OutOfTime>() => Ok(Built {
            stopped: true,
            ..so_far
        }),
        Err(error) => Err(error),
    }
}

/// [`build`], keeping in `so_far` what it has found at each point: the
/// set merged, the branch's last commit and its run, and those left out.
fn building(
    so_far: &mut Built,
    bases: &HashMap<u64, Vec<u64>>,
    rev: &str,
    mut make: impl FnMut(&[u64]) -> Result<Made>,
    mut run: impl FnMut(&str) -> Result<Run>,
) -> Result<()> {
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
    let mut revision: Option<Run> = None;
    loop {
        let commits = match make(&so_far.merged)? {
            Made::Commits(commits) => commits,
            Made::Conflicts(place) => {
                let number = *(so_far.merged)
                    .get(place)
                    .context("a merge past the set's conflicts")?;
                let why = Breaks::Conflicts;
                leave_out(&mut so_far.merged, &mut so_far.left_out, number, why, bases);
                continue;
            }
        };
        so_far.tip = commits.last().map_or(rev, String::as_str).to_string();
        so_far.run = Run::default();
        so_far.run = ran(&so_far.tip, false)?;
        let Some(failing) = so_far.run.failed_at() else {
            return Ok(());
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
            so_far.revision = Some(revision);
            return Ok(());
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
        let number = so_far.merged[first - 1];
        let why = Breaks::Fails { step };
        leave_out(&mut so_far.merged, &mut so_far.left_out, number, why, bases);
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
///
/// What a step writes there may be a pull request's doing, `.git` too,
/// which git would read config from, and so run what it names: git is
/// run on the checkout only with the worktree's own git directory in the
/// clone, never through what `.git` there says.
pub struct Checkout {
    dir: PathBuf,
    /// The worktree's git directory, in the clone's.
    admin: PathBuf,
    /// Where a step's output goes while it runs.
    log: PathBuf,
    /// How long a step's minute is: a minute, but in tests.
    minute: Duration,
    /// The container image each commit's steps run in, if sandboxed, and
    /// whether the steps keep the network.
    sandbox: Option<(Container, bool)>,
    /// When the time the build was given is up.
    until: Option<Instant>,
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
        let at = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        let common = PathBuf::from(String::from_utf8(git(clone, &at)?)?.trim());
        let admin = match dir.exists() {
            // Anything else there, such as a worktree someone added, a
            // checkout of another clone or of one since removed, or one half
            // made, is in the way.
            true => admin_of(&common, &dir)?
                .filter(|admin| admin.join(MADE_BY).exists())
                .with_context(|| {
                    format!(
                        "{} is not a checkout the tool added to {}; remove it, and it is made again",
                        dir.display(),
                        clone.display()
                    )
                })?,
            false => {
                let path = dir.to_str().context("the checkout's path is not UTF-8")?;
                // One removed by hand is a worktree still, until pruned.
                git(clone, &["worktree", "prune"])?;
                git(
                    clone,
                    &["worktree", "add", "--quiet", "--detach", path, "HEAD"],
                )?;
                let admin = admin_of(&common, &dir)?
                    .with_context(|| format!("git added no worktree at {}", dir.display()))?;
                let mark = admin.join(MADE_BY);
                std::fs::write(
                    &mark,
                    "Added by the tool to build branches in, cleaned each run.\n",
                )
                .with_context(|| format!("writing {}", mark.display()))?;
                admin
            }
        };
        let checkout = Checkout {
            log: PathBuf::from(format!("{}.log", dir.display())),
            dir,
            admin,
            minute: Duration::from_secs(60),
            sandbox: None,
            until: None,
        };
        checkout.relink()?;
        Ok(checkout)
    }

    /// Where it is.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Runs each commit's steps in a container of `sandbox`'s image, made
    /// ready now, before any pull request's code has run: by its setup,
    /// and by `steps` run on `revision`, whose results are kept, so that
    /// each commit's container starts with what they built and fetched
    /// outside the checkout (as `/cache`), and with nothing else. What one
    /// commit's steps do there is gone before the next commit's run, and
    /// the checkout is clean of all git ignores.
    pub fn sandbox(&mut self, sandbox: &Sandbox, revision: &str, steps: &[Step]) -> Result<()> {
        let out = PathBuf::from(format!("{}.out", self.dir.display()));
        if out.exists() {
            writable(&out);
            std::fs::remove_dir_all(&out).with_context(|| format!("emptying {}", out.display()))?;
        }
        std::fs::create_dir_all(&out).with_context(|| format!("making {}", out.display()))?;
        let user = owner(&self.dir)?;
        let (ready, warm) = tags(&self.dir);
        // Last run's, whatever this one makes.
        for image in [&warm, &ready] {
            let _ = docker(&["rmi", image]);
        }
        let mut container = Container {
            image: prepare(sandbox, &user, &ready)?,
            env: sandbox.env.clone(),
            fetch: sandbox.fetch.clone(),
            out,
            user,
        };
        self.checkout(revision, true)?;
        let name = container.start(&self.dir)?;
        let warmed = (|| -> Result<()> {
            let fetch = fetches(&container.fetch);
            for step in fetch.iter().chain(steps) {
                // What fails here fails in each commit's run too, alone.
                self.step(step, Some((&container, &name)))?;
            }
            docker(&["commit", &name, &warm])?;
            Ok(())
        })();
        remove(&name);
        self.relink()?;
        warmed.context("running the steps on the revision, to build in")?;
        container.image = warm;
        self.sandbox = Some((container, sandbox.network));
        Ok(())
    }

    /// git, on the checkout, by its git directory in the clone.
    fn git(&self, args: &[&str]) -> Result<Vec<u8>> {
        let git_dir = format!("--git-dir={}", self.admin.display());
        let work_tree = format!("--work-tree={}", self.dir.display());
        let mut all = vec![git_dir.as_str(), work_tree.as_str()];
        all.extend_from_slice(args);
        git(&self.dir, &all)
    }

    /// git on the checkout, and if that fails, once more after making all
    /// in it its owner's to change: a step may have taken that away, as
    /// `chmod 000`, which keeps git from cleaning.
    fn git_mended(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.git(args).or_else(|_| {
            writable(&self.dir);
            self.git(args)
        })
    }

    /// Sets the checkout's `.git` to its git directory again, whatever a
    /// step left there, for anyone who runs git in it.
    fn relink(&self) -> Result<()> {
        let link = self.dir.join(".git");
        let removed = || -> std::io::Result<()> {
            match std::fs::symlink_metadata(&link) {
                Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&link),
                Ok(_) => std::fs::remove_file(&link),
                Err(_) => Ok(()),
            }
        };
        if removed().is_err() {
            writable(&self.dir);
            removed().with_context(|| format!("removing {}", link.display()))?;
        }
        std::fs::write(&link, format!("gitdir: {}\n", self.admin.display()))
            .with_context(|| format!("writing {}", link.display()))
    }

    /// Starts a run: removes all git ignores but `keep`, what a build makes
    /// that the next reuses (see the target's `[fork] keep`).
    pub fn start(&self, keep: &[String]) -> Result<()> {
        let mut clean = vec!["clean", "-ffdxq"];
        for path in keep {
            clean.extend(["-e", path]);
        }
        self.git_mended(&clean)?;
        Ok(())
    }

    /// Checks out `commit`, removing what a step left that git doesn't
    /// ignore, and with `all`, what it ignores too.
    fn checkout(&self, commit: &str, all: bool) -> Result<()> {
        self.git_mended(&["checkout", "--quiet", "--force", "--detach", commit])?;
        self.git_mended(&["clean", if all { "-ffdxq" } else { "-ffdq" }])?;
        Ok(())
    }

    /// Runs no step past `until`: one still running then is stopped, with
    /// all it started, and the run, unfinished, says [`OutOfTime`], as one
    /// that would start after it does.
    pub fn until(&mut self, until: Option<Instant>) {
        self.until = until;
    }

    fn out_of_time(&self) -> bool {
        self.until.is_some_and(|until| Instant::now() >= until)
    }

    /// Runs `steps` on `commit`, in order, up to the first that fails.
    pub fn run(&self, commit: &str, steps: &[Step]) -> Result<Run> {
        if self.out_of_time() {
            return Err(OutOfTime.into());
        }
        // A commit's container has what was built; its checkout, only git's.
        self.checkout(commit, self.sandbox.is_some())?;
        let ran = match &self.sandbox {
            Some((sandbox, network)) => {
                let name = sandbox.start(&self.dir)?;
                let ran = self.contained(sandbox, &name, *network, steps);
                remove(&name);
                ran
            }
            None => self.steps(steps, None),
        };
        self.relink()?;
        ran
    }

    /// A commit's steps in the container `name`: its fetch first, with the
    /// network, then the steps, with it only if `network`.
    fn contained(
        &self,
        sandbox: &Container,
        name: &str,
        network: bool,
        steps: &[Step],
    ) -> Result<Run> {
        // A program that isn't there is no failure of the commit's, as it
        // isn't one unsandboxed.
        let runs = (sandbox.fetch.iter()).chain(steps.iter().map(|step| &step.run));
        for program in runs.filter_map(|run| run.first()) {
            let found = [
                "exec",
                name,
                "sh",
                "-c",
                "command -v \"$1\" >/dev/null",
                "sh",
            ];
            if docker(&[&found[..], &[program.as_str()]].concat()).is_err() {
                bail!("{program} isn't in the sandbox's image, {}", sandbox.image);
            }
        }
        let mut run = self.steps(&fetches(&sandbox.fetch), Some((sandbox, name)))?;
        if run.failed().is_some() {
            return Ok(run);
        }
        if !network {
            disconnect(name)?;
        }
        let rest = self.steps(steps, Some((sandbox, name)))?;
        run.steps.extend(rest.steps);
        Ok(run)
    }

    fn steps(&self, steps: &[Step], container: Option<(&Container, &str)>) -> Result<Run> {
        let mut run = Run::default();
        for step in steps {
            let started = Instant::now();
            let passed = self.step(step, container)?;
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

    /// Runs `step`, its output to the log, here or in `container`: whether
    /// it passed, or, stopped at its `minutes`, failed. Docker failing, or
    /// the container stopping, is an error, not a failure of the commit's.
    fn step(&self, step: &Step, container: Option<(&Container, &str)>) -> Result<bool> {
        let log =
            File::create(&self.log).with_context(|| format!("creating {}", self.log.display()))?;
        let (program, args) = step.run.split_first().context("a step runs a program")?;
        // In a container, its output goes to a file, not docker's, which
        // would keep the step from ending while anything it started holds it:
        // one of its own, so nothing an earlier step left there is read.
        let printed = match container {
            Some((sandbox, _)) => Some(emptied(&sandbox.out)?),
            None => None,
        };
        let mut command = match (container, &printed) {
            (Some((_, name)), Some(printed)) => {
                let file = printed.file_name().unwrap_or_default().to_string_lossy();
                let to = format!("exec \"$@\" >/out/{file} 2>&1");
                let mut docker = Command::new("docker");
                docker.args(["exec", name, "sh", "-c", &to, "sh"]);
                docker.arg(program);
                docker
            }
            _ => {
                let mut here = Command::new(program);
                here.current_dir(&self.dir);
                here
            }
        };
        command
            .args(args)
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
                if let (Some((_, name)), Some(printed)) = (container, &printed) {
                    stop_all(name);
                    self.gather(printed)?;
                    // Docker's failing is no failure of the commit's.
                    if status.code() == Some(125) || !running(name) {
                        bail!(
                            "the sandbox's container {name} stopped in the step {}: {}",
                            step.name,
                            quote(&self.log, None, 5)?
                        );
                    }
                }
                return Ok(status.success());
            }
            if limit.is_some_and(|limit| started.elapsed() >= limit) {
                stop(&mut child)?;
                if let (Some((_, name)), Some(printed)) = (container, &printed) {
                    stop_all(name);
                    self.gather(printed)?;
                }
                let mut log = OpenOptions::new().append(true).open(&self.log)?;
                let minutes = step.minutes.unwrap_or_default();
                // Stopped at its own limit, it fails.
                let s = if minutes == 1 { "" } else { "s" };
                writeln!(log, "\nStopped after {minutes} minute{s}.")?;
                return Ok(false);
            }
            // Stopped at the build's, the commit's run is unfinished.
            if self.out_of_time() {
                stop(&mut child)?;
                if let Some((_, name)) = container {
                    stop_all(name);
                }
                return Err(OutOfTime.into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Puts what a step printed in the container before what docker said
    /// of it, in the log (see [`gathered`]).
    fn gather(&self, printed: &Path) -> Result<()> {
        // A step may have locked where it printed to, as `chmod 000`.
        if let Some(out) = printed.parent() {
            writable(out);
        }
        let said = std::fs::read(&self.log)?;
        let mut log = File::create(&self.log)?;
        gathered(printed, &mut log)?;
        log.write_all(&said)?;
        Ok(())
    }
}

/// Writes to `log` what a step printed in a container to `printed`, a file
/// in a directory the container can write: only a file is read, not a link
/// the step put there instead, to a file of this machine's, nor a pipe,
/// which would never end, and of it no more than [`PRINTED`] bytes, so no
/// amount printed fills this machine's disk.
fn gathered(printed: &Path, log: &mut impl Write) -> Result<()> {
    match regular(printed) {
        Ok(Some(file)) => ends(file, PRINTED, log)?,
        Ok(None) => writeln!(
            log,
            "What the step printed went to what isn't a file, unread."
        )?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        // Such as a socket, which isn't opened: the step's doing, so no
        // error of the build's.
        Err(error) => writeln!(log, "What the step printed couldn't be read: {error}.")?,
    }
    Ok(())
}

/// The file at `path`, opened to read, if it is a file: else none, as for
/// a link, which isn't followed, or a pipe, which isn't waited on. What is
/// opened is what is checked, so nothing put there in between is read.
fn regular(path: &Path) -> std::io::Result<Option<File>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    let file = match options.open(path) {
        Ok(file) => file,
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(file.metadata()?.is_file().then_some(file))
}

/// Copies `file` to `to`: all of it, or, if it is longer than `most` bytes,
/// the first half of them and the last, with a line between saying how
/// many are left out. So the line a quote starts from, often an early
/// one, and the last lines are kept, however much was printed.
fn ends(mut file: File, most: u64, to: &mut impl Write) -> std::io::Result<()> {
    let len = file.metadata()?.len();
    if len <= most {
        // It may have grown since.
        std::io::copy(&mut file.take(most), to)?;
        return Ok(());
    }
    let half = most / 2;
    std::io::copy(&mut (&mut file).take(half), to)?;
    writeln!(
        to,
        "\n[{} bytes of what it printed left out]",
        len - 2 * half
    )?;
    file.seek(SeekFrom::Start(len - half))?;
    std::io::copy(&mut file.take(half), to)?;
    Ok(())
}

/// The minutes a sandbox's fetch may take.
const FETCH_MINUTES: u64 = 30;

/// A sandbox's fetch commands, as steps.
fn fetches(fetch: &[Vec<String>]) -> Vec<Step> {
    (fetch.iter())
        .map(|run| Step {
            name: "fetch".into(),
            run: run.clone(),
            minutes: Some(FETCH_MINUTES),
            quote_from: None,
        })
        .collect()
}

/// The worktree of the clone whose git directory is `common` that is at
/// `dir`, by the git directories the clone keeps for its worktrees: its
/// own, which `dir/.git` names, though a step may change what that says.
fn admin_of(common: &Path, dir: &Path) -> Result<Option<PathBuf>> {
    let Ok(worktrees) = std::fs::read_dir(common.join("worktrees")) else {
        return Ok(None);
    };
    let dir = dir.canonicalize()?;
    for worktree in worktrees {
        let admin = worktree?.path();
        let Ok(gitdir) = std::fs::read_to_string(admin.join("gitdir")) else {
            continue;
        };
        // `<dir>/.git`, as git added it: absolute, or from the worktree's
        // git directory, as git may write it.
        let at = admin.join(gitdir.trim());
        let at = at.parent().map(Path::canonicalize);
        if at.is_some_and(|at| at.is_ok_and(|at| at == dir)) {
            return Ok(Some(admin));
        }
    }
    Ok(None)
}

/// Empties the directory a sandbox's steps print to, of whatever an
/// earlier step left there, but for an empty file the next is to print to,
/// named afresh: the file's path.
fn emptied(out: &Path) -> Result<PathBuf> {
    static MADE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    for entry in std::fs::read_dir(out).with_context(|| format!("reading {}", out.display()))? {
        let path = entry?.path();
        match std::fs::symlink_metadata(&path)?.is_dir() {
            true => std::fs::remove_dir_all(&path),
            false => std::fs::remove_file(&path),
        }
        .with_context(|| format!("removing {}", path.display()))?;
    }
    let n = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let printed = out.join(format!("{n}.log"));
    // Made new, so not through a link put there since it was emptied.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&printed)
        .with_context(|| format!("making {}", printed.display()))?;
    Ok(printed)
}

/// Makes all at `path` its owner's to change, as far as the owner may.
fn writable(path: &Path) {
    let _ = Command::new("chmod")
        .arg("-R")
        .arg("u+rwX")
        .arg(path)
        .stderr(Stdio::null())
        .status();
}

/// The owner of `path`, as `uid:gid`.
fn owner(path: &Path) -> Result<String> {
    let meta = std::fs::metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(format!("{}:{}", meta.uid(), meta.gid()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        bail!("a sandbox runs steps as the checkout's owner, which is known on Unix")
    }
}

/// The tags of the images a checkout's sandbox is made ready as, by its
/// setup and then by the revision's steps: by where the checkout is, so
/// that two never share one, and named as docker takes.
fn tags(dir: &Path) -> (String, String) {
    // FNV-1a, the same in every run.
    let hash = (dir.as_os_str().as_encoded_bytes().iter())
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    let ready = format!("{MADE_BY}-sandbox:h{hash:016x}");
    let warm = format!("{ready}-warm");
    (ready, warm)
}

/// A container image made ready, and what a container of it is run with.
struct Container {
    image: String,
    env: BTreeMap<String, String>,
    fetch: Vec<Vec<String>>,
    /// Where a step's output goes, at `/out`.
    out: PathBuf,
    /// The owner of the checkout, which the steps run as, so that what
    /// they write is the owner's.
    user: String,
}

impl Container {
    /// Starts a container for a commit's steps: its name.
    fn start(&self, dir: &Path) -> Result<String> {
        static STARTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("{MADE_BY}-{}-{n}", std::process::id());
        let args = self.args(&name, dir);
        docker(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
        Ok(name)
    }

    /// How a container is run: as the checkout's owner, with no more than
    /// an owner's due (no capabilities, nothing setuid, a limit on its
    /// processes), and of the machine only the checkout and where its
    /// output goes; with the network, until its fetch is done.
    fn args(&self, name: &str, dir: &Path) -> Vec<String> {
        let mut args: Vec<String> = [
            "run",
            "--detach",
            "--rm",
            "--name",
            name,
            "--user",
            &self.user,
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--pids-limit",
            "4096",
        ]
        .map(String::from)
        .to_vec();
        for (source, target) in [(dir, "/work"), (&self.out, "/out")] {
            args.extend(["--mount".to_string(), bind(source, target)]);
        }
        args.extend(["--workdir", "/work", "--env", "HOME=/cache"].map(String::from));
        for (key, value) in &self.env {
            args.extend(["--env".to_string(), format!("{key}={value}")]);
        }
        args.extend(["--entrypoint", "tail", &self.image, "-f", "/dev/null"].map(String::from));
        args
    }
}

/// A `--mount` of `source` at `target`: its fields comma separated, so the
/// source quoted, as a CSV field, for a path with a comma or a colon.
fn bind(source: &Path, target: &str) -> String {
    let source = source.display().to_string().replace('"', "\"\"");
    format!("type=bind,\"source={source}\",target={target}")
}

/// Makes the sandbox's image ready: pulls it, if asked, runs its setup in
/// a container of it, makes `/cache` for `user`, and saves what that leaves
/// as `tag`.
fn prepare(sandbox: &Sandbox, user: &str, tag: &str) -> Result<String> {
    let image = sandbox.image.as_str();
    if sandbox.pull {
        docker(&["pull", "--quiet", image])?;
    }
    let name = format!("{MADE_BY}-setup-{}", std::process::id());
    docker(&[
        "run",
        "--detach",
        "--name",
        &name,
        "--entrypoint",
        "tail",
        image,
        "-f",
        "/dev/null",
    ])?;
    let ready = (|| -> Result<()> {
        let home = [
            ["mkdir", "-p", "/cache"].map(String::from).to_vec(),
            ["chown", user, "/cache"].map(String::from).to_vec(),
        ];
        for command in sandbox.setup.iter().chain(&home) {
            let mut args = vec!["exec", name.as_str()];
            args.extend(command.iter().map(String::as_str));
            docker(&args).with_context(|| format!("setting up {image}"))?;
        }
        docker(&["commit", &name, tag])?;
        Ok(())
    })();
    remove(&name);
    ready?;
    Ok(tag.to_string())
}

/// Whether the container `name` is running.
fn running(name: &str) -> bool {
    docker(&["inspect", "--format", "{{.State.Running}}", name]).is_ok_and(|on| on == "true")
}

/// Takes a container off each network it is on.
fn disconnect(name: &str) -> Result<()> {
    let on = "{{range $name, $_ := .NetworkSettings.Networks}}{{$name}} {{end}}";
    for network in docker(&["inspect", "--format", on, name])?.split_whitespace() {
        docker(&["network", "disconnect", "--force", network, name])?;
    }
    Ok(())
}

/// Runs docker, failing with what it said if it fails: what it printed.
fn docker(args: &[&str]) -> Result<String> {
    let out = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("running docker; is it installed and on PATH?")?;
    if !out.status.success() {
        bail!(
            "docker {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Stops all a container's steps started, but the container.
fn stop_all(name: &str) {
    // Its first process, which keeps it running, signal -1 spares.
    let _ = Command::new("docker")
        .args(["exec", name, "sh", "-c", "kill -KILL -1"])
        .output();
}

/// Removes a container, with all in it.
fn remove(name: &str) {
    let _ = Command::new("docker")
        .args(["rm", "--force", name])
        .output();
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
    let file = File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let from = from.map(Regex::new).transpose()?;
    // The last lines, until one matches `from`; then it and those after.
    let mut last = VecDeque::new();
    let mut found = None::<Vec<String>>;
    each_line(file, WIDE, |line| {
        let line = String::from_utf8_lossy(line).into_owned();
        match &mut found {
            Some(quoted) => quoted.push(line),
            None if from.as_ref().is_some_and(|from| from.is_match(&line)) => {
                found = Some(vec![line]);
            }
            None => {
                last.push_back(line);
                if last.len() > lines {
                    last.pop_front();
                }
                return true;
            }
        }
        found.as_ref().is_some_and(|quoted| quoted.len() < lines)
    })
    .with_context(|| format!("reading {}", path.display()))?;
    let quoted = found.unwrap_or_else(|| last.into());
    Ok(quoted.join("\n"))
}

/// Calls `each` with each line `read` gives, without its end (`\n` or
/// `\r\n`) and cut at `wide` bytes, until it says to stop: however long
/// what it reads, or a line of it.
fn each_line(
    read: impl Read,
    wide: usize,
    mut each: impl FnMut(&[u8]) -> bool,
) -> std::io::Result<()> {
    let mut read = BufReader::new(read);
    let mut line = Vec::new();
    let ended = |line: &[u8]| line.strip_suffix(b"\r").unwrap_or(line).to_vec();
    loop {
        let buf = read.fill_buf()?;
        if buf.is_empty() {
            if !line.is_empty() {
                each(&ended(&line));
            }
            return Ok(());
        }
        let end = buf.iter().position(|&b| b == b'\n');
        let part = &buf[..end.unwrap_or(buf.len())];
        let room = wide.saturating_sub(line.len());
        line.extend_from_slice(&part[..part.len().min(room)]);
        let used = end.map_or(buf.len(), |end| end + 1);
        read.consume(used);
        if end.is_some() {
            if !each(&ended(&line)) {
                return Ok(());
            }
            line.clear();
        }
    }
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
    fn a_build_out_of_time_stops_with_what_it_found() {
        // #2 fails. Built in full, the commits run are: the branch's last,
        // the revision, two by halves, the one found again, and the branch
        // made again without #2.
        let build_for = |runs: usize| {
            let mut ran = 0;
            let mut run = fake(&[2]);
            build(
                vec![1, 2, 3],
                &HashMap::new(),
                "rev",
                made("rev"),
                |commit| {
                    ran += 1;
                    match ran > runs {
                        true => Err(OutOfTime.into()),
                        false => run(commit),
                    }
                },
            )
            .unwrap()
        };
        let done = build_for(6);
        assert!(!done.stopped);
        assert_eq!(done.merged, [1, 3]);
        assert!(done.run.failed().is_none());
        // Before the branch is run: none of it known.
        let none = build_for(0);
        assert!(none.stopped);
        assert_eq!((none.merged, none.tip), (vec![1, 2, 3], "rev,1,2,3".into()));
        assert!(none.run.steps.is_empty() && none.left_out.is_empty());
        // While finding which merge fails: the branch fails, none left out.
        let finding = build_for(3);
        assert!(finding.stopped);
        assert_eq!(finding.merged, [1, 2, 3]);
        assert_eq!(finding.run.failed().unwrap().output, "rev,1,2,3 fails");
        assert!(finding.left_out.is_empty());
        assert_eq!(finding.revision, None);
        // Once #2 is left out, before the branch without it is run.
        let found = build_for(5);
        assert!(found.stopped);
        assert_eq!(why(&found), [(2, "rev,1,2 fails".to_string())]);
        assert!(found.run.steps.is_empty());
        assert_eq!((found.merged, found.tip), (vec![1, 3], "rev,1,3".into()));
        // Any other error is one.
        let failed = build(vec![1], &HashMap::new(), "rev", made("rev"), |_| {
            bail!("docker failed")
        });
        assert!(failed.is_err());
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
    fn no_step_runs_past_the_time_the_build_was_given() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "a.txt", "a\n");
        let only = commit(&root, "only");
        write(&root, "a.txt", "b\n");
        let other = commit(&root, "other");
        let checks = dir.path().join("checks");
        let mut checkout = Checkout::open(&root, &checks).unwrap();
        let left = dir.path().join("left");
        let script = format!("(sleep 3; touch '{}') & sleep 20", left.display());
        let slow = [
            step("quick", &["true"], None),
            step("slow", &["sh", "-c", &script], Some(60)),
        ];
        // One running at that time is stopped, with what it started, though
        // its own limit is far off; the run says it is out of time.
        checkout.until(Instant::now().checked_add(Duration::from_secs(1)));
        let started = Instant::now();
        let error = checkout.run(&only, &slow).unwrap_err();
        assert!(error.is::<OutOfTime>(), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(15));
        std::thread::sleep(Duration::from_secs(4));
        assert!(!left.exists());
        // Past it, none starts, nor is the commit checked out.
        let ran = dir.path().join("ran");
        let touch = format!("touch '{}'", ran.display());
        let error = checkout
            .run(&other, &[step("touch", &["sh", "-c", &touch], None)])
            .unwrap_err();
        assert!(error.is::<OutOfTime>(), "{error:#}");
        assert!(!ran.exists());
        assert_eq!(
            std::fs::read_to_string(checks.join("a.txt")).unwrap(),
            "a\n"
        );
        // Without a time, it runs.
        checkout.until(None);
        let run = checkout.run(&only, &slow[..1]).unwrap();
        assert!(run.failed().is_none(), "{run:?}");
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
        // Nor what a step made its owner unable to change, nor the
        // checkout itself.
        for also in ["", " && chmod u-w ."] {
            let script = format!("mkdir -p locked/in && chmod 000 locked/in locked{also}");
            let locks = step("locks", &["sh", "-c", &script], None);
            assert!(checkout.run(&good, &[locks]).unwrap().failed().is_none());
            checkout.run(&good, &[]).unwrap();
            assert!(!checks.join("locked").exists(), "{script}");
            assert_eq!(git(&checks, &["status", "--porcelain"]), "");
        }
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

    #[test]
    fn git_runs_nothing_a_checkout_s_dot_git_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "a.txt", "fine\n");
        let good = commit(&root, "good");
        let checks = dir.path().join("checks");
        let checkout = Checkout::open(&root, &checks).unwrap();
        let link = std::fs::read_to_string(checks.join(".git")).unwrap();
        // What a step could leave: `.git` a repository with the commits,
        // whose hooks run what it likes as git checks out.
        let pwned = dir.path().join("pwned");
        let hooks = dir.path().join("hooks");
        write(
            &hooks,
            "post-checkout",
            &format!("#!/bin/sh\ntouch {}\n", pwned.display()),
        );
        std::process::Command::new("chmod")
            .arg("+x")
            .arg(hooks.join("post-checkout"))
            .status()
            .unwrap();
        let tamper = || {
            std::fs::remove_file(checks.join(".git")).unwrap();
            git(&checks, &["init", "-q"]);
            git(&checks, &["fetch", "-q", root.to_str().unwrap(), "main"]);
            git(
                &checks,
                &["config", "core.hooksPath", hooks.to_str().unwrap()],
            );
        };
        tamper();
        let run = checkout.run(&good, &[step("ok", &["true"], None)]).unwrap();
        assert!(run.failed().is_none());
        assert!(!pwned.exists());
        // Its `.git` names its own git directory again.
        assert_eq!(std::fs::read_to_string(checks.join(".git")).unwrap(), link);
        // Opened with one there, it is the tool's still, and set right.
        tamper();
        let checkout = Checkout::open(&root, &checks).unwrap();
        assert_eq!(std::fs::read_to_string(checks.join(".git")).unwrap(), link);
        tamper();
        checkout.start(&[]).unwrap();
        checkout.run(&good, &[]).unwrap();
        assert!(!pwned.exists());
        assert_eq!(std::fs::read_to_string(checks.join(".git")).unwrap(), link);
        // One its owner can't change is set right too.
        tamper();
        let locked = checks.join(".git");
        std::process::Command::new("chmod")
            .arg("000")
            .arg(&locked)
            .status()
            .unwrap();
        checkout.run(&good, &[]).unwrap();
        assert_eq!(std::fs::read_to_string(checks.join(".git")).unwrap(), link);
        // The clone may say where it is from its own git directory.
        let admin = PathBuf::from(link.trim().trim_start_matches("gitdir: "));
        std::fs::write(admin.join("gitdir"), "../../../../checks/.git\n").unwrap();
        Checkout::open(&root, &checks).unwrap();
    }

    #[test]
    fn a_plan_built_is_read_as_together_prints_it() {
        let dir = tempfile::tempdir().unwrap();
        let plan = crate::together::Plan {
            scope: "fast lane".into(),
            considered: vec![1, 2, 3],
            merge: vec![1, 2],
            left_out: Vec::new(),
            rebase: Vec::new(),
            edges: Vec::new(),
            merged: true,
        };
        let passed = StepRun {
            name: "check".into(),
            passed: true,
            seconds: 3,
            output: String::new(),
        };
        let failed = StepRun {
            name: "test".into(),
            passed: false,
            seconds: 4,
            output: "error: \u{2192} <b>".into(),
        };
        let built = Built {
            merged: vec![1],
            tip: "b".repeat(40),
            run: Run {
                steps: vec![passed.clone()],
            },
            left_out: vec![Broken {
                number: 2,
                why: Breaks::Fails { step: failed },
            }],
            revision: Some(Run {
                steps: vec![passed],
            }),
            stopped: true,
        };
        let revision = "a".repeat(40);
        let said = |built: Option<&Built>, plans: &[crate::together::Plan]| {
            let branch = BranchMade {
                name: "picks-fast",
                revision: &revision,
                tip: &built.map_or(String::new(), |b| b.tip.clone()),
                merged: &[1],
                built,
            };
            let together = Together {
                plans,
                branch: Some(branch),
            };
            crate::fixtures::to_ascii_json(&together).unwrap()
        };
        let path = dir.path().join("fast.json");
        let plans = std::slice::from_ref(&plan);
        std::fs::write(&path, said(Some(&built), plans)).unwrap();
        assert_eq!(
            Picked::read(&path).unwrap(),
            Picked {
                scope: "fast lane".into(),
                branch: "picks-fast".into(),
                revision: revision.clone(),
                tip: "b".repeat(40),
                merged: vec![1],
                built: built.clone(),
            }
        );
        // Not built, of no plan, with no branch, or not JSON: none read.
        let read = |text: String| {
            std::fs::write(&path, text).unwrap();
            format!("{:#}", Picked::read(&path).unwrap_err())
        };
        assert!(read(said(None, plans)).contains("wasn't built"));
        assert!(read(said(Some(&built), &[])).contains("has no plan made a branch"));
        let unmade = Together {
            plans,
            branch: None,
        };
        let unmade = crate::fixtures::to_ascii_json(&unmade).unwrap();
        assert!(read(unmade).contains("has no plan made a branch"));
        assert!(read("not json".into()).contains("isn't what together --json says"));
    }

    #[test]
    fn only_a_file_of_what_a_step_printed_is_read_and_no_more_than_its_ends() {
        let dir = tempfile::tempdir().unwrap();
        let gather = |name: &str| {
            let printed = dir.path().join(name);
            // On a thread, so that a pipe waited on fails the test, not
            // hangs it.
            let (send, got) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut log = Vec::new();
                let done = gathered(&printed, &mut log).map(|()| log);
                let _ = send.send(done);
            });
            let log = got.recv_timeout(Duration::from_secs(10)).expect("waited");
            String::from_utf8(log.unwrap()).unwrap()
        };
        std::fs::write(dir.path().join("file"), "error: no\n").unwrap();
        assert_eq!(gather("file"), "error: no\n");
        assert_eq!(gather("none"), "");
        // A link to a file of this machine's isn't followed.
        std::fs::write(dir.path().join("secret"), "the machine's own\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("secret"), dir.path().join("link")).unwrap();
        let link = gather("link");
        assert!(
            link.contains("isn't a file") && !link.contains("machine"),
            "{link}"
        );
        // A pipe isn't waited on, nor a socket opened.
        let made = Command::new("mkfifo")
            .arg(dir.path().join("pipe"))
            .status()
            .unwrap();
        assert!(made.success());
        assert!(gather("pipe").contains("isn't a file"));
        #[cfg(unix)]
        {
            let _socket =
                std::os::unix::net::UnixListener::bind(dir.path().join("socket")).unwrap();
            assert!(gather("socket").contains("couldn't be read"));
        }
        // However much a step printed, no more than its ends are kept.
        let huge = File::create(dir.path().join("huge")).unwrap();
        huge.set_len(1 << 40).unwrap();
        let mut log = Vec::new();
        gathered(&dir.path().join("huge"), &mut log).unwrap();
        assert!(log.len() < PRINTED as usize + 100, "{}", log.len());
        let left_out = format!(
            "\n[{} bytes of what it printed left out]\n",
            (1u64 << 40) - PRINTED
        );
        assert!(
            log.windows(left_out.len())
                .any(|w| w == left_out.as_bytes())
        );
        // Its first half and its last, with how much is left out between.
        let text = dir.path().join("text");
        std::fs::write(&text, "aaaa\nbbbb\ncccc\n").unwrap();
        let mut ended = Vec::new();
        ends(File::open(&text).unwrap(), 8, &mut ended).unwrap();
        assert_eq!(
            String::from_utf8(ended).unwrap(),
            "aaaa\n[7 bytes of what it printed left out]\nccc\n"
        );
        let mut all = Vec::new();
        ends(File::open(&text).unwrap(), 15, &mut all).unwrap();
        assert_eq!(all, b"aaaa\nbbbb\ncccc\n");
    }

    #[test]
    fn a_quote_cuts_long_lines_and_reads_no_further_than_it_needs() {
        /// Fails, if read: what is past what each line asked for.
        struct Past;
        impl Read for Past {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("read past what was needed"))
            }
        }
        let mut lines = Vec::new();
        let read = b"one\r\ntwo\n".as_slice().chain(Past);
        each_line(read, 500, |line| {
            lines.push(String::from_utf8(line.to_vec()).unwrap());
            line != b"two"
        })
        .unwrap();
        assert_eq!(lines, ["one", "two"]);
        // A line past `wide` is cut, and one without an end is a line.
        let mut lines = Vec::new();
        let text = format!("{}\nlast", "x".repeat(10));
        each_line(text.as_bytes(), 4, |line| {
            lines.push(String::from_utf8(line.to_vec()).unwrap());
            true
        })
        .unwrap();
        assert_eq!(lines, ["xxxx", "last"]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let long = "y".repeat(WIDE * 3);
        std::fs::write(&path, format!("a\n{long}\nerror: b\nc\n")).unwrap();
        assert_eq!(quote(&path, None, 2).unwrap(), "error: b\nc");
        let cut = &long[..WIDE];
        assert_eq!(
            quote(&path, None, 3).unwrap(),
            format!("{cut}\nerror: b\nc")
        );
        assert_eq!(quote(&path, Some("^error"), 1).unwrap(), "error: b");
        assert_eq!(quote(&path, Some("^error"), 9).unwrap(), "error: b\nc");
    }

    #[test]
    fn a_container_reaches_no_more_than_it_must() {
        let container = Container {
            image: "image:1".into(),
            env: [("A".to_string(), "b".to_string())].into(),
            fetch: Vec::new(),
            out: "/c/x.out".into(),
            user: "501:20".into(),
        };
        let args = container.args("n", Path::new("/c/a,b:\"c\""));
        let has = |pair: &[&str]| args.windows(pair.len()).any(|w| w == pair);
        for pair in [
            &["--user", "501:20"][..],
            &["--cap-drop", "ALL"],
            &["--security-opt", "no-new-privileges"],
            &["--pids-limit", "4096"],
            &[
                "--mount",
                "type=bind,\"source=/c/a,b:\"\"c\"\"\",target=/work",
            ],
            &["--mount", "type=bind,\"source=/c/x.out\",target=/out"],
            &["--env", "HOME=/cache"],
            &["--env", "A=b"],
            &["image:1", "-f", "/dev/null"],
        ] {
            assert!(has(pair), "{pair:?} in {args:?}");
        }
        assert_eq!(args.iter().filter(|a| *a == "--mount").count(), 2);
        assert!(
            !args
                .iter()
                .any(|a| a == "--privileged" || a.contains("docker.sock"))
        );
        // Its images' tags are docker's kind, their own for each checkout.
        let (a, b) = (
            tags(Path::new("/a/.x.checks")),
            tags(Path::new("/b/.x.checks")),
        );
        let form = Regex::new("^contribution-impact-ranking-sandbox:h[0-9a-f]{16}(-warm)?$");
        let form = form.unwrap();
        assert!(
            [&a.0, &a.1, &b.0, &b.1].iter().all(|t| form.is_match(t)),
            "{a:?} {b:?}"
        );
        assert_ne!(a.0, b.0);
        assert_ne!(a.0, a.1);
        assert_eq!(a, tags(Path::new("/a/.x.checks")));
    }

    /// A directory docker can mount, and an image with `sh`, to run the
    /// sandbox's tests in: `CIR_SANDBOX_TMP` and `CIR_SANDBOX_IMAGE`.
    fn sandboxed() -> (tempfile::TempDir, String) {
        let at = std::env::var("CIR_SANDBOX_TMP").expect("CIR_SANDBOX_TMP");
        let image = std::env::var("CIR_SANDBOX_IMAGE").expect("CIR_SANDBOX_IMAGE");
        (tempfile::tempdir_in(at).unwrap(), image)
    }

    #[test]
    #[ignore = "needs docker; set CIR_SANDBOX_TMP and CIR_SANDBOX_IMAGE"]
    fn sandboxed_steps_run_in_a_container_of_the_image_made_ready() {
        let (dir, image) = sandboxed();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, ".gitignore", "/built\n");
        write(&root, "a.txt", "fine\n");
        let good = commit(&root, "good");
        write(&root, "a.txt", "changed\n");
        let changed = commit(&root, "changed");
        let checks = dir.path().join("checks");
        let mut checkout = Checkout::open(&root, &checks).unwrap();
        checkout.minute = Duration::from_millis(500);
        let uid = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&checks).unwrap().uid()
        };
        let sh = |script: &str| vec!["sh".to_string(), "-c".to_string(), script.to_string()];
        let sandbox = Sandbox {
            image,
            setup: vec![sh("echo ready > /ready")],
            env: [("UID_IS".to_string(), uid.to_string())].into(),
            // With the network, as the steps are without it.
            fetch: vec![sh(
                "test -e /sys/class/net/eth0 && touch \"$HOME/fetched-$(cat a.txt)\"",
            )],
            network: false,
            pull: false,
        };
        // What the revision's steps make outside the checkout, each
        // commit's container starts with; nothing a commit's steps make.
        let warm = step(
            "warm",
            &[
                "sh",
                "-c",
                "touch \"$HOME/warm-$(cat a.txt)\"; touch \"$HOME/left-$(cat a.txt)\"",
            ],
            None,
        );
        // One stopped there stops with all it started.
        let late = step(
            "late",
            &["sh", "-c", "sleep 3; touch \"$HOME/late\""],
            Some(1),
        );
        let wait = step("wait", &["sleep", "4"], None);
        let (ready, warmed) = tags(&checks);
        /// The images made, removed however the test ends.
        struct Made<'a>(&'a str, &'a str);
        impl Drop for Made<'_> {
            fn drop(&mut self) {
                let _ = docker(&["rmi", self.0, self.1]);
            }
        }
        let _made = Made(&warmed, &ready);
        checkout
            .sandbox(&sandbox, &good, &[warm, late, wait])
            .unwrap();
        let steps = [
            step(
                "inside",
                &[
                    "sh",
                    "-c",
                    "test -f /ready && test \"$HOME\" = /cache && test \"$(id -u)\" = \"$UID_IS\" \
                     && test -f /cache/warm-fine && test -f /cache/fetched-changed \
                     && test ! -f /cache/left-changed && test ! -f built && test ! -f /cache/late \
                     && test \"$(ls /sys/class/net)\" = lo \
                     && echo built > built && touch /cache/left-changed",
                ],
                None,
            ),
            // What a step left running stops before the next, though it
            // holds what the step printed to.
            step(
                "leaves",
                &["sh", "-c", "(sleep 2; touch left) & exit 0"],
                None,
            ),
            step("after", &["sh", "-c", "sleep 3; test ! -f left"], None),
        ];
        let run = checkout.run(&changed, &steps).unwrap();
        assert!(run.failed().is_none(), "{run:?}");
        assert_eq!(run.steps.len(), 4);
        // What the steps wrote is the checkout's owner's.
        let owner = |path: &Path| {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(path).unwrap().uid()
        };
        assert_eq!(owner(&checks.join("built")), owner(&checks));
        assert!(!checks.join("left").exists());
        // The next commit's starts afresh, its checkout and its container.
        let run = checkout.run(&changed, &steps[..1]).unwrap();
        assert!(run.failed().is_none(), "{run:?}");
        // What a step printed is quoted, should it fail.
        let says = step("says", &["sh", "-c", "echo inside; exit 1"], None);
        let run = checkout.run(&good, &[says]).unwrap();
        assert_eq!(run.failed().unwrap().output, "inside");
        // But not a file of this machine's it linked to, nor a pipe, which
        // would never end.
        let secret = dir.path().join("secret");
        std::fs::write(&secret, "the machine's own\n").unwrap();
        let link = format!(
            "for f in /out/*; do ln -sf '{}' \"$f\"; done",
            secret.display()
        );
        let stuck = "for f in /out/*; do rm \"$f\" && mkfifo \"$f\"; done; mkdir -p /out/d/e \
                     && chmod 000 /out/d /out";
        for swap in [link.as_str(), stuck] {
            let script = format!("echo inside; {swap}; exit 1");
            let swaps = step("swaps", &["sh", "-c", &script], None);
            let run = checkout.run(&good, &[swaps]).unwrap();
            let output = &run.failed().unwrap().output;
            assert!(
                output.contains("isn't a file") && !output.contains("the machine's own"),
                "{swap}: {output}"
            );
        }
        // And what they left there is gone before the next step.
        let run = checkout.run(&changed, &steps[..1]).unwrap();
        assert!(run.failed().is_none(), "{run:?}");
        let out = dir.path().join("checks.out");
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
        // One that takes too long is stopped, container and all.
        let slow = step("slow", &["sleep", "600"], Some(1));
        let started = Instant::now();
        let run = checkout.run(&good, &[slow]).unwrap();
        assert!(started.elapsed() < Duration::from_secs(60));
        assert_eq!(run.failed().unwrap().output, "\nStopped after 1 minute.");
        // A program the image lacks, or a container that stops, is an
        // error, not a failure of the commit's.
        let none = step("none", &["no-such-program-anywhere"], None);
        let error = checkout.run(&good, &[none]).unwrap_err();
        assert!(
            format!("{error:#}").contains("isn't in the sandbox's image"),
            "{error:#}"
        );
        let ours = format!("name={MADE_BY}-{}-", std::process::id());
        let ps = move |all: &str| docker(&["ps", all, "--quiet", "--filter", &ours]).unwrap();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            for id in ps("--no-trunc").split_whitespace() {
                remove(id);
            }
            ps
        });
        let stopped = step("stopped", &["sleep", "20"], None);
        let error = checkout.run(&good, &[stopped]).unwrap_err();
        let ps = stopper.join().unwrap();
        assert!(
            format!("{error:#}").contains("stopped in the step stopped"),
            "{error:#}"
        );
        // No container is left, and a run replaces the last run's images.
        assert_eq!(ps("--all"), "");
        let id = |image: &str| docker(&["image", "inspect", "--format", "{{.Id}}", image]);
        let last = (id(&ready).unwrap(), id(&warmed).unwrap());
        checkout.sandbox(&sandbox, &good, &[]).unwrap();
        assert!(id(&last.0).is_err() && id(&last.1).is_err());
        docker(&["rmi", &warmed, &ready]).unwrap();
    }
}
