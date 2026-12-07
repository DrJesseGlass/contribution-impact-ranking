//! A branch not yet a pull request, as the pull request it would open, so
//! the report can say where it would go and what open work it relates to.
//! It is reported as change #0, a number no pull request has.

use std::sync::LazyLock;

use jiff::Timestamp;
use regex::Regex;

use crate::model::{Change, Commit, Item, ItemKind, ItemRef, ItemState};
use crate::repo::Branch;

/// The number a branch is reported as.
pub const NUMBER: u64 = 0;

/// What the pull request would say. By default, as GitHub fills them in,
/// its title is its one commit's subject, or else its branch's name, and its
/// body the rest of its commits' messages, where "Fixes #12" says which
/// issue it fixes.
#[derive(Debug, Clone, Default)]
pub struct Proposal {
    pub title: Option<String>,
    pub body: Option<String>,
}

/// `branch`, with at least one commit, as an open pull request of `repo`
/// against `rev`, opened at `at`. `name` is its head as given, and
/// `branch_name` the local branch that is, if one is.
pub fn item(
    repo: &str,
    rev: &str,
    name: &str,
    branch_name: Option<&str>,
    branch: &Branch,
    proposal: &Proposal,
    at: Timestamp,
) -> Item {
    let title =
        proposal
            .title
            .clone()
            .unwrap_or_else(|| match (branch.commits.as_slice(), branch_name) {
                ([only], _) => only.subject.clone(),
                (_, Some(name)) => humanized(name),
                (all, None) => all.first().map_or(String::new(), |c| c.subject.clone()),
            });
    let bodies: Vec<&str> = branch
        .commits
        .iter()
        .map(|c| c.body.as_str())
        .filter(|body| !body.is_empty())
        .collect();
    let head = branch.commits.last().map_or("", |c| c.sha.as_str());
    let body = proposal.body.clone().unwrap_or_else(|| bodies.join("\n\n"));
    let closes = closes(&body, repo);
    Item {
        repo: repo.to_string(),
        number: NUMBER,
        kind: ItemKind::Change,
        url: String::new(),
        title,
        body,
        author: None,
        state: ItemState::Open,
        state_reason: None,
        created_at: at,
        updated_at: at,
        closed_at: None,
        labels: Vec::new(),
        thumbs_up: 0,
        comment_count: 0,
        change: Some(Change {
            draft: false,
            merged_at: None,
            base_ref: rev.to_string(),
            base_sha: branch.base.clone(),
            head_ref: branch_name.unwrap_or(name).to_string(),
            head_sha: head.to_string(),
            head_repo: None,
            additions: branch.files.iter().map(|f| f.additions).sum(),
            deletions: branch.files.iter().map(|f| f.deletions).sum(),
            file_count: branch.files.len() as u64,
            commit_count: branch.commits.len() as u64,
            files: branch.files.clone(),
            commits: branch
                .commits
                .iter()
                .map(|c| Commit {
                    sha: c.sha.clone(),
                    headline: c.subject.clone(),
                    author: None,
                    authored_at: c.authored_at,
                })
                .collect(),
            closes,
        }),
    }
}

/// A branch's name as GitHub titles a pull request from it:
/// `cpu-flash_kv` is "Cpu flash kv".
fn humanized(name: &str) -> String {
    let spaced = name.replace(['-', '_'], " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// A closing keyword right before an issue: `Fixes #12`, `closes
/// owner/name#12`, `Resolves https://github.com/owner/name/issues/12`.
static CLOSES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?):?\s+(?:https://github\.com/([\w.-]+/[\w.-]+)/issues/|([\w.-]+/[\w.-]+)?#)(\d+)\b",
    )
    .unwrap()
});

/// The issues `body` says the pull request closes, as GitHub links them
/// from a pull request's body: a closing keyword right before each, so
/// "Fixes #12" links #12 and "Fixes the crash in #12" doesn't.
fn closes(body: &str, repo: &str) -> Vec<ItemRef> {
    let mut found: Vec<ItemRef> = Vec::new();
    for caps in CLOSES.captures_iter(body) {
        let repo = caps
            .get(1)
            .or_else(|| caps.get(2))
            .map_or(repo, |m| m.as_str());
        let Ok(number) = caps[3].parse() else {
            continue;
        };
        let issue = ItemRef {
            repo: repo.to_string(),
            number,
        };
        if !found.contains(&issue) {
            found.push(issue);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixes::{Finder, How};
    use crate::model::{ChangedFile, FileStatus};
    use crate::repo::BranchCommit;

    fn branch() -> Branch {
        let commit = |sha: &str, subject: &str, body: &str| BranchCommit {
            sha: sha.into(),
            subject: subject.into(),
            body: body.into(),
            authored_at: Timestamp::UNIX_EPOCH,
        };
        Branch {
            base: "b".into(),
            commits: vec![
                commit("1", "Add the Vulkan backend", "Fixes #1810."),
                commit("2", "Tidy", ""),
                commit("3", "Test it", "Also closes #3272"),
            ],
            files: vec![
                ChangedFile {
                    path: "candle-core/src/vulkan.rs".into(),
                    status: FileStatus::Added,
                    additions: 120,
                    deletions: 0,
                },
                ChangedFile {
                    path: "candle-core/src/lib.rs".into(),
                    status: FileStatus::Modified,
                    additions: 2,
                    deletions: 1,
                },
            ],
        }
    }

    #[test]
    fn a_branch_is_an_open_pull_request_numbered_zero() {
        let at = Timestamp::from_second(1_800_000_000).unwrap();
        let item = item(
            "huggingface/candle",
            "upstream/main",
            "abc123",
            None,
            &branch(),
            &Proposal::default(),
            at,
        );
        assert_eq!(item.number, NUMBER);
        assert_eq!(item.state, ItemState::Open);
        assert_eq!(item.title, "Add the Vulkan backend");
        assert_eq!(item.body, "Fixes #1810.\n\nAlso closes #3272");
        assert_eq!(item.created_at, at);
        let change = item.change.as_ref().unwrap();
        assert_eq!(change.head_sha, "3");
        assert_eq!(change.base_sha, "b");
        assert_eq!(change.head_ref, "abc123");
        assert_eq!((change.additions, change.deletions), (122, 1));
        assert_eq!((change.file_count, change.commit_count), (2, 3));
        assert!(!change.is_truncated());
        // What its messages say it fixes, as a pull request's body would.
        let fixes: Vec<(u64, How)> = Finder::new("huggingface/candle")
            .fixes(&item, |_| true)
            .iter()
            .map(|f| (f.issue.number, f.how))
            .collect();
        assert_eq!(fixes, [(1810, How::Closes), (3272, How::Closes)]);
        let closes: Vec<u64> = change.closes.iter().map(|i| i.number).collect();
        assert_eq!(closes, [1810, 3272]);

        // A title and body given are the pull request's.
        let proposal = Proposal {
            title: Some("Vulkan backend".into()),
            body: Some("Part of #1810".into()),
        };
        let item = super::item(
            "r",
            "main",
            "HEAD",
            Some("vulkan"),
            &branch(),
            &proposal,
            at,
        );
        assert_eq!(item.title, "Vulkan backend");
        assert_eq!(item.body, "Part of #1810");
        let change = item.change.unwrap();
        assert!(change.closes.is_empty());
        assert_eq!(change.head_ref, "vulkan");

        // As GitHub titles it: several commits by the branch's name, one by
        // its subject.
        let none = Proposal::default();
        let named = |branch: &Branch, name| {
            super::item("r", "main", "HEAD", Some(name), branch, &none, at).title
        };
        assert_eq!(
            named(&branch(), "cpu-optimized/flash_kv"),
            "Cpu optimized/flash kv"
        );
        let mut one = branch();
        one.commits.truncate(1);
        assert_eq!(named(&one, "vulkan"), "Add the Vulkan backend");
    }

    #[test]
    fn a_body_closes_issues_as_github_links_them() {
        let closes = |body: &str| -> Vec<String> {
            closes(body, "huggingface/candle")
                .iter()
                .map(|i| format!("{}#{}", i.repo, i.number))
                .collect()
        };
        assert_eq!(
            closes(
                "Fixes #12 and closes: #13.\nResolved huggingface/candle#14, \
                 fixes https://github.com/other/repo/issues/15; fixes #12 again"
            ),
            [
                "huggingface/candle#12",
                "huggingface/candle#13",
                "huggingface/candle#14",
                "other/repo#15"
            ]
        );
        // Not right before it, or not a closing keyword.
        assert!(closes("Fixes the crash in #12. Related to #13. Prefix#14").is_empty());
    }
}
