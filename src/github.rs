//! GitHub GraphQL ingest. Queries go out one at a time, as GitHub asks of
//! API clients, so a blocking HTTP client is enough.
//!
//! The raw response types here stay private: callers get [`Item`]s.

use std::cell::Cell;
use std::fmt::Write as _;
use std::process::Command;
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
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
/// GitHub's advice when a secondary rate limit gives no `retry-after`.
const RATE_LIMIT_WAIT: u64 = 60;
/// Longer waits than this fail instead of stalling the command.
const MAX_WAIT: u64 = 300;

const FILE_FIELDS: &str = "path additions deletions changeType";
const COMMIT_FIELDS: &str = "commit { oid messageHeadline authoredDate author { user { login } } }";
const LABEL_FIELDS: &str = "name";
const CLOSING_FIELDS: &str = "number repository { nameWithOwner }";

/// The GraphQL fields that hold one pull request or issue by number.
const PR: &str = "pullRequest";
const ISSUE: &str = "issue";

/// Sends GraphQL queries. [`Http`] talks to GitHub; tests substitute canned
/// responses.
pub trait Transport {
    /// Sends one query and returns its `data`. Fails if the response reports
    /// an error, except `NOT_FOUND`, which leaves its field null.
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

    /// One request and response. Transport failures are worth retrying.
    fn attempt(&self, request: &Value, backoff: Duration) -> Attempt {
        let mut response = match self
            .agent
            .post(ENDPOINT)
            .header("Authorization", &format!("bearer {}", self.token))
            .send_json(request)
        {
            Ok(response) => response,
            Err(err) => return Attempt::Retry(backoff, err.to_string()),
        };
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        let mut reply = Reply {
            status: response.status().as_u16(),
            remaining: header("x-ratelimit-remaining"),
            reset: header("x-ratelimit-reset"),
            retry_after: header("retry-after").and_then(|s| s.parse().ok()),
            body: Vec::new(),
        };
        match response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE)
            .read_to_vec()
        {
            Ok(body) => reply.body = body,
            Err(err) => return Attempt::Retry(backoff, format!("reading response: {err}")),
        }
        classify(&reply, backoff)
    }
}

impl Transport for Http {
    fn query(&self, query: &str, variables: &Value) -> Result<Value> {
        let request = json!({ "query": query, "variables": variables });
        let mut attempt = 1;
        loop {
            let backoff = Duration::from_secs(2u64.pow(attempt));
            match self.attempt(&request, backoff) {
                Attempt::Done(result) => return result,
                Attempt::Retry(wait, why) if attempt < ATTEMPTS => {
                    eprintln!(
                        "github: {why}; retrying in {}s (attempt {attempt} of {ATTEMPTS})",
                        wait.as_secs()
                    );
                    sleep(wait);
                    attempt += 1;
                }
                Attempt::Retry(_, why) => {
                    bail!("GitHub request failed after {ATTEMPTS} attempts: {why}")
                }
            }
        }
    }
}

/// What came back from one HTTP request.
struct Reply {
    status: u16,
    remaining: Option<String>,
    reset: Option<String>,
    retry_after: Option<u64>,
    body: Vec<u8>,
}

enum Attempt {
    Done(Result<Value>),
    /// Wait this long, then try again.
    Retry(Duration, String),
}

/// Decides what a reply means, following GitHub's guidance on rate limits:
/// an exhausted quota waits for its reset; a secondary limit waits for
/// `retry-after`, or a minute without one.
fn classify(reply: &Reply, backoff: Duration) -> Attempt {
    let status = reply.status;
    let rate_limited = status == 429
        || String::from_utf8_lossy(&reply.body)
            .to_lowercase()
            .contains("rate limit");
    match status {
        200 => Attempt::Done(
            serde_json::from_slice(&reply.body)
                .context("GitHub response is not JSON")
                .and_then(into_data),
        ),
        500..=504 => Attempt::Retry(backoff, format!("HTTP {status}")),
        401 => Attempt::Done(Err(anyhow!("GitHub rejected the token (HTTP 401)"))),
        403 | 429 if reply.remaining.as_deref() == Some("0") => {
            let reset = reply
                .reset
                .as_deref()
                .and_then(|s| s.parse::<i64>().ok())
                .and_then(|secs| Timestamp::from_second(secs).ok())
                .map_or_else(|| "unknown".to_string(), |t| t.to_string());
            Attempt::Done(Err(anyhow!(
                "GitHub rate limit exhausted; it resets at {reset}"
            )))
        }
        403 | 429 if rate_limited => match reply.retry_after.unwrap_or(RATE_LIMIT_WAIT) {
            secs if secs <= MAX_WAIT => Attempt::Retry(
                Duration::from_secs(secs),
                format!("secondary rate limit (HTTP {status})"),
            ),
            secs => Attempt::Done(Err(anyhow!(
                "GitHub secondary rate limit; it asks to wait {secs}s"
            ))),
        },
        _ => Attempt::Done(Err(anyhow!(
            "GitHub returned HTTP {status}: {}",
            excerpt(&reply.body)
        ))),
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
/// `NOT_FOUND` errors are let through: the missing field is null in `data`,
/// and the caller says which item it was.
fn into_data(mut body: Value) -> Result<Value> {
    let fatal: Vec<String> = body
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|e| e.get("type").and_then(Value::as_str) != Some("NOT_FOUND"))
        .map(|e| {
            e.get("message")
                .and_then(Value::as_str)
                .unwrap_or("(no message)")
                .to_string()
        })
        .collect();
    if !fatal.is_empty() {
        bail!("GitHub GraphQL error: {}", fatal.join("; "));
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
    /// label, closing reference, file and commit GitHub lists. Returns them
    /// in the order given.
    /// A number that doesn't exist is an error.
    pub fn items(&self, numbers: &[u64]) -> Result<Vec<Item>> {
        Ok(self.fetch(numbers, false)?.into_iter().flatten().collect())
    }

    /// Like [`GitHub::items`], but numbers the repository no longer has
    /// (deleted, transferred, or converted to a discussion) are returned in
    /// `missing` instead of failing.
    pub fn refresh(&self, numbers: &[u64]) -> Result<Refreshed> {
        let mut refreshed = Refreshed::default();
        for (&number, item) in numbers.iter().zip(self.fetch(numbers, true)?) {
            match item {
                Some(item) => refreshed.items.push(item),
                None => refreshed.missing.push(number),
            }
        }
        Ok(refreshed)
    }

    /// One entry per number, `None` where it doesn't exist (only when
    /// `missing_ok`).
    fn fetch(&self, numbers: &[u64], missing_ok: bool) -> Result<Vec<Option<Item>>> {
        let mut items = Vec::with_capacity(numbers.len());
        for batch in numbers.chunks(BATCH) {
            let fetched = self.batch(batch, missing_ok).with_context(|| {
                format!(
                    "fetching the batch starting at #{} ({} of {} items fetched before it)",
                    batch[0],
                    items.len(),
                    numbers.len()
                )
            })?;
            items.extend(fetched);
        }
        Ok(items)
    }

    fn batch(&self, numbers: &[u64], missing_ok: bool) -> Result<Vec<Option<Item>>> {
        let data = self.query(&batch_query(numbers), json!({}))?;
        numbers
            .iter()
            .map(|number| {
                // `into_data` lets only NOT_FOUND through, so a null here
                // means the number doesn't exist.
                let raw = data
                    .pointer(&format!("/repository/n{number}"))
                    .filter(|v| !v.is_null());
                let raw = match raw {
                    Some(raw) => raw,
                    None if missing_ok => return Ok(None),
                    None => bail!("#{number} not found"),
                };
                let raw = RawItem::deserialize(raw)
                    .with_context(|| format!("unexpected shape for #{number}"))?;
                self.complete(raw).map(Some)
            })
            .collect()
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

    /// Converts a raw item, fetching every connection past its first page.
    fn complete(&self, raw: RawItem) -> Result<Item> {
        let pr = match raw {
            RawItem::Issue(issue) => {
                let mut issue = *issue;
                let labels = self.rest_of(
                    issue.number,
                    ISSUE,
                    "labels",
                    LABEL_FIELDS,
                    issue.labels.take(),
                )?;
                return Ok(issue.into_item(self.repo(), labels));
            }
            RawItem::PullRequest(pr) => *pr,
        };
        let number = pr.number;
        let labels = self.rest_of(number, PR, "labels", LABEL_FIELDS, pr.labels)?;
        let closes = self.rest_of(
            number,
            PR,
            "closingIssuesReferences",
            CLOSING_FIELDS,
            pr.closing_issues_references,
        )?;
        let files = self.rest_of(number, PR, "files", FILE_FIELDS, pr.files)?;
        let commit_count = pr.commits.total_count.unwrap_or_default();
        let commits = self.rest_of(number, PR, "commits", COMMIT_FIELDS, Some(pr.commits))?;
        Ok(Item {
            repo: self.repo(),
            number,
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
            labels: labels.into_iter().map(|l| l.name).collect(),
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
                closes: closes
                    .into_iter()
                    .map(|r| ItemRef {
                        repo: r.repository.name_with_owner,
                        number: r.number,
                    })
                    .collect(),
            }),
        })
    }

    /// Every node of an item's connection: its first page, then each later
    /// page by `endCursor`. `object` is [`PR`] or [`ISSUE`].
    fn rest_of<N: DeserializeOwned>(
        &self,
        number: u64,
        object: &str,
        connection: &str,
        fields: &str,
        first: Option<Page<N>>,
    ) -> Result<Vec<N>> {
        let Some(first) = first else {
            return Ok(Vec::new());
        };
        let what = format!("#{number} {connection}");
        let mut nodes: Vec<N> = flat(first.nodes).collect();
        let mut after = next_cursor(first.page_info, None, &what)?;
        while let Some(cursor) = after {
            let variables = json!({ "number": number, "after": cursor });
            let data = self.query(&follow_up_query(object, connection, fields), variables)?;
            let page = data
                .pointer(&format!("/repository/{object}/{connection}"))
                .with_context(|| format!("{what}: no follow-up page"))?;
            let page: Page<N> =
                Page::deserialize(page).with_context(|| format!("{what}: unexpected page"))?;
            nodes.extend(flat(page.nodes));
            after = next_cursor(page.page_info, Some(&cursor), &what)?;
        }
        Ok(nodes)
    }

    /// Lists one kind of item, most recently updated first, each complete
    /// with every file and commit. With [`Scope::UpdatedSince`], stops at the
    /// first item updated before then, without fetching anything for it.
    /// Items that are not open are completed only if `tracked` says so; the
    /// rest are counted in [`Listing::skipped`], which costs nothing past the
    /// listing page.
    ///
    /// GitHub's listing cursors hold the last item's sort key (`updatedAt`
    /// and database id), not a position: an item that closes mid-run can't
    /// shift a later one out of the listing, and one updated mid-run moves
    /// above the cursor, so it is never listed twice. It is listed by the
    /// next run instead, since its new `updatedAt` is past [`Listing::newest`].
    pub fn list(
        &self,
        kind: ItemKind,
        scope: Scope,
        tracked: impl Fn(u64) -> bool,
    ) -> Result<Listing> {
        let (connection, states) = match kind {
            ItemKind::Change => ("pullRequests", "[PullRequestState!]"),
            ItemKind::Issue => ("issues", "[IssueState!]"),
        };
        let query = list_query(kind, connection, states);
        let states = match scope {
            Scope::Open => json!(["OPEN"]),
            Scope::UpdatedSince(_) => Value::Null,
        };
        let what = format!("{} {connection}", self.repo());
        let mut listing = Listing::default();
        let mut after: Option<String> = None;
        loop {
            let variables = json!({ "after": after, "states": states });
            let data = self.query(&query, variables)?;
            let page = data
                .pointer(&format!("/repository/{connection}"))
                .with_context(|| format!("{what}: no page"))?;
            let page: Page<RawItem> =
                Page::deserialize(page).with_context(|| format!("{what}: unexpected page"))?;
            if scope == Scope::Open {
                listing.total = listing.total.or(page.total_count);
            }
            for raw in flat(page.nodes) {
                let updated_at = raw.updated_at();
                if let Scope::UpdatedSince(since) = scope
                    && updated_at < since
                {
                    return Ok(listing);
                }
                listing.newest = listing.newest.max(Some(updated_at));
                if raw.is_open() || tracked(raw.number()) {
                    listing.items.push(self.complete(raw)?);
                } else {
                    listing.skipped += 1;
                }
            }
            match next_cursor(page.page_info, after.as_deref(), &what)? {
                Some(cursor) => after = Some(cursor),
                None => break,
            }
        }
        Ok(listing)
    }
}

#[derive(Debug, Default)]
pub struct Refreshed {
    pub items: Vec<Item>,
    pub missing: Vec<u64>,
}

/// Which items [`GitHub::list`] returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Every open item.
    Open,
    /// Items in any state updated at or after this time.
    UpdatedSince(Timestamp),
}

#[derive(Debug, Default)]
pub struct Listing {
    pub items: Vec<Item>,
    /// Items listed but not fetched: not open, and not tracked.
    pub skipped: usize,
    /// The latest `updatedAt` listed, skipped items included.
    pub newest: Option<Timestamp>,
    /// With [`Scope::Open`]: how many open items GitHub says there are.
    pub total: Option<u64>,
}

/// The cursor for the page after `info`, or `None` at the last page. A
/// missing or repeated cursor would ask for the same page forever, so either
/// is an error.
fn next_cursor(info: PageInfo, previous: Option<&str>, what: &str) -> Result<Option<String>> {
    if !info.has_next_page {
        return Ok(None);
    }
    let cursor = info
        .end_cursor
        .with_context(|| format!("{what}: GitHub says there are more pages but gave no cursor"))?;
    if previous == Some(cursor.as_str()) {
        bail!("{what}: the cursor did not advance");
    }
    Ok(Some(cursor))
}

fn flat<N>(nodes: Option<Vec<Option<N>>>) -> impl Iterator<Item = N> {
    nodes.into_iter().flatten().flatten()
}

/// A connection's first page, selecting `fields` on each node.
fn first_page(connection: &str, fields: &str, extra: &str) -> String {
    format!(
        "{connection}(first: 100) {{ {extra}pageInfo {{ hasNextPage endCursor }} nodes {{ {fields} }} }}"
    )
}

/// GraphQL rejects fragments a query doesn't use, so each kind has its own.
fn fragment(kind: ItemKind) -> String {
    let labels = first_page("labels", LABEL_FIELDS, "");
    match kind {
        ItemKind::Change => format!(
            "fragment Pr on PullRequest {{
  number title body url state isDraft createdAt updatedAt closedAt mergedAt
  author {{ login }}
  baseRefName baseRefOid headRefName headRefOid
  headRepository {{ nameWithOwner }}
  additions deletions changedFiles
  thumbsUp: reactions(content: THUMBS_UP) {{ totalCount }}
  comments {{ totalCount }}
  {labels}
  {closing}
  {files}
  {commits}
}}
",
            closing = first_page("closingIssuesReferences", CLOSING_FIELDS, ""),
            files = first_page("files", FILE_FIELDS, ""),
            commits = first_page("commits", COMMIT_FIELDS, "totalCount "),
        ),
        ItemKind::Issue => format!(
            "fragment Issue on Issue {{
  number title body url state stateReason createdAt updatedAt closedAt
  author {{ login }}
  thumbsUp: reactions(content: THUMBS_UP) {{ totalCount }}
  comments {{ totalCount }}
  {labels}
}}
"
        ),
    }
}

/// Pull requests per listing page carry files and commits, so they come in
/// smaller pages than issues.
fn list_page_size(kind: ItemKind) -> u32 {
    match kind {
        ItemKind::Change => 25,
        ItemKind::Issue => 50,
    }
}

fn list_query(kind: ItemKind, connection: &str, states: &str) -> String {
    let size = list_page_size(kind);
    let spread = match kind {
        ItemKind::Change => "...Pr",
        ItemKind::Issue => "...Issue",
    };
    format!(
        "query($owner: String!, $name: String!, $after: String, $states: {states}) {{
  rateLimit {{ cost remaining }}
  repository(owner: $owner, name: $name) {{
    {connection}(first: {size}, after: $after, states: $states,
        orderBy: {{ field: UPDATED_AT, direction: DESC }}) {{
      totalCount pageInfo {{ hasNextPage endCursor }} nodes {{ __typename {spread} }}
    }}
  }}
}}
{fragment}",
        fragment = fragment(kind)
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
    query.push_str(&fragment(ItemKind::Change));
    query.push_str(&fragment(ItemKind::Issue));
    query
}

fn follow_up_query(object: &str, connection: &str, fields: &str) -> String {
    format!(
        "query($owner: String!, $name: String!, $number: Int!, $after: String) {{
  rateLimit {{ cost remaining }}
  repository(owner: $owner, name: $name) {{
    {object}(number: $number) {{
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

impl RawItem {
    fn number(&self) -> u64 {
        match self {
            RawItem::PullRequest(pr) => pr.number,
            RawItem::Issue(issue) => issue.number,
        }
    }

    fn updated_at(&self) -> Timestamp {
        match self {
            RawItem::PullRequest(pr) => pr.updated_at,
            RawItem::Issue(issue) => issue.updated_at,
        }
    }

    fn is_open(&self) -> bool {
        let state = match self {
            RawItem::PullRequest(pr) => &pr.state,
            RawItem::Issue(issue) => &issue.state,
        };
        matches!(state, RawState::Open)
    }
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
    labels: Option<Page<Label>>,
    closing_issues_references: Option<Page<RawRef>>,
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
    labels: Option<Page<Label>>,
}

impl RawIssue {
    /// `labels` is the complete list, fetched past the first page.
    fn into_item(self, repo: String, labels: Vec<Label>) -> Item {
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
            labels: labels.into_iter().map(|l| l.name).collect(),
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

/// Canned GraphQL responses and builders for their shapes, shared by the
/// tests here and in `snapshot`.
#[cfg(test)]
pub(crate) mod testing {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use anyhow::{Context, Result};
    use serde_json::{Value, json};

    use super::Transport;

    /// Replays canned `data` values and records what was asked.
    #[derive(Default)]
    pub struct Canned {
        responses: RefCell<VecDeque<Value>>,
        pub asked: RefCell<Vec<(String, Value)>>,
    }

    impl Canned {
        pub fn new(responses: impl IntoIterator<Item = Value>) -> Self {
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

    pub fn file(path: &str, change_type: &str) -> Value {
        json!({ "path": path, "additions": 3, "deletions": 1, "changeType": change_type })
    }

    pub fn commit(sha: &str, login: Option<&str>) -> Value {
        let user = login.map(|login| json!({ "login": login }));
        json!({ "commit": {
            "oid": sha, "messageHeadline": format!("commit {sha}"),
            "authoredDate": "2026-06-27T10:00:00Z", "author": { "user": user }
        }})
    }

    pub fn page(has_next: bool, cursor: Option<&str>, nodes: Vec<Value>) -> Value {
        json!({ "pageInfo": { "hasNextPage": has_next, "endCursor": cursor }, "nodes": nodes })
    }

    /// A last page: no more after it.
    pub fn only(nodes: Vec<Value>) -> Value {
        page(false, Some("end"), nodes)
    }

    /// A first page of commits, which also carries the total.
    pub fn commits(total: u64, has_next: bool, cursor: &str, nodes: Vec<Value>) -> Value {
        let mut page = page(has_next, Some(cursor), nodes);
        page["totalCount"] = json!(total);
        page
    }

    pub fn closing(number: u64) -> Value {
        json!({ "number": number, "repository": { "nameWithOwner": "o/n" } })
    }

    pub fn pr(number: u64, changed_files: u64, files: Value, commits: Value) -> Value {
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
            "labels": only(vec![json!({ "name": "autograd" }), Value::Null]),
            "closingIssuesReferences": only(vec![closing(2168)]),
            "files": files,
            "commits": commits,
        })
    }

    pub fn issue(number: u64, labels: Value) -> Value {
        json!({
            "__typename": "Issue",
            "number": number, "title": "AMD support", "body": "",
            "url": format!("https://github.com/o/n/issues/{number}"),
            "state": "CLOSED", "stateReason": "NOT_PLANNED",
            "createdAt": "2023-08-08T00:00:00Z", "updatedAt": "2026-11-01T00:00:00Z",
            "closedAt": "2026-11-01T00:00:00Z",
            "author": null,
            "thumbsUp": { "totalCount": 60 }, "comments": { "totalCount": 12 },
            "labels": labels,
        })
    }

    /// An open pull request with one file and one commit.
    pub fn open_pr(number: u64, updated_at: &str) -> Value {
        let sha = format!("sha{number}");
        let mut pr = pr(
            number,
            1,
            only(vec![file("a.rs", "MODIFIED")]),
            commits(1, false, "c", vec![commit(&sha, None)]),
        );
        pr["updatedAt"] = json!(updated_at);
        pr
    }

    /// An open issue with no labels.
    pub fn open_issue(number: u64, updated_at: &str) -> Value {
        let mut issue = issue(number, only(vec![]));
        issue["state"] = json!("OPEN");
        issue["stateReason"] = Value::Null;
        issue["closedAt"] = Value::Null;
        issue["updatedAt"] = json!(updated_at);
        issue
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn converts_pull_requests_and_issues() {
        let canned = Canned::new([json!({
            "rateLimit": { "cost": 1, "remaining": 4999 },
            "repository": {
                "n4059": pr(
                    4059,
                    1,
                    only(vec![file("candle-nn/src/ops.rs", "MODIFIED")]),
                    commits(2, false, "c1", vec![commit("aaa", Some("someone")), commit("bbb", None)]),
                ),
                "n346": issue(346, only(vec![json!({ "name": "enhancement" })])),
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
        assert_eq!(issue.labels, ["enhancement"]);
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
                page(true, Some("f1"), vec![file("a.rs", "ADDED")]),
                commits(2, true, "c1", vec![commit("c-one", None)]),
            )}}),
            json!({ "repository": { "pullRequest": { "files":
                only(vec![file("b.rs", "RENAMED"), file("c.rs", "DELETED")])
            }}}),
            json!({ "repository": { "pullRequest": { "commits":
                only(vec![commit("c-two", None)])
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
    fn follows_closing_reference_and_issue_label_pages() {
        let mut long = pr(4082, 1, only(vec![]), commits(0, false, "c", vec![]));
        long["closingIssuesReferences"] = page(true, Some("r1"), vec![closing(1)]);
        let canned = Canned::new([
            json!({ "repository": {
                "n4082": long,
                "n7": issue(7, page(true, Some("l1"), vec![json!({ "name": "bug" })])),
            }}),
            json!({ "repository": { "pullRequest": { "closingIssuesReferences":
                only(vec![closing(2)])
            }}}),
            json!({ "repository": { "issue": { "labels":
                only(vec![json!({ "name": "cuda" })])
            }}}),
        ]);
        let items = GitHub::new(&canned, "o", "n").items(&[4082, 7]).unwrap();
        let closes: Vec<u64> = items[0]
            .change
            .as_ref()
            .unwrap()
            .closes
            .iter()
            .map(|r| r.number)
            .collect();
        assert_eq!(closes, [1, 2]);
        assert_eq!(items[1].labels, ["bug", "cuda"]);
        let asked = canned.asked.borrow();
        assert!(
            asked[2].0.contains("issue(number: $number)"),
            "{}",
            asked[2].0
        );
    }

    #[test]
    fn a_page_without_a_cursor_stops_instead_of_looping() {
        let canned = Canned::new([json!({ "repository": { "n1": pr(
            1,
            1,
            page(true, None, vec![file("a.rs", "ADDED")]),
            commits(0, false, "c", vec![]),
        )}})]);
        let err = GitHub::new(&canned, "o", "n").items(&[1]).unwrap_err();
        assert!(format!("{err:#}").contains("gave no cursor"), "{err:#}");
        assert_eq!(canned.asked.borrow().len(), 1);
    }

    #[test]
    fn a_cursor_that_does_not_advance_stops_instead_of_looping() {
        let canned = Canned::new([
            json!({ "repository": { "n1": pr(
                1,
                2,
                page(true, Some("same"), vec![file("a.rs", "ADDED")]),
                commits(0, false, "c", vec![]),
            )}}),
            json!({ "repository": { "pullRequest": { "files":
                page(true, Some("same"), vec![file("b.rs", "ADDED")])
            }}}),
        ]);
        let err = GitHub::new(&canned, "o", "n").items(&[1]).unwrap_err();
        assert!(format!("{err:#}").contains("did not advance"), "{err:#}");
        assert_eq!(canned.asked.borrow().len(), 2);
    }

    #[test]
    fn a_capped_commit_list_is_marked_truncated() {
        // GitHub stops listing a PR's commits at 250, with no next page.
        let canned = Canned::new([json!({ "repository": { "n4110": pr(
            4110,
            1,
            only(vec![file("a.rs", "ADDED")]),
            commits(287, false, "c1", vec![commit("only", None)]),
        )}})]);
        let items = GitHub::new(&canned, "o", "n").items(&[4110]).unwrap();
        let change = items[0].change.as_ref().unwrap();
        assert_eq!((change.commits.len(), change.commit_count), (1, 287));
        assert!(change.is_truncated());
    }

    #[test]
    fn missing_item_is_named() {
        // GitHub reports a missing number as NOT_FOUND beside partial data;
        // `into_data` lets that through so `items` can name the number.
        let data = into_data(json!({
            "data": { "repository": { "n999999": null } },
            "errors": [{
                "type": "NOT_FOUND",
                "path": ["repository", "n999999"],
                "message": "Could not resolve to an issue or pull request with the number of 999999."
            }]
        }))
        .unwrap();
        let canned = Canned::new([data]);
        let err = GitHub::new(&canned, "o", "n").items(&[999999]).unwrap_err();
        assert!(format!("{err:#}").contains("#999999 not found"), "{err:#}");
    }

    #[test]
    fn a_failed_batch_says_how_far_it_got() {
        let first: serde_json::Map<String, Value> = (1..=10)
            .map(|n| (format!("n{n}"), issue(n, only(vec![]))))
            .collect();
        let canned = Canned::new([json!({ "repository": first })]);
        let numbers: Vec<u64> = (1..=11).collect();
        let err = GitHub::new(&canned, "o", "n").items(&numbers).unwrap_err();
        assert!(
            err.to_string()
                .contains("batch starting at #11 (10 of 11 items fetched before it)"),
            "{err}"
        );
    }

    #[test]
    fn graphql_errors_other_than_not_found_fail_the_query() {
        let err = into_data(json!({
            "data": null,
            "errors": [{ "message": "Could not resolve" }, { "type": "NOT_FOUND", "message": "gone" }, { "message": "Timeout" }]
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

    fn reply(status: u16, body: &str) -> Reply {
        Reply {
            status,
            remaining: None,
            reset: None,
            retry_after: None,
            body: body.as_bytes().to_vec(),
        }
    }

    fn retry_wait(attempt: Attempt) -> Option<u64> {
        match attempt {
            Attempt::Retry(wait, _) => Some(wait.as_secs()),
            Attempt::Done(_) => None,
        }
    }

    fn error(attempt: Attempt) -> String {
        match attempt {
            Attempt::Done(Err(err)) => err.to_string(),
            Attempt::Done(Ok(_)) => panic!("expected an error"),
            Attempt::Retry(..) => panic!("expected no retry"),
        }
    }

    const BACKOFF: Duration = Duration::from_secs(2);

    #[test]
    fn server_errors_are_retried_with_backoff() {
        for status in [500, 502, 503, 504] {
            assert_eq!(
                retry_wait(classify(&reply(status, ""), BACKOFF)),
                Some(2),
                "{status}"
            );
        }
    }

    #[test]
    fn secondary_rate_limit_waits_a_minute_without_retry_after() {
        let limited = reply(
            403,
            r#"{"message":"You have exceeded a secondary rate limit."}"#,
        );
        assert_eq!(retry_wait(classify(&limited, BACKOFF)), Some(60));

        let mut told = reply(429, "");
        told.retry_after = Some(5);
        assert_eq!(retry_wait(classify(&told, BACKOFF)), Some(5));

        told.retry_after = Some(3600);
        assert!(error(classify(&told, BACKOFF)).contains("asks to wait 3600s"));
    }

    #[test]
    fn permission_errors_and_exhausted_quota_are_not_retried() {
        let forbidden = reply(
            403,
            r#"{"message":"Resource not accessible by integration"}"#,
        );
        assert!(error(classify(&forbidden, BACKOFF)).contains("HTTP 403"));

        let mut exhausted = reply(403, r#"{"message":"API rate limit exceeded"}"#);
        exhausted.remaining = Some("0".into());
        exhausted.reset = Some("1795000000".into());
        assert!(error(classify(&exhausted, BACKOFF)).contains("resets at 2026-"));

        assert!(error(classify(&reply(401, ""), BACKOFF)).contains("rejected the token"));
    }

    #[test]
    fn a_good_reply_yields_its_data() {
        match classify(&reply(200, r#"{"data":{"ok":true}}"#), BACKOFF) {
            Attempt::Done(Ok(data)) => assert_eq!(data, json!({ "ok": true })),
            _ => panic!("expected data"),
        }
    }
}
