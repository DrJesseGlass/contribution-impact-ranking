//! A branch not yet a pull request, as the pull request it would open, so
//! the report can say where it would go and what open work it relates to.
//! It is reported as change #0, a number no pull request has.

use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use regex::Regex;

use crate::local;
use crate::model::{Change, Commit, Item, ItemKind, ItemRef, ItemState};
use crate::relations;
use crate::repo::{self, Branch, WorkClone};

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

/// A branch to check as the pull request it would open.
#[derive(Debug, Clone, Default)]
pub struct Proposing {
    /// A branch or commit of the local clone; HEAD by default.
    pub head: Option<String>,
    /// An open pull request to leave out, as if it weren't opened yet. Its
    /// head is the branch unless `head` says otherwise, and its title and
    /// body aren't used: what its author had before writing them.
    pub instead_of: Option<u64>,
    pub proposal: Proposal,
}

/// What a branch is compared with.
pub struct Base<'a> {
    /// `owner/name`.
    pub repo: &'a str,
    /// The revision, as given.
    pub rev: &'a str,
    /// Its commit, in the work clone.
    pub commit: &'a str,
    /// Where pull requests' heads are fetched from.
    pub url: &'a str,
}

/// Adds the branch `proposing` names, in the local clone at `clone`, to
/// `items` as the open pull request it would be, opened at `now`, and says
/// which change to ask about: [`NUMBER`] with the branch, or an open pull
/// request.
///
/// A branch whose head is an open pull request's is that pull request,
/// unless a title or body is given for it. A pull request's own branch at
/// another head (its name, and a commit in common the revision lacks: with
/// commits added, behind, or amended) is that pull request as it will be,
/// and so is one given a title or body: it is checked in the pull
/// request's place, with its title, body and age unless given, so that its
/// own pull request isn't other work. Any other branch is new. In a pull
/// request's place, it is that pull request but for its commits: its
/// author, labels, votes and draft state, and the issues it closes unless
/// given a body. In place of one `--instead-of` names, it is none of that:
/// the pull request before it was opened.
///
/// The heads of the pull requests it may be checked in place of are
/// fetched first, if the work clone lacks them.
pub fn propose(
    work: &WorkClone,
    clone: &Path,
    base: &Base,
    items: &mut Vec<Item>,
    proposing: &Proposing,
    now: Timestamp,
) -> Result<(u64, Option<relations::Branch>)> {
    let open = |item: &Item| item.kind == ItemKind::Change && item.state == ItemState::Open;
    let given = proposing.proposal.title.is_some() || proposing.proposal.body.is_some();
    // As given, its commit, the local branch it is, and the open pull
    // request it is checked in place of.
    let (name, head, branch_name, replaced) = match proposing.instead_of {
        Some(number) => {
            let Some(at) = items.iter().position(|i| open(i) && i.number == number) else {
                bail!("#{number} is not an open pull request in the snapshot");
            };
            let item = items.remove(at);
            fetch_heads(work, base.url, &[&item]);
            let head = match &proposing.head {
                Some(head) => repo::resolve_commit(clone, head)?,
                None => {
                    let recorded = recorded(&item).to_string();
                    match work.present(&[recorded.as_str()])?.contains(&recorded) {
                        true => recorded,
                        false => work
                            .commit_of(&format!("refs/pull/{number}"))?
                            .with_context(|| {
                                format!(
                                    "#{number}'s head isn't in {}, nor could it be fetched",
                                    work.path().display()
                                )
                            })?,
                    }
                }
            };
            // Titled as GitHub titles it, from its branch's name.
            let branch_name = item.change.as_ref().map(|c| c.head_ref.clone());
            (format!("#{number}'s head"), head, branch_name, Some(item))
        }
        None => {
            let spec = proposing.head.clone().unwrap_or_else(|| "HEAD".into());
            let head = repo::resolve_commit(clone, &spec)?;
            let branch_name = repo::branch_name(clone, &spec)?;
            let name = branch_name.clone().unwrap_or(spec);
            let at_head = items.iter().position(|i| open(i) && recorded(i) == head);
            let named = |i: &Item| {
                open(i) && i.change.as_ref().map(|c| &c.head_ref) == branch_name.as_ref()
            };
            let its_own = || {
                let candidates: Vec<&Item> = items.iter().filter(|i| named(i)).collect();
                fetch_heads(work, base.url, &candidates);
                items.iter().position(|i| {
                    named(i)
                        && work
                            .share_work(recorded(i), &head, base.commit)
                            .unwrap_or(false)
                })
            };
            match at_head {
                Some(at) if !given => {
                    eprintln!("{name} is the head of #{}", items[at].number);
                    return Ok((items[at].number, None));
                }
                Some(at) => {
                    let item = items.remove(at);
                    (name, head, branch_name, Some(item))
                }
                None => match its_own() {
                    Some(at) => {
                        let item = items.remove(at);
                        eprintln!(
                            "{name} is #{}'s branch at another head: checked in its place",
                            item.number
                        );
                        (name, head, branch_name, Some(item))
                    }
                    None => (name, head, branch_name, None),
                },
            }
        }
    };
    // The work clone has every commit on a ref of the local clone.
    if work.commit_of(&head)?.is_none() {
        bail!(
            "{name} ({head}) is on no branch or tag of {}",
            clone.display()
        );
    }
    let Some(branch) = work.branch(&head, base.commit)? else {
        bail!("{name} shares no history with {}", base.rev);
    };
    if branch.commits.is_empty() {
        bail!("{name} has no commits that {} lacks", base.rev);
    }
    // In a pull request's place, it was opened when that was, and has its
    // title and body unless they are what is checked.
    let mut proposal = proposing.proposal.clone();
    let mut at = now;
    if let Some(item) = &replaced {
        at = item.created_at;
        if proposing.instead_of.is_none() {
            proposal.title.get_or_insert_with(|| item.title.clone());
            proposal.body.get_or_insert_with(|| item.body.clone());
        }
    }
    let commits = branch.commits.len();
    let mut checked = self::item(
        base.repo,
        base.rev,
        &name,
        branch_name.as_deref(),
        &branch,
        &proposal,
        at,
    );
    if let (Some(pr), None) = (&replaced, proposing.instead_of) {
        let body_given = proposing.proposal.body.is_some();
        as_pull_request(&mut checked, pr, body_given, now);
    }
    items.push(checked);
    let branch = relations::Branch {
        name,
        head,
        commits,
        in_place_of: replaced.map(|item| item.number),
    };
    Ok((NUMBER, Some(branch)))
}

/// `checked`, a pull request's branch checked in its place, as that pull
/// request, updated at `now`: what the branch doesn't change is the pull
/// request's, and the issues GitHub links it to (some by hand, not by its
/// body) unless it is given a body.
fn as_pull_request(checked: &mut Item, pr: &Item, body_given: bool, now: Timestamp) {
    checked.url = pr.url.clone();
    checked.author = pr.author.clone();
    checked.labels = pr.labels.clone();
    checked.thumbs_up = pr.thumbs_up;
    checked.comment_count = pr.comment_count;
    checked.updated_at = now;
    if let (Some(change), Some(of_pr)) = (checked.change.as_mut(), pr.change.as_ref()) {
        change.draft = of_pr.draft;
        change.head_repo = of_pr.head_repo.clone();
        if !body_given {
            change.closes = of_pr.closes.clone();
        }
    }
}

/// Fetches the recorded heads of `prs` that the work clone lacks, as the
/// report would. One that can't be fetched is left out: a warning says why.
fn fetch_heads(work: &WorkClone, url: &str, prs: &[&Item]) {
    let heads: Vec<&str> = prs.iter().map(|item| recorded(item)).collect();
    let present = match work.present(&heads) {
        Ok(present) => present,
        Err(error) => return eprintln!("warning: {error:#}"),
    };
    let wanted: Vec<(String, String)> = prs
        .iter()
        .filter(|item| !present.contains(recorded(item)))
        .map(|item| {
            (
                format!("refs/pull/{}/head", item.number),
                local::head_ref(item.number),
            )
        })
        .collect();
    if wanted.is_empty() {
        return;
    }
    eprintln!(
        "fetching {} pull request heads into {}",
        wanted.len(),
        work.path().display()
    );
    let fetched = work.fetch(url, &wanted);
    if let Some(error) = fetched.error {
        eprintln!("warning: {error}");
    }
    for reference in fetched.failed {
        eprintln!("warning: {reference} isn't on {url}");
    }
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

/// The head a pull request's snapshot records.
fn recorded(item: &Item) -> &str {
    item.change.as_ref().map_or("", |c| c.head_sha.as_str())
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
    fn a_pull_requests_own_branch_is_checked_in_its_place() {
        use crate::repo::testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("clone");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "a.rs", "fn a() {}\n");
        let main = commit(&root, "base");
        // #42 is `topic` at its second commit; a third is local.
        git(&root, &["checkout", "-q", "-b", "topic"]);
        write(&root, "b.rs", "fn b() {}\n");
        let one = commit(&root, "one");
        write(&root, "c.rs", "fn c() {}\n");
        let two = commit(&root, "two");
        // `other` builds on #42's head: work stacked on it.
        git(&root, &["checkout", "-q", "-b", "other"]);
        write(&root, "d.rs", "fn d() {}\n");
        commit(&root, "four");
        git(&root, &["checkout", "-q", "topic"]);
        write(&root, "e.rs", "fn e() {}\n");
        commit(&root, "three");
        // A branch behind its pull request, one amended since it was
        // pushed, and one that shares only a name with its pull request.
        git(&root, &["checkout", "-q", "-b", "behind", &one]);
        git(&root, &["checkout", "-q", "-b", "amended", &one]);
        write(&root, "c.rs", "fn c2() {}\n");
        commit(&root, "two, amended");
        git(&root, &["checkout", "-q", "-b", "fresh", &main]);
        write(&root, "f.rs", "fn f() {}\n");
        commit(&root, "fresh");
        git(&root, &["checkout", "-q", "topic"]);
        // #46's head is a commit on `two` that only the source has.
        let source = dir.path().join("source");
        git(
            dir.path(),
            &["clone", "-q", root.to_str().unwrap(), "source"],
        );
        git(&source, &["checkout", "-q", "-b", "pushed", &two]);
        write(&source, "g.rs", "fn g() {}\n");
        let pushed = commit(&source, "pushed");
        git(&source, &["update-ref", "refs/pull/46/head", &pushed]);
        // And #47's, another.
        git(&source, &["checkout", "-q", "-b", "later", &two]);
        write(&source, "h.rs", "fn h() {}\n");
        let later = commit(&source, "later");
        git(&source, &["update-ref", "refs/pull/47/head", &later]);
        // Locally, `pushed` is behind it.
        git(&root, &["branch", "-q", "pushed", &one]);
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let opened = Timestamp::from_second(1_700_000_000).unwrap();
        let now = Timestamp::from_second(1_800_000_000).unwrap();
        // Each pull request is at `two`, on a branch of its own name.
        let pr_of = |number: u64, branch_name: &str| {
            let branch = work.branch(&two, &main).unwrap().unwrap();
            let none = Proposal::default();
            let name = Some(branch_name);
            let mut pr = item("o/n", "main", "", name, &branch, &none, opened);
            pr.number = number;
            pr.title = "Add b and c".into();
            pr.body = "Fixes #7".into();
            // GitHub's: #8 linked by hand.
            pr.author = Some("author".into());
            pr.labels = vec!["bug".into()];
            pr.thumbs_up = 5;
            pr.comment_count = 3;
            let change = pr.change.as_mut().unwrap();
            change.draft = true;
            change.closes = [7, 8]
                .map(|number| ItemRef {
                    repo: "o/n".into(),
                    number,
                })
                .to_vec();
            pr
        };
        let pr = pr_of(42, "topic");
        let base = Base {
            repo: "o/n",
            rev: "main",
            commit: &main,
            url: source.to_str().unwrap(),
        };
        let check = |proposing: Proposing| {
            let mut items = vec![pr.clone()];
            let (number, branch) =
                propose(&work, &root, &base, &mut items, &proposing, now).unwrap();
            (number, branch, items)
        };
        let ours = |items: &[Item]| items.iter().find(|i| i.number == NUMBER).cloned();

        // Its branch with a commit on top: #42 as it will be, in its place.
        let (number, branch, items) = check(Proposing::default());
        assert_eq!(number, NUMBER);
        let branch = branch.unwrap();
        assert_eq!(
            (branch.name.as_str(), branch.in_place_of),
            ("topic", Some(42))
        );
        assert_eq!(branch.commits, 3);
        assert!(items.iter().all(|i| i.number != 42));
        let checked = ours(&items).unwrap();
        assert_eq!(
            (checked.title.as_str(), checked.body.as_str()),
            ("Add b and c", "Fixes #7")
        );
        assert_eq!(checked.created_at, opened);
        // But for its commits, it is #42: its votes, labels, draft state,
        // and the issues it closes.
        assert_eq!(checked.updated_at, now);
        assert_eq!(checked.author.as_deref(), Some("author"));
        assert_eq!((checked.thumbs_up, checked.comment_count), (5, 3));
        assert_eq!(checked.labels, ["bug"]);
        let change = checked.change.unwrap();
        assert!(change.draft);
        let closes = |change: &Change| change.closes.iter().map(|c| c.number).collect::<Vec<u64>>();
        assert_eq!(closes(&change), [7, 8]);
        assert_eq!(change.commit_count, 3);

        // Its head is #42 itself, unless it is given a new title or body.
        let at = |head: &str, title: Option<&str>| Proposing {
            head: Some(head.to_string()),
            proposal: Proposal {
                title: title.map(String::from),
                body: None,
            },
            ..Proposing::default()
        };
        let (number, branch, items) = check(at(&two, None));
        assert_eq!((number, branch.is_none(), items.len()), (42, true, 1));
        let (number, branch, items) = check(at(&two, Some("Add b, c")));
        assert_eq!((number, branch.unwrap().in_place_of), (NUMBER, Some(42)));
        let checked = ours(&items).unwrap();
        assert_eq!(
            (checked.title.as_str(), checked.body.as_str()),
            ("Add b, c", "Fixes #7")
        );
        assert_eq!(closes(checked.change.as_ref().unwrap()), [7, 8]);
        // A new body closes what it says.
        let (_, _, items) = check(Proposing {
            head: Some(two.clone()),
            proposal: Proposal {
                title: None,
                body: Some("Fixes #12".into()),
            },
            ..Proposing::default()
        });
        let checked = ours(&items).unwrap();
        assert_eq!(closes(checked.change.as_ref().unwrap()), [12]);
        assert_eq!(checked.thumbs_up, 5);

        // Work on top of it under another name is new, and stacked on it.
        let (number, branch, items) = check(at("other", None));
        assert_eq!((number, branch.unwrap().in_place_of), (NUMBER, None));
        assert!(items.iter().any(|i| i.number == 42));
        assert_eq!(ours(&items).unwrap().created_at, now);

        // In place of #42 as if it weren't open: its head, with neither its
        // title nor its body, titled from its branch as GitHub would, and
        // opened when it was.
        let (number, branch, items) = check(Proposing {
            instead_of: Some(42),
            ..Proposing::default()
        });
        assert_eq!((number, branch.unwrap().in_place_of), (NUMBER, Some(42)));
        let checked = ours(&items).unwrap();
        assert_eq!(
            (checked.title.as_str(), checked.body.as_str()),
            ("Topic", "")
        );
        assert_eq!(checked.created_at, opened);
        // Nor what it had once opened: votes, labels, draft state, links.
        assert_eq!((checked.author.as_ref(), checked.thumbs_up), (None, 0));
        assert!(checked.labels.is_empty());
        let change = checked.change.unwrap();
        assert_eq!(change.head_sha, two);
        assert!(!change.draft && change.closes.is_empty());

        // In place of a pull request whose head is yet to be fetched.
        let mut unfetched = pr_of(47, "elsewhere");
        unfetched.change.as_mut().unwrap().head_sha = later.clone();
        let mut items = vec![unfetched];
        let instead_of = Proposing {
            instead_of: Some(47),
            ..Proposing::default()
        };
        propose(&work, &root, &base, &mut items, &instead_of, now).unwrap();
        assert_eq!(ours(&items).unwrap().change.unwrap().head_sha, later);

        // Behind its pull request, or amended since: its own still. By
        // name alone, not.
        // #46 is at a head the work clone lacks until it is fetched.
        let mut fetched = pr_of(46, "pushed");
        fetched.change.as_mut().unwrap().head_sha = pushed.clone();
        assert!(work.commit_of(&pushed).unwrap().is_none());
        let prs = [
            pr_of(43, "behind"),
            pr_of(44, "amended"),
            pr_of(45, "fresh"),
            fetched,
        ];
        let all = [43, 44, 45, 46];
        let cases = [
            ("behind", Some(43)),
            ("amended", Some(44)),
            ("fresh", None),
            ("pushed", Some(46)),
        ];
        for (head, own) in cases {
            let mut items = prs.to_vec();
            let (number, branch) =
                propose(&work, &root, &base, &mut items, &at(head, None), now).unwrap();
            let in_place_of = branch.unwrap().in_place_of;
            assert_eq!((head, number, in_place_of), (head, NUMBER, own));
            // Its own is replaced; any other is kept.
            let numbers: Vec<u64> = items.iter().map(|i| i.number).collect();
            let kept: Vec<u64> = all.into_iter().filter(|n| Some(*n) != own).collect();
            assert_eq!(numbers, [kept, vec![NUMBER]].concat(), "{head}");
        }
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
