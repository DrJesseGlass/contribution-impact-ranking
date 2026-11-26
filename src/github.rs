//! GitHub GraphQL ingest. Queries go out one at a time, as GitHub asks of
//! API clients, so a blocking HTTP client is enough.
//!
//! The raw response types here stay private: callers get [`Item`]s.

use std::cell::Cell;
use std::fmt::Write as _;
use std::process::Command;
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::model::{Change, ChangedFile, Commit, FileStatus, Item, ItemKind, ItemRef, ItemState};

const ENDPOINT: &str = "https://api.github.com/graphql";
/// Items per query. Each brings up to 100 files and 100 commits; bigger
/// batches risk GitHub's query timeout.
const BATCH: usize = 10;
const ATTEMPTS: u32 = 4;
const MAX_RESPONSE: u64 = 64 << 20;

const FILE_FIELDS: &str = "path additions deletions changeType";
const COMMIT_FIELDS: &str = "commit { oid messageHeadline authoredDate author { user { login } } }";

/// Sends GraphQL queries. [`Http`] talks to GitHub; tests substitute canned
/// responses.
pub trait Transport {
    /// Sends one query and returns its `data`. Fails if the response reports
    /// any error.
    fn query(&self, query: &str, variables: &Value) -> Result<Value>;
}

/// The token from `GITHUB_TOKEN`, or else from the GitHub CLI's login.
pub fn token() -> Result<String> {
    if let Ok(token) = std::env::var("GITHUB_TOKEN")
        && !token.trim().is_empty()
    {
        return Ok(token.trim().to_string());
    }
    if let Ok(output) = Command::new("gh").args(["auth", "token"]).output()
        && output.status.success()
    {
        let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !token.is_empty() {
            return Ok(token);
        }
    }
    bail!("no GitHub token: set GITHUB_TOKEN, or log in with `gh auth login`")
}

/// GitHub's GraphQL API over HTTPS, with retries for transient failures.
pub struct Http {
    agent: ureq::Agent,
    token: String,
}

impl Http {
    pub fn new(token: String) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .user_agent(concat!(
                "contribution-impact-ranking/",
                env!("CARGO_PKG_VERSION")
            ))
            .timeout_global(Some(Duration::from_secs(90)))
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
            token,
        }
    }
}

impl Transport for Http {
    fn query(&self, query: &str, variables: &Value) -> Result<Value> {
        let request = json!({ "query": query, "variables": variables });
        for attempt in 1..=ATTEMPTS {
            let backoff = Duration::from_secs(2u64.pow(attempt));
            let last = attempt == ATTEMPTS;
            let mut response = match self
                .agent
                .post(ENDPOINT)
                .header("Authorization", &format!("bearer {}", self.token))
                .send_json(&request)
            {
                Ok(response) => response,
                Err(err) if !last => {
                    eprintln!("github: {err}; retrying in {}s", backoff.as_secs());
                    sleep(backoff);
                    continue;
                }
                Err(err) => return Err(err).context("GitHub request failed"),
            };

            let status = response.status().as_u16();
            let header = |name: &str| {
                response
                    .headers()
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
            };
            let exhausted = header("x-ratelimit-remaining").as_deref() == Some("0");
            let reset = header("x-ratelimit-reset");
            let retry_after = header("retry-after").and_then(|s| s.parse::<u64>().ok());
            let body = response
                .body_mut()
                .with_config()
                .limit(MAX_RESPONSE)
                .read_to_vec()
                .context("reading GitHub response")?;

            match status {
                200 => {
                    let body: Value =
                        serde_json::from_slice(&body).context("GitHub response is not JSON")?;
                    return into_data(body);
                }
                502..=504 if !last => {
                    eprintln!("github: HTTP {status}; retrying in {}s", backoff.as_secs());
                    sleep(backoff);
                }
                401 => bail!("GitHub rejected the token (HTTP 401)"),
                403 | 429 if exhausted => {
                    let reset = reset
                        .and_then(|s| s.parse::<i64>().ok())
                        .and_then(|secs| Timestamp::from_second(secs).ok())
                        .map_or_else(|| "unknown".to_string(), |t| t.to_string());
                    bail!("GitHub rate limit exhausted; it resets at {reset}")
                }
                403 | 429 if !last && retry_after.is_some_and(|secs| secs <= 120) => {
                    let secs = retry_after.unwrap_or_default();
                    eprintln!("github: secondary rate limit; waiting {secs}s");
                    sleep(Duration::from_secs(secs));
                }
                _ => bail!("GitHub returned HTTP {status}: {}", excerpt(&body)),
            }
        }
        bail!("GitHub request failed after {ATTEMPTS} attempts")
    }
}

fn excerpt(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    match text.char_indices().nth(300) {
        Some((cut, _)) => format!("{}...", &text[..cut]),
        None => text.to_string(),
    }
}

/// The `data` of a GraphQL response, or an error listing its `errors`.
fn into_data(mut body: Value) -> Result<Value> {
    if let Some(errors) = body.get("errors").and_then(Value::as_array)
        && !errors.is_empty()
    {
        let messages: Vec<&str> = errors
            .iter()
            .map(|e| {
                e.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("(no message)")
            })
            .collect();
        bail!("GitHub GraphQL error: {}", messages.join("; "));
    }
    match body.get_mut("data").map(Value::take) {
        Some(data) if !data.is_null() => Ok(data),
        _ => bail!("GitHub response has no data"),
    }
}

/// GraphQL points spent so far, and what the last response said is left.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub cost: u64,
    pub remaining: Option<u64>,
}

/// Reads one repository's issues and pull requests.
pub struct GitHub<T> {
    transport: T,
    owner: String,
    name: String,
    usage: Cell<Usage>,
}

impl<T: Transport> GitHub<T> {
    pub fn new(transport: T, owner: &str, name: &str) -> Self {
        Self {
            transport,
            owner: owner.to_string(),
            name: name.to_string(),
            usage: Cell::default(),
        }
    }

    pub fn usage(&self) -> Usage {
        self.usage.get()
    }

    /// Fetches the given issues and pull requests, each complete with every
    /// file and commit. Returns them in the order given.
    pub fn items(&self, numbers: &[u64]) -> Result<Vec<Item>> {
        let mut items = Vec::with_capacity(numbers.len());
        for batch in numbers.chunks(BATCH) {
            let data = self.query(&batch_query(batch), json!({}))?;
            for number in batch {
                let raw = data
                    .pointer(&format!("/repository/n{number}"))
                    .filter(|v| !v.is_null())
                    .with_context(|| format!("#{number} not found"))?;
                let raw: RawItem = RawItem::deserialize(raw)
                    .with_context(|| format!("unexpected shape for #{number}"))?;
                items.push(self.complete(raw)?);
            }
        }
        Ok(items)
    }

    fn query(&self, query: &str, mut variables: Value) -> Result<Value> {
        variables["owner"] = json!(self.owner);
        variables["name"] = json!(self.name);
        let data = self.transport.query(query, &variables)?;
        if let Some(rate) = data.get("rateLimit") {
            let mut usage = self.usage.get();
            usage.cost += rate.get("cost").and_then(Value::as_u64).unwrap_or(0);
            usage.remaining = rate.get("remaining").and_then(Value::as_u64);
            self.usage.set(usage);
        }
        Ok(data)
    }

    fn repo(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// Converts a raw item, fetching files and commits past the first page.
    fn complete(&self, raw: RawItem) -> Result<Item> {
        let pr = match raw {
            RawItem::Issue(issue) => return Ok(RawIssue::into_item(*issue, self.repo())),
            RawItem::PullRequest(pr) => *pr,
        };
        let files = match pr.files {
            Some(page) => self.rest_of(pr.number, "files", FILE_FIELDS, page)?,
            None => Vec::new(),
        };
        let commit_count = pr.commits.total_count.unwrap_or_default();
        let commits = self.rest_of(pr.number, "commits", COMMIT_FIELDS, pr.commits)?;
        Ok(Item {
            repo: self.repo(),
            number: pr.number,
            kind: ItemKind::Change,
            url: pr.url,
            title: pr.title,
            body: pr.body,
            author: pr.author.map(|a| a.login),
            state: pr.state.into(),
            state_reason: None,
            created_at: pr.created_at,
            updated_at: pr.updated_at,
            closed_at: pr.closed_at,
            labels: flat(pr.labels.and_then(|l| l.nodes))
                .map(|l| l.name)
                .collect(),
            thumbs_up: pr.thumbs_up.total_count,
            comment_count: pr.comments.total_count,
            change: Some(Change {
                draft: pr.is_draft,
                merged_at: pr.merged_at,
                base_ref: pr.base_ref_name,
                base_sha: pr.base_ref_oid,
                head_ref: pr.head_ref_name,
                head_sha: pr.head_ref_oid,
                head_repo: pr.head_repository.map(|r| r.name_with_owner),
                additions: pr.additions,
                deletions: pr.deletions,
                file_count: pr.changed_files,
                commit_count,
                files: files.into_iter().map(RawFile::into_file).collect(),
                commits: commits
                    .into_iter()
                    .map(|c| c.commit.into_commit())
                    .collect(),
                closes: flat(pr.closing_issues_references.and_then(|r| r.nodes))
                    .map(|r| ItemRef {
                        repo: r.repository.name_with_owner,
                        number: r.number,
                    })
                    .collect(),
            }),
        })
    }

    /// Every node of a pull request's connection, starting from its first
    /// page and following `endCursor` until the last.
    fn rest_of<N: DeserializeOwned>(
        &self,
        number: u64,
        connection: &str,
        fields: &str,
        first: Page<N>,
    ) -> Result<Vec<N>> {
        let mut nodes: Vec<N> = flat(first.nodes).collect();
        let mut info = first.page_info;
        while info.has_next_page {
            let variables = json!({ "number": number, "after": info.end_cursor });
            let data = self.query(&follow_up_query(connection, fields), variables)?;
            let page = data
                .pointer(&format!("/repository/pullRequest/{connection}"))
                .with_context(|| format!("#{number}: no {connection} in follow-up page"))?;
            let page: Page<N> = Page::deserialize(page)
                .with_context(|| format!("#{number}: unexpected {connection} page"))?;
            nodes.extend(flat(page.nodes));
            info = page.page_info;
        }
        Ok(nodes)
    }
}

fn flat<N>(nodes: Option<Vec<Option<N>>>) -> impl Iterator<Item = N> {
    nodes.into_iter().flatten().flatten()
}

fn fragments() -> String {
    format!(
        "fragment Pr on PullRequest {{
  number title body url state isDraft createdAt updatedAt closedAt mergedAt
  author {{ login }}
  baseRefName baseRefOid headRefName headRefOid
  headRepository {{ nameWithOwner }}
  additions deletions changedFiles
  thumbsUp: reactions(content: THUMBS_UP) {{ totalCount }}
  comments {{ totalCount }}
  labels(first: 100) {{ nodes {{ name }} }}
  closingIssuesReferences(first: 100) {{ nodes {{ number repository {{ nameWithOwner }} }} }}
  files(first: 100) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ {FILE_FIELDS} }} }}
  commits(first: 100) {{ totalCount pageInfo {{ hasNextPage endCursor }} nodes {{ {COMMIT_FIELDS} }} }}
}}
fragment Issue on Issue {{
  number title body url state stateReason createdAt updatedAt closedAt
  author {{ login }}
  thumbsUp: reactions(content: THUMBS_UP) {{ totalCount }}
  comments {{ totalCount }}
  labels(first: 100) {{ nodes {{ name }} }}
}}
"
    )
}

fn batch_query(numbers: &[u64]) -> String {
    let mut query = String::from(
        "query($owner: String!, $name: String!) {\n  rateLimit { cost remaining }\n  \
         repository(owner: $owner, name: $name) {\n",
    );
    for number in numbers {
        let _ = writeln!(
            query,
            "    n{number}: issueOrPullRequest(number: {number}) {{ __typename ...Pr ...Issue }}"
        );
    }
    query.push_str("  }\n}\n");
    query.push_str(&fragments());
    query
}

fn follow_up_query(connection: &str, fields: &str) -> String {
    format!(
        "query($owner: String!, $name: String!, $number: Int!, $after: String) {{
  rateLimit {{ cost remaining }}
  repository(owner: $owner, name: $name) {{
    pullRequest(number: $number) {{
      {connection}(first: 100, after: $after) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ {fields} }} }}
    }}
  }}
}}
"
    )
}

// Raw GraphQL shapes. GraphQL lists may contain nulls, hence `Option` nodes.

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum RawItem {
    PullRequest(Box<RawPr>),
    Issue(Box<RawIssue>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPr {
    number: u64,
    title: String,
    body: String,
    url: String,
    state: RawState,
    is_draft: bool,
    created_at: Timestamp,
    updated_at: Timestamp,
    closed_at: Option<Timestamp>,
    merged_at: Option<Timestamp>,
    author: Option<Login>,
    base_ref_name: String,
    base_ref_oid: String,
    head_ref_name: String,
    head_ref_oid: String,
    head_repository: Option<NameWithOwner>,
    additions: u64,
    deletions: u64,
    changed_files: u64,
    thumbs_up: Count,
    comments: Count,
    labels: Option<Nodes<Label>>,
    closing_issues_references: Option<Nodes<RawRef>>,
    files: Option<Page<RawFile>>,
    commits: Page<RawCommitNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawIssue {
    number: u64,
    title: String,
    body: String,
    url: String,
    state: RawState,
    state_reason: Option<String>,
    created_at: Timestamp,
    updated_at: Timestamp,
    closed_at: Option<Timestamp>,
    author: Option<Login>,
    thumbs_up: Count,
    comments: Count,
    labels: Option<Nodes<Label>>,
}

impl RawIssue {
    fn into_item(self, repo: String) -> Item {
        Item {
            repo,
            number: self.number,
            kind: ItemKind::Issue,
            url: self.url,
            title: self.title,
            body: self.body,
            author: self.author.map(|a| a.login),
            state: self.state.into(),
            state_reason: self.state_reason.map(|r| r.to_lowercase()),
            created_at: self.created_at,
            updated_at: self.updated_at,
            closed_at: self.closed_at,
            labels: flat(self.labels.and_then(|l| l.nodes))
                .map(|l| l.name)
                .collect(),
            thumbs_up: self.thumbs_up.total_count,
            comment_count: self.comments.total_count,
            change: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum RawState {
    Open,
    Closed,
    Merged,
}

impl From<RawState> for ItemState {
    fn from(state: RawState) -> Self {
        match state {
            RawState::Open => ItemState::Open,
            RawState::Closed => ItemState::Closed,
            RawState::Merged => ItemState::Merged,
        }
    }
}

#[derive(Deserialize)]
struct Login {
    login: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NameWithOwner {
    name_with_owner: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Count {
    total_count: u64,
}

#[derive(Deserialize)]
struct Nodes<N> {
    nodes: Option<Vec<Option<N>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<N> {
    /// Only requested where it's needed (the first page of commits).
    #[serde(default)]
    total_count: Option<u64>,
    page_info: PageInfo,
    nodes: Option<Vec<Option<N>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

#[derive(Deserialize)]
struct RawRef {
    number: u64,
    repository: NameWithOwner,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFile {
    path: String,
    additions: u64,
    deletions: u64,
    change_type: RawChangeType,
}

impl RawFile {
    fn into_file(self) -> ChangedFile {
        ChangedFile {
            path: self.path,
            status: match self.change_type {
                RawChangeType::Added => FileStatus::Added,
                RawChangeType::Modified => FileStatus::Modified,
                RawChangeType::Deleted => FileStatus::Deleted,
                RawChangeType::Renamed => FileStatus::Renamed,
                RawChangeType::Copied => FileStatus::Copied,
                RawChangeType::Changed => FileStatus::Changed,
            },
            additions: self.additions,
            deletions: self.deletions,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum RawChangeType {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    Changed,
}

#[derive(Deserialize)]
struct RawCommitNode {
    commit: RawCommit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCommit {
    oid: String,
    message_headline: String,
    authored_date: Timestamp,
    author: Option<RawGitActor>,
}

impl RawCommit {
    fn into_commit(self) -> Commit {
        Commit {
            sha: self.oid,
            headline: self.message_headline,
            author: self.author.and_then(|a| a.user).map(|u| u.login),
            authored_at: self.authored_date,
        }
    }
}

#[derive(Deserialize)]
struct RawGitActor {
    user: Option<Login>,
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use super::*;

    /// Replays canned `data` values and records what was asked.
    #[derive(Default)]
    struct Canned {
        responses: RefCell<VecDeque<Value>>,
        asked: RefCell<Vec<(String, Value)>>,
    }

    impl Canned {
        fn new(responses: impl IntoIterator<Item = Value>) -> Self {
            Self {
                responses: RefCell::new(responses.into_iter().collect()),
                ..Self::default()
            }
        }
    }

    impl Transport for &Canned {
        fn query(&self, query: &str, variables: &Value) -> Result<Value> {
            self.asked
                .borrow_mut()
                .push((query.to_string(), variables.clone()));
            self.responses
                .borrow_mut()
                .pop_front()
                .context("no canned response left")
        }
    }

    fn file(path: &str, change_type: &str) -> Value {
        json!({ "path": path, "additions": 3, "deletions": 1, "changeType": change_type })
    }

    fn commit(sha: &str, login: Option<&str>) -> Value {
        let user = login.map(|login| json!({ "login": login }));
        json!({ "commit": {
            "oid": sha, "messageHeadline": format!("commit {sha}"),
            "authoredDate": "2026-06-27T10:00:00Z", "author": { "user": user }
        }})
    }

    fn page(has_next: bool, cursor: &str, nodes: Vec<Value>) -> Value {
        json!({ "pageInfo": { "hasNextPage": has_next, "endCursor": cursor }, "nodes": nodes })
    }

    /// A first page of commits, which also carries the total.
    fn commits(total: u64, has_next: bool, cursor: &str, nodes: Vec<Value>) -> Value {
        let mut page = page(has_next, cursor, nodes);
        page["totalCount"] = json!(total);
        page
    }

    fn pr(number: u64, changed_files: u64, files: Value, commits: Value) -> Value {
        json!({
            "__typename": "PullRequest",
            "number": number, "title": "Fused backward", "body": "Fixes #2168",
            "url": format!("https://github.com/o/n/pull/{number}"),
            "state": "OPEN", "isDraft": false,
            "createdAt": "2026-10-22T09:00:00Z", "updatedAt": "2026-11-20T09:00:00Z",
            "closedAt": null, "mergedAt": null,
            "author": { "login": "someone" },
            "baseRefName": "main", "baseRefOid": "b".repeat(40),
            "headRefName": "fused-bwd", "headRefOid": "h".repeat(40),
            "headRepository": { "nameWithOwner": "someone/n" },
            "additions": 266, "deletions": 6, "changedFiles": changed_files,
            "thumbsUp": { "totalCount": 2 }, "comments": { "totalCount": 5 },
            "labels": { "nodes": [{ "name": "autograd" }, null] },
            "closingIssuesReferences": { "nodes": [
                { "number": 2168, "repository": { "nameWithOwner": "o/n" } }
            ]},
            "files": files,
            "commits": commits,
        })
    }

    fn issue(number: u64) -> Value {
        json!({
            "__typename": "Issue",
            "number": number, "title": "AMD support", "body": "",
            "url": format!("https://github.com/o/n/issues/{number}"),
            "state": "CLOSED", "stateReason": "NOT_PLANNED",
            "createdAt": "2023-08-08T00:00:00Z", "updatedAt": "2026-11-01T00:00:00Z",
            "closedAt": "2026-11-01T00:00:00Z",
            "author": null,
            "thumbsUp": { "totalCount": 60 }, "comments": { "totalCount": 12 },
            "labels": { "nodes": [] },
        })
    }

    #[test]
    fn converts_pull_requests_and_issues() {
        let canned = Canned::new([json!({
            "rateLimit": { "cost": 1, "remaining": 4999 },
            "repository": {
                "n4059": pr(
                    4059,
                    1,
                    page(false, "f1", vec![file("candle-nn/src/ops.rs", "MODIFIED")]),
                    commits(2, false, "c1", vec![commit("aaa", Some("someone")), commit("bbb", None)]),
                ),
                "n346": issue(346),
            }
        })]);
        let github = GitHub::new(&canned, "o", "n");
        let items = github.items(&[4059, 346]).unwrap();

        let pr = &items[0];
        assert_eq!(
            (pr.kind, pr.state, pr.number),
            (ItemKind::Change, ItemState::Open, 4059)
        );
        assert_eq!(pr.repo, "o/n");
        assert_eq!(pr.labels, ["autograd"]);
        let change = pr.change.as_ref().unwrap();
        assert_eq!(change.files[0].path, "candle-nn/src/ops.rs");
        assert_eq!(change.files[0].status, FileStatus::Modified);
        assert_eq!(change.commits[0].author.as_deref(), Some("someone"));
        assert_eq!(change.commits[1].author, None);
        assert_eq!(
            change.closes,
            [ItemRef {
                repo: "o/n".into(),
                number: 2168
            }]
        );
        assert_eq!(change.head_repo.as_deref(), Some("someone/n"));
        assert_eq!((change.file_count, change.commit_count), (1, 2));
        assert!(!change.is_truncated());

        let issue = &items[1];
        assert_eq!(
            (issue.kind, issue.state),
            (ItemKind::Issue, ItemState::Closed)
        );
        assert_eq!(issue.state_reason.as_deref(), Some("not_planned"));
        assert_eq!((issue.author.as_deref(), issue.thumbs_up), (None, 60));
        assert!(issue.change.is_none());

        assert_eq!(
            github.usage(),
            Usage {
                cost: 1,
                remaining: Some(4999)
            }
        );
        let asked = canned.asked.borrow();
        assert_eq!(asked[0].1, json!({ "owner": "o", "name": "n" }));
        assert!(
            asked[0]
                .0
                .contains("n4059: issueOrPullRequest(number: 4059)")
        );
    }

    #[test]
    fn follows_file_and_commit_pages() {
        let canned = Canned::new([
            json!({ "repository": { "n3668": pr(
                3668,
                3,
                page(true, "f1", vec![file("a.rs", "ADDED")]),
                commits(2, true, "c1", vec![commit("c-one", None)]),
            )}}),
            json!({ "repository": { "pullRequest": { "files":
                page(false, "f2", vec![file("b.rs", "RENAMED"), file("c.rs", "DELETED")])
            }}}),
            json!({ "repository": { "pullRequest": { "commits":
                page(false, "c2", vec![commit("c-two", None)])
            }}}),
        ]);
        let github = GitHub::new(&canned, "o", "n");
        let items = github.items(&[3668]).unwrap();

        let change = items[0].change.as_ref().unwrap();
        let paths: Vec<_> = change.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a.rs", "b.rs", "c.rs"]);
        assert_eq!(change.files[1].status, FileStatus::Renamed);
        let shas: Vec<_> = change.commits.iter().map(|c| c.sha.as_str()).collect();
        assert_eq!(shas, ["c-one", "c-two"]);
        assert!(!change.is_truncated());

        let asked = canned.asked.borrow();
        assert_eq!(asked.len(), 3);
        assert!(asked[1].0.contains("files(first: 100, after: $after)"));
        assert_eq!(asked[1].1["after"], "f1");
        assert_eq!(asked[1].1["number"], 3668);
        assert_eq!(asked[2].1["after"], "c1");
    }

    #[test]
    fn a_capped_commit_list_is_marked_truncated() {
        // GitHub stops listing a PR's commits at 250, with no next page.
        let canned = Canned::new([json!({ "repository": { "n4110": pr(
            4110,
            1,
            page(false, "f1", vec![file("a.rs", "ADDED")]),
            commits(287, false, "c1", vec![commit("only", None)]),
        )}})]);
        let items = GitHub::new(&canned, "o", "n").items(&[4110]).unwrap();
        let change = items[0].change.as_ref().unwrap();
        assert_eq!((change.commits.len(), change.commit_count), (1, 287));
        assert!(change.is_truncated());
    }

    #[test]
    fn missing_item_is_an_error() {
        let canned = Canned::new([json!({ "repository": { "n1": null } })]);
        let err = GitHub::new(&canned, "o", "n").items(&[1]).unwrap_err();
        assert_eq!(err.to_string(), "#1 not found");
    }

    #[test]
    fn graphql_errors_fail_the_query() {
        let err = into_data(json!({
            "data": null,
            "errors": [{ "message": "Could not resolve" }, { "message": "Timeout" }]
        }))
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "GitHub GraphQL error: Could not resolve; Timeout"
        );
        assert_eq!(
            into_data(json!({ "data": { "a": 1 } })).unwrap(),
            json!({ "a": 1 })
        );
    }
}
