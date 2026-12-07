//! Principle checks (M1 step 11): what an open change does that a change
//! usually shouldn't, each with the evidence to put to its author. They are
//! what a stage 2 comment on the pull request will say.
//!
//! - *Fixes a closed issue:* an issue it claims to fix is closed, so the
//!   change may no longer be needed, or should name another issue. A claim
//!   is a closing reference, or a fixing keyword before the number (see
//!   [`Finder::claims`](crate::fixes::Finder::claims)): a title that only
//!   names an issue, "Follow-up to #12", claims nothing. Only an issue the
//!   snapshot has can be known to be closed. `snapshot` fetches the closed
//!   issues open changes close, but not those only their text names, which
//!   may be pull requests: on Candle, one closed issue is missed this way.
//! - *Duplicates an open change* opened before it (see
//!   [`workgraph::duplicates`](crate::workgraph::duplicates)). The earlier
//!   one is not flagged: when it was opened, there was nothing to
//!   duplicate.
//! - *Adds an end point and edits others:* a change of an `adds` type (a
//!   new model, a new backend) also edits end points it doesn't add, as
//!   #3458 adds Qwen3-Embedding and edits five Gemma 4 files. An addition
//!   is reviewed as self-contained, and edits elsewhere are a change of
//!   their own.
//! - *Copies existing code:* it adds items like code in another file at
//!   the revision (see [`crate::repeats::ChangeCopies`]), which one shared
//!   version could serve, as a new model's `RotaryEmbedding` is like thirty
//!   others. Moving code isn't copying it, nor is adding a shared version
//!   that replaces copies.
//! - *Too large for one review:* more effective lines than one review
//!   covers (`[size] one_review`). Reviewers find fewer defects past about
//!   400 lines, or an hour, at a time (SmartBear's study of code review at
//!   Cisco). A stacked change counts its own commits.

use std::collections::{BTreeSet, HashMap};

use jiff::Timestamp;
use serde::Serialize;

use crate::classify::{Classification, Classifier, Touch};
use crate::fixes::{Fix, How};
use crate::model::{Item, ItemKind, ItemState};
use crate::repeats::{Added, Repeats};
use crate::scores::Size;
use crate::workgraph::Duplicate;

/// A check a change breaks, with its evidence.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "check", rename_all = "kebab-case")]
pub enum Check {
    /// It fixes these issues, which are closed.
    FixesClosed { issues: Vec<ClosedIssue> },
    /// It duplicates these open changes, opened before it.
    Duplicates { earlier: Vec<u64> },
    /// It adds these end points, and edits others.
    EditsOthers {
        adds: Vec<String>,
        edits: Vec<Edited>,
    },
    /// It adds these items, copies of code at the revision.
    CopiesCode { copies: Vec<Added> },
    /// It has more effective lines than one review covers.
    TooLarge {
        effective: f64,
        hours: f64,
        one_review: f64,
    },
}

/// A closed issue a change fixes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClosedIssue {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub closed_at: Option<Timestamp>,
    /// Why, as the source says: `completed`, `not_planned`, `duplicate`.
    pub reason: Option<String>,
    /// How the change says it fixes it.
    pub how: How,
}

/// An end point an addition edits, and the files it changes there: none
/// when it only moves files out of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Edited {
    pub kind: String,
    pub endpoint: String,
    pub files: Vec<String>,
}

/// Each check by name, in the order a report lists them: those that
/// most likely mean a change can be closed first.
pub const NAMES: [&str; 5] = [
    "fixes-closed",
    "duplicates",
    "edits-others",
    "copies-code",
    "too-large",
];

impl Check {
    /// Its name in [`NAMES`], which JSON, CSV and the page use.
    pub fn name(&self) -> &'static str {
        match self {
            Check::FixesClosed { .. } => NAMES[0],
            Check::Duplicates { .. } => NAMES[1],
            Check::EditsOthers { .. } => NAMES[2],
            Check::CopiesCode { .. } => NAMES[3],
            Check::TooLarge { .. } => NAMES[4],
        }
    }
}

/// What a check asks of a change, said of one that breaks it.
pub fn title(name: &str) -> &'static str {
    match name {
        "fixes-closed" => "fixes a closed issue",
        "duplicates" => "duplicates an open pull request",
        "edits-others" => "adds an end point and edits others",
        "copies-code" => "copies existing code",
        "too-large" => "too large for one review",
        _ => "",
    }
}

/// A change to check, with what the report found about it.
pub struct Subject<'a> {
    pub item: &'a Item,
    pub classification: &'a Classification,
    /// The issues it claims to fix.
    pub claims: &'a [Fix],
    pub size: &'a Size,
}

/// What the checks compare a change with.
pub struct Checker<'a> {
    pub repo: &'a str,
    pub classifier: &'a Classifier,
    pub one_review: f64,
    /// Duplicate pairs among the open changes.
    pub duplicates: &'a [Duplicate],
    /// Stored changes and issues, by number.
    pub changes: &'a HashMap<u64, &'a Item>,
    pub issues: &'a HashMap<u64, &'a Item>,
    /// The repeated code, with what changes do to it.
    pub repeats: &'a Repeats,
}

impl Checker<'_> {
    /// Every check the change breaks, in the order of [`NAMES`]. A change
    /// that isn't open breaks none: the checks are for one that can still
    /// change.
    pub fn check(&self, subject: &Subject) -> Vec<Check> {
        if subject.item.state != ItemState::Open {
            return Vec::new();
        }
        [
            fixes_closed(subject.claims, self.repo, |n| self.issues.get(&n).copied()),
            duplicates(subject.item, self.duplicates, |n| {
                self.changes.get(&n).copied()
            }),
            edits_others(self.classifier, subject.item, subject.classification),
            copies_code(subject.item.number, self.repeats),
            too_large(subject.size, self.one_review),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

/// The issues of `repo` among `fixes` that `issue` says are closed.
pub fn fixes_closed<'a>(
    fixes: &[Fix],
    repo: &str,
    issue: impl Fn(u64) -> Option<&'a Item>,
) -> Option<Check> {
    let issues: Vec<ClosedIssue> = fixes
        .iter()
        .filter(|fix| fix.issue.repo == repo)
        .filter_map(|fix| {
            let issue = issue(fix.issue.number)?;
            (issue.kind == ItemKind::Issue && issue.state != ItemState::Open).then(|| ClosedIssue {
                number: issue.number,
                title: issue.title.clone(),
                url: issue.url.clone(),
                closed_at: issue.closed_at,
                reason: issue.state_reason.clone(),
                how: fix.how,
            })
        })
        .collect();
    (!issues.is_empty()).then_some(Check::FixesClosed { issues })
}

/// The open changes `item` duplicates that were opened before it, by
/// number. Two opened in the same second go by number.
pub fn duplicates<'a>(
    item: &Item,
    duplicates: &[Duplicate],
    change: impl Fn(u64) -> Option<&'a Item>,
) -> Option<Check> {
    let earlier: BTreeSet<u64> = duplicates
        .iter()
        .filter_map(|duplicate| match duplicate.pair {
            (a, b) if a == item.number => Some(b),
            (a, b) if b == item.number => Some(a),
            _ => None,
        })
        .filter(|&number| {
            change(number).is_some_and(|other| {
                other.state == ItemState::Open
                    && (other.created_at, other.number) < (item.created_at, item.number)
            })
        })
        .collect();
    (!earlier.is_empty()).then(|| Check::Duplicates {
        earlier: earlier.into_iter().collect(),
    })
}

/// For a change of an `adds` type, the end points it edits besides those
/// it adds. An end point edited only in files the type allows
/// (`allow_edits`) doesn't count.
pub fn edits_others(
    classifier: &Classifier,
    item: &Item,
    classification: &Classification,
) -> Option<Check> {
    let additions: Vec<_> = classification
        .types
        .iter()
        .filter(|t| t.adds.is_some())
        .collect();
    if additions.is_empty() {
        return None;
    }
    let also: BTreeSet<&str> = additions
        .iter()
        .flat_map(|t| t.also_changes.iter().map(String::as_str))
        .collect();
    let listed: Vec<&str> = item.change.as_ref().map_or_else(Vec::new, |change| {
        change.files.iter().map(|f| f.path.as_str()).collect()
    });
    let mut adds = Vec::new();
    let mut edits = Vec::new();
    for (kind, endpoints) in &classification.reach.endpoints {
        for (endpoint, touch) in endpoints {
            if *touch == Touch::Adds {
                adds.push(endpoint.clone());
                continue;
            }
            let within = |path: &str| classifier.endpoint_in(kind, path) == Some(endpoint.as_str());
            let files: Vec<String> = also
                .iter()
                .filter(|path| within(path))
                .map(|path| path.to_string())
                .collect();
            // Files there, none of them also changed: only allowed edits.
            if files.is_empty() && listed.iter().any(|path| within(path)) {
                continue;
            }
            edits.push(Edited {
                kind: kind.clone(),
                endpoint: endpoint.clone(),
                files,
            });
        }
    }
    (!adds.is_empty() && !edits.is_empty()).then_some(Check::EditsOthers { adds, edits })
}

/// The items change `number` adds that copy code at the revision.
pub fn copies_code(number: u64, repeats: &Repeats) -> Option<Check> {
    let copies = repeats.of(number).map_or(&[][..], |c| c.adds.as_slice());
    (!copies.is_empty()).then(|| Check::CopiesCode {
        copies: copies.to_vec(),
    })
}

/// Whether `size` is more than one review covers.
pub fn too_large(size: &Size, one_review: f64) -> Option<Check> {
    (size.effective > one_review).then_some(Check::TooLarge {
        effective: size.effective,
        hours: size.hours,
        one_review,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::Config;
    use crate::model::{Change, ChangedFile, FileStatus, ItemRef};
    use crate::repo::Tree;

    const CONFIG: &str = r#"
        [repository]
        owner = "o"
        name = "n"

        [endpoints.models]
        paths = ["models/*"]
        exclude = ["models/mod.rs"]
        [endpoints.examples]
        paths = ["examples/*"]

        [[types.model-add]]
        adds = "models"
        allow_edits = ["models/mod.rs", "examples/llama/README.md"]
        [[types.model-change]]
        match = "all"
        files = "existing"
        paths = ["models/**", "examples/**"]
    "#;

    fn classifier() -> Classifier {
        let tree = Tree::from_files([
            "examples/llama/README.md",
            "examples/llama/main.rs",
            "models/gemma/mod.rs",
            "models/llama.rs",
            "models/mod.rs",
        ]);
        Classifier::new(&Config::parse(CONFIG).unwrap(), tree).unwrap()
    }

    fn at(day: u32) -> Timestamp {
        format!("2026-06-{day:02}T00:00:00Z").parse().unwrap()
    }

    fn item(number: u64, kind: ItemKind, state: ItemState, created: u32) -> Item {
        Item {
            repo: "o/n".into(),
            number,
            kind,
            url: format!("https://github.com/o/n/issues/{number}"),
            title: format!("item {number}"),
            body: String::new(),
            author: None,
            state,
            state_reason: None,
            created_at: at(created),
            updated_at: at(created),
            closed_at: None,
            labels: Vec::new(),
            thumbs_up: 0,
            comment_count: 0,
            change: None,
        }
    }

    fn change(number: u64, created: u32, files: &[(&str, FileStatus)]) -> Item {
        Item {
            change: Some(Change {
                draft: false,
                merged_at: None,
                base_ref: "main".into(),
                base_sha: String::new(),
                head_ref: "pr".into(),
                head_sha: String::new(),
                head_repo: None,
                additions: 0,
                deletions: 0,
                file_count: files.len() as u64,
                commit_count: 1,
                files: files
                    .iter()
                    .map(|&(path, status)| ChangedFile {
                        path: path.into(),
                        status,
                        additions: 1,
                        deletions: 0,
                    })
                    .collect(),
                commits: Vec::new(),
                closes: Vec::new(),
            }),
            ..item(number, ItemKind::Change, ItemState::Open, created)
        }
    }

    fn fix(repo: &str, number: u64, how: How) -> Fix {
        Fix {
            issue: ItemRef {
                repo: repo.into(),
                number,
            },
            how,
        }
    }

    fn size(effective: f64) -> Size {
        Size {
            effective,
            classes: BTreeMap::new(),
            hours: effective / 400.0,
        }
    }

    use FileStatus::{Added, Modified, Renamed};

    #[test]
    fn a_fixed_issue_counts_only_when_it_is_known_and_closed() {
        let closed = Item {
            closed_at: Some(at(30)),
            state_reason: Some("not_planned".into()),
            ..item(10, ItemKind::Issue, ItemState::Closed, 1)
        };
        let open = item(11, ItemKind::Issue, ItemState::Open, 1);
        // A change in the issue's place can't be a closed issue.
        let pr = item(12, ItemKind::Change, ItemState::Merged, 1);
        let known = [closed, open, pr];
        let lookup = |n: u64| known.iter().find(|i| i.number == n);
        let fixes = [
            fix("o/n", 10, How::Body),
            fix("o/n", 11, How::Closes),
            fix("o/n", 12, How::Closes),
            // Not in the snapshot: its state is unknown.
            fix("o/n", 13, How::Closes),
            fix("other/repo", 10, How::Closes),
        ];
        let Some(Check::FixesClosed { issues }) = fixes_closed(&fixes, "o/n", lookup) else {
            panic!("no check");
        };
        assert_eq!(
            issues,
            [ClosedIssue {
                number: 10,
                title: "item 10".into(),
                url: "https://github.com/o/n/issues/10".into(),
                closed_at: Some(at(30)),
                reason: Some("not_planned".into()),
                how: How::Body,
            }]
        );
        assert_eq!(fixes_closed(&fixes[1..], "o/n", lookup), None);
    }

    #[test]
    fn only_the_later_of_a_duplicate_pair_duplicates_the_other() {
        let changes = [
            change(1, 1, &[]),
            change(2, 5, &[]),
            change(3, 9, &[]),
            Item {
                state: ItemState::Closed,
                ..change(4, 2, &[])
            },
        ];
        let lookup = |n: u64| changes.iter().find(|i| i.number == n);
        let pair = |a, b| Duplicate {
            pair: (a, b),
            evidence: Vec::new(),
        };
        let pairs = [pair(1, 3), pair(2, 3), pair(1, 2), pair(3, 4), pair(4, 9)];
        assert_eq!(duplicates(&changes[0], &pairs, lookup), None);
        assert_eq!(
            duplicates(&changes[1], &pairs, lookup),
            Some(Check::Duplicates { earlier: vec![1] })
        );
        // #4 came first but is closed.
        assert_eq!(
            duplicates(&changes[2], &pairs, lookup),
            Some(Check::Duplicates {
                earlier: vec![1, 2]
            })
        );
        // Opened in the same second, the higher number is the later.
        let twins = [change(5, 3, &[]), change(6, 3, &[])];
        let lookup = |n: u64| twins.iter().find(|i| i.number == n);
        let pairs = [pair(5, 6)];
        assert_eq!(duplicates(&twins[0], &pairs, lookup), None);
        assert_eq!(
            duplicates(&twins[1], &pairs, lookup),
            Some(Check::Duplicates { earlier: vec![5] })
        );
    }

    #[test]
    fn an_addition_that_edits_another_end_point_breaks_its_check() {
        let classifier = classifier();
        let check = |item: &Item| edits_others(&classifier, item, &classifier.classify(item));
        // Adding a model with its example, and registering it, is one thing.
        let alone = change(
            1,
            1,
            &[
                ("models/qwen.rs", Added),
                ("examples/qwen/main.rs", Added),
                ("models/mod.rs", Modified),
            ],
        );
        assert_eq!(check(&alone), None);
        // So is an allowed edit to another end point.
        let allowed = change(
            1,
            1,
            &[
                ("models/qwen.rs", Added),
                ("examples/llama/README.md", Modified),
            ],
        );
        assert_eq!(check(&allowed), None);
        let stray = change(
            1,
            1,
            &[
                ("models/qwen.rs", Added),
                ("models/gemma/mod.rs", Modified),
                ("models/gemma/text.rs", Added),
                ("examples/llama/main.rs", Modified),
                ("examples/llama/README.md", Modified),
            ],
        );
        assert_eq!(
            check(&stray),
            Some(Check::EditsOthers {
                adds: vec!["models/qwen.rs".into()],
                edits: vec![
                    Edited {
                        kind: "examples".into(),
                        endpoint: "examples/llama".into(),
                        files: vec!["examples/llama/main.rs".into()],
                    },
                    Edited {
                        kind: "models".into(),
                        endpoint: "models/gemma".into(),
                        files: vec!["models/gemma/mod.rs".into(), "models/gemma/text.rs".into()],
                    },
                ],
            })
        );
        // Editing end points without adding one is no addition.
        let edits = change(1, 1, &[("models/gemma/mod.rs", Modified)]);
        assert_eq!(check(&edits), None);
    }

    #[test]
    fn an_allowed_edit_counts_for_every_kind_its_end_point_is_of() {
        // `models/vit` is an end point of both kinds.
        let config = Config::parse(
            r#"
            [repository]
            owner = "o"
            name = "n"
            [endpoints.models]
            paths = ["models/*"]
            [endpoints.vision]
            paths = ["models/vit"]
            [[types.model-add]]
            adds = "models"
            allow_edits = ["models/vit/a.rs"]
            "#,
        )
        .unwrap();
        let tree = Tree::from_files(["models/vit/a.rs", "models/llama.rs"]);
        let classifier = Classifier::new(&config, tree).unwrap();
        let item = change(
            1,
            1,
            &[("models/qwen.rs", Added), ("models/vit/a.rs", Modified)],
        );
        let classification = classifier.classify(&item);
        assert_eq!(edits_others(&classifier, &item, &classification), None);
    }

    #[test]
    fn moving_files_out_of_an_end_point_edits_it() {
        let classifier = classifier();
        // Moved into a module of its own, as #3325 moves Gemma's models:
        // the module is new, and the file it was is edited.
        let item = change(1, 1, &[("models/llama/mod.rs", Renamed)]);
        let facts = crate::repo::Facts {
            files: vec![crate::repo::FileFacts {
                path: "models/llama/mod.rs".into(),
                old_path: Some("models/llama.rs".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let classification = classifier.classify_with(&item, Some(&facts));
        let Some(Check::EditsOthers { edits, .. }) =
            edits_others(&classifier, &item, &classification)
        else {
            panic!("no check");
        };
        assert_eq!(
            edits,
            [Edited {
                kind: "models".into(),
                endpoint: "models/llama.rs".into(),
                files: Vec::new(),
            }]
        );
    }

    #[test]
    fn more_than_one_review_covers_is_too_large() {
        assert_eq!(too_large(&size(400.0), 400.0), None);
        assert_eq!(
            too_large(&size(401.0), 400.0),
            Some(Check::TooLarge {
                effective: 401.0,
                hours: 401.0 / 400.0,
                one_review: 400.0
            })
        );
    }

    #[test]
    fn a_change_that_is_not_open_breaks_nothing() {
        let classifier = classifier();
        let closed = Item {
            state: ItemState::Merged,
            ..change(1, 1, &[])
        };
        let changes = HashMap::new();
        let repeats = Repeats::default();
        let checker = Checker {
            repo: "o/n",
            classifier: &classifier,
            one_review: 10.0,
            duplicates: &[],
            changes: &changes,
            issues: &changes,
            repeats: &repeats,
        };
        let classification = classifier.classify(&closed);
        let large = size(400.0);
        let subject = |item| Subject {
            item,
            classification: &classification,
            claims: &[],
            size: &large,
        };
        assert!(checker.check(&subject(&closed)).is_empty());
        let open = change(1, 1, &[]);
        assert_eq!(checker.check(&subject(&open))[0].name(), "too-large");
    }

    #[test]
    fn checks_serialize_with_their_name() {
        let check = Check::Duplicates { earlier: vec![3] };
        assert_eq!(
            serde_json::to_string(&check).unwrap(),
            r#"{"check":"duplicates","earlier":[3]}"#
        );
    }
}
