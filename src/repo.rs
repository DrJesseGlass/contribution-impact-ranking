//! Read-only access to a local clone of a target repository.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail, ensure};
use jiff::Timestamp;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::fork::Made;
use crate::items;
use crate::leanitems;
use crate::manifest::{self, Bump};
use crate::model::{ChangedFile, FileStatus};

/// Every path in a commit's tree: the files, plus the directories that
/// contain them. Paths are relative to the repository root and use `/`.
#[derive(Debug, Clone, Default)]
pub struct Tree {
    entries: BTreeSet<String>,
    file_count: usize,
}

impl Tree {
    /// Builds a tree from file paths. Directories are derived from the files'
    /// ancestors.
    pub fn from_files<I, S>(files: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut entries = BTreeSet::new();
        let mut file_count = 0;
        for file in files {
            let file = file.into();
            let mut end = file.len();
            // Insert ancestors bottom-up. Once one is already present, all of
            // its ancestors are too.
            while let Some(slash) = file[..end].rfind('/') {
                if !entries.insert(file[..slash].to_string()) {
                    break;
                }
                end = slash;
            }
            if entries.insert(file) {
                file_count += 1;
            }
        }
        Self {
            entries,
            file_count,
        }
    }

    /// Files and directories, in sorted order. A directory sorts before
    /// everything inside it.
    pub fn entries(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(String::as_str)
    }

    pub fn file_count(&self) -> usize {
        self.file_count
    }

    /// Whether `path` is a file or directory in the tree.
    pub fn contains(&self, path: &str) -> bool {
        self.entries.contains(path)
    }
}

/// Resolves `rev` (a branch, tag or commit) to a full commit id.
pub fn resolve_commit(repo: &Path, rev: &str) -> Result<String> {
    // Rejected here so git never reads `rev` as an option.
    if rev.starts_with('-') {
        bail!("revision `{rev}` starts with `-`");
    }
    let out = run(repo, &["rev-parse", "--git-dir"])?;
    if !out.status.success() {
        bail!(
            "{} is not a git repository{}",
            repo.display(),
            detail(&out.stderr)
        );
    }
    let spec = format!("{rev}^{{commit}}");
    let out = run(repo, &["rev-parse", "--verify", "--quiet", &spec])?;
    if !out.status.success() {
        bail!("`{rev}` is not a commit in {}", repo.display());
    }
    let commit = String::from_utf8(out.stdout).context("git rev-parse printed non-UTF-8")?;
    Ok(commit.trim().to_string())
}

/// The local branch `spec` names in `repo`: itself if it is one, or for
/// `HEAD`, the branch checked out. `None` for a commit, a tag or a
/// detached HEAD.
pub fn branch_name(repo: &Path, spec: &str) -> Result<Option<String>> {
    if spec.starts_with('-') {
        bail!("revision `{spec}` starts with `-`");
    }
    let out = match spec {
        "HEAD" => run(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])?,
        _ => {
            // An exact ref: `topic~1` resolves, but isn't a branch.
            let full = format!("refs/heads/{spec}");
            let out = run(repo, &["show-ref", "--verify", "--quiet", &full])?;
            return Ok(out.status.success().then(|| spec.to_string()));
        }
    };
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

/// Lists every file in `commit`'s tree, without checking anything out.
pub fn tree_at(repo: &Path, commit: &str) -> Result<Tree> {
    let out = git(
        repo,
        &["ls-tree", "-r", "-z", "--name-only", "--full-tree", commit],
    )?;
    // A path that isn't UTF-8 is kept, lossily; no rule can name it.
    let files = out
        .split(|&b| b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned());
    Ok(Tree::from_files(files))
}

/// The tool's own bare repository for a target, beside the snapshot. Pull
/// request heads are fetched into it, so the user's clone is only read. It
/// holds a copy of every ref of that clone under `refs/source/`, refreshed
/// on open, so any of its revisions can be compared with, heads under
/// `refs/pull/<number>`, and the tips of other branches. It borrows the
/// clone's objects (git alternates) rather than copying them, but for what
/// its own refs reach beyond the revision a report compares with, which it
/// keeps (see [`Self::forget`]): a clone given later, such as each CI
/// run's new one, lacks what a branch rewritten or deleted since held, and
/// a head built on such a branch would lose its history. A clone given
/// later must still hold the revision's history, as a full clone of the
/// repository does.
#[derive(Debug, Clone)]
pub struct WorkClone {
    path: PathBuf,
}

/// Settings that change what diffs, logs and merges make, pinned so that
/// facts, patch ids and conflicts don't depend on the user's git config.
const PINNED: &[&str] = &[
    "-c",
    "core.quotePath=false",
    "-c",
    "diff.noprefix=false",
    "-c",
    "diff.mnemonicPrefix=false",
    "-c",
    "diff.relative=false",
    "-c",
    "diff.algorithm=myers",
    "-c",
    "diff.context=3",
    "-c",
    "diff.interHunkContext=0",
    "-c",
    "diff.indentHeuristic=true",
    "-c",
    "diff.suppressBlankEmpty=false",
    "-c",
    "diff.renameLimit=1000",
    "-c",
    "log.showSignature=false",
    // Merges as GitHub's: git's text merge for a file whose attributes
    // name no other.
    "-c",
    "merge.default=text",
];

/// The work clone's config key that names, as a digest, its own refs and
/// the commit beyond which it last kept what they reach (see
/// [`WorkClone::keep`]). Its fetches leave out git's own upkeep, which
/// would run in the background and drop what it keeps.
const OWNED: &str = "contribution-impact-ranking.owned";

/// How many refspecs go in one `git fetch`.
const FETCH_BATCH: usize = 100;

/// Who makes the commits of a branch the tool makes (see
/// [`WorkClone::make_branch`]): their author and committer, and what sets
/// the branch, as its reflog says.
pub const MADE_BY: &str = "contribution-impact-ranking";
const MADE_BY_EMAIL: &str = "contribution-impact-ranking@localhost";

/// The work clone's ref for a branch it makes while the clone fetches it,
/// removed then (see [`WorkClone::make_branch`]).
const MAKING: &str = "refs/together/making";

/// Whether [`WorkClone::make_branch`] may make the branch `name` of the
/// clone at `clone`, and the branch's last commit if it has one. It may
/// if git takes the name as it is, and if the branch, if any, was last set
/// by the tool, to where it still is, as the branch's reflog says: so not
/// one someone made, even from the tool's, nor one they moved since.
pub fn branch_to_make(clone: &Path, name: &str) -> Result<Option<String>> {
    // As it is: git takes `@{-1}` for the branch checked out before.
    let named = run(clone, &["check-ref-format", "--branch", name])?;
    if !named.status.success() || named.stdout.trim_ascii() != name.as_bytes() {
        bail!("{name} is not a branch name git takes");
    }
    let branch = format!("refs/heads/{name}");
    let tip = run(clone, &["rev-parse", "--verify", "--quiet", &branch])?;
    if !tip.status.success() {
        return Ok(None);
    }
    let tip = String::from_utf8(tip.stdout)?.trim().to_string();
    let last = git(
        clone,
        &[
            PINNED,
            &["reflog", "show", "-1", "--format=%H %gs", &branch],
        ]
        .concat(),
    )?;
    if !String::from_utf8_lossy(&last).starts_with(&format!("{tip} {MADE_BY}: ")) {
        bail!(
            "{} has a branch {name} that this tool didn't set last, or that moved since, \
             so it isn't replaced; delete it or choose another name",
            clone.display()
        );
    }
    Ok(Some(tip))
}

impl WorkClone {
    /// Opens the work clone at `path`, creating it if needed, borrows
    /// `source`'s objects and copies in its refs. Its own refs that reach
    /// an object neither has are dropped, with a warning, so that they are
    /// fetched again. One that copied the clone's objects, before it
    /// borrowed them, drops its copies when it next keeps what its refs
    /// reach (see [`Self::forget`]).
    pub fn open(path: &Path, source: &Path) -> Result<Self> {
        // Relative to the work clone, where git will run.
        let source = source
            .canonicalize()
            .with_context(|| format!("{} is not readable", source.display()))?;
        let created = !path.join("HEAD").exists();
        if created {
            std::fs::create_dir_all(path)
                .with_context(|| format!("creating {}", path.display()))?;
            git(path, &["init", "--quiet", "--bare"])?;
        }
        // Bare repositories read attributes from info/attributes. git's
        // built-in Rust driver names the enclosing function in hunk headers.
        let info = path.join("info");
        std::fs::create_dir_all(&info)?;
        std::fs::write(info.join("attributes"), "*.rs diff=rust\n")?;
        let source = source.to_str().context("the clone's path is not UTF-8")?;
        // git fetch skips a shallow clone's refs with only a warning, and
        // copies their commits without the history merge bases need.
        let shallow = git(Path::new(source), &["rev-parse", "--is-shallow-repository"])?;
        if String::from_utf8_lossy(&shallow).trim() == "true" {
            bail!(
                "{source} is a shallow clone, without the history merge bases need; \
                 run `git fetch --unshallow` in it"
            );
        }
        let objects = git(
            Path::new(source),
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ],
        )?;
        let objects = PathBuf::from(String::from_utf8_lossy(&objects).trim())
            .canonicalize()
            .with_context(|| format!("{source} has no objects directory"))?;
        let objects = objects
            .to_str()
            .context("the clone's objects path is not UTF-8")?;
        let alternates = path.join("objects/info/alternates");
        let borrowed = std::fs::read_to_string(&alternates).ok();
        let borrowing = format!("{objects}\n");
        if borrowed.as_deref() != Some(borrowing.as_str()) {
            std::fs::create_dir_all(path.join("objects/info"))?;
            std::fs::write(&alternates, &borrowing)
                .with_context(|| format!("writing {}", alternates.display()))?;
        }
        let work = Self {
            path: path.to_path_buf(),
        };
        work.copy_refs(Path::new(source))
            .with_context(|| format!("copying refs from {source}"))?;
        let dropped = work.drop_broken()?;
        if !dropped.is_empty() {
            eprintln!(
                "warning: {source} no longer has all that {} of {}'s refs reach, such as {}; \
                 they are fetched again",
                dropped.len(),
                path.display(),
                dropped[0]
            );
        }
        Ok(work)
    }

    /// Copies `source`'s refs, and what its HEAD is, under `refs/source/`,
    /// dropping those it no longer has. Copied rather than fetched: a
    /// fetch would walk the work clone's own refs first, and stop at one
    /// whose objects `source` no longer has.
    fn copy_refs(&self, source: &Path) -> Result<()> {
        let theirs = git(
            source,
            &["for-each-ref", "--format=%(objectname) %(refname)"],
        )?;
        let mut copies: HashMap<String, String> = HashMap::new();
        for line in String::from_utf8(theirs)?.lines() {
            let (object, name) = line.split_once(' ').context("git for-each-ref")?;
            if let Some(name) = name.strip_prefix("refs/") {
                copies.insert(format!("refs/source/{name}"), object.to_string());
            }
        }
        let head = run(source, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
        if head.status.success() {
            let head = String::from_utf8(head.stdout)?.trim().to_string();
            copies.insert("refs/source/HEAD".into(), head);
        }
        let ours = git(
            &self.path,
            &["for-each-ref", "--format=%(refname)", "refs/source/"],
        )?;
        // Those gone first: `refs/source/a` gone and `refs/source/a/b`
        // new can't be one update.
        let gone: String = (String::from_utf8(ours)?.lines())
            .filter(|name| !copies.contains_key(*name))
            .map(|name| format!("delete {name}\n"))
            .collect();
        if !gone.is_empty() {
            git_input(&self.path, &["update-ref", "--stdin"], gone.as_bytes())?;
        }
        let mut copies: Vec<(String, String)> = copies.into_iter().collect();
        copies.sort();
        let update: String = (copies.iter())
            .map(|(name, object)| format!("update {name} {object}\n"))
            .collect();
        git_input(&self.path, &["update-ref", "--stdin"], update.as_bytes())?;
        Ok(())
    }

    /// The work clone's own refs, those outside `refs/source/`: heads and
    /// the tips of other branches, each with its object.
    fn own_refs(&self) -> Result<Vec<(String, String)>> {
        let out = git(
            &self.path,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )?;
        Ok(String::from_utf8(out)?
            .lines()
            .filter(|line| !line.starts_with("refs/source/"))
            .filter_map(|line| line.split_once(' '))
            .map(|(name, object)| (name.to_string(), object.to_string()))
            .collect())
    }

    /// Drops the work clone's own refs that reach an object neither it nor
    /// the clone has, so that they are fetched again: those an earlier run
    /// fetched and didn't keep (see [`Self::forget`]), when the clone given
    /// now lacks a branch it borrowed them from. Which they are.
    fn drop_broken(&self) -> Result<Vec<String>> {
        let ours = self.own_refs()?;
        // Whether all `refs` reach is there, walking only what the
        // clone's refs don't reach.
        let whole = |refs: &[&str]| -> Result<bool> {
            let mut args = vec!["rev-list", "--objects", "--quiet"];
            args.extend_from_slice(refs);
            args.extend(["--not", "--glob=refs/source/*"]);
            Ok(run(&self.path, &args)?.status.success())
        };
        if ours.is_empty() || whole(&["--exclude=refs/source/*", "--all"])? {
            return Ok(Vec::new());
        }
        let mut broken = Vec::new();
        for (name, _) in ours {
            if !whole(&[&name])? {
                broken.push(name);
            }
        }
        let input: String = broken
            .iter()
            .map(|name| format!("delete {name}\n"))
            .collect();
        if !input.is_empty() {
            git_input(&self.path, &["update-ref", "--stdin"], input.as_bytes())?;
        }
        Ok(broken)
    }

    /// Drops the heads of changes not in `keep`, such as those closed
    /// since, and keeps what the rest reach beyond `stable`, the commit a
    /// report compares with (see [`Self::keep`]), so that their objects
    /// can go. How many heads it dropped. Keeping can wait for the next
    /// run, so it only warns when it fails.
    pub fn forget(&self, keep: &HashSet<u64>, stable: &str) -> Result<usize> {
        let mut gone: Vec<u64> = (self.heads()?.into_keys())
            .filter(|number| !keep.contains(number))
            .collect();
        gone.sort_unstable();
        if !gone.is_empty() {
            let input: String = gone
                .iter()
                .map(|number| format!("delete refs/pull/{number}\n"))
                .collect();
            git_input(&self.path, &["update-ref", "--stdin"], input.as_bytes())?;
        }
        if let Err(error) = self.keep(stable) {
            eprintln!(
                "warning: {} keeps what its heads reach beyond {stable} on the next run \
                 instead: {error:#}",
                self.path.display()
            );
        }
        Ok(gone.len())
    }

    /// Packs every object the work clone's own refs reach and `stable`
    /// doesn't, whether it or the clone has it, into one pack of its own,
    /// and drops every other pack and loose object it has: the clone has
    /// the rest, as `stable`'s history does, or nothing refers to them.
    /// So a head keeps its history when a branch it was built on is
    /// rewritten, and `stable` is what a clone given later must still
    /// hold. The pack is marked kept (`.keep`), so that git's gc, which
    /// drops copies of what the clone has, leaves it. Nothing is done when
    /// the refs and `stable` are as they were when it last packed (its
    /// config's `OWNED` says so), and it has nothing else.
    pub fn keep(&self, stable: &str) -> Result<()> {
        let refs = self.own_refs()?;
        let mut text = format!("{stable}\n");
        for (name, object) in &refs {
            text.push_str(&format!("{name} {object}\n"));
        }
        let owned = digest(text.as_bytes());
        let objects = self.path.join("objects");
        let pack = objects.join("pack");
        let packed: Vec<PathBuf> = match std::fs::read_dir(&pack) {
            Ok(entries) => entries
                .map(|entry| Ok(entry?.path()))
                .collect::<std::io::Result<_>>()?,
            Err(_) => Vec::new(),
        };
        let mut loose: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(&objects)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let fanout = name.len() == 2 && name.chars().all(|c| c.is_ascii_hexdigit());
            if fanout && std::fs::read_dir(entry.path())?.next().is_some() {
                loose.push(entry.path());
            }
        }
        let named = |extension: &str| {
            (packed.iter())
                .filter(|file| file.extension().is_some_and(|e| e == extension))
                .count()
        };
        let recorded = run(&self.path, &["config", "--get", OWNED])?;
        let recorded = String::from_utf8_lossy(&recorded.stdout).trim().to_string();
        let packs = named("pack");
        if recorded == owned && loose.is_empty() && packs <= 1 && named("keep") == packs {
            return Ok(());
        }
        // The new pack's files, `pack-<hash>.*`.
        let mut kept = None;
        if !refs.is_empty() {
            std::fs::create_dir_all(&pack)?;
            let mut input: String = refs
                .iter()
                .map(|(_, object)| format!("{object}\n"))
                .collect();
            input.push_str(&format!("--not\n{stable}\n"));
            // Where git runs, in the work clone, not where the tool does.
            let out = git_input(
                &self.path,
                &[
                    "pack-objects",
                    "--revs",
                    "--quiet",
                    "--delta-base-offset",
                    "objects/pack/pack",
                ],
                input.as_bytes(),
            )?;
            let hash = String::from_utf8(out)?.trim().to_string();
            std::fs::write(pack.join(format!("pack-{hash}.keep")), "")?;
            kept = Some(format!("pack-{hash}."));
        }
        // An earlier pack of the same objects has the same name.
        for file in packed {
            let name = file.file_name().map(|n| n.to_string_lossy().into_owned());
            if kept.is_none() || !name.is_some_and(|n| n.starts_with(kept.as_deref().unwrap())) {
                std::fs::remove_file(&file)
                    .or_else(|_| std::fs::remove_dir_all(&file))
                    .with_context(|| format!("removing {}", file.display()))?;
            }
        }
        for dir in loose {
            std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
        }
        // What git keeps about the objects it had.
        for info in ["info/commit-graph", "info/commit-graphs", "info/packs"] {
            let path = objects.join(info);
            if path.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else if path.exists() {
                std::fs::remove_file(&path)?;
            }
        }
        git(&self.path, &["config", OWNED, &owned])?;
        Ok(())
    }

    /// What each of `queries`, `<commit>:<path>` with no newline, names:
    /// `blob`, `tree` or `commit` (a submodule), or None where the commit
    /// has nothing at the path.
    pub fn kinds(&self, queries: &[String]) -> Result<Vec<Option<String>>> {
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        let input: String = queries.iter().map(|query| format!("{query}\n")).collect();
        let out = git_input(
            &self.path,
            &["cat-file", "--batch-check=%(objecttype)"],
            input.as_bytes(),
        )?;
        let out = String::from_utf8(out)?;
        let kinds: Vec<Option<String>> = out
            .lines()
            .map(|line| matches!(line, "blob" | "tree" | "commit").then(|| line.to_string()))
            .collect();
        ensure!(
            kinds.len() == queries.len(),
            "git cat-file answered {} of {} lookups",
            kinds.len(),
            queries.len()
        );
        Ok(kinds)
    }

    /// Every path in `rev`'s tree, files and directories, with its mode,
    /// type and object, which change whenever its content does.
    pub fn listing(&self, rev: &str) -> Result<Listing> {
        let out = self.git(&["ls-tree", "-r", "-t", "-z", "--full-tree", rev])?;
        let mut listing = Listing::new();
        // `<mode> <type> <object><TAB><path>`, each ended by a NUL.
        for record in out.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            let record = String::from_utf8_lossy(record);
            let (entry, path) = (record.split_once('\t'))
                .with_context(|| format!("git ls-tree {rev} printed an unexpected record"))?;
            listing.insert(path.to_string(), entry.to_string());
        }
        Ok(listing)
    }

    /// What `to`, a commit after `from`, changed: the commits it has that
    /// `from` lacks, and the paths whose content differs. None when `from`
    /// isn't an ancestor of `to`, or the work clone lacks either.
    pub fn moved(&self, from: &str, to: &str) -> Result<Option<Moved>> {
        if !self.is_ancestor(from, to)? {
            return Ok(None);
        }
        let commits = self.git(&["rev-list", &format!("{from}..{to}")])?;
        let paths = self.git(&["diff", "--name-only", "-z", "--no-renames", from, to])?;
        Ok(Some(Moved {
            commits: String::from_utf8_lossy(&commits)
                .lines()
                .map(String::from)
                .collect(),
            paths: (String::from_utf8_lossy(&paths).split('\0'))
                .filter(|path| !path.is_empty())
                .map(String::from)
                .collect(),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Fetches each `(remote ref, local ref)` from `url`, forcing updates.
    /// A ref the source lacks fails only itself. Any other failure, such as
    /// no network, stops the fetch: every ref not yet fetched is reported
    /// failed, with the error, rather than retried one by one.
    pub fn fetch(&self, url: &str, refs: &[(String, String)]) -> Fetched {
        let mut fetched = Fetched::default();
        for (at, batch) in refs.chunks(FETCH_BATCH).enumerate() {
            match self.fetch_batch(url, batch) {
                Ok(()) => continue,
                Err(err) if !is_missing_ref(&err) => {
                    let rest = refs[at * FETCH_BATCH..].iter();
                    fetched
                        .failed
                        .extend(rest.map(|(remote, _)| remote.clone()));
                    fetched.error = Some(format!("{err:#}"));
                    return fetched;
                }
                Err(_) => {}
            }
            // One missing ref fails the whole batch, so find which.
            for (i, one) in batch.iter().enumerate() {
                match self.fetch_batch(url, std::slice::from_ref(one)) {
                    Ok(()) => {}
                    Err(err) if is_missing_ref(&err) => fetched.failed.push(one.0.clone()),
                    Err(err) => {
                        let rest = refs[at * FETCH_BATCH + i..].iter();
                        fetched
                            .failed
                            .extend(rest.map(|(remote, _)| remote.clone()));
                        fetched.error = Some(format!("{err:#}"));
                        return fetched;
                    }
                }
            }
        }
        fetched
    }

    fn fetch_batch(&self, url: &str, refs: &[(String, String)]) -> Result<()> {
        let specs: Vec<String> = refs
            .iter()
            .map(|(remote, local)| format!("+{remote}:{local}"))
            .collect();
        let mut args = vec![
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-auto-maintenance",
            url,
        ];
        args.extend(specs.iter().map(String::as_str));
        git(&self.path, &args).map(|_| ())
    }

    /// Every fetched head, by pull request number, from one git call.
    pub fn heads(&self) -> Result<HashMap<u64, String>> {
        let out = self.git(&[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/pull/",
        ])?;
        Ok(String::from_utf8(out)?
            .lines()
            .filter_map(|line| {
                let (name, sha) = line.split_once(' ')?;
                let number = name.strip_prefix("refs/pull/")?.parse().ok()?;
                Some((number, sha.to_string()))
            })
            .collect())
    }

    /// Which of `commits` the work clone has, from one git call.
    pub fn present(&self, commits: &[&str]) -> Result<HashSet<String>> {
        if commits.is_empty() {
            return Ok(HashSet::new());
        }
        let mut child = command(&self.path)
            .args(["cat-file", "--batch-check=%(objectname) %(objecttype)"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to run git cat-file")?;
        let mut stdin = child.stdin.take().context("cat-file stdin")?;
        let input: String = commits.iter().map(|c| format!("{c}\n")).collect();
        let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
        let out = child.wait_with_output()?;
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("cat-file writer panicked"))??;
        if !out.status.success() {
            bail!("git cat-file failed{}", detail(&out.stderr));
        }
        // `<sha> commit` for each commit; `<input> missing` for the rest.
        Ok(String::from_utf8(out.stdout)?
            .lines()
            .filter_map(|line| line.strip_suffix(" commit"))
            .map(String::from)
            .collect())
    }

    /// The commit `reference` points to, if it exists.
    pub fn commit_of(&self, reference: &str) -> Result<Option<String>> {
        let spec = format!("{reference}^{{commit}}");
        let out = run(&self.path, &["rev-parse", "--verify", "--quiet", &spec])?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8(out.stdout)?.trim().to_string()))
    }

    /// What git says about the change whose head is `head`, compared with
    /// `rev`: its commits since the merge base, with patch ids, and its diff.
    /// `None` if `head` shares no history with `rev`.
    pub fn facts(&self, number: u64, head: &str, rev: &str) -> Result<Option<Facts>> {
        let Some(base) = self.merge_base(rev, head)? else {
            return Ok(None);
        };
        let range = format!("{base}..{head}");
        let mut commits = self.commits(&range)?;
        let ids = self.patch_ids(&range)?;
        for commit in &mut commits {
            commit.patch_id = ids.get(&commit.sha).cloned();
        }
        let mut files = self.changed_files(&base, head)?;
        self.read_patch(&base, head, &mut files)?;
        self.read_manifests(&base, head, rev, &mut files)?;
        Ok(Some(Facts {
            number,
            head: head.to_string(),
            base,
            commits,
            files,
        }))
    }

    /// `head` as the pull request it would open against `rev`: its commits
    /// since their merge base, with their messages, and the files it
    /// changes, with the lines it adds and deletes in each. `None` if `head`
    /// shares no history with `rev`.
    pub fn branch(&self, head: &str, rev: &str) -> Result<Option<Branch>> {
        let Some(base) = self.merge_base(rev, head)? else {
            return Ok(None);
        };
        let range = format!("{base}..{head}");
        let log = self.git(&[
            "log",
            "--reverse",
            "--no-color",
            "-z",
            "--format=%H%x1f%at%x1f%B",
            &range,
        ])?;
        let mut commits = Vec::new();
        for record in log.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            let record = String::from_utf8_lossy(record);
            let mut fields = record.splitn(3, '\x1f');
            let (Some(sha), Some(at), Some(message)) =
                (fields.next(), fields.next(), fields.next())
            else {
                bail!("git log of {range} printed an unexpected record");
            };
            let at: i64 = at.trim().parse().context("a commit's author time")?;
            let message = message.trim();
            let (subject, body) = message.split_once('\n').unwrap_or((message, ""));
            commits.push(BranchCommit {
                sha: sha.trim().to_string(),
                subject: subject.trim().to_string(),
                body: body.trim().to_string(),
                authored_at: Timestamp::from_second(at)?,
            });
        }
        let named = named(&self.git(&[
            "diff",
            "--name-status",
            "-z",
            "-M",
            "--no-ext-diff",
            &base,
            head,
        ])?)?;
        let lines = parse_numstat(&self.git(&[
            "diff",
            "--numstat",
            "-z",
            "-M",
            "--no-ext-diff",
            &base,
            head,
        ])?)?;
        let files = named
            .into_iter()
            .map(|named| {
                let (additions, deletions) = lines.get(&named.path).copied().unwrap_or((0, 0));
                ChangedFile {
                    status: match named.status {
                        b'A' => FileStatus::Added,
                        b'D' => FileStatus::Deleted,
                        b'R' => FileStatus::Renamed,
                        b'C' => FileStatus::Copied,
                        b'T' => FileStatus::Changed,
                        _ => FileStatus::Modified,
                    },
                    path: named.path,
                    additions,
                    deletions,
                }
            })
            .collect();
        Ok(Some(Branch {
            base,
            commits,
            files,
        }))
    }

    /// Whether `ancestor` is `head` or one of its ancestors. False when the
    /// work clone lacks either.
    pub fn is_ancestor(&self, ancestor: &str, head: &str) -> Result<bool> {
        let mut args: Vec<&str> = PINNED.to_vec();
        args.extend(["merge-base", "--is-ancestor", ancestor, head]);
        let out = run(&self.path, &args)?;
        Ok(out.status.success())
    }

    /// Whether `a` and `b` share a commit `rev` lacks: one is the other
    /// with commits added, or both are another with some changed. False
    /// when the work clone lacks either.
    pub fn share_work(&self, a: &str, b: &str, rev: &str) -> Result<bool> {
        let Ok(Some(base)) = self.merge_base(a, b) else {
            return Ok(false);
        };
        Ok(!self.is_ancestor(&base, rev)?)
    }

    /// The merge base of `rev` and `head`, or `None` if they share no
    /// history.
    fn merge_base(&self, rev: &str, head: &str) -> Result<Option<String>> {
        let mut args: Vec<&str> = PINNED.to_vec();
        args.extend(["merge-base", rev, head]);
        let out = run(&self.path, &args)?;
        if no_common_ancestor(&out) {
            return Ok(None);
        }
        if !out.status.success() {
            bail!(
                "git merge-base {rev} {head} failed in {}{}",
                self.path.display(),
                detail(&out.stderr)
            );
        }
        Ok(Some(String::from_utf8(out.stdout)?.trim().to_string()))
    }

    fn git(&self, args: &[&str]) -> Result<Vec<u8>> {
        let mut all: Vec<&str> = PINNED.to_vec();
        all.extend_from_slice(args);
        git(&self.path, &all)
    }

    /// git's version, as `git --version` says it: another git may merge
    /// otherwise.
    pub fn version(&self) -> Result<String> {
        let out = self.git(&["--version"])?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// A place to merge changes in, with [`Merges`].
    pub fn merges(&self) -> Result<Merges<'_>> {
        let alternate = self
            .path
            .canonicalize()
            .with_context(|| format!("{} is not readable", self.path.display()))?
            .join("objects");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let objects = std::env::temp_dir().join(format!(
            "contribution-impact-ranking-merges-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&objects)
            .with_context(|| format!("creating {}", objects.display()))?;
        Ok(Merges {
            work: self,
            alternate,
            objects,
        })
    }

    /// Makes the branch `name` in the clone at `clone`: `rev` with each of
    /// `merges`, a head and its commit's message, merged into it in turn,
    /// as a merge commit of the branch so far and the head, so that one
    /// stacked on another merges from it. The commits are the tool's
    /// ([`MADE_BY`]), each dated as the later of its parents, so the same
    /// merges make the same branch. A branch of that name is replaced only
    /// as [`branch_to_make`] says, so never one someone works on; and git
    /// won't replace the one checked out, unless it is already there. The
    /// branch's commits, a merge each, in order: its last is its tip, and
    /// with no merges there are none, and the branch is at `rev`; or, with
    /// the branch left as it was, the place of the merge that conflicts.
    pub fn make_branch(
        &self,
        clone: &Path,
        name: &str,
        rev: &str,
        merges: &[(String, String)],
    ) -> Result<Made> {
        let tip = branch_to_make(clone, name)?;
        let mut at = rev.to_string();
        let mut commits = Vec::new();
        for (place, (head, message)) in merges.iter().enumerate() {
            // git in the work clone, writing its objects there, and
            // committing as the tool at `date`, in UTF-8 whatever the
            // config says, which would otherwise name its encoding.
            // merge-tree says a conflict as 1, and nothing more.
            let merged = |args: &[&str], date: &str| -> Result<Option<String>> {
                let mut all: Vec<&str> = PINNED.to_vec();
                all.extend_from_slice(&["-c", "i18n.commitEncoding=UTF-8"]);
                all.extend_from_slice(args);
                let mut git = command(&self.path);
                git.args(&all);
                for (who, value) in [("NAME", MADE_BY), ("EMAIL", MADE_BY_EMAIL), ("DATE", date)] {
                    git.env(format!("GIT_AUTHOR_{who}"), value);
                    git.env(format!("GIT_COMMITTER_{who}"), value);
                }
                let out = git
                    .output()
                    .context("failed to run git; is it installed and on PATH?")?;
                if args[0] == "merge-tree" && out.status.code() == Some(1) {
                    return Ok(None);
                }
                if !out.status.success() {
                    bail!(
                        "git {} failed in {}{}",
                        args.join(" "),
                        self.path.display(),
                        detail(&out.stderr)
                    );
                }
                Ok(Some(String::from_utf8(out.stdout)?.trim().to_string()))
            };
            let dates = git(
                &self.path,
                &[PINNED, &["show", "-s", "--format=%ct", &at, head]].concat(),
            )?;
            let date = (String::from_utf8_lossy(&dates).lines())
                .filter_map(|line| line.trim().parse::<i64>().ok())
                .max()
                .unwrap_or(0);
            let date = format!("@{date} +0000");
            // Clean, as the plan's merges were, so just the tree; but in
            // another order, or without some, one may conflict.
            let tree = merged(&["merge-tree", "--write-tree", &at, head], &date)
                .with_context(|| format!("merging {head} into the branch"))?;
            let Some(tree) = tree else {
                return Ok(Made::Conflicts(place));
            };
            let commit = ["commit-tree", &tree, "-p", &at, "-p", head, "-m", message];
            at = merged(&commit, &date)?.context("commit-tree gave no commit")?;
            commits.push(at.clone());
        }
        // Already there: nothing to set, even on the branch checked out.
        if tip.as_deref() == Some(at.as_str()) {
            return Ok(Made::Commits(commits));
        }
        // The clone fetches it, as the tool for its reflog, from a ref the
        // work clone has only meanwhile: once fetched, the clone keeps it.
        let path = self.path.canonicalize()?;
        let path = path
            .to_str()
            .context("the work clone's path is not UTF-8")?;
        git(&self.path, &["update-ref", MAKING, &at])?;
        let fetched = command(clone)
            .args(["fetch", "--quiet", "--no-tags", "--no-write-fetch-head"])
            .arg(path)
            .arg(format!("+{MAKING}:refs/heads/{name}"))
            .env("GIT_REFLOG_ACTION", MADE_BY)
            .output()
            .context("failed to run git; is it installed and on PATH?");
        git(&self.path, &["update-ref", "-d", MAKING])?;
        let fetched = fetched?;
        if !fetched.status.success() {
            bail!(
                "git fetch of the branch {name} failed in {}{}",
                clone.display(),
                detail(&fetched.stderr)
            );
        }
        Ok(Made::Commits(commits))
    }

    /// Commits in `range`, oldest first, with line counts. Merges have no
    /// counts of their own.
    fn commits(&self, range: &str) -> Result<Vec<CommitFacts>> {
        let out = self.git(&[
            "log",
            "--reverse",
            "--no-color",
            "-M",
            "-z",
            "--format=%x01%H %P",
            "--numstat",
            range,
        ])?;
        Ok(parse_commits(&out))
    }

    /// Patch id of each non-merge commit in `range`, by commit. Equal patch
    /// ids mean the same change, even after a rebase or cherry-pick.
    fn patch_ids(&self, range: &str) -> Result<HashMap<String, String>> {
        let patches = self.git(&[
            "log",
            "-p",
            "-M",
            "--no-merges",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--format=commit %H",
            range,
        ])?;
        let mut child = command(&self.path)
            .args(["patch-id", "--stable"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to run git patch-id")?;
        let mut stdin = child.stdin.take().context("patch-id stdin")?;
        // Write from another thread: patch-id prints as it reads, and a full
        // stdout pipe would otherwise stall both processes.
        let writer = std::thread::spawn(move || stdin.write_all(&patches));
        let out = child.wait_with_output()?;
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("patch-id writer panicked"))??;
        if !out.status.success() {
            bail!("git patch-id failed{}", detail(&out.stderr));
        }
        Ok(String::from_utf8(out.stdout)?
            .lines()
            .filter_map(|line| {
                let (id, commit) = line.split_once(' ')?;
                Some((commit.to_string(), id.to_string()))
            })
            .collect())
    }

    /// Files changed between `base` and `head`, with rename sources.
    fn changed_files(&self, base: &str, head: &str) -> Result<Vec<FileFacts>> {
        let out = self.git(&[
            "diff",
            "--name-status",
            "-z",
            "-M",
            "--no-ext-diff",
            base,
            head,
        ])?;
        parse_name_status(&out)
    }

    /// Reads the diff into `files`: for each file, a fingerprint of its
    /// change; for each Rust or Lean file, also the items it changes and
    /// adds; and for each Rust file, the cfg predicates its changed lines
    /// name.
    fn read_patch(&self, base: &str, head: &str, files: &mut [FileFacts]) -> Result<()> {
        let out = self.git(&[
            "diff",
            "-U0",
            "-M",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            base,
            head,
        ])?;
        let patch = String::from_utf8_lossy(&out);
        let index: HashMap<String, usize> = files
            .iter()
            .enumerate()
            .map(|(i, file)| (file.path.clone(), i))
            .collect();
        let mut changed: Vec<Vec<Changed>> = vec![Vec::new(); files.len()];
        let mut current: Option<usize> = None;
        let mut in_header = false;
        let mut old_path: Option<String> = None;
        // The next line number on each side of the current hunk.
        let (mut old_line, mut new_line) = (0, 0);
        for line in patch.lines() {
            if line.starts_with("diff --git ") {
                in_header = true;
                current = None;
                old_path = None;
                continue;
            }
            if in_header {
                if let Some(path) = line.strip_prefix("--- ") {
                    old_path = header_path(path, "a/");
                } else if let Some(path) = line.strip_prefix("+++ ") {
                    // A deleted file's only path is the old one.
                    let path = match header_path(path, "b/") {
                        Some(path) => Some(path),
                        None => old_path.take().filter(|_| path == "/dev/null"),
                    };
                    current = path.and_then(|path| index.get(&path).copied());
                } else if line.starts_with("@@") {
                    in_header = false;
                }
            }
            if in_header {
                continue;
            }
            let Some(i) = current else { continue };
            if line.starts_with("@@") {
                (old_line, new_line) = hunk_starts(line).unwrap_or((0, 0));
            } else if let Some(text) = line.strip_prefix('-') {
                changed[i].push(Changed::new(false, old_line, text));
                old_line += 1;
            } else if let Some(text) = line.strip_prefix('+') {
                changed[i].push(Changed::new(true, new_line, text));
                new_line += 1;
            }
        }

        // Both sides of each changed Rust or Lean file, from one git call. A
        // path that holds a newline can't be asked for, and one decoded
        // lossily isn't the real path, so those files are left unparsed.
        // Both sides are read in the language of the path the file has now:
        // a rename from `build.rs.in` to `build.rs` is of Rust.
        let mut code: Vec<(usize, Parser)> = Vec::new();
        for (i, file) in files.iter_mut().enumerate() {
            let Some(parser) = items_of(&file.path) else {
                continue;
            };
            if changed[i].is_empty() {
                continue;
            }
            // From the diff alone, so a file that doesn't parse keeps them.
            if file.path.ends_with(".rs") {
                for line in &changed[i] {
                    file.cfgs.extend(cfg_predicates(&line.text));
                }
            }
            let readable = |path: &str| !path.contains(['\n', '\u{fffd}']);
            if readable(&file.path) && file.old_path.as_deref().is_none_or(readable) {
                code.push((i, parser));
            } else {
                file.unparsed = true;
            }
        }
        let specs: Vec<String> = code
            .iter()
            .flat_map(|&(i, _)| {
                let file = &files[i];
                let before = file.old_path.as_ref().unwrap_or(&file.path);
                [format!("{base}:{before}"), format!("{head}:{}", file.path)]
            })
            .collect();
        let blobs = self.blobs(&specs)?;
        for (n, &(i, parser)) in code.iter().enumerate() {
            let parse = |blob: &Option<Vec<u8>>| match blob {
                None => Some(Vec::new()),
                Some(bytes) => parser(&String::from_utf8_lossy(bytes)),
            };
            let (Some(before), Some(after)) = (parse(&blobs[2 * n]), parse(&blobs[2 * n + 1]))
            else {
                files[i].unparsed = true;
                continue;
            };
            let existing: HashSet<&str> = before.iter().map(|s| s.path.as_str()).collect();
            for line in &changed[i] {
                let side = if line.added { &after } else { &before };
                if let Some(item) = items::item_at(side, line.line) {
                    if line.added && !existing.contains(item) {
                        files[i].added_items.insert(item.to_string());
                    }
                    files[i].items.insert(item.to_string());
                }
            }
        }
        for (file, lines) in files.iter_mut().zip(&changed) {
            file.change = fingerprint(lines);
        }
        Ok(())
    }

    /// Reads into each changed `Cargo.toml` the dependencies it bumps, with
    /// what `rev` requires of them now. A manifest added or removed bumps
    /// nothing, nor does one either side of which isn't TOML.
    fn read_manifests(
        &self,
        base: &str,
        head: &str,
        rev: &str,
        files: &mut [FileFacts],
    ) -> Result<()> {
        // Paths that can't be asked for by name are passed over, as Rust
        // files are, rather than failing the change's facts.
        let readable = |path: &str| !path.contains(['\n', '\u{fffd}']);
        let manifests: Vec<usize> = files
            .iter()
            .enumerate()
            .filter(|(_, file)| {
                read_at_revision(&file.path)
                    && readable(&file.path)
                    && file.old_path.as_deref().is_none_or(readable)
            })
            .map(|(i, _)| i)
            .collect();
        let specs: Vec<String> = manifests
            .iter()
            .flat_map(|&i| {
                let file = &files[i];
                let before = file.old_path.as_ref().unwrap_or(&file.path);
                [
                    format!("{base}:{before}"),
                    format!("{head}:{}", file.path),
                    format!("{rev}:{}", file.path),
                ]
            })
            .collect();
        let blobs = self.blobs(&specs)?;
        for (n, &i) in manifests.iter().enumerate() {
            let text = |blob: &Option<Vec<u8>>| {
                blob.as_deref()
                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            };
            let (Some(before), Some(after)) = (text(&blobs[3 * n]), text(&blobs[3 * n + 1])) else {
                continue;
            };
            let now = text(&blobs[3 * n + 2]);
            files[i].bumps = manifest::bumps(&before, &after, now.as_deref()).unwrap_or_default();
        }
        Ok(())
    }

    /// The contents of each of `paths` at `rev`, or `None` where it is no
    /// file.
    pub fn files(&self, rev: &str, paths: &[&str]) -> Result<Vec<Option<Vec<u8>>>> {
        let specs: Vec<(&str, &str)> = paths.iter().map(|&path| (rev, path)).collect();
        self.files_at(&specs)
    }

    /// The contents of each `(rev, path)`, or `None` where it is no file.
    pub fn files_at(&self, specs: &[(&str, &str)]) -> Result<Vec<Option<Vec<u8>>>> {
        let specs: Vec<String> = specs
            .iter()
            .map(|(rev, path)| format!("{rev}:{path}"))
            .collect();
        self.blobs(&specs)
    }

    /// The contents of each `<commit>:<path>`, or `None` where there is no
    /// such file, from one `git cat-file --batch`.
    fn blobs(&self, specs: &[String]) -> Result<Vec<Option<Vec<u8>>>> {
        if specs.is_empty() {
            return Ok(Vec::new());
        }
        if specs.iter().any(|spec| spec.contains('\n')) {
            bail!("a path holds a newline");
        }
        let mut child = command(&self.path)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to run git cat-file")?;
        let mut stdin = child.stdin.take().context("cat-file stdin")?;
        let input: String = specs.iter().map(|spec| format!("{spec}\n")).collect();
        let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
        let out = child.wait_with_output()?;
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("cat-file writer panicked"))??;
        if !out.status.success() {
            bail!("git cat-file failed{}", detail(&out.stderr));
        }
        let mut rest = out.stdout.as_slice();
        let mut blobs = Vec::with_capacity(specs.len());
        for spec in specs {
            let end = rest
                .iter()
                .position(|&b| b == b'\n')
                .context("git cat-file ended early")?;
            let header = String::from_utf8_lossy(&rest[..end]).into_owned();
            rest = &rest[end + 1..];
            // `<spec> missing`, or `<oid> <type> <size>` and then the
            // contents and a newline.
            if header.ends_with(" missing") || header.ends_with(" ambiguous") {
                blobs.push(None);
                continue;
            }
            let (kind, size) = match header.split(' ').collect::<Vec<_>>()[..] {
                [_, kind, size] => (kind, size.parse::<usize>().ok()),
                _ => ("", None),
            };
            let Some(size) = size.filter(|&size| rest.len() > size) else {
                bail!("git cat-file: unexpected `{header}` for {spec}");
            };
            // A directory at that path is no file.
            blobs.push((kind == "blob").then(|| rest[..size].to_vec()));
            rest = &rest[size + 1..];
        }
        Ok(blobs)
    }
}

/// The format of [`Facts`] and how they are read. Bump it when either
/// changes, so cached facts are read again.
pub const FACTS_VERSION: i64 = 10;

/// What finds a source file's items, or `None` if it doesn't parse.
type Parser = fn(&str) -> Option<Vec<items::ItemSpan>>;

/// How the items of a file at `path` are found: a Rust file's by parsing
/// it, which may fail, and a Lean file's declarations by where their
/// commands start, which can't.
fn items_of(path: &str) -> Option<Parser> {
    if path.ends_with(".rs") {
        Some(items::items)
    } else if path.ends_with(".lean") {
        Some(|source| Some(leanitems::items(source)))
    } else {
        None
    }
}

/// Every path in a commit's tree, files and directories, with what
/// `git ls-tree` says of it: `<mode> <type> <object>`.
pub type Listing = HashMap<String, String>;

/// What a revision changed since an earlier one, from [`WorkClone::moved`].
#[derive(Debug, Default)]
pub struct Moved {
    pub commits: HashSet<String>,
    pub paths: HashSet<String>,
}

/// What a change merged onto a revision changes there, from
/// [`Merges::changed`]: the files, at the paths the revision has them (a
/// renamed file at both), and the lines it changes in those it edits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Onto {
    pub files: Vec<String>,
    /// For each file it edits as text in place, one the revision has as a
    /// regular file of the same mode: the revision's lines each of its
    /// changes there replaces, as `[start, end)` from 0, an insertion
    /// empty at the line it goes before. They are the changes
    /// `git merge-tree` finds, from a histogram diff with no indent
    /// heuristic, and it merges two whose lines in a file neither overlap
    /// nor touch. Not for a file it adds, removes, changes the mode or
    /// type of, or that git takes as binary.
    #[serde(default)]
    pub lines: BTreeMap<String, Vec<(u32, u32)>>,
}

/// Whether facts read `path` at the revision compared with, as well as at
/// the base and head: a manifest, whose dependencies are compared with
/// the revision's.
fn read_at_revision(path: &str) -> bool {
    path.rsplit('/').next() == Some("Cargo.toml")
}

impl Facts {
    /// The files whose content at the revision compared with these facts
    /// depend on (see [`read_at_revision`]): the rest come from the base
    /// and head alone.
    pub fn read_at_revision(&self) -> impl Iterator<Item = &str> {
        (self.files.iter())
            .map(|file| file.path.as_str())
            .filter(|path| read_at_revision(path))
    }
}

/// `git log -z --format=%x01%H %P --numstat`: each commit's header, then
/// `added<TAB>deleted<TAB>path` per file, every field ending in a NUL. A
/// rename leaves the path empty and gives the old and new path as the next
/// two fields. Binary files count `-`. Paths may be any bytes.
fn parse_commits(out: &[u8]) -> Vec<CommitFacts> {
    let mut commits: Vec<CommitFacts> = Vec::new();
    let mut fields = out.split(|&b| b == 0).map(String::from_utf8_lossy);
    while let Some(field) = fields.next() {
        // The header ends in a newline before the first file.
        let field = field.strip_prefix('\n').unwrap_or(&field);
        if let Some(header) = field.strip_prefix('\u{1}') {
            let mut words = header.split(' ');
            let sha = words.next().unwrap_or_default().to_string();
            commits.push(CommitFacts {
                sha,
                merge: words.count() > 1,
                patch_id: None,
                additions: 0,
                deletions: 0,
                files: BTreeMap::new(),
            });
            continue;
        }
        let Some(commit) = commits.last_mut() else {
            continue;
        };
        let mut counts = field.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) =
            (counts.next(), counts.next(), counts.next())
        else {
            continue;
        };
        let path = if path.is_empty() {
            // A rename: the old path, then the new.
            fields.next();
            fields
                .next()
                .map(|new| new.into_owned())
                .unwrap_or_default()
        } else {
            path.to_string()
        };
        let added = added.parse::<u64>().unwrap_or(0);
        let deleted = deleted.parse::<u64>().unwrap_or(0);
        commit.additions += added;
        commit.deletions += deleted;
        *commit.files.entry(path).or_default() += added + deleted;
    }
    commits
}

/// Merges with `git merge-tree`, which writes the objects of each merge but
/// no ref and no work tree. Nothing keeps those objects, so they go in a
/// temporary directory of their own, removed when this is dropped (or by
/// the system, if a run is killed): a day's merges of Candle would
/// otherwise add thousands of loose objects to the work clone.
pub struct Merges<'a> {
    work: &'a WorkClone,
    /// The work clone's objects, which the merges read.
    alternate: PathBuf,
    objects: PathBuf,
}

impl Merges<'_> {
    /// `head` merged onto `rev`, a commit it shares history with, as a
    /// commit on `rev` alone, or none when they conflict. The same merge
    /// makes the same commit.
    pub fn onto(&self, rev: &str, head: &str) -> Result<Option<String>> {
        self.merged(rev, head, &[rev])
    }

    /// `head` merged into `at`, as a merge commit of the two, or none when
    /// they conflict: so a change stacked on `head` merges into it from
    /// `head`, as a chain of merges onto a revision needs.
    pub fn into(&self, at: &str, head: &str) -> Result<Option<String>> {
        self.merged(at, head, &[at, head])
    }

    /// `head` merged with `at`, as a commit with `parents`.
    fn merged(&self, at: &str, head: &str, parents: &[&str]) -> Result<Option<String>> {
        let (tree, conflicts) = self.merge_tree(&[at, head])?;
        if conflicts.is_some() {
            return Ok(None);
        }
        let mut args = vec!["-c", "commit.gpgSign=false", "commit-tree", &tree];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        args.extend(["-m", "merged"]);
        let out = self.git(&args)?;
        if !out.status.success() {
            bail!(
                "git commit-tree failed in {}{}",
                self.work.path.display(),
                detail(&out.stderr)
            );
        }
        Ok(Some(String::from_utf8(out.stdout)?.trim().to_string()))
    }

    /// What `merged`, a commit from [`Self::onto`], changes on `rev`: the
    /// files of its change, where the revision has them, so at a path the
    /// revision renamed a file to (a renamed file is at both its paths),
    /// and the lines it changes in each it edits (see [`Onto::lines`]).
    pub fn changed(&self, rev: &str, merged: &str) -> Result<Onto> {
        let diff = |args: &[&str]| -> Result<Vec<u8>> {
            let mut all = vec!["diff", "--no-renames", "--no-color", "--no-ext-diff"];
            all.extend_from_slice(args);
            all.extend([rev, merged]);
            let out = self.git(&all)?;
            if !out.status.success() {
                bail!(
                    "git diff {rev} {merged} failed in {}{}",
                    self.work.path.display(),
                    detail(&out.stderr)
                );
            }
            Ok(out.stdout)
        };
        let files = String::from_utf8_lossy(&diff(&["--name-only", "-z"])?)
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(String::from)
            .collect();
        // With context: with none, git trims the lines both files end in
        // before it diffs them, and may then place a change elsewhere
        // than a merge does.
        let patch = diff(&[
            "-U1",
            "--histogram",
            "--no-indent-heuristic",
            "--no-textconv",
        ])?;
        let lines = changed_lines(&String::from_utf8_lossy(&patch));
        Ok(Onto { files, lines })
    }

    /// Of `paths`, those whose merge may not be what the lines each side
    /// changes say (see [`Onto::lines`]), by their attributes: one that
    /// names another way to merge them than git's text merge (`merge`), or
    /// that has a diff take them as text whatever they hold, where a merge
    /// takes a binary file as binary (`diff` set, or a diff driver git's
    /// config says is binary or not). The work clone is bare, so the
    /// repository's own `.gitattributes` files are read by neither; its
    /// own, `*.rs diff=rust`, names a driver for hunk headers only.
    pub fn attributed(&self, paths: &[&str]) -> Result<HashSet<String>> {
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        // `diff.<driver>.binary <value>` for each driver that says; git
        // exits 1, saying nothing, when none does.
        let config = self.git(&["config", "--get-regexp", r"^diff\..*\.binary$"])?;
        let none = config.status.code() == Some(1) && config.stdout.is_empty();
        if !config.status.success() && !none {
            bail!(
                "git config --get-regexp failed in {}{}",
                self.work.path.display(),
                detail(&config.stderr)
            );
        }
        let says_binary: HashSet<String> = String::from_utf8_lossy(&config.stdout)
            .lines()
            .filter_map(|line| {
                let key = line.split(' ').next()?;
                let driver = key.strip_prefix("diff.")?.strip_suffix(".binary")?;
                Some(driver.to_string())
            })
            .collect();
        let input: Vec<u8> = (paths.iter())
            .flat_map(|path| path.bytes().chain([0]))
            .collect();
        let out = git_input(
            &self.work.path,
            &["check-attr", "-z", "--stdin", "merge", "diff"],
            &input,
        )?;
        // `<path> NUL <attribute> NUL <value> NUL` for each.
        let out = String::from_utf8_lossy(&out);
        let fields: Vec<&str> = out.split('\0').collect();
        Ok((fields.as_chunks::<3>().0.iter())
            .filter(|field| match (field[1], field[2]) {
                (_, "unspecified") => false,
                // git's text merge, which `merge.default` is pinned to.
                ("merge", value) => value != "set",
                // Binary to a diff: it has no lines, so it is merged.
                (_, "unset") => false,
                (_, "set") => true,
                (_, driver) => says_binary.contains(driver),
            })
            .map(|field| field[0].to_string())
            .collect())
    }

    /// The files in which `a` and `b` conflict when merged together, from
    /// their merge base: none when they merge cleanly. Commits from
    /// [`Self::onto`] with the same revision have it as their merge base.
    pub fn conflicts(&self, a: &str, b: &str) -> Result<Option<Vec<String>>> {
        Ok(self.merge_tree(&[a, b])?.1)
    }

    /// git in the work clone, writing objects to the merges' directory.
    /// Commits are made by a fixed identity at a fixed time.
    fn git(&self, args: &[&str]) -> Result<Output> {
        let mut all: Vec<&str> = PINNED.to_vec();
        all.extend_from_slice(args);
        command(&self.work.path)
            .args(&all)
            .env("GIT_OBJECT_DIRECTORY", &self.objects)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.alternate)
            .env("GIT_AUTHOR_NAME", "merges")
            .env("GIT_AUTHOR_EMAIL", "merges@localhost")
            .env("GIT_AUTHOR_DATE", "@0 +0000")
            .env("GIT_COMMITTER_NAME", "merges")
            .env("GIT_COMMITTER_EMAIL", "merges@localhost")
            .env("GIT_COMMITTER_DATE", "@0 +0000")
            .output()
            .context("failed to run git; is it installed and on PATH?")
    }

    /// `git merge-tree` with `args`: the tree it writes, and the files that
    /// conflict, or none when it merges cleanly.
    fn merge_tree(&self, args: &[&str]) -> Result<(String, Option<Vec<String>>)> {
        let mut all = vec![
            "merge-tree",
            "--write-tree",
            "-z",
            "--name-only",
            "--no-messages",
        ];
        all.extend_from_slice(args);
        let out = self.git(&all)?;
        let clean = match out.status.code() {
            Some(0) => true,
            Some(1) => false,
            _ => bail!(
                "git merge-tree {} failed in {} (it needs git 2.38 or later){}",
                args.join(" "),
                self.work.path.display(),
                detail(&out.stderr)
            ),
        };
        // The tree, then each conflicted file, each ended by a NUL.
        let text = String::from_utf8_lossy(&out.stdout);
        let mut fields = text.split('\0').filter(|field| !field.is_empty());
        let tree = fields
            .next()
            .context("git merge-tree wrote no tree")?
            .to_string();
        let files = fields.map(String::from).collect();
        Ok((tree, (!clean).then_some(files)))
    }
}

impl Drop for Merges<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.objects);
    }
}

/// A branch not yet a pull request, as [`WorkClone::branch`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    /// The merge base of its head and the revision.
    pub base: String,
    /// `base..head`, oldest first.
    pub commits: Vec<BranchCommit>,
    /// `git diff base head`, with renames.
    pub files: Vec<ChangedFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchCommit {
    pub sha: String,
    /// The first line of its message.
    pub subject: String,
    /// The rest of it.
    pub body: String,
    pub authored_at: Timestamp,
}

/// What the local clone says about one change, beyond what the source's API
/// reports: its commits with patch ids, and facts from its diff.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    pub number: u64,
    /// The head commit that was fetched.
    pub head: String,
    /// The merge base of the head and the revision compared with.
    pub base: String,
    /// `base..head`, oldest first.
    pub commits: Vec<CommitFacts>,
    /// `git diff base head`, with renames detected.
    pub files: Vec<FileFacts>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitFacts {
    pub sha: String,
    pub merge: bool,
    /// `git patch-id --stable`; none for merges.
    pub patch_id: Option<String>,
    pub additions: u64,
    pub deletions: u64,
    /// Lines added and deleted, by the path the commit leaves each file at.
    /// Binary files count none. Empty for merges.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFacts {
    pub path: String,
    /// Where a renamed file came from.
    pub old_path: Option<String>,
    /// Rust and Lean: the items (see [`items`] and [`leanitems`]) whose
    /// lines the diff adds or removes.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub items: BTreeSet<String>,
    /// Rust and Lean: of `items`, those the base version lacks.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub added_items: BTreeSet<String>,
    /// Rust and Lean: one side doesn't parse, or its path can't be asked
    /// for, so `items` is empty.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unparsed: bool,
    /// Rust only: cfg predicates on added or removed lines, outside
    /// `not(...)` and without spaces, e.g. `target_arch="aarch64"`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub cfgs: BTreeSet<String>,
    /// A fingerprint of the change, equal for two diffs that add and remove
    /// the same lines, compared token by token in any order, so that the
    /// same edit made separately matches. None for fewer than three
    /// changed lines that aren't blank.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    /// `Cargo.toml` only: the dependencies the change requires another
    /// version of.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bumps: Vec<Bump>,
}

/// One added or removed line, with its number on its own side.
#[derive(Clone)]
struct Changed {
    added: bool,
    line: usize,
    text: String,
}

impl Changed {
    fn new(added: bool, line: usize, text: &str) -> Self {
        Self {
            added,
            line,
            text: text.to_string(),
        }
    }
}

/// The lines each file's changes replace on the old side of `patch`, a
/// `git diff` with context and without renames (see [`Onto::lines`]), for
/// each file it modifies as text and whose `index` line gives its mode, as
/// it does when the mode is unchanged, as a regular file's.
fn changed_lines(patch: &str) -> BTreeMap<String, Vec<(u32, u32)>> {
    let mut found: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
    // The file being read, if it is such a file, and its changes so far.
    let mut file: Option<(String, Vec<(u32, u32)>)> = None;
    let mut regular = false;
    let mut in_header = false;
    // The next old line, from 0, and where the current change began.
    let mut old: u32 = 0;
    let mut start: Option<u32> = None;
    let close = |file: &mut Option<(String, Vec<(u32, u32)>)>, start: &mut Option<u32>, old| {
        if let (Some((_, changes)), Some(start)) = (file.as_mut(), start.take()) {
            changes.push((start, old));
        }
    };
    for line in patch.split('\n') {
        if line.starts_with("diff --git ") {
            close(&mut file, &mut start, old);
            found.extend(file.take());
            (in_header, regular) = (true, false);
            continue;
        }
        if in_header {
            if let Some(index) = line.strip_prefix("index ") {
                regular = matches!(index.rsplit(' ').next(), Some("100644" | "100755"))
                    && index.contains(' ');
            } else if let Some(path) = line.strip_prefix("+++ ") {
                file = (header_path(path, "b/"))
                    .filter(|_| regular)
                    .map(|path| (path, Vec::new()));
            } else if line.starts_with("@@") {
                in_header = false;
            }
            if in_header {
                continue;
            }
        }
        if file.is_none() {
            continue;
        }
        if line.starts_with("@@") {
            close(&mut file, &mut start, old);
            match old_side(line) {
                Some((at, 0)) => old = at,
                Some((at, _)) => old = at.saturating_sub(1),
                // Not a diff this can read: the file is left out.
                None => file = None,
            }
        } else if line.starts_with('-') {
            start.get_or_insert(old);
            old += 1;
        } else if line.starts_with('+') {
            start.get_or_insert(old);
        } else if !line.starts_with('\\') {
            // Context, an empty line among it, or the end.
            close(&mut file, &mut start, old);
            old += 1;
        }
    }
    close(&mut file, &mut start, old);
    found.extend(file);
    found
}

/// A hunk header's old side: its first line, from 1, and how many lines.
fn old_side(header: &str) -> Option<(u32, u32)> {
    let old = header.split(' ').nth(1)?.strip_prefix('-')?;
    let (at, count) = old.split_once(',').unwrap_or((old, "1"));
    Some((at.parse().ok()?, count.parse().ok()?))
}

/// The first line number on each side of a hunk header,
/// `@@ -a[,b] +c[,d] @@`. A side with no lines names the line before the
/// hunk, so its next line is `a + 1`; it is never read then.
fn hunk_starts(header: &str) -> Option<(usize, usize)> {
    let mut words = header.split(' ');
    let old = words.nth(1)?.strip_prefix('-')?;
    let new = words.next()?.strip_prefix('+')?;
    let start = |range: &str| range.split(',').next()?.parse::<usize>().ok();
    Some((start(old)?, start(new)?))
}

/// A 128-bit FNV-1a hash of `bytes`, in hex: stable across builds and
/// machines, unlike std's hasher, for keys kept in the snapshot.
pub fn digest(bytes: &[u8]) -> String {
    let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    format!("{hash:032x}")
}

/// See [`FileFacts::change`].
fn fingerprint(lines: &[Changed]) -> Option<String> {
    static WORD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[A-Za-z0-9_.]+").expect("valid regex"));
    let mut normalized: Vec<String> = lines
        .iter()
        .filter(|line| !line.text.trim().is_empty())
        .map(|line| {
            let mut words: Vec<&str> = WORD.find_iter(&line.text).map(|m| m.as_str()).collect();
            words.sort_unstable();
            format!("{}{}", if line.added { '+' } else { '-' }, words.join(" "))
        })
        .collect();
    if normalized.len() < 3 {
        return None;
    }
    normalized.sort_unstable();
    // FNV-1a, which is stable across builds, unlike std's hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in normalized.join("\n").bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Some(format!("{hash:016x}"))
}

/// What `fetch` got: the remote refs it could not fetch and, if it stopped
/// early, why.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Fetched {
    pub failed: Vec<String>,
    pub error: Option<String>,
}

/// Whether a fetch failed only because the source lacks a ref.
fn is_missing_ref(err: &anyhow::Error) -> bool {
    format!("{err:#}").contains("couldn't find remote ref")
}

/// The path in a `---` or `+++` line of a patch, without `prefix` (`a/` or
/// `b/`); `None` for `/dev/null`. git quotes a path holding a control
/// character, `"` or `\` C-style, and ends one holding a space with a tab.
fn header_path(text: &str, prefix: &str) -> Option<String> {
    let text = text.trim_end_matches('\t');
    let path = match text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        Some(quoted) => unquote(quoted),
        None => text.to_string(),
    };
    path.strip_prefix(prefix).map(String::from)
}

/// Undoes git's C-style quoting: `\t`, `\n`, `\"`, `\\` and the like, and
/// octal escapes, which stand for bytes.
fn unquote(quoted: &str) -> String {
    let mut bytes = Vec::with_capacity(quoted.len());
    let mut chars = quoted.bytes().peekable();
    while let Some(b) = chars.next() {
        if b != b'\\' {
            bytes.push(b);
            continue;
        }
        match chars.next() {
            Some(b'a') => bytes.push(0x07),
            Some(b'b') => bytes.push(0x08),
            Some(b'f') => bytes.push(0x0c),
            Some(b'n') => bytes.push(b'\n'),
            Some(b'r') => bytes.push(b'\r'),
            Some(b't') => bytes.push(b'\t'),
            Some(b'v') => bytes.push(0x0b),
            Some(d @ b'0'..=b'7') => {
                let mut value = u32::from(d - b'0');
                for _ in 0..2 {
                    match chars.peek() {
                        Some(&o @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(o - b'0');
                            chars.next();
                        }
                        _ => break,
                    }
                }
                bytes.push(value as u8);
            }
            Some(other) => bytes.push(other),
            None => bytes.push(b'\\'),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// One file of `git diff --name-status -z`.
struct Named {
    /// Its status letter: `M`, `A`, `D`, `R`, `C` or `T`.
    status: u8,
    /// Where a renamed or copied file came from.
    from: Option<String>,
    path: String,
}

/// Parses `git diff --name-status -z`: a status, then one path, or two (from
/// and to) for a rename or copy.
fn named(out: &[u8]) -> Result<Vec<Named>> {
    let mut fields = out.split(|&b| b == 0).filter(|f| !f.is_empty());
    let mut files = Vec::new();
    while let Some(status) = fields.next() {
        // Lossy, as the patch is read, so the two agree on any path.
        let mut path = || -> Result<String> {
            let field = fields
                .next()
                .context("git diff --name-status ended early")?;
            Ok(String::from_utf8_lossy(field).into_owned())
        };
        let status = status.first().copied().unwrap_or(b'M');
        let first = path()?;
        let (from, path) = match status {
            b'R' | b'C' => (Some(first), path()?),
            _ => (None, first),
        };
        files.push(Named { status, from, path });
    }
    Ok(files)
}

/// [`named`] as facts: a copy leaves its source as it was, so only a
/// rename records it.
fn parse_name_status(out: &[u8]) -> Result<Vec<FileFacts>> {
    Ok(named(out)?
        .into_iter()
        .map(|named| FileFacts {
            old_path: named.from.filter(|_| named.status == b'R'),
            path: named.path,
            ..FileFacts::default()
        })
        .collect())
}

/// Parses `git diff --numstat -z`: lines added and deleted by path, the
/// path a rename leaves. A binary file counts none.
fn parse_numstat(out: &[u8]) -> Result<HashMap<String, (u64, u64)>> {
    let mut fields = out.split(|&b| b == 0);
    let mut lines = HashMap::new();
    while let Some(field) = fields.next() {
        if field.is_empty() {
            continue;
        }
        let field = String::from_utf8_lossy(field);
        let mut parts = field.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            bail!("git diff --numstat printed an unexpected line");
        };
        // A rename's paths follow, from and to.
        let path = if path.is_empty() {
            fields.next().context("git diff --numstat ended early")?;
            let to = fields.next().context("git diff --numstat ended early")?;
            String::from_utf8_lossy(to).into_owned()
        } else {
            path.to_string()
        };
        let count = |n: &str| n.parse().unwrap_or(0);
        lines.insert(path, (count(added), count(deleted)));
    }
    Ok(lines)
}

/// The cfg predicates on a line that name a machine or a feature, e.g.
/// `target_arch="aarch64"`. A predicate inside `not(...)` is left out: it
/// marks code for every other machine. Parentheses are tracked within the
/// line only, which is where cfg expressions almost always are.
pub fn cfg_predicates(text: &str) -> Vec<String> {
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"\b(?P<not>not)\s*\(|(?P<open>\()|(?P<close>\))|\b(?P<key>target_arch|target_feature|target_os|target_family|feature)\s*=\s*"(?P<value>[^"]*)""#,
        )
        .expect("valid regex")
    });
    // For each open parenthesis, whether it is a `not(`.
    let mut open: Vec<bool> = Vec::new();
    let mut found = Vec::new();
    for token in TOKEN.captures_iter(text) {
        if token.name("not").is_some() {
            open.push(true);
        } else if token.name("open").is_some() {
            open.push(false);
        } else if token.name("close").is_some() {
            open.pop();
        } else if !open.contains(&true) {
            found.push(format!("{}=\"{}\"", &token["key"], &token["value"]));
        }
    }
    found
}

/// Runs git and returns its stdout, failing if git exits non-zero.
pub(crate) fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = run(repo, args)?;
    if !output.status.success() {
        bail!(
            "git {} failed in {}{}",
            args.join(" "),
            repo.display(),
            detail(&output.stderr)
        );
    }
    Ok(output.stdout)
}

/// Runs git with `input` on its stdin, and returns its stdout, failing if
/// git exits non-zero.
fn git_input(repo: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let mut child = command(repo)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run git; is it installed and on PATH?")?;
    let mut stdin = child.stdin.take().context("git's stdin")?;
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output()?;
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("the writer to git panicked"))??;
    if !output.status.success() {
        bail!(
            "git {} failed in {}{}",
            args.join(" "),
            repo.display(),
            detail(&output.stderr)
        );
    }
    Ok(output.stdout)
}

/// Runs git, failing only if it can't be started.
fn run(repo: &Path, args: &[&str]) -> Result<Output> {
    command(repo)
        .args(args)
        .output()
        .context("failed to run git; is it installed and on PATH?")
}

/// git in `repo`, with messages in English, since some are matched.
fn command(repo: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(repo).env("LC_ALL", "C");
    command
}

/// Whether `git merge-base` found no common ancestor: exit 1 with no output.
/// A missing commit is an error, which some git versions also exit 1 for.
fn no_common_ancestor(out: &Output) -> bool {
    out.status.code() == Some(1) && out.stdout.is_empty() && out.stderr.is_empty()
}

/// git's stderr as a `: ...` suffix for an error message, or nothing.
fn detail(stderr: &[u8]) -> String {
    match String::from_utf8_lossy(stderr).trim() {
        "" => String::new(),
        text => format!(": {text}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_status_keeps_rename_sources_but_not_copy_sources() {
        let out = b"M\0a.rs\0R087\0old.rs\0new.rs\0C100\0src.rs\0copy.rs\0D\0gone.rs\0";
        let files = parse_name_status(out).unwrap();
        let paths: Vec<(&str, Option<&str>)> = files
            .iter()
            .map(|f| (f.path.as_str(), f.old_path.as_deref()))
            .collect();
        assert_eq!(
            paths,
            [
                ("a.rs", None),
                ("new.rs", Some("old.rs")),
                ("copy.rs", None),
                ("gone.rs", None),
            ]
        );
        assert!(parse_name_status(b"R100\0only-one.rs\0").is_err());
        // A path that isn't UTF-8 is read lossily, not refused.
        let files = parse_name_status(b"A\0bad\xff.rs\0").unwrap();
        assert_eq!(files[0].path, "bad\u{fffd}.rs");
    }

    #[test]
    fn cfg_predicates_skip_negated_ones() {
        let found = |text| cfg_predicates(text);
        assert_eq!(
            found(r#"#[cfg(all(target_arch = "aarch64", target_feature="neon"))]"#),
            [r#"target_arch="aarch64""#, r#"target_feature="neon""#]
        );
        assert_eq!(
            found(r#"#[cfg(all(feature = "cuda", not(feature = "metal")))]"#),
            [r#"feature="cuda""#]
        );
        assert!(found(r#"#[cfg(not(any(feature = "metal", feature = "cuda")))]"#).is_empty());
        // After the `not(...)` closes, predicates count again.
        assert_eq!(
            found(r#"if cfg!(not(feature = "mkl")) && cfg!(feature = "cuda") {"#),
            [r#"feature="cuda""#]
        );
        // `target_feature` is not read as `feature`.
        assert_eq!(
            found(r#"target_feature = "avx2""#),
            [r#"target_feature="avx2""#]
        );
    }

    #[test]
    fn from_files_derives_directories() {
        let tree = Tree::from_files(["a/b/c.rs", "a/b/d.rs", "a/e.rs", "top.md"]);
        let entries: Vec<_> = tree.entries().collect();
        assert_eq!(
            entries,
            ["a", "a/b", "a/b/c.rs", "a/b/d.rs", "a/e.rs", "top.md"]
        );
        assert_eq!(tree.file_count(), 4);
    }

    fn git_isolated(dir: &Path, args: &[&str]) {
        testing::git(dir, args);
    }

    /// A source repository: `main` with a library and a model, and
    /// `feature` on top with two commits, the second a rename. Returns
    /// (main, feature) commits.
    fn source(root: &Path) -> (String, String) {
        use testing::{commit, git, write};
        git(root, &["init", "-q", "-b", "main"]);
        write(root, "src/lib.rs", "fn old() {}\n");
        write(
            root,
            "models/a.rs",
            "pub struct A;\nimpl A {\n    fn new() -> Self { A }\n}\n",
        );
        let main = commit(root, "base");
        git(root, &["checkout", "-q", "-b", "feature"]);
        write(
            root,
            "src/lib.rs",
            "fn old() {}\n#[cfg(all(target_arch = \"aarch64\", not(target_os = \"macos\")))]\nfn neon_dot() {}\n",
        );
        commit(root, "neon");
        git(root, &["mv", "models/a.rs", "models/b.rs"]);
        let feature = commit(root, "move");
        (main, feature)
    }

    #[test]
    fn facts_hold_commits_patch_ids_renames_functions_and_cfgs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        let (main, feature) = source(&root);
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        // The source's refs are copied; the source itself is only read.
        assert_eq!(
            work.commit_of("refs/source/heads/feature")
                .unwrap()
                .as_deref(),
            Some(feature.as_str())
        );

        let facts = work.facts(7, &feature, &main).unwrap().unwrap();
        assert_eq!((facts.number, facts.base.as_str()), (7, main.as_str()));
        assert_eq!(facts.commits.len(), 2);
        assert!(
            facts
                .commits
                .iter()
                .all(|c| !c.merge && c.patch_id.is_some())
        );
        assert_eq!(
            (facts.commits[0].additions, facts.commits[0].deletions),
            (2, 0)
        );
        // `git mv` with no edit: the rename has no line changes.
        assert_eq!(
            (facts.commits[1].additions, facts.commits[1].deletions),
            (0, 0)
        );
        // Each commit's files, a renamed one at its new path.
        assert_eq!(
            facts.commits[0].files,
            BTreeMap::from([("src/lib.rs".to_string(), 2)])
        );
        assert_eq!(
            facts.commits[1].files,
            BTreeMap::from([("models/b.rs".to_string(), 0)])
        );
        let paths: Vec<(&str, Option<&str>)> = facts
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.old_path.as_deref()))
            .collect();
        assert_eq!(
            paths,
            [("models/b.rs", Some("models/a.rs")), ("src/lib.rs", None)]
        );
        // The added function is a changed item and a new one; the pure
        // rename changes none.
        let lib = &facts.files[1];
        assert_eq!(lib.items, BTreeSet::from(["neon_dot".to_string()]));
        assert_eq!(lib.added_items, lib.items);
        assert!(facts.files[0].items.is_empty() && facts.files[0].change.is_none());
        // The negated predicate is left out.
        assert_eq!(
            facts.files[1].cfgs.iter().collect::<Vec<_>>(),
            ["target_arch=\"aarch64\""]
        );
        assert!(facts.files[0].cfgs.is_empty());
    }

    #[test]
    fn a_cherry_picked_commit_keeps_its_patch_id() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        let (main, feature) = source(&root);
        // Pick the neon commit onto a main that has moved on.
        git(&root, &["checkout", "-q", "main"]);
        write(&root, "README.md", "moved on\n");
        let moved = commit(&root, "unrelated");
        git(&root, &["checkout", "-q", "-b", "picked"]);
        git(&root, &["cherry-pick", "feature~1"]);
        let picked = git(&root, &["rev-parse", "HEAD"]);

        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let original = work.facts(1, &feature, &main).unwrap().unwrap();
        let rebased = work.facts(2, &picked, &moved).unwrap().unwrap();
        assert_ne!(original.commits[0].sha, rebased.commits[0].sha);
        assert_eq!(original.commits[0].patch_id, rebased.commits[0].patch_id);
    }

    #[test]
    fn fetch_reports_missing_refs_and_fetches_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        let (_, feature) = source(&root);
        testing::git(&root, &["update-ref", "refs/pull/1/head", &feature]);
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let url = root.to_str().unwrap();
        let refs = |n: u64| (format!("refs/pull/{n}/head"), format!("refs/pull/{n}"));
        let fetched = work.fetch(url, &[refs(1), refs(2), refs(3)]);
        assert_eq!(
            fetched,
            Fetched {
                failed: vec!["refs/pull/2/head".into(), "refs/pull/3/head".into()],
                error: None,
            }
        );
        assert_eq!(work.heads().unwrap(), HashMap::from([(1, feature.clone())]));
        assert_eq!(
            work.present(&[&feature, "0000000000000000000000000000000000000000"])
                .unwrap(),
            HashSet::from([feature])
        );
    }

    #[test]
    fn fetch_stops_at_an_error_other_than_a_missing_ref() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        source(&root);
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        // Like no network: every ref fails, for one reason.
        let absent = dir.path().join("absent");
        let refs: Vec<(String, String)> = (1..=3)
            .map(|n| (format!("refs/pull/{n}/head"), format!("refs/pull/{n}")))
            .collect();
        let fetched = work.fetch(absent.to_str().unwrap(), &refs);
        assert_eq!(fetched.failed.len(), 3);
        let error = fetched.error.unwrap();
        assert!(
            error.contains("does not appear to be a git repository"),
            "{error}"
        );
    }

    /// What `git count-objects -v` says of `repo`: its own objects, loose
    /// and packed.
    fn own_objects(repo: &Path) -> u64 {
        let out = testing::git(repo, &["count-objects", "-v"]);
        let count = |name: &str| -> u64 {
            (out.lines())
                .find_map(|line| line.strip_prefix(name)?.trim().parse().ok())
                .unwrap()
        };
        count("count:") + count("in-pack:")
    }

    /// The files in `repo`'s pack directory.
    fn pack_files(repo: &Path) -> BTreeSet<String> {
        std::fs::read_dir(repo.join("objects/pack"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// A stand-in for GitHub, `hub.git`, with main, a branch `b` that is
    /// #1's head, a branch `gone`, and #2's head, from a fork, on top of
    /// `b`; and `make`, which clones it afresh to `source`, as each CI run
    /// does. Main's commit, #1's and #2's heads, and the working copy
    /// that pushes to the hub.
    fn hub(dir: &Path) -> (String, String, String, PathBuf) {
        use testing::{commit, git, write};
        let up = dir.join("up");
        std::fs::create_dir_all(&up).unwrap();
        git(&up, &["init", "-q", "-b", "main"]);
        write(&up, "a.rs", "fn a() {}\n");
        let main = commit(&up, "main");
        git(&up, &["checkout", "-q", "-b", "gone"]);
        write(&up, "gone.rs", "fn gone() {}\n");
        commit(&up, "gone");
        git(&up, &["checkout", "-q", "-b", "b", &main]);
        write(&up, "b.rs", "fn b() {}\n");
        let one = commit(&up, "b");
        write(&up, "s.rs", "fn s() {}\n");
        let two = commit(&up, "stacked");
        let hub = dir.join("hub.git");
        git(dir, &["init", "-q", "--bare", "hub.git"]);
        let to = hub.to_str().unwrap();
        git(
            &up,
            &[
                "push",
                "-q",
                to,
                "main",
                "gone",
                &format!("{one}:refs/heads/b"),
            ],
        );
        git(&up, &["push", "-q", to, &format!("{one}:refs/pull/1/head")]);
        git(&up, &["push", "-q", to, &format!("{two}:refs/pull/2/head")]);
        git(&up, &["reset", "-q", "--hard", &one]);
        (main, one, two, up)
    }

    /// Clones `dir`'s hub afresh to `dir/source`.
    fn make_source(dir: &Path) -> PathBuf {
        let source = dir.join("source");
        if source.exists() {
            std::fs::remove_dir_all(&source).unwrap();
        }
        testing::git(dir, &["clone", "-q", "--no-local", "hub.git", "source"]);
        source
    }

    /// Rewrites `b`, #1's head, in the hub, deletes `gone`, and drops what
    /// nothing there refers to.
    fn rewrite_hub(dir: &Path, up: &Path) -> String {
        use testing::git;
        git(up, &["commit", "-q", "--amend", "-m", "b again"]);
        let again = git(up, &["rev-parse", "HEAD"]);
        let to = dir.join("hub.git");
        let to = to.to_str().unwrap();
        git(
            up,
            &[
                "push",
                "-q",
                "-f",
                to,
                "b",
                &format!("{again}:refs/pull/1/head"),
            ],
        );
        git(up, &["push", "-q", to, ":gone"]);
        git(&dir.join("hub.git"), &["gc", "-q", "--prune=now"]);
        again
    }

    #[test]
    fn the_work_clone_borrows_the_clone_s_objects_but_keeps_what_its_heads_need() {
        let dir = tempfile::tempdir().unwrap();
        let (main, one, two, up) = hub(dir.path());
        let source = make_source(dir.path());
        // Relative to where the tool runs, as CI's `data/<slug>.git` is.
        let here = tempfile::tempdir_in("target").unwrap();
        let path = Path::new("target")
            .join(here.path().file_name().unwrap())
            .join("work.git");
        assert!(path.is_relative());
        let work = WorkClone::open(&path, &source).unwrap();
        // Its refs, but none of the objects: those are the clone's.
        assert_eq!(own_objects(&path), 0);
        let alternates = std::fs::read_to_string(path.join("objects/info/alternates")).unwrap();
        let objects = source.join(".git/objects").canonicalize().unwrap();
        assert_eq!(alternates, format!("{}\n", objects.display()));
        assert_eq!(
            work.commit_of("refs/source/remotes/origin/main").unwrap(),
            Some(main.clone())
        );
        assert_eq!(
            work.commit_of("refs/source/HEAD").unwrap(),
            Some(main.clone())
        );
        let url = dir.path().join("hub.git");
        let url = url.to_str().unwrap();
        let heads: Vec<(String, String)> = (1..=2)
            .map(|n| (format!("refs/pull/{n}/head"), format!("refs/pull/{n}")))
            .collect();
        assert_eq!(work.fetch(url, &heads), Fetched::default());
        // #2's own commit, tree and blob; #1's are the clone's, on `b`.
        assert_eq!(own_objects(&path), 3);

        // It keeps what both reach beyond main, #1's three objects too,
        // in one pack it marks kept, and nothing else.
        assert_eq!(work.forget(&HashSet::from([1, 2]), &main).unwrap(), 0);
        assert_eq!(own_objects(&path), 6);
        let packed = pack_files(&path);
        assert_eq!(packed.iter().filter(|f| f.ends_with(".keep")).count(), 1);
        assert_eq!(packed.iter().filter(|f| f.ends_with(".pack")).count(), 1);
        // As they were, they are left as they are.
        work.forget(&HashSet::from([1, 2]), &main).unwrap();
        assert_eq!(pack_files(&path), packed);

        // The next run's clone lacks `b` as it was, and `gone`: both
        // heads keep their history, and #1's new head is fetched.
        let again = rewrite_hub(dir.path(), &up);
        let source = make_source(dir.path());
        let work = WorkClone::open(&path, &source).unwrap();
        assert_eq!(
            work.heads().unwrap(),
            HashMap::from([(1, one.clone()), (2, two.clone())])
        );
        assert_eq!(
            work.commit_of("refs/source/remotes/origin/gone").unwrap(),
            None
        );
        assert!(work.facts(2, &two, &main).unwrap().is_some());
        assert!(work.facts(1, &one, &main).unwrap().is_some());
        assert_eq!(work.fetch(url, &heads[..1]), Fetched::default());
        assert_eq!(work.heads().unwrap()[&1], again);
        // Which the clone has, all but its commit too, so the fetch copied
        // nothing; it keeps that commit.
        assert_eq!(own_objects(&path), 6);
        assert_eq!(work.forget(&HashSet::from([1, 2]), &main).unwrap(), 0);
        assert_eq!(own_objects(&path), 7);

        // Closed, #1's head is dropped, and what only it reached with it.
        assert_eq!(work.forget(&HashSet::from([2]), &main).unwrap(), 1);
        assert_eq!(work.heads().unwrap(), HashMap::from([(2, two.clone())]));
        assert_eq!(own_objects(&path), 6);
        assert_eq!(work.forget(&HashSet::from([2]), &main).unwrap(), 0);

        // A work clone that copied the clone's objects, as before it
        // borrowed them, drops its copies, and an object nothing refers
        // to, when it next keeps what its heads reach.
        std::fs::remove_file(path.join("objects/info/alternates")).unwrap();
        let from = source.to_str().unwrap();
        testing::git(&path, &["fetch", "-q", from, "+refs/*:refs/copied/*"]);
        let copied = testing::git(
            &path,
            &["for-each-ref", "--format=delete %(refname)", "refs/copied/"],
        );
        git_with_input(
            &path,
            &["update-ref", "--stdin"],
            format!("{copied}\n").as_bytes(),
        );
        git_with_input(&path, &["hash-object", "-w", "--stdin"], b"stray\n");
        assert!(own_objects(&path) > 6);
        let work = WorkClone::open(&path, &source).unwrap();
        work.forget(&HashSet::from([2]), &main).unwrap();
        assert_eq!(own_objects(&path), 6);
        assert!(work.facts(2, &two, &main).unwrap().is_some());
    }

    #[test]
    fn refs_that_reach_what_no_clone_has_are_dropped_and_fetched_again() {
        let dir = tempfile::tempdir().unwrap();
        let (main, one, two, up) = hub(dir.path());
        let source = make_source(dir.path());
        let path = dir.path().join("work.git");
        let work = WorkClone::open(&path, &source).unwrap();
        let url = dir.path().join("hub.git");
        let url = url.to_str().unwrap();
        let heads: Vec<(String, String)> = (1..=2)
            .map(|n| (format!("refs/pull/{n}/head"), format!("refs/pull/{n}")))
            .collect();
        assert_eq!(work.fetch(url, &heads), Fetched::default());
        let branch = ("refs/heads/b".to_string(), "refs/branches/b".to_string());
        assert_eq!(work.fetch(url, &[branch]), Fetched::default());
        assert_eq!(
            work.commit_of("refs/branches/b").unwrap(),
            Some(one.clone())
        );
        // Not kept, as when a run stops before it keeps them: the next
        // run's clone lacks #1's head and the branch's tip, and the
        // commit #2's own builds on.
        let again = rewrite_hub(dir.path(), &up);
        let source = make_source(dir.path());
        let work = WorkClone::open(&path, &source).unwrap();
        assert!(work.heads().unwrap().is_empty());
        assert_eq!(work.commit_of("refs/branches/b").unwrap(), None);
        // Fetched again, #2 has its history back.
        assert_eq!(work.fetch(url, &heads), Fetched::default());
        assert_eq!(
            work.heads().unwrap(),
            HashMap::from([(1, again), (2, two.clone())])
        );
        assert!(work.facts(2, &two, &main).unwrap().is_some());
    }

    #[test]
    fn a_head_sharing_no_history_has_no_facts() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        let (main, _) = source(&root);
        git(&root, &["checkout", "-q", "--orphan", "unrelated"]);
        write(&root, "other.rs", "fn other() {}\n");
        let orphan = commit(&root, "unrelated");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        assert_eq!(work.facts(1, &orphan, &main).unwrap(), None);
        // Other git failures are still errors.
        let missing = "1111111111111111111111111111111111111111";
        assert!(work.facts(1, missing, &main).is_err());
    }

    #[test]
    fn quoted_paths_in_a_patch_still_find_their_file() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        let (main, _) = source(&root);
        git(&root, &["checkout", "-q", "-b", "quoted", "main"]);
        // git quotes a path holding `"` in patch headers.
        write(
            &root,
            "src/we\"ird.rs",
            "#[cfg(target_arch = \"x86_64\")]\nfn avx() {}\n",
        );
        let head = commit(&root, "quoted");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts = work.facts(1, &head, &main).unwrap().unwrap();
        assert_eq!(facts.files[0].path, "src/we\"ird.rs");
        assert!(facts.files[0].items.contains("avx"));
        assert_eq!(
            facts.files[0].cfgs.iter().collect::<Vec<_>>(),
            ["target_arch=\"x86_64\""]
        );
    }

    #[test]
    fn manifests_say_what_they_bump_and_what_main_has_now() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(
            &root,
            "Cargo.toml",
            "[workspace.dependencies]\nrand = \"0.8\"\nzip = \"1\"\n",
        );
        write(&root, "a/Cargo.toml", "[dependencies]\nminijinja = \"2\"\n");
        write(
            &root,
            "b/Cargo.toml",
            "[dependencies]\nrand = { workspace = true }\n",
        );
        commit(&root, "base");
        // The change bumps rand and minijinja, adds a crate, and moves b's
        // manifest; main bumps rand on its own meanwhile.
        git(&root, &["checkout", "-q", "-b", "pr"]);
        write(
            &root,
            "Cargo.toml",
            "[workspace.dependencies]\nrand = \"0.9\"\nzip = \"1\"\n",
        );
        write(&root, "a/Cargo.toml", "[dependencies]\nminijinja = \"3\"\n");
        write(&root, "c/Cargo.toml", "[dependencies]\nnew = \"1\"\n");
        git(&root, &["mv", "b", "d"]);
        write(&root, "a/src/lib.rs", "fn uses_minijinja_3() {}\n");
        let head = commit(&root, "bump");
        git(&root, &["checkout", "-q", "main"]);
        write(
            &root,
            "Cargo.toml",
            "[workspace.dependencies]\nrand = \"0.8.5\"\nzip = \"1\"\n",
        );
        let main = commit(&root, "main moves");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts = work.facts(1, &head, &main).unwrap().unwrap();
        let bumps: Vec<(&str, &Bump)> = facts
            .files
            .iter()
            .flat_map(|f| f.bumps.iter().map(move |b| (f.path.as_str(), b)))
            .collect();
        let bump = |name: &str, from: &str, to: &str, now: &str| Bump {
            name: name.into(),
            from: from.into(),
            to: to.into(),
            now: Some(now.into()),
        };
        assert_eq!(
            bumps,
            [
                ("Cargo.toml", &bump("rand", "0.8", "0.9", "0.8.5")),
                ("a/Cargo.toml", &bump("minijinja", "2", "3", "2")),
            ]
        );
    }

    #[test]
    fn items_are_read_from_both_sides_of_the_diff() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        let before = "pub struct Softmax;

impl CustomOp1 for Softmax {
    fn name(&self) -> &'static str {
        \"softmax\"
    }

    fn cpu_fwd(&self) -> u32 {
        1
    }
}

pub fn gone() {}
";
        write(&root, "src/ops.rs", before);
        let main = commit(&root, "base");
        git(&root, &["checkout", "-q", "-b", "pr"]);
        let after = before
            .replace("        1\n", "        2\n")
            .replace(
                "        2\n    }\n",
                "        2\n    }\n\n    fn bwd(&self) -> u32 {\n        3\n    }\n",
            )
            .replace("\npub fn gone() {}\n", "");
        write(&root, "src/ops.rs", &after);
        let head = commit(&root, "bwd");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let file = &work.facts(1, &head, &main).unwrap().unwrap().files[0];
        let set = |items: &[&str]| items.iter().map(|i| i.to_string()).collect::<BTreeSet<_>>();
        // The edited method, the added one, and the deleted function; not
        // the impl, whose only own lines here are blank.
        assert_eq!(
            file.items,
            set(&[
                "<Softmax as CustomOp1>::bwd",
                "<Softmax as CustomOp1>::cpu_fwd",
                "gone"
            ])
        );
        assert_eq!(file.added_items, set(&["<Softmax as CustomOp1>::bwd"]));
        assert!(!file.unparsed && file.change.is_some());
    }

    #[test]
    fn a_lean_files_declarations_are_read_from_both_sides_of_the_diff() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        let before = "import Mathlib.Order.Basic

namespace Nat

/-- Kept. -/
theorem kept : 1 = 1 := rfl

theorem edited : 2 = 2 := by
  rfl

theorem gone : 3 = 3 := rfl

end Nat
";
        write(&root, "Mathlib/Foo.lean", before);
        // Renamed, a file is read on both sides as its new path's language.
        let old = "def moved : Nat := 0\ndef stays : Nat := 1\n";
        write(&root, "Mathlib/Old.txt", old);
        let main = commit(&root, "base");
        git(&root, &["checkout", "-q", "-b", "pr"]);
        let after = before.replace("  rfl\n", "  simp\n").replace(
            "theorem gone : 3 = 3 := rfl\n",
            "lemma added : 4 = 4 := rfl\n",
        );
        write(&root, "Mathlib/Foo.lean", &after);
        std::fs::remove_file(root.join("Mathlib/Old.txt")).unwrap();
        write(&root, "Mathlib/New.lean", &old.replace(":= 0", ":= 2"));
        let head = commit(&root, "edit");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts = work.facts(1, &head, &main).unwrap().unwrap();
        let file = |path: &str| facts.files.iter().find(|f| f.path == path).unwrap();
        let set = |items: &[&str]| items.iter().map(|i| i.to_string()).collect::<BTreeSet<_>>();
        let foo = file("Mathlib/Foo.lean");
        assert_eq!(foo.items, set(&["Nat.added", "Nat.edited", "Nat.gone"]));
        assert_eq!(foo.added_items, set(&["Nat.added"]));
        assert!(!foo.unparsed && foo.cfgs.is_empty());
        let new = file("Mathlib/New.lean");
        assert_eq!(new.old_path.as_deref(), Some("Mathlib/Old.txt"));
        assert!(!new.unparsed);
        assert_eq!(new.items, set(&["moved"]));
        assert!(new.added_items.is_empty());
    }

    #[test]
    fn a_branch_is_the_revision_with_each_head_merged_in_turn() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        let lines = |edits: &[usize]| -> String {
            (1..=10)
                .map(|n| match edits.contains(&n) {
                    true => format!("{n} edited\n"),
                    false => format!("{n}\n"),
                })
                .collect()
        };
        write(&root, "a.txt", &lines(&[]));
        let main = commit(&root, "base");
        // #1 edits line 2, #2 is stacked on it and edits line 5, and #3
        // edits line 9, committed later than the rest.
        git(&root, &["checkout", "-q", "-b", "one", &main]);
        write(&root, "a.txt", &lines(&[2]));
        let one = commit(&root, "one");
        git(&root, &["checkout", "-q", "-b", "two"]);
        write(&root, "a.txt", &lines(&[2, 5]));
        let two = commit(&root, "two");
        git(&root, &["checkout", "-q", "-b", "three", &main]);
        write(&root, "a.txt", &lines(&[9]));
        git(&root, &["add", "-A"]);
        let later = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(["commit", "-q", "--no-verify", "-m", "three"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_COMMITTER_DATE", "@2000000000 +0000")
            .status()
            .unwrap();
        assert!(later.success());
        let three = git(&root, &["rev-parse", "HEAD"]);
        // #4 edits line 2 as #1 doesn't.
        git(&root, &["checkout", "-q", "-b", "four", &main]);
        write(&root, "a.txt", &lines(&[]).replacen("2\n", "2 other\n", 1));
        let four = commit(&root, "four");
        git(&root, &["checkout", "-q", "main"]);
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        // A config that would name another encoding in each commit.
        let config = ["config", "i18n.commitEncoding", "ISO-8859-1"];
        git(&dir.path().join("work.git"), &config);
        let merges: Vec<(String, String)> = [(&one, 1), (&two, 2), (&three, 3)]
            .iter()
            .map(|(head, n)| (head.to_string(), format!("Merge #{n}\n\nWhy.\n")))
            .collect();
        let made = |made: Result<Made>| match made.unwrap() {
            Made::Commits(commits) => commits,
            Made::Conflicts(place) => panic!("the merge at {place} conflicts"),
        };
        let commits = made(work.make_branch(&root, "next", &main, &merges));
        let tip = commits[2].clone();
        assert_eq!(git(&root, &["rev-parse", "next"]), tip);
        let object = git(&root, &["cat-file", "commit", "next"]);
        assert!(!object.contains("\nencoding "), "{object}");
        // Back from its last commit, each merges a head into the one
        // before, as the tool, dated as the later of the two.
        let log = git(
            &root,
            &["log", "--first-parent", "--format=%P %an %ct %s", "next"],
        );
        let log: Vec<Vec<&str>> = log.lines().map(|l| l.split(' ').collect()).collect();
        let at = |n: usize| git(&root, &["rev-parse", &format!("next~{n}")]);
        let date = |commit: &str| git(&root, &["show", "-s", "--format=%ct", commit]);
        assert_eq!(log.len(), 4);
        for (n, (head, message)) in [(&three, "#3"), (&two, "#2"), (&one, "#1")]
            .into_iter()
            .enumerate()
        {
            assert_eq!(log[n][..2], [at(n + 1).as_str(), head.as_str()]);
            assert_eq!(log[n][2], MADE_BY);
            assert_eq!(log[n][4..], ["Merge", message]);
        }
        assert_eq!(at(3), main);
        assert_eq!(commits, [at(2), at(1), at(0)]);
        assert_eq!(log[0][3], "2000000000");
        assert_eq!(log[1][3], date(&two).max(date(&at(2))));
        assert_eq!(git(&root, &["show", "-s", "--format=%b", "next"]), "Why.");
        assert_eq!(
            git(&root, &["show", "next:a.txt"]),
            lines(&[2, 5, 9]).trim()
        );
        // Made again, it is the same; from fewer, it is replaced.
        assert_eq!(
            made(work.make_branch(&root, "next", &main, &merges)),
            commits
        );
        let fewer = made(work.make_branch(&root, "next", &main, &merges[..1]));
        assert_eq!(fewer.len(), 1);
        let fewer = fewer[0].clone();
        assert_eq!(git(&root, &["rev-parse", "next"]), fewer);
        // With one whose merge conflicts, it is left as it was, and that
        // one's place is said.
        let conflicts = [
            merges[0].clone(),
            (four, "Merge #4".into()),
            merges[2].clone(),
        ];
        assert_eq!(
            work.make_branch(&root, "next", &main, &conflicts).unwrap(),
            Made::Conflicts(1)
        );
        assert_eq!(git(&root, &["rev-parse", "next"]), fewer);
        // From none, it is the revision.
        assert!(made(work.make_branch(&root, "bare", &main, &[])).is_empty());
        assert_eq!(git(&root, &["rev-parse", "bare"]), main);
        assert_eq!(git(&root, &["rev-parse", "next^2"]), one);
        // Not a branch someone made, even from the tool's.
        git(&root, &["branch", "mine", "next"]);
        for (name, at) in [("two", &two), ("mine", &fewer)] {
            let error = work.make_branch(&root, name, &main, &merges).unwrap_err();
            assert!(
                format!("{error:#}").contains("didn't set last"),
                "{error:#}"
            );
            assert_eq!(git(&root, &["rev-parse", name]), *at);
        }
        // Checked out, it is made again only as it is.
        git(&root, &["checkout", "-q", "next"]);
        let again = made(work.make_branch(&root, "next", &main, &merges[..1]));
        assert_eq!(again, std::slice::from_ref(&fewer));
        assert!(work.make_branch(&root, "next", &main, &merges).is_err());
        assert_eq!(git(&root, &["rev-parse", "next"]), fewer);
        // Nor one moved since the tool set it, by a commit that names it.
        write(&root, "b.txt", "b\n");
        commit(&root, "contribution-impact-ranking: mine");
        git(&root, &["checkout", "-q", "main"]);
        let error = work.make_branch(&root, "next", &main, &merges).unwrap_err();
        assert!(
            format!("{error:#}").contains("didn't set last"),
            "{error:#}"
        );
        // Nor a name git doesn't take, or takes for another.
        for name in ["a..b", "@{-1}", ""] {
            let error = work.make_branch(&root, name, &main, &merges).unwrap_err();
            assert!(
                format!("{error:#}").contains("not a branch name"),
                "{error:#}"
            );
        }
        // The work clone keeps nothing of them.
        let refs = git(
            &dir.path().join("work.git"),
            &["for-each-ref", "refs/together"],
        );
        assert_eq!(refs, "");
    }

    #[test]
    fn a_rust_file_that_does_not_parse_keeps_its_cfgs() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "src/lib.rs", "pub fn a() {}\n");
        let main = commit(&root, "base");
        write(
            &root,
            "src/lib.rs",
            "pub fn a() {}\n#[cfg(target_arch = \"aarch64\")]\nfn broken( {\n",
        );
        let head = commit(&root, "wip");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let file = &work.facts(1, &head, &main).unwrap().unwrap().files[0];
        assert!(file.unparsed && file.items.is_empty());
        assert_eq!(
            file.cfgs,
            BTreeSet::from(["target_arch=\"aarch64\"".to_string()])
        );
    }

    #[test]
    fn a_branch_reads_as_the_pull_request_it_would_open() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        let ten: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        write(&root, "a.txt", "a\nb\n");
        write(&root, "b.txt", &ten);
        write(&root, "gone.txt", "x\n");
        let base = commit(&root, "base");
        git(&root, &["checkout", "-q", "-b", "topic"]);
        write(&root, "a.txt", "a\nB\nc\n");
        write(&root, "c.txt", "1\n2\n3\n");
        commit(&root, "Add c\n\nFixes #12.\nSecond line.");
        git(&root, &["mv", "b.txt", "d.txt"]);
        write(&root, "d.txt", &ten.replace("line 5", "line five"));
        git(&root, &["rm", "-q", "gone.txt"]);
        let head = commit(&root, "Move b");
        // Main moves on: the branch is still read from the merge base.
        git(&root, &["checkout", "-q", "main"]);
        write(&root, "e.txt", "e\n");
        let main = commit(&root, "main moves");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();

        let branch = work.branch(&head, &main).unwrap().unwrap();
        assert_eq!(branch.base, base);
        let commits: Vec<(&str, &str)> = branch
            .commits
            .iter()
            .map(|c| (c.subject.as_str(), c.body.as_str()))
            .collect();
        assert_eq!(
            commits,
            [("Add c", "Fixes #12.\nSecond line."), ("Move b", "")]
        );
        assert_eq!(branch.commits[1].sha, head);
        assert!(work.is_ancestor(&branch.commits[0].sha, &head).unwrap());
        assert!(work.is_ancestor(&head, &head).unwrap());
        assert!(!work.is_ancestor(&head, &main).unwrap());
        let absent = "0000000000000000000000000000000000000000";
        assert!(!work.is_ancestor(absent, &head).unwrap());
        // The branch's two commits share work; each with main doesn't.
        assert!(
            work.share_work(&branch.commits[0].sha, &head, &main)
                .unwrap()
        );
        assert!(!work.share_work(&main, &head, &main).unwrap());
        assert!(!work.share_work(absent, &head, &main).unwrap());
        let files: Vec<(&str, FileStatus, u64, u64)> = branch
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.status, f.additions, f.deletions))
            .collect();
        assert_eq!(
            files,
            [
                ("a.txt", FileStatus::Modified, 2, 1),
                ("c.txt", FileStatus::Added, 3, 0),
                ("d.txt", FileStatus::Renamed, 1, 1),
                ("gone.txt", FileStatus::Deleted, 0, 1),
            ]
        );
        // Its name: a local branch, or the one HEAD is on.
        assert_eq!(branch_name(&root, "HEAD").unwrap().as_deref(), Some("main"));
        assert_eq!(
            branch_name(&root, "topic").unwrap().as_deref(),
            Some("topic")
        );
        assert_eq!(branch_name(&root, &head).unwrap(), None);
        assert_eq!(branch_name(&root, "topic~1").unwrap(), None);
        git(&root, &["checkout", "-q", "--detach", &head]);
        assert_eq!(branch_name(&root, "HEAD").unwrap(), None);
        // None for a head that shares no history.
        git(&root, &["checkout", "-q", "--orphan", "other"]);
        write(&root, "z.txt", "z\n");
        let other = commit(&root, "other");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        assert_eq!(work.branch(&other, &main).unwrap(), None);
    }

    #[test]
    fn a_merge_says_which_lines_of_each_file_it_edits_its_changes_replace() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        let numbered = |n: usize| (1..=n).map(|i| format!("line {i}\n")).collect::<String>();
        write(&root, "a.txt", &numbered(12));
        write(&root, "sp ace.txt", &numbered(3));
        write(&root, "end.txt", "a\nb");
        write(&root, "mode.sh", &numbered(3));
        write(&root, "bin.dat", "a\0b\n");
        std::os::unix::fs::symlink("a.txt", root.join("link")).unwrap();
        // Where git's diffs differ, a merge's: by histogram, not Myers; with
        // no indent heuristic; and with the whole file, not trimmed of the
        // lines both end in, as a diff with no context is.
        write(&root, "algorithm.txt", "}\nb\nc\n}\n");
        write(&root, "indent.txt", "fn f() {\nfn f() {\n    y\n}\n");
        let run = |n: usize| format!("start\n{}", "x\n".repeat(n));
        write(&root, "run.txt", &run(1000));
        let main = commit(&root, "base");
        // Line 2 replaced, a line after 5, 9 and 10 removed, one at the end.
        let mut a = numbered(12).replace("line 2\n", "line 2 x\n");
        a = a.replace("line 5\n", "line 5\nnew\n");
        a = a.replace("line 9\nline 10\n", "");
        a.push_str("end\n");
        write(&root, "a.txt", &a);
        write(&root, "sp ace.txt", "line 1\nline 2\nline 3\nline 4\n");
        // The last line gains the newline it lacked, and one follows.
        write(&root, "end.txt", "a\nb\nc\n");
        write(&root, "new.txt", "new\n");
        write(&root, "mode.sh", "line 1\nline 2 x\nline 3\n");
        let mode = root.join("mode.sh");
        let mut permissions = std::fs::metadata(&mode).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&mode, permissions).unwrap();
        write(&root, "bin.dat", "a\0c\n");
        write(&root, "algorithm.txt", "}\n}\nc\n");
        write(&root, "indent.txt", "fn f() {\n    y\n");
        write(&root, "run.txt", &run(1001));
        std::fs::remove_file(root.join("link")).unwrap();
        std::os::unix::fs::symlink("sp ace.txt", root.join("link")).unwrap();
        let head = commit(&root, "edits");

        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let merges = work.merges().unwrap();
        let merged = merges.onto(&main, &head).unwrap().unwrap();
        let onto = merges.changed(&main, &merged).unwrap();
        assert_eq!(
            onto.files,
            [
                "a.txt",
                "algorithm.txt",
                "bin.dat",
                "end.txt",
                "indent.txt",
                "link",
                "mode.sh",
                "new.txt",
                "run.txt",
                "sp ace.txt"
            ]
        );
        // Neither a new file, a mode or a link changed, nor a binary one.
        let expected: BTreeMap<String, Vec<(u32, u32)>> = [
            ("a.txt", vec![(1, 2), (5, 5), (8, 10), (12, 12)]),
            // Myers: (1, 3), (4, 4).
            ("algorithm.txt", vec![(1, 2), (3, 4)]),
            ("end.txt", vec![(1, 2)]),
            // With the heuristic: (0, 1), (3, 4).
            ("indent.txt", vec![(1, 2), (3, 4)]),
            // Trimmed: (490, 490).
            ("run.txt", vec![(1001, 1001)]),
            ("sp ace.txt", vec![(3, 3)]),
        ]
        .into_iter()
        .map(|(path, lines)| (path.to_string(), lines))
        .collect();
        assert_eq!(onto.lines, expected);
    }

    #[test]
    fn hunk_headers_give_the_old_side() {
        assert_eq!(old_side("@@ -3,2 +3,4 @@ fn f() {"), Some((3, 2)));
        assert_eq!(old_side("@@ -7 +7,2 @@"), Some((7, 1)));
        assert_eq!(old_side("@@ -0,0 +1 @@"), Some((0, 0)));
        assert_eq!(old_side("@@ +1 -1 @@"), None);
        // A file of none: an insertion at its start.
        assert_eq!(
            changed_lines(
                "diff --git a/e b/e\nindex 1..2 100644\n--- a/e\n+++ b/e\n@@ -0,0 +1 @@\n+x\n"
            ),
            [("e".to_string(), vec![(0, 0)])].into()
        );
        // A removed line that looks like a header, and one more change.
        assert_eq!(
            changed_lines(
                "diff --git a/f b/f\nindex 1..2 100755\n--- a/f\n+++ b/f\n\
                 @@ -1,3 +1,2 @@\n a\n--- a/f\n c\n@@ -9,2 +8,3 @@\n i\n+j\n k\n"
            ),
            [("f".to_string(), vec![(1, 2), (9, 9)])].into()
        );
    }

    #[test]
    fn merge_tree_finds_conflicts_with_the_revision_and_between_changes() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        let lines = |edit: &[(usize, &str)]| {
            (1..=12)
                .map(|n| {
                    let line = edit.iter().find(|(at, _)| *at == n).map_or("", |e| e.1);
                    format!("line {n}{line}\n")
                })
                .collect::<String>()
        };
        write(&root, "a.txt", &lines(&[]));
        write(&root, "b.txt", "b\n");
        let base = commit(&root, "base");
        let branch = |name: &str, path: &str, content: &str| {
            git(&root, &["checkout", "-q", "-b", name, &base]);
            write(&root, path, content);
            commit(&root, name)
        };
        let x = branch("x", "a.txt", &lines(&[(2, " x")]));
        let y = branch("y", "a.txt", &lines(&[(2, " y")]));
        let z = branch("z", "a.txt", &lines(&[(10, " z")]));
        let w = branch("w", "a.txt", &lines(&[(6, " w")]));
        // Renames b.txt.
        git(&root, &["checkout", "-q", "-b", "v", &base]);
        git(&root, &["mv", "b.txt", "c.txt"]);
        let v = commit(&root, "v");
        // Main moves on after the changes branched.
        git(&root, &["checkout", "-q", "main"]);
        write(&root, "a.txt", &lines(&[(6, " main")]));
        let main = commit(&root, "main moves");

        let path = dir.path().join("work.git");
        let work = WorkClone::open(&path, &root).unwrap();
        let loose = || git(&path, &["count-objects"]);
        let before = loose();
        let merges = work.merges().unwrap();
        let tree = |head: &str| merges.onto(&main, head).unwrap();
        // #w changes the line main changed since.
        assert_eq!(tree(&w), None);
        let (tx, ty, tz) = (tree(&x).unwrap(), tree(&y).unwrap(), tree(&z).unwrap());
        assert_eq!(
            merges.conflicts(&tx, &ty).unwrap(),
            Some(vec!["a.txt".to_string()])
        );
        assert_eq!(merges.conflicts(&tx, &tz).unwrap(), None);
        assert_eq!(merges.changed(&main, &tx).unwrap().files, ["a.txt"]);
        // A renamed file is at both its paths.
        let tv = tree(&v).unwrap();
        assert_eq!(
            merges.changed(&main, &tv).unwrap().files,
            ["b.txt", "c.txt"]
        );
        // The same merge makes the same tree.
        assert_eq!(tree(&x), Some(tx));
        assert!(merges.onto(&main, "no-such-commit").is_err());
        // The merges' objects are gone with them, and the work clone has
        // none of them.
        let objects = merges.objects.clone();
        assert!(objects.is_dir());
        // Outside the work clone, which is kept between runs.
        assert!(!objects.starts_with(path.canonicalize().unwrap()));
        drop(merges);
        assert!(!objects.exists());
        assert_eq!(loose(), before);
    }

    #[test]
    fn a_directory_named_like_a_rust_file_is_no_file() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "src/foo.rs/inner.txt", "x\n");
        let main = commit(&root, "base");
        std::fs::remove_dir_all(root.join("src/foo.rs")).unwrap();
        write(&root, "src/foo.rs", "pub fn a() {}\n");
        let head = commit(&root, "directory to file");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts = work.facts(1, &head, &main).unwrap().unwrap();
        let file = facts.files.iter().find(|f| f.path == "src/foo.rs").unwrap();
        assert!(!file.unparsed);
        assert_eq!(file.added_items, BTreeSet::from(["a".to_string()]));
    }

    #[test]
    fn a_renamed_file_is_read_at_its_old_path_on_the_base() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        let body = (1..=12)
            .map(|n| format!("    let x{n} = {n};\n"))
            .collect::<String>();
        let before =
            format!("pub fn kept() {{\n{body}}}\n\npub fn edited() -> u32 {{\n    1\n}}\n");
        write(&root, "src/old.rs", &before);
        let main = commit(&root, "base");
        git(&root, &["checkout", "-q", "-b", "pr"]);
        std::fs::remove_file(root.join("src/old.rs")).unwrap();
        write(&root, "src/new.rs", &before.replace("    1\n", "    2\n"));
        let head = commit(&root, "rename and edit");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let file = &work.facts(1, &head, &main).unwrap().unwrap().files[0];
        assert_eq!(file.old_path.as_deref(), Some("src/old.rs"));
        assert_eq!(file.items, BTreeSet::from(["edited".to_string()]));
        // It was there before, under the old name.
        assert!(file.added_items.is_empty(), "{:?}", file.added_items);
    }

    #[test]
    fn the_same_edit_written_twice_has_one_fingerprint() {
        let lines = |texts: &[(bool, &str)]| -> Vec<Changed> {
            texts
                .iter()
                .enumerate()
                .map(|(n, &(added, text))| Changed::new(added, n + 1, text))
                .collect()
        };
        let one = lines(&[
            (false, "#[cfg(target_feature = \"neon\")]"),
            (
                true,
                "#[cfg(any(target_feature = \"neon\", target_feature = \"avx2\"))]",
            ),
            (true, ""),
            (true, "fn vec_dot() {}"),
        ]);
        // The arguments of `any` swapped, and the lines in another order.
        let two = lines(&[
            (true, "fn vec_dot() {}"),
            (
                true,
                "#[cfg(any(target_feature = \"avx2\", target_feature = \"neon\"))]",
            ),
            (false, "#[cfg(target_feature = \"neon\")]"),
        ]);
        assert!(fingerprint(&one).is_some());
        assert_eq!(fingerprint(&one), fingerprint(&two));
        // Adding a line instead of removing it is another change.
        let mut three = two.clone();
        three[2].added = true;
        assert_ne!(fingerprint(&one), fingerprint(&three));
        // Too small to tell.
        assert_eq!(fingerprint(&one[..2]), None);
    }

    #[test]
    fn hunk_headers_give_each_side_its_first_line() {
        assert_eq!(
            hunk_starts("@@ -619,0 +620,39 @@ fn metal_fwd("),
            Some((619, 620))
        );
        assert_eq!(hunk_starts("@@ -4 +4 @@"), Some((4, 4)));
        assert_eq!(hunk_starts("@@ junk"), None);
    }

    #[test]
    fn header_paths_are_unquoted_and_unprefixed() {
        assert_eq!(
            header_path("b/src/lib.rs", "b/").as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            header_path("a/my file.rs\t", "a/").as_deref(),
            Some("my file.rs")
        );
        assert_eq!(header_path("/dev/null", "a/"), None);
        assert_eq!(
            header_path(r#""b/tab\there\"q\\.rs""#, "b/").as_deref(),
            Some("tab\there\"q\\.rs")
        );
        // Octal escapes are bytes: here UTF-8 for e with an acute accent.
        assert_eq!(
            header_path(r#""a/caf\303\251.rs""#, "a/").as_deref(),
            Some("caf\u{e9}.rs")
        );
    }

    /// Runs git in `dir` with `input` on stdin, as `testing::git` does.
    fn git_with_input(dir: &Path, args: &[&str], input: &[u8]) -> String {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[test]
    fn a_path_that_is_not_utf8_is_read_lossily() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "a.txt", "a\n");
        let base = commit(&root, "base");
        // macOS won't create such files, so build the tree directly.
        let text = git_with_input(&root, &["hash-object", "-w", "--stdin"], b"x\ny\n");
        let code = git_with_input(&root, &["hash-object", "-w", "--stdin"], b"fn a() {}\n");
        // Each entry ends in a NUL, which trimming keeps.
        let mut listing = git(&root, &["ls-tree", "-z", "main"]).into_bytes();
        for (blob, name) in [
            (&text, &b"caf\xff.txt"[..]),
            (&code, b"we\xffird.rs"),
            (&code, b"new\nline.rs"),
        ] {
            listing.extend_from_slice(format!("100644 blob {blob}\t").as_bytes());
            listing.extend_from_slice(name);
            listing.push(0);
        }
        let tree = git_with_input(&root, &["mktree", "-z"], &listing);
        let head = git(&root, &["commit-tree", &tree, "-p", &base, "-m", "add"]);
        git(&root, &["update-ref", "refs/heads/pr", &head]);

        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts = work.facts(1, &head, &base).unwrap().unwrap();
        assert_eq!(facts.commits[0].additions, 4);
        // Even a newline in a path stays in it.
        assert_eq!(
            facts.commits[0].files,
            BTreeMap::from([
                ("caf\u{fffd}.txt".to_string(), 2),
                ("new\nline.rs".to_string(), 1),
                ("we\u{fffd}ird.rs".to_string(), 1),
            ])
        );
        let file = |path: &str| facts.files.iter().find(|f| f.path == path).unwrap();
        assert!(
            !file("caf\u{fffd}.txt").unparsed,
            "only Rust files are parsed"
        );
        // Rust files that can't be read back by path are left unparsed.
        for path in ["we\u{fffd}ird.rs", "new\nline.rs"] {
            assert!(
                file(path).unparsed && file(path).items.is_empty(),
                "{path:?}"
            );
        }
        let tree = tree_at(&root, &head).unwrap();
        assert!(tree.entries().any(|path| path == "caf\u{fffd}.txt"));
    }

    #[test]
    fn a_manifest_moved_from_a_path_holding_a_newline_keeps_the_facts() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "a.txt", "a\n");
        let first = commit(&root, "first");
        // A crate in `new\nline/`, moved to `crate/`: built directly, as
        // macOS won't create such a directory.
        let manifest = git_with_input(
            &root,
            &["hash-object", "-w", "--stdin"],
            b"[package]\nname = \"x\"\n[dependencies]\nrand = \"0.8\"\n",
        );
        let sub = git_with_input(
            &root,
            &["mktree", "-z"],
            format!("100644 blob {manifest}\tCargo.toml\0").as_bytes(),
        );
        let tree = |name: &[u8]| {
            let mut listing = git(&root, &["ls-tree", "-z", &first]).into_bytes();
            listing.extend_from_slice(format!("040000 tree {sub}\t").as_bytes());
            listing.extend_from_slice(name);
            listing.push(0);
            git_with_input(&root, &["mktree", "-z"], &listing)
        };
        let base = git(
            &root,
            &[
                "commit-tree",
                &tree(b"new\nline"),
                "-p",
                &first,
                "-m",
                "base",
            ],
        );
        let head = git(
            &root,
            &["commit-tree", &tree(b"crate"), "-p", &base, "-m", "move"],
        );
        git(&root, &["update-ref", "refs/heads/main", &base]);
        git(&root, &["update-ref", "refs/heads/pr", &head]);

        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts = work.facts(1, &head, &base).unwrap().unwrap();
        let file = facts
            .files
            .iter()
            .find(|f| f.path == "crate/Cargo.toml")
            .unwrap();
        assert_eq!(file.old_path.as_deref(), Some("new\nline/Cargo.toml"));
        assert!(file.bumps.is_empty());
    }

    #[test]
    fn a_shallow_clone_is_refused() {
        use testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let full = dir.path().join("full");
        std::fs::create_dir_all(&full).unwrap();
        git(&full, &["init", "-q", "-b", "main"]);
        for n in 1..=3 {
            write(&full, "a.txt", &format!("{n}\n"));
            commit(&full, "change");
        }
        let url = format!("file://{}", full.display());
        git(
            dir.path(),
            &["clone", "-q", "--depth", "1", &url, "shallow"],
        );
        let err = WorkClone::open(&dir.path().join("work.git"), &dir.path().join("shallow"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("shallow clone"), "{err}");
        assert!(WorkClone::open(&dir.path().join("work.git"), &full).is_ok());
    }

    #[test]
    fn merge_base_failing_is_not_unrelated_history() {
        use std::os::unix::process::ExitStatusExt;
        let out = |code: i32, stdout: &[u8], stderr: &[u8]| Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        };
        assert!(no_common_ancestor(&out(1, b"", b"")));
        assert!(!no_common_ancestor(&out(
            1,
            b"",
            b"error: Could not read 3992"
        )));
        assert!(!no_common_ancestor(&out(0, b"3992\n", b"")));
        assert!(!no_common_ancestor(&out(255, b"", b"")));
    }

    #[test]
    fn reopening_the_work_clone_drops_deleted_source_refs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        source(&root);
        let path = dir.path().join("work.git");
        WorkClone::open(&path, &root).unwrap();
        testing::git(&root, &["checkout", "-q", "main"]);
        testing::git(&root, &["branch", "-q", "-D", "feature"]);
        let work = WorkClone::open(&path, &root).unwrap();
        assert_eq!(work.commit_of("refs/source/heads/feature").unwrap(), None);
        assert!(work.commit_of("refs/source/heads/main").unwrap().is_some());
    }

    #[test]
    fn reads_tree_at_a_revision_not_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git_isolated(root, &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(root.join("src/models")).unwrap();
        std::fs::write(root.join("src/models/llama.rs"), "").unwrap();
        std::fs::write(root.join("README.md"), "").unwrap();
        git_isolated(root, &["add", "."]);
        git_isolated(root, &["commit", "-q", "--no-verify", "-m", "first"]);
        // Untracked and uncommitted files must not show up.
        std::fs::write(root.join("untracked.rs"), "").unwrap();

        let commit = resolve_commit(root, "main").unwrap();
        assert_eq!(commit.len(), 40);
        let tree = tree_at(root, &commit).unwrap();
        let entries: Vec<_> = tree.entries().collect();
        assert_eq!(
            entries,
            ["README.md", "src", "src/models", "src/models/llama.rs"]
        );
    }

    #[test]
    fn unknown_revision_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        git_isolated(dir.path(), &["init", "-q"]);
        let err = resolve_commit(dir.path(), "no-such-branch").unwrap_err();
        assert!(err.to_string().contains("`no-such-branch` is not a commit"));
    }

    #[test]
    fn missing_repository_is_not_reported_as_a_missing_revision() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve_commit(&dir.path().join("absent"), "HEAD").unwrap_err();
        assert!(err.to_string().contains("is not a git repository"), "{err}");
    }

    #[test]
    fn revision_starting_with_a_dash_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        git_isolated(dir.path(), &["init", "-q"]);
        let err = resolve_commit(dir.path(), "--all").unwrap_err();
        assert!(err.to_string().contains("starts with `-`"), "{err}");
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::path::Path;
    use std::process::Command;

    /// Runs git in `dir` with the user's global and system config hidden, so
    /// hooks, signing and identity settings can't affect the test. Returns
    /// its trimmed stdout.
    pub fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    pub fn write(dir: &Path, path: &str, content: &str) {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// Commits everything in the worktree and returns the commit.
    pub fn commit(dir: &Path, message: &str) -> String {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "--no-verify", "-m", message]);
        git(dir, &["rev-parse", "HEAD"])
    }
}
