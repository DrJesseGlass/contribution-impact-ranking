//! M3 steps 2 and 3 against the recorded Candle fixtures: the fields each
//! pull request's item holds, its link to its row of the page among them,
//! and a sync against a board kept in memory, which answers the queries and
//! mutations the sync sends as GitHub would. A second sync writes nothing.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use contribution_impact_ranking::classify::Classifier;
use contribution_impact_ranking::config::Config;
use contribution_impact_ranking::fixtures::{Fixture, GitFixture};
use contribution_impact_ranking::github::Transport;
use contribution_impact_ranking::local::Gathered;
use contribution_impact_ranking::project::{
    self, BoardRef, CHECKS, CLUSTER, FIELDS, HOURS, LANE, PLACE, REPORT, STACK, Sync, TIER, TYPES,
    VOTES, Value, Wanted,
};
use contribution_impact_ranking::repo::Tree;
use contribution_impact_ranking::report::{Inputs, Report};
use contribution_impact_ranking::scores::Scorer;
use contribution_impact_ranking::topics::Topics;
use regex::Regex;
use serde_json::{Value as Json, json};

const REPO: &str = "huggingface/candle";

/// The report of every open pull request in the fixtures.
fn report() -> Report {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = Config::load(&root.join("targets/huggingface-candle.toml")).unwrap();
    let listing =
        std::fs::read_to_string(root.join("tests/fixtures/huggingface-candle-tree.txt")).unwrap();
    let tree = Tree::from_files(listing.lines().filter(|line| !line.starts_with('#')));
    let classifier = Classifier::new(&config, tree).unwrap();
    let scorer = Scorer::new(&config).unwrap();
    let topics = Topics::new(&config, &classifier).unwrap();
    let items = Fixture::load(&root.join("tests/fixtures/huggingface-candle.json")).unwrap();
    let git = GitFixture::load(&root.join("tests/fixtures/huggingface-candle-git.json")).unwrap();
    let gathered = Gathered {
        facts: git.facts,
        unfetched: Vec::new(),
        fetch_error: None,
        moved: Vec::new(),
        unrelated: Vec::new(),
        conflicts: git.conflicts,
        conflicts_error: None,
    };
    Report::build(&Inputs {
        repo: REPO,
        rev: "upstream/main",
        commit: &git.rev,
        synced_at: Some(items.recorded_at),
        classifier: &classifier,
        scorer: &scorer,
        topics: &topics,
        unbatched: &config.lanes.unbatched,
        rank: &config.rank,
        items: &items.items,
        numbers: &[],
        gathered: &gathered,
        repeats: &git.repeats,
        graph: &git.graph,
    })
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

fn values(wanted: &[Wanted], number: u64) -> &BTreeMap<&'static str, Value> {
    &wanted.iter().find(|w| w.number == number).unwrap().values
}

#[test]
fn each_pull_request_holds_its_lane_place_and_evidence() {
    let report = report();
    let wanted = project::wanted(&report, Some("https://someone.github.io/ranking/"));
    assert_eq!(wanted.len(), report.changes.len());
    // Every pull request has a lane, place, tier, votes and hours, and the
    // place is its rank in its lane.
    for want in &wanted {
        let change = report.change(want.number).unwrap();
        assert_eq!(want.values[LANE], Value::Choice(change.lane.name().into()));
        assert_eq!(want.values[PLACE], Value::Number(change.rank as f64));
        assert!(want.values.contains_key(TIER) && want.values.contains_key(VOTES));
        assert!(want.values.contains_key(HOURS));
        // And links to its row of the page.
        assert_eq!(
            want.values[REPORT],
            text(&format!(
                "https://someone.github.io/ranking/#pr-{}",
                want.number
            ))
        );
    }
    // Without a page, no link.
    let unlinked = project::wanted(&report, None);
    assert!(unlinked.iter().all(|w| !w.values.contains_key(REPORT)));
    assert_eq!(
        project::row_link("https://someone.github.io/ranking", 7),
        "https://someone.github.io/ranking/#pr-7"
    );
    assert_eq!(
        project::row_link("https://someone.example/ranking/index.html", 7),
        "https://someone.example/ranking/index.html#pr-7"
    );
    // A query is kept, and a fragment replaced.
    assert_eq!(
        project::row_link("https://someone.example/ranking/?v=2#tab=checks", 7),
        "https://someone.example/ranking/?v=2#pr-7"
    );
    assert_eq!(
        project::row_link("https://someone.example/ranking/index.html?v=2", 7),
        "https://someone.example/ranking/index.html?v=2#pr-7"
    );
    // --page takes only a web page's URL: never an empty one, which would
    // link to GitHub's own paths.
    for page in [
        "https://someone.github.io/ranking/",
        " http://localhost:8765 ",
    ] {
        assert_eq!(project::page_url(page), Ok(page.trim().to_string()));
    }
    for page in [
        "",
        "  ",
        "https://",
        "https:///ranking",
        "someone.github.io/ranking",
        "file:///tmp/index.html",
    ] {
        assert!(project::page_url(page).is_err(), "{page:?}");
    }
    // #3458 adds Qwen3-Embedding and edits Gemma 4.
    let stray = values(&wanted, 3458);
    assert_eq!(stray[TYPES], text("model-add"));
    assert_eq!(
        stray[CHECKS],
        text("adds an end point and edits others, copies existing code, too large for one review")
    );
    assert_eq!(stray[HOURS], Value::Number(1.8));
    // Its own 2 thumbs-up and #344's 37.
    assert_eq!(values(&wanted, 3379)[VOTES], Value::Number(39.0));
    // The stacks: #3668 on four bases, and #3684 on #3682.
    assert_eq!(
        values(&wanted, 3668)[STACK],
        text("on #3664, #3665, #3666, #3667")
    );
    for n in [3664, 3665, 3666, 3667] {
        assert_eq!(values(&wanted, n)[STACK], text("base of #3668"), "#{n}");
    }
    assert_eq!(values(&wanted, 3684)[STACK], text("on #3682"));
    assert_eq!(values(&wanted, 3682)[STACK], text("base of #3684"));
    assert!(!values(&wanted, 3458).contains_key(STACK));
    // A cluster is named by its first member, the same on each.
    let fused = values(&wanted, 4059)[CLUSTER].clone();
    assert_eq!(fused, text("#3526 (5 pull requests)"));
    for n in [3526, 3613, 3724, 3823] {
        assert_eq!(values(&wanted, n)[CLUSTER], fused, "#{n}");
    }
}

/// A board kept in memory, answering the sync's queries and mutations.
#[derive(Default)]
struct Board {
    state: RefCell<State>,
}

/// (id, name, data type, options as (id, name)).
type Field = (String, String, String, Vec<(String, String)>);

#[derive(Default)]
struct State {
    fields: Vec<Field>,
    items: Vec<Item>,
    next: usize,
    /// Mutations applied.
    writes: usize,
    /// Items per page, small enough that the fixtures take several.
    page: usize,
}

struct Item {
    id: String,
    archived: bool,
    /// (repository, number), or none for a draft issue.
    content: Option<(String, u64)>,
    /// By field id: `{"text": ..}`, `{"number": ..}` or
    /// `{"singleSelectOptionId": ..}`.
    values: BTreeMap<String, Json>,
}

impl State {
    fn id(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{prefix}{}", self.next)
    }

    fn field(&self, id: &str) -> Result<&Field> {
        self.fields
            .iter()
            .find(|f| f.0 == id)
            .with_context(|| format!("no field {id}"))
    }

    fn item(&mut self, id: &str) -> Result<&mut Item> {
        self.items
            .iter_mut()
            .find(|i| i.id == id)
            .with_context(|| format!("no item {id}"))
    }

    fn page(&self, after: Option<usize>) -> Json {
        let start = after.unwrap_or(0);
        let end = (start + self.page).min(self.items.len());
        let fields: Vec<Json> = self
            .fields
            .iter()
            .map(|(id, name, data_type, options)| {
                let options: Vec<Json> = options
                    .iter()
                    .map(|(id, name)| json!({ "id": id, "name": name }))
                    .collect();
                json!({ "id": id, "name": name, "dataType": data_type, "options": options })
            })
            .collect();
        let items: Vec<Json> = self.items[start..end]
            .iter()
            .map(|item| {
                let content = match &item.content {
                    Some((repo, number)) => {
                        json!({ "number": number, "repository": { "nameWithOwner": repo } })
                    }
                    None => json!({}),
                };
                let mut values = vec![json!({ "text": "a title", "field": { "name": "Title" } })];
                for (field, value) in &item.values {
                    let (_, name, _, options) = self.field(field).unwrap();
                    let mut value = value.clone();
                    if let Some(option) = value.get("singleSelectOptionId").cloned() {
                        let (_, option) = options.iter().find(|o| o.0 == option).unwrap();
                        value = json!({ "name": option });
                    }
                    value["field"] = json!({ "name": name });
                    values.push(value);
                }
                json!({ "id": item.id, "isArchived": item.archived, "content": content,
                        "fieldValues": { "nodes": values } })
            })
            .collect();
        json!({
            "rateLimit": { "cost": 1, "remaining": 4999 },
            "owner": { "projectV2": {
                "id": "board", "title": "Candle", "fields": { "nodes": fields },
                "items": {
                    "pageInfo": { "hasNextPage": end < self.items.len(), "endCursor": end.to_string() },
                    "nodes": items
                }
            } }
        })
    }

    fn mutate(&mut self, name: &str, input: &Json) -> Result<Json> {
        assert_eq!(input["projectId"], "board");
        self.writes += 1;
        let item = || input["itemId"].as_str().unwrap().to_string();
        Ok(match name {
            "createProjectV2Field" => {
                let id = self.id("field-");
                let mut options = Vec::new();
                for option in input["singleSelectOptions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    options.push((self.id("option-"), option["name"].as_str().unwrap().into()));
                }
                let field = (
                    id,
                    input["name"].as_str().unwrap().to_string(),
                    input["dataType"].as_str().unwrap().to_string(),
                    options,
                );
                self.fields.push(field.clone());
                let options: Vec<Json> = field
                    .3
                    .iter()
                    .map(|(id, name)| json!({ "id": id, "name": name }))
                    .collect();
                json!({ "projectV2Field": { "id": field.0, "name": field.1,
                                            "dataType": field.2, "options": options } })
            }
            "addProjectV2ItemById" => {
                let content = input["contentId"].as_str().unwrap();
                let number: u64 = content.strip_prefix("PR_").unwrap().parse()?;
                let key = Some((REPO.to_string(), number));
                if let Some(item) = self.items.iter().find(|i| i.content == key) {
                    json!({ "item": { "id": item.id, "isArchived": item.archived } })
                } else {
                    let id = self.id("item-");
                    self.items.push(Item {
                        id: id.clone(),
                        archived: false,
                        content: key,
                        values: BTreeMap::new(),
                    });
                    json!({ "item": { "id": id, "isArchived": false } })
                }
            }
            "updateProjectV2ItemFieldValue" => {
                let field = input["fieldId"].as_str().unwrap().to_string();
                let (_, _, data_type, options) = self.field(&field)?.clone();
                let value = input["value"].clone();
                match data_type.as_str() {
                    "TEXT" => assert!(value["text"].is_string()),
                    "NUMBER" => assert!(value["number"].is_number()),
                    _ => assert!(options.iter().any(|o| o.0 == value["singleSelectOptionId"])),
                }
                self.item(&item())?.values.insert(field, value);
                json!({ "clientMutationId": null })
            }
            "clearProjectV2ItemFieldValue" => {
                let field = input["fieldId"].as_str().unwrap();
                self.item(&item())?.values.remove(field);
                json!({ "clientMutationId": null })
            }
            "archiveProjectV2Item" => {
                self.item(&item())?.archived = true;
                json!({ "clientMutationId": null })
            }
            "unarchiveProjectV2Item" => {
                self.item(&item())?.archived = false;
                json!({ "clientMutationId": null })
            }
            other => bail!("unexpected mutation {other}"),
        })
    }
}

impl Transport for &Board {
    fn query(&self, query: &str, variables: &Json) -> Result<Json> {
        let mut state = self.state.borrow_mut();
        if query.starts_with("mutation(") {
            let call = Regex::new(r"m(\d+): (\w+)\(input: \$a(\d+)\)").unwrap();
            let mut data = serde_json::Map::new();
            for c in call.captures_iter(query) {
                let input = &variables[format!("a{}", &c[3])];
                data.insert(format!("m{}", &c[1]), state.mutate(&c[2], input)?);
            }
            return Ok(Json::Object(data));
        }
        if query.contains("projectV2(number: $number)") {
            let after = variables["after"].as_str().map(|a| a.parse().unwrap());
            return Ok(state.page(after));
        }
        if query.contains("repository(owner: $owner, name: $name)") {
            let pr = Regex::new(r"n(\d+): pullRequest\(number: (\d+)\)").unwrap();
            let found: serde_json::Map<String, Json> = pr
                .captures_iter(query)
                .map(|c| {
                    (
                        format!("n{}", &c[1]),
                        json!({ "id": format!("PR_{}", &c[2]) }),
                    )
                })
                .collect();
            return Ok(json!({ "rateLimit": { "cost": 1, "remaining": 4998 },
                              "repository": found }));
        }
        bail!("unexpected query {query}")
    }
}

fn board_ref() -> BoardRef {
    "https://github.com/users/someone/projects/1"
        .parse()
        .unwrap()
}

/// Reads the board, plans and applies; the plan.
fn sync(board: &Board, wanted: &[Wanted]) -> project::Plan {
    let sync = Sync::new(board, board_ref(), REPO);
    let mut read = sync.read().unwrap();
    let plan = project::plan(&read, wanted).unwrap();
    sync.apply(&mut read, &plan).unwrap();
    plan
}

#[test]
fn a_sync_fills_an_empty_board_and_a_second_writes_nothing() {
    let report = report();
    let wanted = project::wanted(&report, Some("https://someone.github.io/ranking/"));
    let board = Board::default();
    {
        let mut state = board.state.borrow_mut();
        state.page = 20;
        // A draft issue and a closed pull request someone put there.
        for (id, content) in [("draft", None), ("old", Some((REPO.to_string(), 2000)))] {
            state.items.push(Item {
                id: id.into(),
                archived: false,
                content,
                values: BTreeMap::new(),
            });
        }
    }
    let first = sync(&board, &wanted);
    // Every field, and the link.
    assert_eq!(first.create.len(), FIELDS.len() + 1);
    assert_eq!(first.add.len(), wanted.len());
    assert_eq!(first.archive, [2000]);
    let written: usize = wanted.iter().map(|w| w.values.len()).sum();
    assert_eq!(first.write.len(), written);
    {
        let state = board.state.borrow();
        assert_eq!(
            state.writes,
            FIELDS.len() + 1 + wanted.len() + written + 1,
            "fields, items, values and one archived"
        );
        // The draft issue is left alone.
        let draft = state.items.iter().find(|i| i.id == "draft").unwrap();
        assert!(!draft.archived && draft.values.is_empty());
    }

    let before = board.state.borrow().writes;
    let second = sync(&board, &wanted);
    assert!(second.is_empty(), "{second:?}");
    assert_eq!(board.state.borrow().writes, before);

    // #3458 closes, and #3668 moves up a place: one archived, one written.
    let mut next: Vec<Wanted> = wanted
        .iter()
        .filter(|w| w.number != 3458)
        .cloned()
        .collect();
    let head = next.iter_mut().find(|w| w.number == 3668).unwrap();
    let Value::Number(place) = head.values[PLACE] else {
        panic!("place is a number")
    };
    head.values.insert(PLACE, Value::Number(place - 1.0));
    let third = sync(&board, &next);
    assert_eq!(third.archive, [3458]);
    assert_eq!(third.write.len(), 1);
    assert_eq!(board.state.borrow().writes, before + 2);

    // Reopened, it comes back with its fields as they were.
    let fourth = sync(&board, &wanted);
    assert_eq!(fourth.unarchive, [3458]);
    assert_eq!(fourth.write.len(), 1, "only #3668's place");

    // A sync without the page leaves the links as they are.
    let fifth = sync(&board, &project::wanted(&report, None));
    assert!(fifth.is_empty(), "{fifth:?}");
}
