//! Projects v2 sync (M3 step 2): each open pull request of the report as
//! an item on a GitHub project board, with fields to sort, group and filter
//! the backlog by.
//!
//! The board belongs to a user or an organization and is named by its URL.
//! The sync creates the fields it writes when the board lacks them, adds the
//! pull requests the board lacks, writes a field only when its value
//! changed, and archives the items of pull requests that are no longer
//! open, so a run with nothing changed writes nothing. Items it doesn't
//! manage (issues, other repositories' pull requests) are left alone, as
//! are fields it doesn't write.
//!
//! Projects v2 has no multi-select field. Lane and risk tier are single
//! selects, so the board can group by them; place, votes and review hours
//! are numbers, so it can sort by them; what a pull request can have several
//! of (types, topics, checks, machines) is text.
//!
//! Writing to a project needs a token with the `project` scope; the
//! workflow's `GITHUB_TOKEN` can't.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::str::FromStr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value as Json, json};

use crate::checks;
use crate::github::Transport;
use crate::report::{Report, numbered};

/// Archiving more than this many items, and more than half the board, needs
/// to be allowed.
const MASS_ARCHIVE: usize = 10;
/// How many items a page of the board reads.
const ITEM_PAGE: usize = 100;
/// How many pull requests' ids one query looks up.
const ID_BATCH: usize = 100;
/// How many mutations go in one request. A project mutation takes about
/// 0.6 s on GitHub's side, and a request that runs past about 10 s fails
/// with HTTP 502: on Candle's first sync, batches of 25 mostly did, and 39
/// of 491 items they added never showed on the board. Batches of 5 take
/// about 3 s, and wrote 3,147 fields without one.
const WRITE_BATCH: usize = 5;

/// A board, from its URL: `https://github.com/users/<login>/projects/<n>`
/// or `https://github.com/orgs/<login>/projects/<n>`, with or without a
/// view after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardRef {
    pub organization: bool,
    pub login: String,
    pub number: u64,
}

impl FromStr for BoardRef {
    type Err = anyhow::Error;

    fn from_str(url: &str) -> Result<Self> {
        // As a browser copies it: with a scheme, a query or a fragment.
        let path = url.trim();
        let path = path.split(['?', '#']).next().unwrap_or_default();
        let path = path.trim_end_matches('/');
        let path = ["https://", "http://"]
            .iter()
            .find_map(|scheme| path.strip_prefix(scheme))
            .unwrap_or(path);
        let path = ["www.github.com/", "github.com/"]
            .iter()
            .find_map(|host| path.strip_prefix(host))
            .unwrap_or(path);
        let parts: Vec<&str> = path.split('/').collect();
        let bad = || {
            format!(
                "{url} is not a project's URL, such as \
                 https://github.com/users/<login>/projects/<number>"
            )
        };
        match parts.as_slice() {
            [kind @ ("users" | "orgs"), login, "projects", number, ..] if !login.is_empty() => {
                Ok(Self {
                    organization: *kind == "orgs",
                    login: login.to_string(),
                    number: number.parse().with_context(bad)?,
                })
            }
            _ => bail!(bad()),
        }
    }
}

/// An option of a single-select field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub name: &'static str,
    /// One of GitHub's option colors: GRAY, BLUE, GREEN, YELLOW, ORANGE,
    /// RED, PINK, PURPLE.
    pub color: &'static str,
    pub description: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Number,
    Select(&'static [Choice]),
}

impl Kind {
    /// GitHub's name for it.
    pub fn data_type(self) -> &'static str {
        match self {
            Kind::Text => "TEXT",
            Kind::Number => "NUMBER",
            Kind::Select(_) => "SINGLE_SELECT",
        }
    }
}

/// A field the sync writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spec {
    pub name: &'static str,
    pub kind: Kind,
}

pub const LANE: &str = "Lane";
pub const PLACE: &str = "Place";
pub const TIER: &str = "Risk tier";
pub const VOTES: &str = "Votes";
pub const HOURS: &str = "Review hours";
pub const TYPES: &str = "Types";
pub const TOPICS: &str = "Topics";
pub const CHECKS: &str = "Checks";
pub const CLUSTER: &str = "Cluster";
pub const STACK: &str = "Stack";
pub const MACHINES: &str = "Machines";
pub const REPORT: &str = "Report";

/// The link to a pull request's row of the report's page, written when the
/// sync is given the page.
pub const LINK: Spec = Spec {
    name: REPORT,
    kind: Kind::Text,
};

/// The fields a sync of these values writes: every one of [`FIELDS`], and
/// [`LINK`] when they hold a page to link to. Without a page, a board's
/// Report field is left as it is.
fn written(wanted: &[Wanted]) -> Vec<&'static Spec> {
    let link = wanted.iter().any(|w| w.values.contains_key(REPORT));
    FIELDS.iter().chain(link.then_some(&LINK)).collect()
}

/// Every field the sync writes, in the order it creates them.
pub const FIELDS: &[Spec] = &[
    Spec {
        name: LANE,
        kind: Kind::Select(&[
            Choice {
                name: "fast",
                color: "GREEN",
                description: "Low risk: reviewed in batches",
            },
            Choice {
                name: "standard",
                color: "BLUE",
                description: "Neither high nor low risk",
            },
            Choice {
                name: "careful",
                color: "ORANGE",
                description: "High risk: reviewed with care",
            },
            Choice {
                name: "waiting",
                color: "GRAY",
                description: "Not ready for review: waiting on its author or another",
            },
        ]),
    },
    Spec {
        name: PLACE,
        kind: Kind::Number,
    },
    Spec {
        name: TIER,
        kind: Kind::Select(&[
            Choice {
                name: "low",
                color: "GREEN",
                description: "",
            },
            Choice {
                name: "medium",
                color: "YELLOW",
                description: "",
            },
            Choice {
                name: "high",
                color: "RED",
                description: "",
            },
        ]),
    },
    Spec {
        name: VOTES,
        kind: Kind::Number,
    },
    Spec {
        name: HOURS,
        kind: Kind::Number,
    },
    Spec {
        name: TYPES,
        kind: Kind::Text,
    },
    Spec {
        name: TOPICS,
        kind: Kind::Text,
    },
    Spec {
        name: CHECKS,
        kind: Kind::Text,
    },
    Spec {
        name: CLUSTER,
        kind: Kind::Text,
    },
    Spec {
        name: STACK,
        kind: Kind::Text,
    },
    Spec {
        name: MACHINES,
        kind: Kind::Text,
    },
];

/// A field's value on an item.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Text(String),
    Number(f64),
    /// A single-select option, by name.
    Choice(String),
}

impl Value {
    /// Whether two values are the same, numbers to within rounding.
    pub fn same(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Number(a), Value::Number(b)) => (a - b).abs() < 1e-6,
            _ => self == other,
        }
    }
}

/// What one pull request's item holds: a value for each field that isn't
/// empty.
#[derive(Debug, Clone, PartialEq)]
pub struct Wanted {
    pub number: u64,
    pub values: BTreeMap<&'static str, Value>,
}

/// The page `sync-project --page` names: an http or https URL with a
/// host, so that no item links to a path of GitHub's own.
pub fn page_url(page: &str) -> Result<String, String> {
    let page = page.trim();
    let host = page
        .strip_prefix("https://")
        .or_else(|| page.strip_prefix("http://"))
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .unwrap_or_default();
    if host.is_empty() {
        return Err(format!("not the page's http or https URL: {page:?}"));
    }
    Ok(page.to_string())
}

/// The link to row `number` of the page at `page`, the URL of its
/// directory or of its file, with any query it has.
pub fn row_link(page: &str, number: u64) -> String {
    let page = page.trim();
    let page = page.split_once('#').map_or(page, |(page, _)| page);
    let (path, query) = page.split_once('?').unwrap_or((page, ""));
    let path = if path.ends_with(".html") {
        path.to_string()
    } else {
        format!("{}/", path.trim_end_matches('/'))
    };
    let query = if query.is_empty() {
        String::new()
    } else {
        format!("?{query}")
    };
    format!("{path}{query}#pr-{number}")
}

/// What the board should hold for each open pull request of `report`; with
/// `page`, the report's page, each links to its row.
pub fn wanted(report: &Report, page: Option<&str>) -> Vec<Wanted> {
    let stacks: HashMap<u64, &[u64]> = report
        .stacks
        .iter()
        .map(|s| (s.number, s.bases.as_slice()))
        .collect();
    let mut all: Vec<Wanted> = report
        .changes
        .iter()
        .map(|change| {
            let mut values = BTreeMap::new();
            let mut text = |field: &'static str, parts: Vec<String>| {
                if !parts.is_empty() {
                    values.insert(field, Value::Text(parts.join(", ")));
                }
            };
            text(TYPES, change.types.iter().map(|t| t.name.clone()).collect());
            text(
                TOPICS,
                change.topics.iter().map(|t| t.name.clone()).collect(),
            );
            text(
                CHECKS,
                change
                    .checks
                    .iter()
                    .map(|c| checks::title(c.name()).to_string())
                    .collect(),
            );
            text(MACHINES, change.machines.clone());
            let mut stack = Vec::new();
            if let Some(bases) = stacks.get(&change.number) {
                stack.push(format!("on {}", numbered(bases)));
            }
            if !change.base_of.is_empty() {
                stack.push(format!("base of {}", numbered(&change.base_of)));
            }
            if !stack.is_empty() {
                values.insert(STACK, Value::Text(stack.join("; ")));
            }
            // Named by its first member, which stays while it is open.
            if let Some(members) = change.cluster.and_then(|i| report.clusters.get(i))
                && let Some(first) = members.iter().min()
            {
                values.insert(
                    CLUSTER,
                    Value::Text(format!("#{first} ({} pull requests)", members.len())),
                );
            }
            values.insert(LANE, Value::Choice(change.lane.name().to_string()));
            values.insert(PLACE, Value::Number(change.rank as f64));
            values.insert(TIER, Value::Choice(change.risk.tier.name().to_string()));
            values.insert(VOTES, Value::Number(change.votes.total() as f64));
            values.insert(
                HOURS,
                Value::Number((change.size.hours * 10.0).round() / 10.0),
            );
            if let Some(page) = page {
                values.insert(REPORT, Value::Text(row_link(page, change.number)));
            }
            Wanted {
                number: change.number,
                values,
            }
        })
        .collect();
    all.sort_by_key(|w| w.number);
    all
}

/// A board as read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Board {
    pub id: String,
    pub title: String,
    /// Every field, by name.
    pub fields: BTreeMap<String, Field>,
    pub items: Vec<BoardItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub id: String,
    pub data_type: String,
    /// A single select's options: name to id.
    pub options: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoardItem {
    pub id: String,
    pub archived: bool,
    /// The pull request of the target repository it holds; none for any
    /// other item.
    pub number: Option<u64>,
    /// Its text, number and single-select values, by field name.
    pub values: BTreeMap<String, Value>,
}

/// What a sync changes, by field name and pull request number, so that it
/// can be shown before the fields exist.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    /// Fields to create.
    pub create: Vec<&'static str>,
    /// Pull requests to add.
    pub add: Vec<u64>,
    /// Pull requests whose items are archived, to bring back.
    pub unarchive: Vec<u64>,
    pub write: Vec<Write>,
    /// Pull requests no longer open whose items to archive.
    pub archive: Vec<u64>,
}

/// A field to set on a pull request's item, or to clear.
#[derive(Debug, Clone, PartialEq)]
pub struct Write {
    pub number: u64,
    pub field: &'static str,
    pub value: Option<Value>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.create.is_empty()
            && self.add.is_empty()
            && self.unarchive.is_empty()
            && self.write.is_empty()
            && self.archive.is_empty()
    }

    /// Refuses to archive most of `board`'s items at once, unless that is
    /// few: a report with few or no open pull requests is more likely
    /// broken (an empty snapshot, a renamed repository) than true.
    pub fn check_archive(&self, board: &Board) -> Result<()> {
        let open = managed(board).values().filter(|i| !i.archived).count();
        let archive = self.archive.len();
        if archive > MASS_ARCHIVE && archive * 2 > open {
            bail!(
                "the sync would archive {archive} of the board's {open} open items: \
                 check that the snapshot is up to date, or allow it"
            );
        }
        Ok(())
    }

    /// One line: what it creates, adds, writes and archives.
    pub fn describe(&self) -> String {
        if self.is_empty() {
            return "nothing to change".to_string();
        }
        let cleared = self.write.iter().filter(|w| w.value.is_none()).count();
        let items: BTreeSet<u64> = self.write.iter().map(|w| w.number).collect();
        let mut parts = Vec::new();
        if !self.create.is_empty() {
            parts.push(format!("create fields {}", self.create.join(", ")));
        }
        parts.push(format!("add {}", self.add.len()));
        parts.push(format!("bring back {}", self.unarchive.len()));
        parts.push(format!(
            "write {} fields ({cleared} cleared) on {} items",
            self.write.len(),
            items.len()
        ));
        parts.push(format!("archive {}", self.archive.len()));
        parts.join("; ")
    }
}

/// What `board` needs to hold `wanted`. Fails when a field the sync writes
/// exists with another type, or a single select lacks an option.
pub fn plan(board: &Board, wanted: &[Wanted]) -> Result<Plan> {
    let mut plan = Plan::default();
    let specs = written(wanted);
    for spec in &specs {
        let Some(field) = board.fields.get(spec.name) else {
            plan.create.push(spec.name);
            continue;
        };
        if field.data_type != spec.kind.data_type() {
            bail!(
                "the board's field {:?} is {}, and the sync writes {}: rename or delete it",
                spec.name,
                field.data_type,
                spec.kind.data_type()
            );
        }
        // An option the field lacks counts only once an item needs it, so
        // a board made before an option was added keeps working till then.
        if let Kind::Select(choices) = spec.kind {
            let used = |name: &str| {
                wanted.iter().any(|w| {
                    matches!(w.values.get(spec.name), Some(Value::Choice(chosen)) if chosen == name)
                })
            };
            let missing: Vec<&str> = choices
                .iter()
                .map(|c| c.name)
                .filter(|name| !field.options.contains_key(*name) && used(name))
                .collect();
            if !missing.is_empty() {
                bail!(
                    "the board's field {:?} lacks the options {}: add them, or delete the field",
                    spec.name,
                    missing.join(", ")
                );
            }
        }
    }
    let items = managed(board);
    for want in wanted {
        let Some(item) = items.get(&want.number) else {
            plan.add.push(want.number);
            plan.write
                .extend(want.values.iter().map(|(&field, value)| Write {
                    number: want.number,
                    field,
                    value: Some(value.clone()),
                }));
            continue;
        };
        if item.archived {
            plan.unarchive.push(want.number);
        }
        for spec in &specs {
            let have = item.values.get(spec.name);
            match want.values.get(spec.name) {
                Some(value) if have.is_some_and(|have| have.same(value)) => {}
                Some(value) => plan.write.push(Write {
                    number: want.number,
                    field: spec.name,
                    value: Some(value.clone()),
                }),
                None if have.is_some() => plan.write.push(Write {
                    number: want.number,
                    field: spec.name,
                    value: None,
                }),
                None => {}
            }
        }
    }
    let open: BTreeSet<u64> = wanted.iter().map(|w| w.number).collect();
    plan.archive = items
        .iter()
        .filter(|(number, item)| !item.archived && !open.contains(number))
        .map(|(&number, _)| number)
        .collect();
    plan.archive.sort_unstable();
    Ok(plan)
}

/// The item holding each pull request of the target repository: the first
/// one not archived, or else the first. `plan` and `apply` both go by it, so
/// a board holding a pull request twice is compared and written alike.
fn managed(board: &Board) -> HashMap<u64, &BoardItem> {
    let mut items: HashMap<u64, &BoardItem> = HashMap::new();
    for item in &board.items {
        if let Some(number) = item.number {
            let kept = items.entry(number).or_insert(item);
            if kept.archived && !item.archived {
                *kept = item;
            }
        }
    }
    items
}

/// What a sync did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Applied {
    pub created: usize,
    pub added: usize,
    pub unarchived: usize,
    pub written: usize,
    pub archived: usize,
    /// Pull requests GitHub no longer has, so not added.
    pub missing: usize,
    /// It stopped at its time budget; the next sync carries on.
    pub stopped: bool,
}

/// Reads and writes one board.
pub struct Sync<T> {
    transport: T,
    board: BoardRef,
    /// The target repository, `owner/name`.
    repo: String,
    cost: Cell<u64>,
    remaining: Cell<Option<u64>>,
    requests: Cell<usize>,
    /// When to stop sending mutations.
    deadline: Option<Instant>,
    stopped: Cell<bool>,
}

impl<T: Transport> Sync<T> {
    pub fn new(transport: T, board: BoardRef, repo: &str) -> Self {
        Self {
            transport,
            board,
            repo: repo.to_string(),
            cost: Cell::new(0),
            remaining: Cell::new(None),
            requests: Cell::new(0),
            deadline: None,
            stopped: Cell::new(false),
        }
    }

    /// Stops sending mutations once `budget` has passed. What is left is
    /// done by the next sync, which plans from the board as it then is: a
    /// first sync of Candle's backlog takes 45 minutes.
    pub fn with_budget(mut self, budget: Duration) -> Self {
        self.deadline = Some(Instant::now() + budget);
        self
    }

    /// GraphQL points the reads cost, what the last read said is left, and
    /// how many requests were sent. Mutations report no cost.
    pub fn usage(&self) -> (u64, Option<u64>, usize) {
        (self.cost.get(), self.remaining.get(), self.requests.get())
    }

    fn query(&self, query: &str, variables: &Json) -> Result<Json> {
        self.requests.set(self.requests.get() + 1);
        let data = self.transport.query(query, variables)?;
        if let Some(rate) = data.get("rateLimit") {
            let cost = rate.get("cost").and_then(Json::as_u64).unwrap_or(0);
            self.cost.set(self.cost.get() + cost);
            self.remaining
                .set(rate.get("remaining").and_then(Json::as_u64));
        }
        Ok(data)
    }

    /// The board, with every item and its values.
    pub fn read(&self) -> Result<Board> {
        let owner = if self.board.organization {
            "organization"
        } else {
            "user"
        };
        let query = board_query(owner);
        let mut board = Board::default();
        let mut after: Option<String> = None;
        loop {
            let data = self.query(
                &query,
                &json!({ "login": self.board.login, "number": self.board.number, "after": after }),
            )?;
            let project = data
                .get("owner")
                .filter(|o| !o.is_null())
                .and_then(|o| o.get("projectV2"))
                .filter(|p| !p.is_null())
                .with_context(|| {
                    format!(
                        "no project {} of {}, or the token can't read it \
                         (it needs the project scope)",
                        self.board.number, self.board.login
                    )
                })?;
            if after.is_none() {
                board.id = string(project, "id")?;
                board.title = project
                    .get("title")
                    .and_then(Json::as_str)
                    .unwrap_or_default()
                    .to_string();
                if more(project.get("fields")) {
                    bail!("the board has more than 100 fields, and the sync reads 100");
                }
                // A field type the query doesn't select comes back empty.
                for node in nodes(project.get("fields")).filter(|n| n.get("id").is_some()) {
                    let (name, field) = parse_field(node)?;
                    board.fields.insert(name, field);
                }
            }
            let items = project.get("items").context("project has no items")?;
            for node in nodes(Some(items)) {
                board.items.push(parse_item(node, &self.repo)?);
            }
            let info = items.get("pageInfo").context("items have no pageInfo")?;
            if info.get("hasNextPage").and_then(Json::as_bool) != Some(true) {
                break;
            }
            let next = string(info, "endCursor")?;
            if after.as_deref() == Some(next.as_str()) {
                bail!("the board's item pages repeat the cursor {next}");
            }
            after = Some(next);
        }
        Ok(board)
    }

    /// Carries out `plan` on the board, until the time budget runs out.
    /// The fields it creates are added to `board`; its items are left as
    /// they were read. Prints progress for long runs.
    pub fn apply(&self, board: &mut Board, plan: &Plan) -> Result<Applied> {
        let mut applied = Applied::default();
        for &name in &plan.create {
            let spec = FIELDS
                .iter()
                .chain([&LINK])
                .find(|s| s.name == name)
                .context("unknown field")?;
            let (name, field) = self.create_field(&board.id, spec)?;
            board.fields.insert(name, field);
            applied.created += 1;
        }
        let mut ids: HashMap<u64, String> = managed(board)
            .into_iter()
            .map(|(number, item)| (number, item.id.clone()))
            .collect();

        // Add the pull requests the board lacks.
        let contents = self.pull_request_ids(&plan.add)?;
        applied.missing = plan.add.len() - contents.len();
        let mut back: Vec<u64> = plan.unarchive.clone();
        let adds: Vec<(u64, Op)> = plan
            .add
            .iter()
            .filter_map(|n| Some((*n, contents.get(n)?)))
            .map(|(n, content)| {
                (
                    n,
                    Op {
                        mutation: "addProjectV2ItemById",
                        input_type: "AddProjectV2ItemByIdInput",
                        input: json!({ "projectId": board.id, "contentId": content }),
                        selection: "item { id isArchived }",
                    },
                )
            })
            .collect();
        for (numbers, results) in self.run(&adds, "adding")? {
            for (number, result) in numbers.into_iter().zip(results) {
                // Gone since its id was looked up.
                let Some(item) = result.get("item").filter(|i| !i.is_null()) else {
                    applied.missing += 1;
                    continue;
                };
                ids.insert(number, string(item, "id")?);
                // Adding a pull request the board holds archived returns
                // that item.
                if item.get("isArchived").and_then(Json::as_bool) == Some(true) {
                    back.push(number);
                }
                applied.added += 1;
            }
        }

        let item_op = |mutation: &'static str, input_type: &'static str, item: &str| Op {
            mutation,
            input_type,
            input: json!({ "projectId": board.id, "itemId": item }),
            selection: "clientMutationId",
        };
        let unarchives: Vec<(u64, Op)> = back
            .iter()
            .filter_map(|n| Some((*n, ids.get(n)?)))
            .map(|(n, item)| {
                (
                    n,
                    item_op(
                        "unarchiveProjectV2Item",
                        "UnarchiveProjectV2ItemInput",
                        item,
                    ),
                )
            })
            .collect();
        applied.unarchived = self.run(&unarchives, "bringing back")?.done();

        let mut writes = Vec::new();
        for write in &plan.write {
            // A pull request GitHub no longer has wasn't added.
            let Some(item) = ids.get(&write.number) else {
                continue;
            };
            let field = board
                .fields
                .get(write.field)
                .with_context(|| format!("the board has no field {:?}", write.field))?;
            let op = match &write.value {
                None => Op {
                    mutation: "clearProjectV2ItemFieldValue",
                    input_type: "ClearProjectV2ItemFieldValueInput",
                    input: json!({ "projectId": board.id, "itemId": item, "fieldId": field.id }),
                    selection: "clientMutationId",
                },
                Some(value) => {
                    let value = match value {
                        Value::Text(text) => json!({ "text": text }),
                        Value::Number(number) => json!({ "number": number }),
                        Value::Choice(name) => json!({
                            "singleSelectOptionId": field.options.get(name).with_context(|| {
                                format!("the board's field {:?} has no option {name:?}", write.field)
                            })?
                        }),
                    };
                    Op {
                        mutation: "updateProjectV2ItemFieldValue",
                        input_type: "UpdateProjectV2ItemFieldValueInput",
                        input: json!({
                            "projectId": board.id,
                            "itemId": item,
                            "fieldId": field.id,
                            "value": value,
                        }),
                        selection: "clientMutationId",
                    }
                }
            };
            writes.push((write.number, op));
        }
        applied.written = self.run(&writes, "writing")?.done();

        let archives: Vec<(u64, Op)> = plan
            .archive
            .iter()
            .filter_map(|n| Some((*n, ids.get(n)?)))
            .map(|(n, item)| {
                (
                    n,
                    item_op("archiveProjectV2Item", "ArchiveProjectV2ItemInput", item),
                )
            })
            .collect();
        applied.archived = self.run(&archives, "archiving")?.done();
        applied.stopped = self.stopped.get();
        Ok(applied)
    }

    fn create_field(&self, project: &str, spec: &Spec) -> Result<(String, Field)> {
        let mut input = json!({
            "projectId": project,
            "dataType": spec.kind.data_type(),
            "name": spec.name,
        });
        if let Kind::Select(choices) = spec.kind {
            input["singleSelectOptions"] = choices
                .iter()
                .map(|c| json!({ "name": c.name, "color": c.color, "description": c.description }))
                .collect();
        }
        let op = Op {
            mutation: "createProjectV2Field",
            input_type: "CreateProjectV2FieldInput",
            input,
            selection: FIELD_SELECTION,
        };
        let (query, variables) = mutation(std::slice::from_ref(&op));
        let data = self.query(&query, &variables)?;
        let field = data
            .get("m0")
            .and_then(|m| m.get("projectV2Field"))
            .context("createProjectV2Field returned no field")?;
        parse_field(field)
    }

    /// The node ids of these pull requests of the target repository; one
    /// GitHub no longer has is left out.
    fn pull_request_ids(&self, numbers: &[u64]) -> Result<HashMap<u64, String>> {
        let (owner, name) = self
            .repo
            .split_once('/')
            .context("the repository is not owner/name")?;
        let mut ids = HashMap::new();
        for batch in numbers.chunks(ID_BATCH) {
            let fields: Vec<String> = batch
                .iter()
                .map(|n| format!("n{n}: pullRequest(number: {n}) {{ id }}"))
                .collect();
            let query = format!(
                "query($owner: String!, $name: String!) {{\n  rateLimit {{ cost remaining }}\n  \
                 repository(owner: $owner, name: $name) {{\n    {}\n  }}\n}}",
                fields.join("\n    ")
            );
            let data = self.query(&query, &json!({ "owner": owner, "name": name }))?;
            let repository = data.get("repository").context("no repository")?;
            for n in batch {
                if let Some(id) = repository
                    .get(format!("n{n}"))
                    .and_then(|pr| pr.get("id"))
                    .and_then(Json::as_str)
                {
                    ids.insert(*n, id.to_string());
                }
            }
        }
        Ok(ids)
    }

    /// Sends `ops` in batches until the time budget runs out; each batch's
    /// numbers with their results, null for one that failed (a deleted
    /// item, say).
    fn run(&self, ops: &[(u64, Op)], doing: &str) -> Result<Batches> {
        let mut done = Vec::new();
        let mut sent = 0;
        let start = Instant::now();
        for batch in ops.chunks(WRITE_BATCH) {
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                self.stopped.set(true);
                break;
            }
            let only: Vec<Op> = batch.iter().map(|(_, op)| op.clone()).collect();
            let (query, variables) = mutation(&only);
            let data = self
                .query(&query, &variables)
                .with_context(|| format!("{doing} items, after {sent} of {}", ops.len()))?;
            let results: Vec<Json> = (0..batch.len())
                .map(|k| data.get(format!("m{k}")).cloned().unwrap_or(Json::Null))
                .collect();
            done.push((batch.iter().map(|(n, _)| *n).collect(), results));
            sent += batch.len();
            if ops.len() > 10 * WRITE_BATCH && sent % (10 * WRITE_BATCH) == 0 {
                eprintln!(
                    "{doing}: {sent} of {} in {}s",
                    ops.len(),
                    start.elapsed().as_secs()
                );
            }
        }
        Ok(Batches(done))
    }
}

/// Each batch's pull request numbers and mutation results.
struct Batches(Vec<(Vec<u64>, Vec<Json>)>);

impl Batches {
    /// How many mutations returned a result.
    fn done(&self) -> usize {
        self.0
            .iter()
            .flat_map(|(_, results)| results)
            .filter(|r| !r.is_null())
            .count()
    }
}

impl IntoIterator for Batches {
    type Item = (Vec<u64>, Vec<Json>);
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// One mutation, its input passed as a variable.
#[derive(Debug, Clone)]
struct Op {
    mutation: &'static str,
    input_type: &'static str,
    input: Json,
    selection: &'static str,
}

/// One request holding every op, as `m0`, `m1`, ... with inputs `$a0`,
/// `$a1`, ...
fn mutation(ops: &[Op]) -> (String, Json) {
    let declared: Vec<String> = ops
        .iter()
        .enumerate()
        .map(|(k, op)| format!("$a{k}: {}!", op.input_type))
        .collect();
    let calls: Vec<String> = ops
        .iter()
        .enumerate()
        .map(|(k, op)| {
            format!(
                "  m{k}: {}(input: $a{k}) {{ {} }}",
                op.mutation, op.selection
            )
        })
        .collect();
    let query = format!(
        "mutation({}) {{\n{}\n}}",
        declared.join(", "),
        calls.join("\n")
    );
    let variables: serde_json::Map<String, Json> = ops
        .iter()
        .enumerate()
        .map(|(k, op)| (format!("a{k}"), op.input.clone()))
        .collect();
    (query, Json::Object(variables))
}

const FIELD_SELECTION: &str = "projectV2Field { \
     ... on ProjectV2FieldCommon { id name dataType } \
     ... on ProjectV2SingleSelectField { options { id name } } }";

/// A page of the board: its fields, and items after `$after`.
fn board_query(owner: &str) -> String {
    format!(
        "query($login: String!, $number: Int!, $after: String) {{
  rateLimit {{ cost remaining }}
  owner: {owner}(login: $login) {{
    projectV2(number: $number) {{
      id
      title
      fields(first: 100) {{
        pageInfo {{ hasNextPage }}
        nodes {{
          ... on ProjectV2FieldCommon {{ id name dataType }}
          ... on ProjectV2SingleSelectField {{ options {{ id name }} }}
        }}
      }}
      items(first: {ITEM_PAGE}, after: $after) {{
        pageInfo {{ hasNextPage endCursor }}
        nodes {{
          id
          isArchived
          content {{
            ... on PullRequest {{ number repository {{ nameWithOwner }} }}
          }}
          fieldValues(first: 50) {{
            pageInfo {{ hasNextPage }}
            nodes {{
              ... on ProjectV2ItemFieldTextValue {{ text field {{ ... on ProjectV2FieldCommon {{ name }} }} }}
              ... on ProjectV2ItemFieldNumberValue {{ number field {{ ... on ProjectV2FieldCommon {{ name }} }} }}
              ... on ProjectV2ItemFieldSingleSelectValue {{ name field {{ ... on ProjectV2FieldCommon {{ name }} }} }}
            }}
          }}
        }}
      }}
    }}
  }}
}}"
    )
}

fn nodes(connection: Option<&Json>) -> impl Iterator<Item = &Json> {
    connection
        .and_then(|c| c.get("nodes"))
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter(|n| !n.is_null())
}

fn string(json: &Json, key: &str) -> Result<String> {
    json.get(key)
        .and_then(Json::as_str)
        .map(str::to_string)
        .with_context(|| format!("no {key} in {json}"))
}

fn parse_field(node: &Json) -> Result<(String, Field)> {
    let options = node
        .get("options")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .map(|o| Ok((string(o, "name")?, string(o, "id")?)))
        .collect::<Result<_>>()?;
    Ok((
        string(node, "name")?,
        Field {
            id: string(node, "id")?,
            data_type: string(node, "dataType")?,
            options,
        },
    ))
}

/// Whether a connection has a page after this one.
fn more(connection: Option<&Json>) -> bool {
    connection
        .and_then(|c| c.get("pageInfo"))
        .and_then(|p| p.get("hasNextPage"))
        .and_then(Json::as_bool)
        == Some(true)
}

fn parse_item(node: &Json, repo: &str) -> Result<BoardItem> {
    // Values past the first page would read as empty, and be written on
    // every sync.
    if more(node.get("fieldValues")) {
        bail!(
            "item {} has more than 50 field values, and the sync reads 50",
            string(node, "id")?
        );
    }
    let content = node.get("content").filter(|c| !c.is_null());
    let number = content
        .filter(|c| {
            c.get("repository")
                .and_then(|r| r.get("nameWithOwner"))
                .and_then(Json::as_str)
                .is_some_and(|name| name.eq_ignore_ascii_case(repo))
        })
        .and_then(|c| c.get("number"))
        .and_then(Json::as_u64);
    let mut values = BTreeMap::new();
    for value in nodes(node.get("fieldValues")) {
        let Some(field) = value
            .get("field")
            .and_then(|f| f.get("name"))
            .and_then(Json::as_str)
        else {
            continue;
        };
        let value = if let Some(text) = value.get("text").and_then(Json::as_str) {
            Value::Text(text.to_string())
        } else if let Some(number) = value.get("number").and_then(Json::as_f64) {
            Value::Number(number)
        } else if let Some(name) = value.get("name").and_then(Json::as_str) {
            Value::Choice(name.to_string())
        } else {
            continue;
        };
        values.insert(field.to_string(), value);
    }
    Ok(BoardItem {
        id: string(node, "id")?,
        archived: node.get("isArchived").and_then(Json::as_bool) == Some(true),
        number,
        values,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::testing::Canned;

    #[test]
    fn a_board_is_named_by_its_url() {
        let user: BoardRef = "https://github.com/users/someone/projects/3"
            .parse()
            .unwrap();
        assert_eq!(
            user,
            BoardRef {
                organization: false,
                login: "someone".into(),
                number: 3
            }
        );
        let view: BoardRef = "https://github.com/orgs/acme/projects/12/views/2"
            .parse()
            .unwrap();
        assert!(view.organization);
        assert_eq!((view.login.as_str(), view.number), ("acme", 12));
        // As browsers copy it, and as people type it.
        for copied in [
            "https://github.com/users/someone/projects/3?pane=info",
            "https://github.com/users/someone/projects/3/views/1?filterQuery=lane%3Afast#top",
            "https://github.com/users/someone/projects/3#top",
            "http://github.com/users/someone/projects/3",
            "https://www.github.com/users/someone/projects/3/",
            "github.com/users/someone/projects/3",
            "users/someone/projects/3",
        ] {
            assert_eq!(copied.parse::<BoardRef>().unwrap(), user, "{copied}");
        }
        for bad in [
            "https://github.com/someone/repo",
            "https://github.com/users/someone/projects/x",
            "https://example.com/users/someone/projects/3",
            "users//projects/3",
        ] {
            assert!(bad.parse::<BoardRef>().is_err(), "{bad}");
        }
    }

    fn text(s: &str) -> Value {
        Value::Text(s.into())
    }

    fn choice(s: &str) -> Value {
        Value::Choice(s.into())
    }

    fn want(number: u64, values: &[(&'static str, Value)]) -> Wanted {
        Wanted {
            number,
            values: values.iter().cloned().collect(),
        }
    }

    /// Every field the sync writes, with its options.
    fn fields() -> BTreeMap<String, Field> {
        FIELDS
            .iter()
            .map(|spec| {
                let options = match spec.kind {
                    Kind::Select(choices) => choices
                        .iter()
                        .map(|c| (c.name.to_string(), format!("opt-{}", c.name)))
                        .collect(),
                    _ => BTreeMap::new(),
                };
                (
                    spec.name.to_string(),
                    Field {
                        id: format!("field-{}", spec.name),
                        data_type: spec.kind.data_type().into(),
                        options,
                    },
                )
            })
            .collect()
    }

    fn item(number: u64, archived: bool, values: &[(&str, Value)]) -> BoardItem {
        BoardItem {
            id: format!("item-{number}"),
            archived,
            number: Some(number),
            values: values
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        }
    }

    #[test]
    fn an_empty_board_gets_every_field_and_item() {
        let wanted = [
            want(1, &[(LANE, choice("fast")), (PLACE, Value::Number(1.0))]),
            want(2, &[(LANE, choice("careful")), (TYPES, text("backend"))]),
        ];
        let plan = plan(&Board::default(), &wanted).unwrap();
        assert_eq!(plan.create.len(), FIELDS.len());
        assert_eq!(plan.add, [1, 2]);
        assert_eq!(plan.write.len(), 4);
        assert!(plan.write.iter().all(|w| w.value.is_some()));
        assert!(plan.archive.is_empty() && plan.unarchive.is_empty());
    }

    #[test]
    fn only_what_changed_is_written() {
        let board = Board {
            id: "board".into(),
            fields: fields(),
            items: vec![
                item(
                    1,
                    false,
                    &[
                        (LANE, choice("fast")),
                        (PLACE, Value::Number(3.0)),
                        (HOURS, Value::Number(0.30000000000000004)),
                        (TYPES, text("docs")),
                        // A field the sync doesn't write is left alone.
                        ("Status", choice("Todo")),
                    ],
                ),
                item(2, false, &[(LANE, choice("fast"))]),
                item(3, true, &[(LANE, choice("standard"))]),
                // Another repository's, or an issue: not the sync's.
                BoardItem {
                    number: None,
                    ..item(9, false, &[])
                },
            ],
            ..Board::default()
        };
        let wanted = [
            // Moved up one place; no longer docs; hours the same.
            want(
                1,
                &[
                    (LANE, choice("fast")),
                    (PLACE, Value::Number(2.0)),
                    (HOURS, Value::Number(0.3)),
                ],
            ),
            // Reopened.
            want(3, &[(LANE, choice("standard"))]),
            want(4, &[(LANE, choice("careful"))]),
        ];
        let plan = plan(&board, &wanted).unwrap();
        assert!(plan.create.is_empty());
        assert_eq!(plan.add, [4]);
        assert_eq!(plan.unarchive, [3]);
        assert_eq!(plan.archive, [2]);
        assert_eq!(
            plan.write,
            [
                Write {
                    number: 1,
                    field: PLACE,
                    value: Some(Value::Number(2.0))
                },
                Write {
                    number: 1,
                    field: TYPES,
                    value: None
                },
                Write {
                    number: 4,
                    field: LANE,
                    value: Some(choice("careful"))
                },
            ]
        );
    }

    #[test]
    fn a_field_of_another_type_or_without_an_option_is_refused() {
        let mut board = Board {
            fields: fields(),
            ..Board::default()
        };
        board.fields.get_mut(PLACE).unwrap().data_type = "TEXT".into();
        let err = plan(&board, &[]).unwrap_err().to_string();
        assert!(err.contains("\"Place\" is TEXT"), "{err}");
        let mut board = Board {
            fields: fields(),
            ..Board::default()
        };
        board
            .fields
            .get_mut(LANE)
            .unwrap()
            .options
            .remove("careful");
        // Only an item in the careful lane needs the option.
        assert!(plan(&board, &[want(1, &[(LANE, choice("fast"))])]).is_ok());
        let err = plan(&board, &[want(1, &[(LANE, choice("careful"))])])
            .unwrap_err()
            .to_string();
        assert!(err.contains("lacks the options careful"), "{err}");
    }

    #[test]
    fn archiving_most_of_a_board_is_refused() {
        // 30 open items, and one archived.
        let board = Board {
            fields: fields(),
            items: (1..=30)
                .map(|n| item(n, false, &[]))
                .chain([item(31, true, &[])])
                .collect(),
            ..Board::default()
        };
        let open = |last: u64| (1..=last).map(|n| want(n, &[])).collect::<Vec<_>>();
        // A report with nothing open, as a broken snapshot gives.
        let empty = plan(&board, &[]).unwrap();
        assert_eq!(empty.archive.len(), 30);
        let err = empty.check_archive(&board).unwrap_err().to_string();
        assert!(
            err.contains("would archive 30 of the board's 30 open items"),
            "{err}"
        );
        // 16 of 30 is more than half; 15 is not.
        let check = |last| plan(&board, &open(last)).unwrap().check_archive(&board);
        assert!(check(14).is_err());
        assert!(check(15).is_ok());
        // A board of 10 may be emptied.
        let small = Board {
            fields: fields(),
            items: (1..=10).map(|n| item(n, false, &[])).collect(),
            ..Board::default()
        };
        plan(&small, &[]).unwrap().check_archive(&small).unwrap();
    }

    #[test]
    fn a_pull_request_held_twice_is_written_where_it_was_compared() {
        let mut board = Board {
            id: "board".into(),
            fields: fields(),
            items: vec![
                BoardItem {
                    id: "first".into(),
                    ..item(1, false, &[(LANE, choice("fast"))])
                },
                BoardItem {
                    id: "second".into(),
                    ..item(1, false, &[(LANE, choice("careful"))])
                },
            ],
            ..Board::default()
        };
        // Compared with the first, which is fast, so written to it.
        let plan = plan(&board, &[want(1, &[(LANE, choice("careful"))])]).unwrap();
        assert_eq!(plan.write.len(), 1);
        let canned = Canned::new([json!({ "m0": {} })]);
        let board_ref: BoardRef = "https://github.com/users/me/projects/1".parse().unwrap();
        Sync::new(&canned, board_ref, "o/r")
            .apply(&mut board, &plan)
            .unwrap();
        assert_eq!(canned.asked.borrow()[0].1["a0"]["itemId"], "first");
    }

    #[test]
    fn a_mutation_that_fails_is_not_counted() {
        let mut board = Board {
            id: "board".into(),
            fields: fields(),
            items: vec![item(1, false, &[]), item(2, false, &[])],
            ..Board::default()
        };
        let lane = |number| Write {
            number,
            field: LANE,
            value: Some(choice("fast")),
        };
        let plan = Plan {
            add: vec![3, 4],
            write: vec![lane(1), lane(2)],
            ..Plan::default()
        };
        let canned = Canned::new([
            json!({ "repository": { "n3": { "id": "PR_3" }, "n4": { "id": "PR_4" } } }),
            // #4 was deleted after its id was looked up.
            json!({ "m0": { "item": { "id": "item-3", "isArchived": false } }, "m1": null }),
            // Item 1 was deleted by hand after the board was read.
            json!({ "m0": null, "m1": { "clientMutationId": null } }),
        ]);
        let board_ref: BoardRef = "https://github.com/users/me/projects/1".parse().unwrap();
        let applied = Sync::new(&canned, board_ref, "o/r")
            .apply(&mut board, &plan)
            .unwrap();
        assert_eq!(
            applied,
            Applied {
                added: 1,
                written: 1,
                missing: 1,
                ..Applied::default()
            }
        );
    }

    #[test]
    fn a_sync_stops_at_its_budget_and_not_before() {
        let board = Board {
            id: "board".into(),
            fields: fields(),
            items: vec![item(1, false, &[]), item(2, false, &[])],
            ..Board::default()
        };
        let plan = Plan {
            write: vec![Write {
                number: 1,
                field: LANE,
                value: Some(choice("fast")),
            }],
            archive: vec![2],
            ..Plan::default()
        };
        let board_ref: BoardRef = "https://github.com/users/me/projects/1".parse().unwrap();
        // Spent: nothing is sent (an empty Canned fails any request).
        let canned = Canned::default();
        let applied = Sync::new(&canned, board_ref.clone(), "o/r")
            .with_budget(Duration::ZERO)
            .apply(&mut board.clone(), &plan)
            .unwrap();
        assert_eq!(
            applied,
            Applied {
                stopped: true,
                ..Applied::default()
            }
        );
        // Plenty left: all of it is.
        let canned = Canned::new([json!({ "m0": {} }), json!({ "m0": {} })]);
        let applied = Sync::new(&canned, board_ref, "o/r")
            .with_budget(Duration::from_secs(3600))
            .apply(&mut board.clone(), &plan)
            .unwrap();
        assert_eq!(
            applied,
            Applied {
                written: 1,
                archived: 1,
                ..Applied::default()
            }
        );
    }

    #[test]
    fn a_board_or_item_past_one_page_of_fields_is_refused() {
        let board_ref: BoardRef = "https://github.com/users/me/projects/1".parse().unwrap();
        let pr = json!({ "number": 1, "repository": { "nameWithOwner": "o/r" } });
        let mut node = board_item("i1", pr, vec![]);
        node["fieldValues"]["pageInfo"] = json!({ "hasNextPage": true });
        let canned = Canned::new([page(false, "c1", vec![node])]);
        let err = Sync::new(&canned, board_ref.clone(), "o/r")
            .read()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("item i1 has more than 50 field values"),
            "{err}"
        );
        let mut many = page(false, "c1", vec![]);
        many["owner"]["projectV2"]["fields"]["pageInfo"] = json!({ "hasNextPage": true });
        let canned = Canned::new([many]);
        let err = Sync::new(&canned, board_ref, "o/r")
            .read()
            .unwrap_err()
            .to_string();
        assert!(err.contains("more than 100 fields"), "{err}");
    }

    fn page(has_next: bool, cursor: &str, items: Vec<Json>) -> Json {
        json!({
            "rateLimit": { "cost": 1, "remaining": 4990 },
            "owner": { "projectV2": {
                "id": "board",
                "title": "Review queue",
                "fields": { "nodes": [
                    { "id": "f-title", "name": "Title", "dataType": "TITLE" },
                    { "id": "f-lane", "name": "Lane", "dataType": "SINGLE_SELECT",
                      "options": [{ "id": "o-fast", "name": "fast" }] },
                    {}
                ] },
                "items": {
                    "pageInfo": { "hasNextPage": has_next, "endCursor": cursor },
                    "nodes": items
                }
            } }
        })
    }

    fn board_item(id: &str, content: Json, values: Vec<Json>) -> Json {
        json!({ "id": id, "isArchived": false, "content": content,
                "fieldValues": { "nodes": values } })
    }

    #[test]
    fn a_board_is_read_page_by_page() {
        let pr =
            |n: u64, repo: &str| json!({ "number": n, "repository": { "nameWithOwner": repo } });
        let canned = Canned::new([
            page(
                true,
                "c1",
                vec![board_item(
                    "i1",
                    pr(1, "o/r"),
                    vec![
                        json!({ "text": "One", "field": { "name": "Title" } }),
                        json!({ "name": "fast", "field": { "name": "Lane" } }),
                        json!({ "number": 2.5, "field": { "name": "Review hours" } }),
                        json!({}),
                    ],
                )],
            ),
            page(
                false,
                "c2",
                vec![
                    board_item("i2", pr(2, "other/repo"), vec![]),
                    // A draft issue has no repository.
                    board_item("i3", json!({}), vec![]),
                ],
            ),
        ]);
        let board: BoardRef = "https://github.com/users/me/projects/1".parse().unwrap();
        let sync = Sync::new(&canned, board, "o/r");
        let board = sync.read().unwrap();
        assert_eq!(
            (board.id.as_str(), board.title.as_str()),
            ("board", "Review queue")
        );
        assert_eq!(board.fields["Lane"].options["fast"], "o-fast");
        assert_eq!(
            board.items.iter().map(|i| i.number).collect::<Vec<_>>(),
            [Some(1), None, None]
        );
        assert_eq!(board.items[0].values[LANE], choice("fast"));
        assert_eq!(board.items[0].values[HOURS], Value::Number(2.5));
        let asked = canned.asked.borrow();
        assert!(asked[0].0.contains("owner: user(login: $login)"));
        assert_eq!(asked[0].1["after"], Json::Null);
        assert_eq!(asked[1].1["after"], "c1");
        assert_eq!(sync.usage(), (2, Some(4990), 2));
    }

    #[test]
    fn a_sync_adds_then_writes_by_item_id_and_archives() {
        let mut board = Board {
            id: "board".into(),
            fields: fields(),
            items: vec![item(2, false, &[(LANE, choice("fast"))])],
            ..Board::default()
        };
        let plan = Plan {
            add: vec![1, 5],
            write: vec![
                Write {
                    number: 1,
                    field: LANE,
                    value: Some(choice("careful")),
                },
                Write {
                    number: 1,
                    field: PLACE,
                    value: Some(Value::Number(4.0)),
                },
                Write {
                    number: 5,
                    field: LANE,
                    value: Some(choice("fast")),
                },
            ],
            archive: vec![2],
            ..Plan::default()
        };
        let canned = Canned::new([
            // #5 no longer exists.
            json!({ "repository": { "n1": { "id": "PR_1" }, "n5": null } }),
            json!({ "m0": { "item": { "id": "item-1", "isArchived": true } } }),
            json!({ "m0": { "clientMutationId": null } }),
            json!({ "m0": {}, "m1": {} }),
            json!({ "m0": {} }),
        ]);
        let board_ref: BoardRef = "https://github.com/users/me/projects/1".parse().unwrap();
        let sync = Sync::new(&canned, board_ref, "o/r");
        let applied = sync.apply(&mut board, &plan).unwrap();
        assert_eq!(
            applied,
            Applied {
                added: 1,
                unarchived: 1,
                written: 2,
                archived: 1,
                missing: 1,
                ..Applied::default()
            }
        );
        let asked = canned.asked.borrow();
        assert!(asked[0].0.contains("n1: pullRequest(number: 1) { id }"));
        assert_eq!(asked[0].1, json!({ "owner": "o", "name": "r" }));
        assert!(asked[1].0.contains("m0: addProjectV2ItemById(input: $a0)"));
        assert_eq!(
            asked[1].1["a0"],
            json!({ "projectId": "board", "contentId": "PR_1" })
        );
        // The added item was archived, so it is brought back.
        assert!(asked[2].0.contains("unarchiveProjectV2Item"));
        assert_eq!(asked[2].1["a0"]["itemId"], "item-1");
        assert!(asked[3].0.starts_with(
            "mutation($a0: UpdateProjectV2ItemFieldValueInput!, \
             $a1: UpdateProjectV2ItemFieldValueInput!)"
        ));
        assert_eq!(
            asked[3].1,
            json!({
                "a0": { "projectId": "board", "itemId": "item-1", "fieldId": "field-Lane",
                        "value": { "singleSelectOptionId": "opt-careful" } },
                "a1": { "projectId": "board", "itemId": "item-1", "fieldId": "field-Place",
                        "value": { "number": 4.0 } },
            })
        );
        assert!(asked[4].0.contains("archiveProjectV2Item"));
        assert_eq!(asked[4].1["a0"]["itemId"], "item-2");
        assert_eq!(asked.len(), 5);
    }

    #[test]
    fn a_missing_field_is_created_with_its_options() {
        let mut board = Board {
            id: "board".into(),
            ..Board::default()
        };
        let plan = Plan {
            create: vec![TIER],
            ..Plan::default()
        };
        let canned = Canned::new([json!({ "m0": { "projectV2Field": {
            "id": "f-tier", "name": "Risk tier", "dataType": "SINGLE_SELECT",
            "options": [{ "id": "o-low", "name": "low" }, { "id": "o-medium", "name": "medium" },
                        { "id": "o-high", "name": "high" }]
        } } })]);
        let board_ref: BoardRef = "https://github.com/orgs/acme/projects/1".parse().unwrap();
        let sync = Sync::new(&canned, board_ref, "o/r");
        assert_eq!(sync.apply(&mut board, &plan).unwrap().created, 1);
        assert_eq!(board.fields[TIER].options["high"], "o-high");
        let asked = canned.asked.borrow();
        assert_eq!(asked[0].1["a0"]["dataType"], "SINGLE_SELECT");
        assert_eq!(
            asked[0].1["a0"]["singleSelectOptions"][2],
            json!({ "name": "high", "color": "RED", "description": "" })
        );
    }
}
