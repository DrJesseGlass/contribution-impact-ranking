//! Read-only access to a local clone of a target repository.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};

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
/// on open, so any of its revisions can be compared with, and heads under
/// `refs/pull/<number>`.
#[derive(Debug, Clone)]
pub struct WorkClone {
    path: PathBuf,
}

/// Settings that change what diffs and logs print, pinned so that facts and
/// patch ids don't depend on the user's git config.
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
];

/// How many refspecs go in one `git fetch`.
const FETCH_BATCH: usize = 100;

impl WorkClone {
    /// Opens the work clone at `path`, creating it if needed, and copies
    /// in `source`'s refs.
    pub fn open(path: &Path, source: &Path) -> Result<Self> {
        // Relative to the work clone, where git will run.
        let source = source
            .canonicalize()
            .with_context(|| format!("{} is not readable", source.display()))?;
        if !path.join("HEAD").exists() {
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
        git(
            path,
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--prune",
                "--no-write-fetch-head",
                source,
                "+refs/*:refs/source/*",
                "+HEAD:refs/source/HEAD",
            ],
        )
        .with_context(|| format!("copying refs from {source}"))?;
        Ok(Self {
            path: path.to_path_buf(),
        })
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
        let base = String::from_utf8(out.stdout)?.trim().to_string();
        let range = format!("{base}..{head}");
        let mut commits = self.commits(&range)?;
        let ids = self.patch_ids(&range)?;
        for commit in &mut commits {
            commit.patch_id = ids.get(&commit.sha).cloned();
        }
        let mut files = self.changed_files(&base, head)?;
        self.read_patch(&base, head, &mut files)?;
        Ok(Some(Facts {
            number,
            head: head.to_string(),
            base,
            commits,
            files,
        }))
    }

    fn git(&self, args: &[&str]) -> Result<Vec<u8>> {
        let mut all: Vec<&str> = PINNED.to_vec();
        all.extend_from_slice(args);
        git(&self.path, &all)
    }

    /// Commits in `range`, oldest first, with line counts. Merges have no
    /// counts of their own.
    fn commits(&self, range: &str) -> Result<Vec<CommitFacts>> {
        let out = self.git(&[
            "log",
            "--reverse",
            "--no-color",
            "-M",
            "--format=%x01%H %P",
            "--numstat",
            range,
        ])?;
        let mut commits: Vec<CommitFacts> = Vec::new();
        // Paths may be any bytes, and only the counts are read.
        for line in String::from_utf8_lossy(&out).lines() {
            if let Some(header) = line.strip_prefix('\u{1}') {
                let mut words = header.split(' ');
                let sha = words.next().unwrap_or_default().to_string();
                commits.push(CommitFacts {
                    sha,
                    merge: words.count() > 1,
                    patch_id: None,
                    additions: 0,
                    deletions: 0,
                });
            } else if let Some(commit) = commits.last_mut() {
                // `added<TAB>deleted<TAB>path`; binary files count `-`.
                let mut fields = line.split('\t');
                let (Some(added), Some(deleted)) = (fields.next(), fields.next()) else {
                    continue;
                };
                commit.additions += added.parse::<u64>().unwrap_or(0);
                commit.deletions += deleted.parse::<u64>().unwrap_or(0);
            }
        }
        Ok(commits)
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

    /// Reads the diff into `files`: for each Rust file, the functions its
    /// hunks fall in or change, and the cfg predicates its changed lines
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
        let mut current: Option<usize> = None;
        let mut in_header = false;
        let mut old_path: Option<String> = None;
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
            let rust = current.filter(|&i| files[i].path.ends_with(".rs"));
            if let Some(context) = line.strip_prefix("@@") {
                // `@@ -a,b +c,d @@ <enclosing line>`
                if let (Some(i), Some((_, context))) = (rust, context.split_once("@@")) {
                    files[i].functions.extend(function_names(context));
                }
            } else if let (Some(i), Some(text)) = (
                rust,
                line.strip_prefix('+').or_else(|| line.strip_prefix('-')),
            ) {
                files[i].cfgs.extend(cfg_predicates(text));
                files[i].functions.extend(function_names(text));
            }
        }
        Ok(())
    }
}

/// The format of [`Facts`] and how they are read. Bump it when either
/// changes, so cached facts are read again.
pub const FACTS_VERSION: i64 = 5;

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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFacts {
    pub path: String,
    /// Where a renamed file came from.
    pub old_path: Option<String>,
    /// Rust only: functions whose definition the diff adds, removes or
    /// changes, or whose body a hunk falls in, by name.
    pub functions: BTreeSet<String>,
    /// Rust only: cfg predicates on added or removed lines, outside
    /// `not(...)` and without spaces, e.g. `target_arch="aarch64"`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub cfgs: BTreeSet<String>,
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

/// Parses `git diff --name-status -z`: a status, then one path, or two (from
/// and to) for a rename or copy.
fn parse_name_status(out: &[u8]) -> Result<Vec<FileFacts>> {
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
        // A copy leaves its source as it was, so only a rename records it.
        let first = path()?;
        let (old_path, path) = match status.first() {
            Some(b'R') => (Some(first), path()?),
            Some(b'C') => (None, path()?),
            _ => (None, first),
        };
        files.push(FileFacts {
            path,
            old_path,
            functions: BTreeSet::new(),
            cfgs: BTreeSet::new(),
        });
    }
    Ok(files)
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

fn function_names(text: &str) -> impl Iterator<Item = String> + '_ {
    static FN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)").expect("valid regex"));
    FN.captures_iter(text).map(|c| c[1].to_string())
}

/// Runs git and returns its stdout, failing if git exits non-zero.
fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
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
        let paths: Vec<(&str, Option<&str>)> = facts
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.old_path.as_deref()))
            .collect();
        assert_eq!(
            paths,
            [("models/b.rs", Some("models/a.rs")), ("src/lib.rs", None)]
        );
        // The added function, and the one its hunk header names.
        let lib = &facts.files[1].functions;
        assert!(lib.contains("neon_dot"), "{lib:?}");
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
        assert!(facts.files[0].functions.contains("avx"));
        assert_eq!(
            facts.files[0].cfgs.iter().collect::<Vec<_>>(),
            ["target_arch=\"x86_64\""]
        );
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
        // macOS won't create such a file, so build the tree directly.
        let blob = git_with_input(&root, &["hash-object", "-w", "--stdin"], b"x\ny\n");
        let mut listing = git(&root, &["ls-tree", "main"]).into_bytes();
        listing.extend_from_slice(format!("\n100644 blob {blob}\t").as_bytes());
        listing.extend_from_slice(b"caf\xff.txt\n");
        let tree = git_with_input(&root, &["mktree"], &listing);
        let head = git(&root, &["commit-tree", &tree, "-p", &base, "-m", "add"]);
        git(&root, &["update-ref", "refs/heads/pr", &head]);

        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts = work.facts(1, &head, &base).unwrap().unwrap();
        assert_eq!(facts.commits[0].additions, 2);
        assert_eq!(facts.files[0].path, "caf\u{fffd}.txt");
        let tree = tree_at(&root, &head).unwrap();
        assert!(tree.entries().any(|path| path == "caf\u{fffd}.txt"));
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
