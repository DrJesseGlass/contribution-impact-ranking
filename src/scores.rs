//! Scores, each kept with its parts: demand (votes, own and through the
//! issues a change fixes), effective size, and the risk tier.
//!
//! A stacked change is judged by its own commits, since its bases are
//! reviewed as changes of their own; any other change by its diff.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use globset::GlobMatcher;
use serde::Serialize;

use crate::classify::{Classification, Classifier};
use crate::config::{self, Config};
use crate::fixes::{Fix, How};
use crate::model::{Item, ItemRef, ItemState};
use crate::repo::Facts;
use crate::workgraph::Stack;

/// Thumbs-up on a change and on the issues it fixes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Votes {
    pub own: u64,
    pub through: Vec<Inherited>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Inherited {
    pub issue: ItemRef,
    pub how: How,
    /// The issue's thumbs-up; none when it isn't open, or isn't known.
    pub votes: Option<u64>,
}

impl Votes {
    pub fn total(&self) -> u64 {
        self.own + self.inherited()
    }

    pub fn inherited(&self) -> u64 {
        self.through.iter().filter_map(|i| i.votes).sum()
    }
}

/// The votes `item` has and inherits through `fixes`, looking each issue
/// up with `issue`. A closed issue passes on nothing.
pub fn votes<'a>(
    item: &Item,
    fixes: &[Fix],
    issue: impl Fn(&ItemRef) -> Option<&'a Item>,
) -> Votes {
    let through = fixes
        .iter()
        .map(|fix| Inherited {
            issue: fix.issue.clone(),
            how: fix.how,
            votes: issue(&fix.issue)
                .filter(|issue| issue.state == ItemState::Open)
                .map(|issue| issue.thumbs_up),
        })
        .collect();
    Votes {
        own: item.thumbs_up,
        through,
    }
}

/// What a change is judged by: lines changed per path, for a stacked
/// change in its own commits, each file at most what its diff changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Own {
    pub files: BTreeMap<String, u64>,
    pub own_commits: bool,
    /// The source listed fewer files than the change has.
    pub partial: bool,
}

impl Own {
    pub fn of(item: &Item, stack: Option<&Stack>) -> Self {
        if let Some(stack) = stack {
            // Its own commits' lines, summed, count a line changed twice
            // twice, as a long-lived branch that reworks a file does: on
            // Mathlib, 1.6 million lines in the stacks of 2026-12-09, where
            // their diffs change 0.24 million of them. Its diff counts each
            // once, but holds its bases' work too, so a file counts the
            // less of the two. A file the diff doesn't list, its commits
            // changed and changed back, unless the source listed only some.
            let change = item.change.as_ref();
            let listed: BTreeMap<&str, u64> = change
                .into_iter()
                .flat_map(|c| &c.files)
                .map(|f| (f.path.as_str(), f.additions + f.deletions))
                .collect();
            let complete =
                change.is_some_and(|c| !c.files.is_empty() && c.files.len() as u64 >= c.file_count);
            let files = stack
                .files
                .iter()
                .filter_map(|(path, &lines)| match listed.get(path.as_str()) {
                    Some(&diff) => Some((path.clone(), lines.min(diff))),
                    None if complete => None,
                    None => Some((path.clone(), lines)),
                })
                .collect();
            return Self {
                files,
                own_commits: true,
                partial: false,
            };
        }
        let mut files = BTreeMap::new();
        let mut partial = false;
        if let Some(change) = &item.change {
            for file in &change.files {
                *files.entry(file.path.clone()).or_default() += file.additions + file.deletions;
            }
            partial = (change.files.len() as u64) < change.file_count;
        }
        Self {
            files,
            own_commits: false,
            partial,
        }
    }
}

/// Lines changed, each weighted by its file's class.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Size {
    pub effective: f64,
    /// Lines by class, source included, with each class's weight: in
    /// JSON, `[lines, weight]`.
    pub classes: BTreeMap<&'static str, (u64, f64)>,
    pub hours: f64,
}

pub const SOURCE: &str = "source";

pub struct Scorer {
    classes: Vec<(&'static str, f64, Vec<GlobMatcher>)>,
    lines_per_hour: f64,
    one_review: f64,
    careful: Vec<GlobMatcher>,
    /// The careful files' patterns, as the config gives them.
    careful_patterns: Vec<String>,
    /// The tests class's paths: a change to any file there has tests,
    /// whatever class weighs it.
    tests: Vec<GlobMatcher>,
    wide: f64,
    small: u64,
    low_types: BTreeSet<String>,
    depended_on: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Low,
    Medium,
    High,
}

impl Tier {
    pub fn name(self) -> &'static str {
        match self {
            Tier::Low => "low",
            Tier::Medium => "medium",
            Tier::High => "high",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Risk {
    pub tier: Tier,
    /// What set the tier: for high, everything that makes it high; for
    /// medium, everything that keeps it from low.
    pub reasons: Vec<Reason>,
    /// High, lowered to medium by tests and little shared source.
    pub lowered: bool,
    /// Effective lines of source that other code depends on: in no end
    /// point (and not registering an addition), in an end point of a kind
    /// others run on, or in a careful file.
    pub shared_source: f64,
    pub tests: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// High: changes files the config marks careful.
    Careful(Vec<String>),
    /// High: edits this many of a kind's end points.
    Wide {
        kind: String,
        edited: usize,
        of: usize,
    },
    /// Low: only adds end points of this kind (and registers them).
    OnlyAdds(String),
    /// Low: has only these types.
    OnlyTypes(Vec<String>),
    /// Low: edits at most one end point and no shared source.
    Contained,
    /// Medium: edits shared source.
    SharedSource,
    /// Medium: edits this many end points.
    Several(usize),
    /// Medium: edits an end point of this kind, which other code runs on.
    RunsOn(String),
}

impl Scorer {
    pub fn new(config: &Config) -> Result<Self> {
        let classes = config
            .size
            .classes()
            .map(|(name, class)| Ok((name, class.weight, config::globs(&class.paths)?)))
            .collect::<Result<_>>()?;
        Ok(Self {
            classes,
            lines_per_hour: config.size.lines_per_hour,
            one_review: config.size.one_review,
            careful: config::globs(&config.risk.careful)?,
            careful_patterns: config.risk.careful.clone(),
            tests: match &config.size.tests {
                Some(class) => config::globs(&class.paths)?,
                None => Vec::new(),
            },
            wide: config.risk.wide,
            small: config.risk.small,
            low_types: config.risk.low_types.iter().cloned().collect(),
            depended_on: config.risk.depended_on.iter().cloned().collect(),
        })
    }

    /// Effective lines one review covers (`[size] one_review`).
    pub fn one_review(&self) -> f64 {
        self.one_review
    }

    /// The careful files' patterns (`[risk] careful`).
    pub fn careful(&self) -> &[String] {
        &self.careful_patterns
    }

    /// The share of a kind's end points, and how many lines of shared
    /// source, that make a change high risk and keep it so
    /// (`[risk] wide` and `small`).
    pub fn wide_and_small(&self) -> (f64, u64) {
        (self.wide, self.small)
    }

    /// The types that alone make a change low risk (`[risk] low_types`).
    pub fn low_types(&self) -> impl Iterator<Item = &str> {
        self.low_types.iter().map(String::as_str)
    }

    /// The end point kinds other code runs on (`[risk] depended_on`).
    pub fn depended_on(&self) -> impl Iterator<Item = &str> {
        self.depended_on.iter().map(String::as_str)
    }

    /// Effective lines an hour of review covers (`[size] lines_per_hour`).
    pub fn lines_per_hour(&self) -> f64 {
        self.lines_per_hour
    }

    /// Whether `path` is in the tests class (`[size.tests]`).
    pub fn is_test(&self, path: &str) -> bool {
        config::matches_within(&self.tests, path)
    }

    /// The classes `path` is in, whatever their weight.
    pub fn classes_of<'a>(&'a self, path: &'a str) -> impl Iterator<Item = &'static str> + 'a {
        self.classes
            .iter()
            .filter(move |(_, _, paths)| config::matches_within(paths, path))
            .map(|&(name, _, _)| name)
    }

    /// The class of `path` and its weight: of the classes it is in, the one
    /// that weighs least, and otherwise source.
    pub fn class_of(&self, path: &str) -> (&'static str, f64) {
        self.classes
            .iter()
            .filter(|(_, _, paths)| config::matches_within(paths, path))
            .map(|&(name, weight, _)| (name, weight))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or((SOURCE, 1.0))
    }

    pub fn size(&self, own: &Own) -> Size {
        let mut classes: BTreeMap<&'static str, (u64, f64)> = BTreeMap::new();
        let mut effective = 0.0;
        for (path, &lines) in &own.files {
            let (class, weight) = self.class_of(path);
            let entry = classes.entry(class).or_insert((0, weight));
            entry.0 += lines;
            effective += lines as f64 * weight;
        }
        Size {
            effective,
            classes,
            hours: effective / self.lines_per_hour,
        }
    }

    /// The risk tier of a change with these own changes and this
    /// classification. `facts` add where renamed files came from, which
    /// the change edits too, and tests found in Rust test modules. They
    /// describe the whole diff, so a stacked change, judged by its own
    /// commits, goes without them.
    pub fn risk(
        &self,
        classifier: &Classifier,
        own: &Own,
        classification: &Classification,
        facts: Option<&Facts>,
    ) -> Risk {
        // What an addition may also change to register itself: the files
        // in no end point it doesn't report as also changed.
        let registered: BTreeSet<&str> = classification
            .types
            .iter()
            .filter(|t| t.adds.is_some())
            .flat_map(|t| {
                own.files.keys().filter(|path| {
                    classifier.endpoint_of(path).is_none()
                        && !t.also_changes.iter().any(|also| also == *path)
                })
            })
            .map(String::as_str)
            .collect();
        let mut shared_source = 0.0;
        let mut edited: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let mut careful = Vec::new();
        let mut tests = false;
        let facts = facts.filter(|_| !own.own_commits);
        let renamed_from: BTreeMap<&str, &str> = facts
            .into_iter()
            .flat_map(|facts| &facts.files)
            .filter_map(|file| Some((file.path.as_str(), file.old_path.as_deref()?)))
            .collect();
        for (path, &lines) in &own.files {
            let (class, weight) = self.class_of(path);
            tests |= config::matches_within(&self.tests, path);
            let from = renamed_from.get(path.as_str()).copied();
            let is_careful = std::iter::once(path.as_str())
                .chain(from)
                .any(|path| config::matches_within(&self.careful, path) && classifier.exists(path));
            if let Some((kind, endpoint)) = from.and_then(|from| classifier.endpoint_of(from))
                && classifier.exists(endpoint)
            {
                edited.entry(kind).or_default().insert(endpoint);
            }
            let shared = match classifier.endpoint_of(path) {
                Some((kind, endpoint)) => {
                    let exists = classifier.exists(endpoint);
                    if exists {
                        edited.entry(kind).or_default().insert(endpoint);
                    }
                    exists && self.depended_on.contains(kind)
                }
                None => !registered.contains(path.as_str()),
            };
            if class == SOURCE && (shared || is_careful) {
                shared_source += lines as f64 * weight;
            }
            if is_careful {
                careful.push(path.clone());
            }
        }
        tests |= facts.is_some_and(|facts| {
            facts.files.iter().any(|file| {
                own.files.contains_key(&file.path)
                    && file
                        .items
                        .iter()
                        .any(|item| item.split("::").any(|part| part == "tests"))
            })
        });

        let mut high = Vec::new();
        if !careful.is_empty() {
            high.push(Reason::Careful(careful));
        }
        let counts = classifier.counts();
        for (kind, endpoints) in &edited {
            let of = counts.get(kind).copied().unwrap_or(0);
            let needed = ((of as f64 * self.wide).ceil() as usize).max(3);
            if endpoints.len() >= needed {
                high.push(Reason::Wide {
                    kind: kind.to_string(),
                    edited: endpoints.len(),
                    of,
                });
            }
        }
        let risk = |tier, reasons, lowered| Risk {
            tier,
            reasons,
            lowered,
            shared_source,
            tests,
        };
        if !high.is_empty() {
            let lowered = tests && shared_source <= self.small as f64;
            let tier = if lowered { Tier::Medium } else { Tier::High };
            return risk(tier, high, lowered);
        }
        let types = &classification.types;
        // Renaming files out of an end point edits it, which the source's
        // file list doesn't show.
        let only_adds = types
            .iter()
            .filter(|t| t.also_changes.is_empty() && edited.is_empty())
            .find_map(|t| t.adds.clone());
        if let Some(kind) = only_adds {
            return risk(Tier::Low, vec![Reason::OnlyAdds(kind)], false);
        }
        // A low type such as a dependency bump may bring code changes;
        // more than a little is not low.
        let low_types = !types.is_empty() && types.iter().all(|t| self.low_types.contains(&t.name));
        if low_types && shared_source <= self.small as f64 {
            let names = types.iter().map(|t| t.name.clone()).collect();
            return risk(Tier::Low, vec![Reason::OnlyTypes(names)], false);
        }
        let edits: usize = edited.values().map(BTreeSet::len).sum();
        let mut medium = Vec::new();
        if shared_source > 0.0 {
            medium.push(Reason::SharedSource);
        }
        if edits > 1 {
            medium.push(Reason::Several(edits));
        }
        medium.extend(
            edited
                .keys()
                .filter(|kind| self.depended_on.contains(**kind))
                .map(|kind| Reason::RunsOn(kind.to_string())),
        );
        if medium.is_empty() {
            return risk(Tier::Low, vec![Reason::Contained], false);
        }
        risk(Tier::Medium, medium, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Change, ChangedFile, FileStatus, ItemKind};
    use crate::repo::{FileFacts, Tree};

    const CONFIG: &str = r#"
        [repository]
        owner = "o"
        name = "n"

        [endpoints.models]
        paths = ["models/*"]
        exclude = ["models/mod.rs"]
        [endpoints.backends]
        paths = ["core/src/*_backend"]

        [[types.autograd]]
        title = '(?i)backward'
        [[types.model-add]]
        adds = "models"
        allow_edits = ["models/mod.rs"]
        [[types.docs]]
        match = "all"
        paths = ["**/*.md"]
        [[types.infra]]
        match = "any"
        paths = ["**/Cargo.toml"]
        title = '(?i)^bump\b'

        [size]
        lines_per_hour = 100
        [size.tests]
        weight = 0.25
        paths = ["**/tests"]
        [size.examples]
        weight = 0.1
        paths = ["examples"]
        [size.docs]
        weight = 0.5
        paths = ["**/*.md"]

        [risk]
        careful = ["core/src/backprop.rs", "core/src/*_backend/device.rs"]
        wide = 0.1
        small = 20
        low_types = ["docs", "infra"]
        depended_on = ["backends"]
    "#;

    struct Setup {
        classifier: Classifier,
        scorer: Scorer,
    }

    fn setup() -> Setup {
        let config = Config::parse(CONFIG).unwrap();
        let mut files: Vec<String> = (0..20).map(|i| format!("models/m{i}.rs")).collect();
        files.extend(
            [
                "models/mod.rs",
                "core/src/backprop.rs",
                "core/src/lib.rs",
                "core/src/cpu_backend/mod.rs",
                "core/src/cuda_backend/mod.rs",
                "core/src/cuda_backend/device.rs",
                "core/src/metal_backend/mod.rs",
                "core/tests/grad.rs",
                "README.md",
                "Cargo.toml",
                "examples/tests/run.rs",
            ]
            .map(String::from),
        );
        let tree = Tree::from_files(files.iter().map(String::as_str));
        Setup {
            classifier: Classifier::new(&config, tree).unwrap(),
            scorer: Scorer::new(&config).unwrap(),
        }
    }

    fn change(files: &[(&str, FileStatus, u64)]) -> Item {
        let at = "2026-01-01T00:00:00Z".parse().unwrap();
        Item {
            repo: "o/n".into(),
            number: 1,
            kind: ItemKind::Change,
            url: String::new(),
            title: "t".into(),
            body: String::new(),
            author: None,
            state: ItemState::Open,
            state_reason: None,
            created_at: at,
            updated_at: at,
            closed_at: None,
            labels: Vec::new(),
            thumbs_up: 2,
            comment_count: 0,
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
                    .map(|&(path, status, lines)| ChangedFile {
                        path: path.into(),
                        status,
                        additions: lines,
                        deletions: 0,
                    })
                    .collect(),
                commits: Vec::new(),
                closes: Vec::new(),
            }),
        }
    }

    use FileStatus::{Added, Modified};

    impl Setup {
        fn risk(&self, files: &[(&str, FileStatus, u64)]) -> Risk {
            self.risk_with(files, None)
        }

        fn risk_with(&self, files: &[(&str, FileStatus, u64)], facts: Option<&Facts>) -> Risk {
            let item = change(files);
            let classification = self.classifier.classify(&item);
            let own = Own::of(&item, None);
            self.scorer
                .risk(&self.classifier, &own, &classification, facts)
        }
    }

    #[test]
    fn votes_come_from_the_change_and_the_open_issues_it_fixes() {
        let item = change(&[]);
        let issue = |number: u64, state, thumbs_up| Item {
            number,
            kind: ItemKind::Issue,
            state,
            thumbs_up,
            change: None,
            ..item.clone()
        };
        let issues = [
            issue(10, ItemState::Open, 35),
            issue(11, ItemState::Closed, 9),
        ];
        let fix = |number: u64, how| Fix {
            issue: ItemRef {
                repo: "o/n".into(),
                number,
            },
            how,
        };
        let fixes = [
            fix(10, How::Body),
            fix(11, How::Closes),
            fix(12, How::Title),
        ];
        let votes = votes(&item, &fixes, |r| {
            issues.iter().find(|i| i.number == r.number)
        });
        let through: Vec<(u64, Option<u64>)> = votes
            .through
            .iter()
            .map(|i| (i.issue.number, i.votes))
            .collect();
        // A closed issue and one the snapshot lacks pass on nothing.
        assert_eq!(through, [(10, Some(35)), (11, None), (12, None)]);
        assert_eq!((votes.own, votes.inherited(), votes.total()), (2, 35, 37));
    }

    #[test]
    fn lines_weigh_by_the_lightest_class_of_their_file() {
        let s = setup();
        let item = change(&[
            ("core/src/lib.rs", Modified, 100),
            ("core/tests/grad.rs", Modified, 40),
            ("core/tests/README.md", Added, 8),
            ("README.md", Modified, 10),
        ]);
        let size = s.scorer.size(&Own::of(&item, None));
        assert_eq!(
            size.effective,
            100.0 + 40.0 * 0.25 + 8.0 * 0.25 + 10.0 * 0.5
        );
        assert_eq!(
            size.classes,
            BTreeMap::from([
                ("docs", (10, 0.5)),
                (SOURCE, (100, 1.0)),
                ("tests", (48, 0.25)),
            ])
        );
        assert_eq!(size.hours, size.effective / 100.0);
    }

    #[test]
    fn a_stacked_change_is_judged_by_its_own_commits() {
        let item = change(&[("core/src/lib.rs", Modified, 500)]);
        let stack = Stack {
            number: 1,
            bases: vec![2],
            new_commits: 1,
            new_merges: 0,
            additions: 7,
            deletions: 0,
            files: BTreeMap::from([("core/src/lib.rs".to_string(), 7)]),
        };
        let own = Own::of(&item, Some(&stack));
        assert!(own.own_commits);
        assert_eq!(setup().scorer.size(&own).effective, 7.0);
    }

    #[test]
    fn a_stacked_change_counts_a_file_at_most_as_its_diff_does() {
        // Its own commits change lib.rs 900 lines, reworking it, where its
        // diff changes 500; and ops.rs, which its diff doesn't list.
        let item = change(&[
            ("core/src/lib.rs", Modified, 500),
            ("core/src/tensor.rs", Modified, 40),
        ]);
        let stack = Stack {
            number: 1,
            bases: vec![2],
            new_commits: 30,
            new_merges: 0,
            additions: 900,
            deletions: 0,
            files: BTreeMap::from([
                ("core/src/lib.rs".to_string(), 900),
                ("core/src/tensor.rs".to_string(), 10),
                ("core/src/ops.rs".to_string(), 60),
            ]),
        };
        let own = Own::of(&item, Some(&stack));
        assert_eq!(
            own.files,
            BTreeMap::from([
                ("core/src/lib.rs".to_string(), 500),
                ("core/src/tensor.rs".to_string(), 10),
            ])
        );
        // Listed only in part, a file the list lacks keeps its commits'.
        let mut partial = item.clone();
        partial.change.as_mut().unwrap().file_count = 3;
        assert_eq!(Own::of(&partial, Some(&stack)).files["core/src/ops.rs"], 60);
    }

    #[test]
    fn careful_files_and_wide_edits_are_high() {
        let s = setup();
        let risk = s.risk(&[("core/src/backprop.rs", Modified, 100)]);
        assert_eq!(risk.tier, Tier::High);
        assert_eq!(
            risk.reasons,
            [Reason::Careful(vec!["core/src/backprop.rs".into()])]
        );
        assert_eq!((risk.shared_source, risk.tests), (100.0, false));
        // A new backend's device file is depended on by nothing yet.
        let new = s.risk(&[("core/src/rocm_backend/device.rs", Added, 100)]);
        assert!(new.reasons.iter().all(|r| !matches!(r, Reason::Careful(_))));
        // Three of 20 models is wide; two is not.
        let models = |n: usize| -> Vec<(String, FileStatus, u64)> {
            (0..n)
                .map(|i| (format!("models/m{i}.rs"), Modified, 1))
                .collect()
        };
        fn refs(files: &[(String, FileStatus, u64)]) -> Vec<(&str, FileStatus, u64)> {
            files
                .iter()
                .map(|(p, st, l)| (p.as_str(), *st, *l))
                .collect()
        }
        assert_eq!(
            s.risk(&refs(&models(3))).reasons,
            [Reason::Wide {
                kind: "models".into(),
                edited: 3,
                of: 20
            }]
        );
        assert_eq!(s.risk(&refs(&models(2))).tier, Tier::Medium);
        // All three backends.
        let backends = s.risk(&[
            ("core/src/cpu_backend/mod.rs", Modified, 1),
            ("core/src/cuda_backend/mod.rs", Modified, 1),
            ("core/src/metal_backend/mod.rs", Modified, 1),
        ]);
        assert_eq!(backends.tier, Tier::High);
    }

    #[test]
    fn tests_and_little_shared_source_lower_high_to_medium() {
        let s = setup();
        let small = s.risk(&[
            ("core/src/backprop.rs", Modified, 20),
            ("core/tests/grad.rs", Modified, 50),
        ]);
        assert_eq!(
            (small.tier, small.lowered, small.tests),
            (Tier::Medium, true, true)
        );
        let large = s.risk(&[
            ("core/src/backprop.rs", Modified, 21),
            ("core/tests/grad.rs", Modified, 50),
        ]);
        assert_eq!((large.tier, large.lowered), (Tier::High, false));
        // A test module in a source file is a test too.
        let facts = Facts {
            files: vec![FileFacts {
                path: "core/src/backprop.rs".into(),
                items: BTreeSet::from(["Tensor::backward".into(), "tests::grad".into()]),
                ..FileFacts::default()
            }],
            ..Facts::default()
        };
        let inline = s.risk_with(&[("core/src/backprop.rs", Modified, 20)], Some(&facts));
        assert_eq!((inline.tier, inline.tests), (Tier::Medium, true));
        assert_eq!(
            s.risk(&[("core/src/backprop.rs", Modified, 20)]).tier,
            Tier::High
        );
        // A stacked change's test modules may be its bases', so they don't
        // count.
        let item = change(&[]);
        let stack = Stack {
            number: 1,
            bases: vec![2],
            new_commits: 1,
            new_merges: 0,
            additions: 20,
            deletions: 0,
            files: BTreeMap::from([("core/src/backprop.rs".to_string(), 20)]),
        };
        let own = Own::of(&item, Some(&stack));
        let stacked = s.scorer.risk(
            &s.classifier,
            &own,
            &s.classifier.classify(&item),
            Some(&facts),
        );
        assert_eq!((stacked.tier, stacked.tests), (Tier::High, false));
        // A test file is a test whatever class weighs it least.
        let example = s.risk(&[
            ("core/src/backprop.rs", Modified, 20),
            ("examples/tests/run.rs", Modified, 5),
        ]);
        assert_eq!(s.scorer.class_of("examples/tests/run.rs").0, "examples");
        assert!(example.tests && example.lowered);
    }

    #[test]
    fn additions_low_types_and_one_end_point_are_low() {
        let s = setup();
        let add = s.risk(&[
            ("models/new.rs", Added, 300),
            ("models/mod.rs", Modified, 1),
        ]);
        assert_eq!(add.tier, Tier::Low);
        assert_eq!(add.reasons, [Reason::OnlyAdds("models".into())]);
        // The registration is part of the addition, not shared source.
        assert_eq!(add.shared_source, 0.0);
        // Whatever other types it has.
        let mut item = change(&[("models/new.rs", Added, 300)]);
        item.title = "Add a model with its backward pass".into();
        let classification = s.classifier.classify(&item);
        assert_eq!(classification.types.len(), 2);
        let titled = s
            .scorer
            .risk(&s.classifier, &Own::of(&item, None), &classification, None);
        assert_eq!(titled.reasons, [Reason::OnlyAdds("models".into())]);
        let docs = s.risk(&[("README.md", Modified, 30)]);
        assert_eq!(docs.reasons, [Reason::OnlyTypes(vec!["docs".into()])]);
        // A low type with more than `small` lines of shared source is not.
        let mut bump = change(&[
            ("Cargo.toml", Modified, 2),
            ("core/src/lib.rs", Modified, 10),
        ]);
        bump.title = "Bump a dependency".into();
        let classified = s.classifier.classify(&bump);
        assert_eq!(classified.types.len(), 1);
        let own = Own::of(&bump, None);
        let low = s.scorer.risk(&s.classifier, &own, &classified, None);
        assert_eq!(low.reasons, [Reason::OnlyTypes(vec!["infra".into()])]);
        bump.change.as_mut().unwrap().files[1].additions = 40;
        let own = Own::of(&bump, None);
        let large = s.scorer.risk(&s.classifier, &own, &classified, None);
        assert_eq!((large.tier, large.shared_source), (Tier::Medium, 42.0));
        assert_eq!(large.reasons, [Reason::SharedSource]);
        let one = s.risk(&[
            ("models/m1.rs", Modified, 30),
            ("core/tests/grad.rs", Modified, 5),
        ]);
        assert_eq!(
            (one.tier, &one.reasons[..]),
            (Tier::Low, &[Reason::Contained][..])
        );
        // Two end points, or any shared source, is medium.
        let two = s.risk(&[("models/m1.rs", Modified, 3), ("models/m2.rs", Modified, 3)]);
        assert_eq!(
            (two.tier, &two.reasons[..]),
            (Tier::Medium, &[Reason::Several(2)][..])
        );
        let shared = s.risk(&[
            ("models/m1.rs", Modified, 3),
            ("core/src/lib.rs", Modified, 1),
        ]);
        assert_eq!((shared.tier, shared.shared_source), (Tier::Medium, 1.0));
        // A backend is shared, even with no source lines changed in it.
        let backend = s.risk(&[("core/src/cpu_backend/mod.rs", Modified, 3)]);
        assert_eq!((backend.tier, backend.shared_source), (Tier::Medium, 3.0));
        assert_eq!(
            backend.reasons,
            [Reason::SharedSource, Reason::RunsOn("backends".into())]
        );
        let kernel = s.risk(&[("core/src/cpu_backend/kernel.metal", Added, 0)]);
        assert_eq!(
            (kernel.tier, &kernel.reasons[..]),
            (Tier::Medium, &[Reason::RunsOn("backends".into())][..])
        );
        // A careful file counts as shared wherever it is.
        let device = s.risk(&[("core/src/cuda_backend/device.rs", Modified, 9)]);
        assert_eq!(device.shared_source, 9.0);
        // Moving a model's file into a new end point edits the one it left.
        let item = change(&[
            ("models/gemma/m1.rs", FileStatus::Renamed, 0),
            ("models/gemma/m2.rs", FileStatus::Renamed, 0),
        ]);
        let facts = Facts {
            files: ["m1", "m2"]
                .map(|m| FileFacts {
                    path: format!("models/gemma/{m}.rs"),
                    old_path: Some(format!("models/{m}.rs")),
                    ..FileFacts::default()
                })
                .to_vec(),
            ..Facts::default()
        };
        let moved = s.scorer.risk(
            &s.classifier,
            &Own::of(&item, None),
            &s.classifier.classify_with(&item, Some(&facts)),
            Some(&facts),
        );
        assert_eq!(moved.tier, Tier::Medium);
        // An addition that edits one other model edits one end point.
        let stray = s.risk(&[("models/new.rs", Added, 300), ("models/m1.rs", Modified, 3)]);
        assert_eq!(stray.tier, Tier::Low);
        assert_eq!(stray.reasons, [Reason::Contained]);
    }
}
