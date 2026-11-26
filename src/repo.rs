//! Read-only access to a local clone of a target repository.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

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
}

/// Resolves `rev` (a branch, tag or commit) to a full commit id.
pub fn resolve_commit(repo: &Path, rev: &str) -> Result<String> {
    let spec = format!("{rev}^{{commit}}");
    let out = git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
    )
    .with_context(|| format!("`{rev}` is not a commit in {}", repo.display()))?;
    let commit = String::from_utf8(out).context("git rev-parse printed non-UTF-8")?;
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

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .context("failed to run git; is it installed and on PATH?")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = match stderr.trim() {
            "" => String::new(),
            text => format!(": {text}"),
        };
        bail!(
            "git {} failed in {}{detail}",
            args.join(" "),
            repo.display()
        );
    }
    Ok(output.stdout)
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
}
