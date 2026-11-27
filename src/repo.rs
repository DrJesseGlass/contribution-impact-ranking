//! Read-only access to a local clone of a target repository.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context, Result, bail};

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
    let files = out
        .split(|&b| b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| {
            String::from_utf8(name.to_vec())
                .with_context(|| format!("non-UTF-8 path in {commit}: {name:?}"))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Tree::from_files(files))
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
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .context("failed to run git; is it installed and on PATH?")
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
    fn from_files_derives_directories() {
        let tree = Tree::from_files(["a/b/c.rs", "a/b/d.rs", "a/e.rs", "top.md"]);
        let entries: Vec<_> = tree.entries().collect();
        assert_eq!(
            entries,
            ["a", "a/b", "a/b/c.rs", "a/b/d.rs", "a/e.rs", "top.md"]
        );
        assert_eq!(tree.file_count(), 4);
    }

    /// Runs git in `dir` with the user's global and system config hidden, so
    /// hooks, signing and identity settings can't affect the test.
    fn git_isolated(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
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
