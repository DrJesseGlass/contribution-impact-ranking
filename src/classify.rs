//! Types and L0 reach: what a change is and which end points it falls in,
//! judged from its file paths and title alone.
//!
//! Everything is compared with one base tree, the target's default branch at
//! some revision: an end point the tree lacks is one the change adds. A
//! change made against an older base is still compared with this tree, which
//! is what it would merge into.
//!
//! GitHub's GraphQL API doesn't report where a renamed file came from. With
//! facts from the local clone, reach also counts the end point a renamed
//! file leaves as edited; without them it shows only the destination.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use globset::GlobMatcher;
use regex::Regex;

use crate::config::{self, Config, EndpointMatcher, MatchMode, TypeRule, matches_within};
use crate::model::{ChangedFile, FileStatus, Item};
use crate::repo::{Facts, Tree};

pub struct Classifier {
    tree: Tree,
    kinds: Vec<Kind>,
    types: Vec<(String, Vec<Rule>)>,
    machines: Vec<Machine>,
}

struct Machine {
    name: String,
    cfg: Vec<(String, GlobMatcher)>,
    paths: Vec<GlobMatcher>,
}

struct Kind {
    name: String,
    matcher: EndpointMatcher,
    /// End points of this kind in the base tree.
    endpoints: Vec<String>,
}

struct Rule {
    mode: Option<MatchMode>,
    paths: Vec<GlobMatcher>,
    files: config::FileStatus,
    adds: Option<String>,
    allow_edits: Vec<GlobMatcher>,
    title: Option<Regex>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    /// The types that apply, by name.
    pub types: Vec<Type>,
    pub reach: Reach,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Type {
    pub name: String,
    /// For a type matched by `adds`: the changed files that are neither new
    /// files in an end point the change adds nor `allow_edits`. Empty when
    /// the change is the addition and nothing else.
    pub also_changes: Vec<String>,
    /// The end point kind the matched rule adds, if it is an `adds` rule.
    pub adds: Option<String>,
}

/// The end points a change's files fall in (L0: by path alone).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reach {
    /// By kind, each end point a changed file falls in.
    pub endpoints: BTreeMap<String, BTreeMap<String, Touch>>,
    /// Changed files in no end point.
    pub shared: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Touch {
    /// The base tree doesn't have the end point.
    Adds,
    Edits,
}

impl Reach {
    /// The end points of `kind` the change touches in the given way.
    pub fn touching(&self, kind: &str, touch: Touch) -> impl Iterator<Item = &str> {
        self.endpoints
            .get(kind)
            .into_iter()
            .flatten()
            .filter(move |&(_, &t)| t == touch)
            .map(|(endpoint, _)| endpoint.as_str())
    }
}

impl Classification {
    pub fn has(&self, name: &str) -> bool {
        self.types.iter().any(|t| t.name == name)
    }
}

impl Classifier {
    /// Checks `config` against `tree`, the base that changes are compared
    /// with, and compiles its rules.
    pub fn new(config: &Config, tree: Tree) -> Result<Self> {
        let resolved = match config.check(&tree) {
            Ok(endpoints) => endpoints,
            Err(problems) => {
                let lines: Vec<String> = problems.iter().map(|p| format!("  {p}")).collect();
                bail!(
                    "the target config does not fit this tree:\n{}",
                    lines.join("\n")
                );
            }
        };
        let kinds = config
            .endpoints
            .iter()
            .map(|(name, kind)| {
                Ok(Kind {
                    name: name.clone(),
                    matcher: EndpointMatcher::new(kind)?,
                    endpoints: resolved.get(name).cloned().unwrap_or_default(),
                })
            })
            .collect::<Result<_>>()?;
        let types = config
            .types
            .iter()
            .map(|(name, rules)| {
                let rules = rules.iter().map(Rule::new).collect::<Result<_>>()?;
                Ok((name.clone(), rules))
            })
            .collect::<Result<_>>()?;
        let machines = config
            .machines
            .iter()
            .map(|(name, machine)| {
                let cfg = machine
                    .cfg
                    .iter()
                    .map(|pattern| config::cfg_pattern(pattern));
                Ok(Machine {
                    name: name.clone(),
                    cfg: cfg
                        .collect::<Result<_, String>>()
                        .map_err(anyhow::Error::msg)?,
                    paths: config::globs(&machine.paths)?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            tree,
            kinds,
            types,
            machines,
        })
    }

    /// Every type's name, in the config's order.
    pub fn type_names(&self) -> impl Iterator<Item = &str> {
        self.types.iter().map(|(name, _)| name.as_str())
    }

    /// The machines a change's code is specific to, by name, judged from
    /// what the local clone says about it: a file under a machine's paths,
    /// or a file whose changed lines name that machine's cfg predicates and
    /// no other machine's. A file naming several machines selects between
    /// them, like device selection or a SIMD dispatch, and is for all.
    pub fn machines(&self, facts: &Facts) -> Vec<String> {
        let mut found: BTreeSet<usize> = BTreeSet::new();
        for file in &facts.files {
            let named: BTreeSet<usize> = file
                .cfgs
                .iter()
                .filter_map(|cfg| {
                    let (key, value) = cfg.split_once('=')?;
                    Some((key, value.trim_matches('"')))
                })
                .flat_map(|(key, value)| {
                    self.machines
                        .iter()
                        .enumerate()
                        .filter(move |(_, machine)| {
                            machine
                                .cfg
                                .iter()
                                .any(|(k, pattern)| k == key && pattern.is_match(value))
                        })
                })
                .map(|(i, _)| i)
                .collect();
            if named.len() == 1 {
                found.extend(named);
            }
            for (i, machine) in self.machines.iter().enumerate() {
                let mut paths = std::iter::once(&file.path).chain(&file.old_path);
                if paths.any(|path| matches_within(&machine.paths, path)) {
                    found.insert(i);
                }
            }
        }
        found
            .into_iter()
            .map(|i| self.machines[i].name.clone())
            .collect()
    }

    /// Whether the base tree has `path`, a file or a directory.
    pub fn exists(&self, path: &str) -> bool {
        self.tree.contains(path)
    }

    /// How many end points of each kind the base tree has.
    pub fn counts(&self) -> BTreeMap<&str, usize> {
        self.kinds
            .iter()
            .map(|kind| (kind.name.as_str(), kind.endpoints.len()))
            .collect()
    }

    /// The base tree.
    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    /// The end points of each kind in the base tree.
    pub fn endpoints(&self) -> BTreeMap<&str, &[String]> {
        self.kinds
            .iter()
            .map(|kind| (kind.name.as_str(), kind.endpoints.as_slice()))
            .collect()
    }

    /// The end point of `kind` that `path` falls in.
    pub fn endpoint_in<'a>(&'a self, kind: &str, path: &'a str) -> Option<&'a str> {
        let kind = self.kinds.iter().find(|k| k.name == kind)?;
        kind.matcher.endpoint_of(path)
    }

    /// The first end point `path` falls in, as (kind, end point).
    pub fn endpoint_of<'a>(&'a self, path: &'a str) -> Option<(&'a str, &'a str)> {
        self.kinds.iter().find_map(|kind| {
            kind.matcher
                .endpoint_of(path)
                .map(|endpoint| (kind.name.as_str(), endpoint))
        })
    }

    /// Types and reach of an item. Issues have no files, so only rules that
    /// set nothing but `title` can match them.
    pub fn classify(&self, item: &Item) -> Classification {
        self.classify_with(item, None)
    }

    /// Like [`Classifier::classify`], adding to reach the end points that
    /// `facts` show files being renamed out of. Types are judged from the
    /// item alone, so they don't depend on whether the clone had the head.
    pub fn classify_with(&self, item: &Item, facts: Option<&Facts>) -> Classification {
        let (files, complete) = match &item.change {
            Some(change) => (
                change.files.as_slice(),
                change.files.len() as u64 >= change.file_count,
            ),
            None => (&[][..], true),
        };
        let reach = self.reach(files);
        let types = self
            .types
            .iter()
            .filter_map(|(name, rules)| {
                let (also_changes, adds) = rules.iter().find_map(|rule| {
                    let also_changes = self.check(rule, item, files, complete, &reach)?;
                    Some((also_changes, rule.adds.clone()))
                })?;
                Some(Type {
                    name: name.clone(),
                    also_changes,
                    adds,
                })
            })
            .collect();
        let mut reach = reach;
        let sources = facts.into_iter().flat_map(|f| &f.files);
        for source in sources.filter_map(|file| file.old_path.as_deref()) {
            if let Some((kind, endpoint)) = self.endpoint_of(source) {
                reach
                    .endpoints
                    .entry(kind.to_string())
                    .or_default()
                    .entry(endpoint.to_string())
                    .or_insert(Touch::Edits);
            }
        }
        Classification { types, reach }
    }

    /// An end point is added when the base tree lacks it and the change
    /// puts a file at a new path in it. Without such a file it is edited:
    /// the change predates main deleting or moving it.
    fn reach(&self, files: &[ChangedFile]) -> Reach {
        let mut reach = Reach::default();
        for file in files {
            let mut found = false;
            for kind in &self.kinds {
                if let Some(endpoint) = kind.matcher.endpoint_of(&file.path) {
                    found = true;
                    let adds = !self.tree.contains(endpoint) && is_new_path(file.status);
                    let touch = reach
                        .endpoints
                        .entry(kind.name.clone())
                        .or_default()
                        .entry(endpoint.to_string())
                        .or_insert(Touch::Edits);
                    if adds {
                        *touch = Touch::Adds;
                    }
                }
            }
            if !found {
                reach.shared.push(file.path.clone());
            }
        }
        reach
    }

    /// `Some` with the files it reports as also changed if `rule` matches.
    fn check(
        &self,
        rule: &Rule,
        item: &Item,
        files: &[ChangedFile],
        complete: bool,
        reach: &Reach,
    ) -> Option<Vec<String>> {
        if let Some(title) = &rule.title
            && !title.is_match(&item.title)
        {
            return None;
        }
        let status = |file: &ChangedFile| match rule.files {
            config::FileStatus::Any => true,
            config::FileStatus::New => is_new_path(file.status),
            config::FileStatus::Existing => !is_new_path(file.status),
        };
        let in_paths = |file: &ChangedFile| matches_within(&rule.paths, &file.path) && status(file);
        let allowed = |file: &ChangedFile| matches_within(&rule.allow_edits, &file.path);
        let paths_hold = match rule.mode {
            None => true,
            Some(MatchMode::Any) => files.iter().any(in_paths),
            // A partial file list can't show that every file matches.
            Some(MatchMode::All) => {
                complete
                    && !files.is_empty()
                    && files.iter().all(|file| allowed(file) || in_paths(file))
            }
        };
        if !paths_hold {
            return None;
        }
        let Some(kind) = &rule.adds else {
            return Some(Vec::new());
        };
        reach.touching(kind, Touch::Adds).next()?;
        let part_of_addition = |file: &ChangedFile| {
            file.status == FileStatus::Added
                && self.kinds.iter().any(|kind| {
                    kind.matcher
                        .endpoint_of(&file.path)
                        .is_some_and(|endpoint| {
                            reach.endpoints[&kind.name].get(endpoint) == Some(&Touch::Adds)
                        })
                })
        };
        Some(
            files
                .iter()
                .filter(|file| !part_of_addition(file) && !allowed(file))
                .map(|file| file.path.clone())
                .collect(),
        )
    }
}

/// Whether the change puts a file at a path the base didn't have.
fn is_new_path(status: FileStatus) -> bool {
    matches!(
        status,
        FileStatus::Added | FileStatus::Renamed | FileStatus::Copied
    )
}

impl Rule {
    fn new(rule: &TypeRule) -> Result<Self> {
        let title = match &rule.title {
            Some(pattern) => Some(
                config::title_regex(pattern).map_err(|err| anyhow::anyhow!("`{pattern}` {err}"))?,
            ),
            None => None,
        };
        Ok(Self {
            mode: rule.match_mode,
            paths: config::globs(&rule.paths)?,
            files: rule.files,
            adds: rule.adds.clone(),
            allow_edits: config::globs(&rule.allow_edits)?,
            title,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Change, ItemKind, ItemState};

    const CONFIG: &str = r#"
        [repository]
        owner = "o"
        name = "n"

        [endpoints.models]
        paths = ["models/*"]
        exclude = ["models/mod.rs"]
        [endpoints.examples]
        paths = ["examples/*"]
        [endpoints.backends]
        paths = ["core/src/*_backend"]

        [[types.model-add]]
        adds = "models"
        allow_edits = ["models/mod.rs"]
        [[types.model-change]]
        match = "all"
        files = "existing"
        paths = ["models/**", "examples/**"]
        [[types.backend]]
        adds = "backends"
        [[types.cpu-perf]]
        match = "any"
        paths = ["core/src/cpu_backend/**"]
        title = '\dx\b'
        [[types.autograd]]
        match = "any"
        paths = ["core/src/backprop.rs"]
        [[types.autograd]]
        title = '(?i)\bbackward\b'
        [[types.docs]]
        match = "all"
        paths = ["**/*.md"]

        [machines.aarch64]
        cfg = ['target_arch = "aarch64"', 'target_feature = "neon"']
        [machines.cpu]
        paths = ["core/src/cpu_backend"]
        [machines.x86_64]
        cfg = ['target_arch = "x86_64"']
    "#;

    fn classifier() -> Classifier {
        classifier_of(CONFIG)
    }

    fn classifier_of(config: &str) -> Classifier {
        let tree = Tree::from_files([
            "README.md",
            "core/src/backprop.rs",
            "core/src/cpu_backend/mod.rs",
            "examples/llama/main.rs",
            "models/llama.rs",
            "models/mod.rs",
            "models/whisper/mod.rs",
        ]);
        Classifier::new(&Config::parse(config).unwrap(), tree).unwrap()
    }

    fn change(title: &str, files: &[(&str, FileStatus)]) -> Item {
        Item {
            repo: "o/n".into(),
            number: 1,
            kind: ItemKind::Change,
            url: String::new(),
            title: title.into(),
            body: String::new(),
            author: None,
            state: ItemState::Open,
            state_reason: None,
            created_at: "2026-11-01T00:00:00Z".parse().unwrap(),
            updated_at: "2026-11-01T00:00:00Z".parse().unwrap(),
            closed_at: None,
            labels: Vec::new(),
            thumbs_up: 0,
            comment_count: 0,
            change: Some(Change {
                draft: false,
                merged_at: None,
                base_ref: "main".into(),
                base_sha: String::new(),
                head_ref: "head".into(),
                head_sha: String::new(),
                head_repo: None,
                additions: 1,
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
        }
    }

    fn names(classification: &Classification) -> Vec<&str> {
        classification
            .types
            .iter()
            .map(|t| t.name.as_str())
            .collect()
    }

    use FileStatus::{Added, Modified, Renamed};

    #[test]
    fn a_new_model_with_its_registration_is_only_an_addition() {
        let c = classifier().classify(&change(
            "Add Mistral",
            &[
                ("models/mistral/mod.rs", Added),
                ("models/mod.rs", Modified),
                ("examples/mistral/main.rs", Added),
            ],
        ));
        assert_eq!(names(&c), ["model-add"]);
        assert!(c.types[0].also_changes.is_empty());
        let adds = |kind| c.reach.touching(kind, Touch::Adds).collect::<Vec<_>>();
        assert_eq!(adds("models"), ["models/mistral"]);
        assert_eq!(adds("examples"), ["examples/mistral"]);
        assert_eq!(c.reach.shared, ["models/mod.rs"]);
    }

    #[test]
    fn edits_beside_an_addition_are_reported() {
        let c = classifier().classify(&change(
            "Add Mistral",
            &[
                ("models/mistral.rs", Added),
                ("models/whisper/mod.rs", Modified),
                ("core/src/backprop.rs", Modified),
            ],
        ));
        assert_eq!(names(&c), ["autograd", "model-add"]);
        assert_eq!(
            c.types[1].also_changes,
            ["models/whisper/mod.rs", "core/src/backprop.rs"]
        );
        let edits: Vec<_> = c.reach.touching("models", Touch::Edits).collect();
        assert_eq!(edits, ["models/whisper"]);
    }

    #[test]
    fn a_type_pattern_naming_a_directory_holds_its_files() {
        // As every other pattern does: `paths` and `allow_edits` name
        // directories here.
        let config = format!(
            "{CONFIG}\n[[types.cpu]]\nmatch = \"all\"\n\
             paths = [\"core/src/cpu_backend\"]\nallow_edits = [\"models\"]\n"
        );
        let c = classifier_of(&config).classify(&change(
            "Tune the CPU",
            &[
                ("core/src/cpu_backend/mod.rs", Modified),
                ("models/llama.rs", Modified),
            ],
        ));
        assert!(c.has("cpu"), "{c:?}");
    }

    #[test]
    fn a_new_file_in_an_existing_model_adds_nothing() {
        let c = classifier().classify(&change(
            "Whisper large",
            &[("models/whisper/large.rs", Added)],
        ));
        // Not model-change either: that one needs existing files.
        assert!(c.types.is_empty(), "{c:?}");
        assert_eq!(c.reach.endpoints["models"]["models/whisper"], Touch::Edits);
    }

    #[test]
    fn files_moved_into_a_new_end_point_are_also_changes() {
        let c = classifier().classify(&change(
            "Move llama into a module",
            &[
                ("models/llama/mod.rs", Renamed),
                ("models/llama/v2.rs", Added),
            ],
        ));
        assert_eq!(names(&c), ["model-add"]);
        assert_eq!(c.types[0].also_changes, ["models/llama/mod.rs"]);
    }

    #[test]
    fn an_end_point_main_removed_is_edited_not_added() {
        // Made against an older base, before main deleted models/old.rs.
        let c = classifier().classify(&change("Fix old", &[("models/old.rs", Modified)]));
        assert_eq!(c.reach.endpoints["models"]["models/old.rs"], Touch::Edits);
        assert!(!c.has("model-add"), "{c:?}");
    }

    #[test]
    fn a_move_is_not_an_edit_of_existing_files() {
        // A rename's path is new, so moving a model into a module is an
        // addition (of the module), not a model-change.
        let c = classifier().classify(&change("Move llama", &[("models/llama/mod.rs", Renamed)]));
        assert_eq!(names(&c), ["model-add"]);
    }

    #[test]
    fn edits_to_existing_models_are_model_changes() {
        let c = classifier().classify(&change(
            "Fix llama",
            &[
                ("models/llama.rs", Modified),
                ("examples/llama/main.rs", Modified),
                ("models/mod.rs", Modified),
            ],
        ));
        assert_eq!(names(&c), ["model-change"]);
    }

    #[test]
    fn all_conditions_of_a_rule_must_hold() {
        let classifier = classifier();
        let kernel = [("core/src/cpu_backend/mod.rs", Modified)];
        assert_eq!(
            names(&classifier.classify(&change("SIMD (2x)", &kernel))),
            ["cpu-perf"]
        );
        assert!(
            classifier
                .classify(&change("SIMD", &kernel))
                .types
                .is_empty()
        );
        // A matching title alone doesn't make it cpu-perf.
        let docs = [("README.md", Modified)];
        assert_eq!(
            names(&classifier.classify(&change("Docs (2x)", &docs))),
            ["docs"]
        );
    }

    #[test]
    fn any_rule_of_a_type_is_enough() {
        let c = classifier().classify(&change(
            "Add a backward pass",
            &[("core/src/ops.rs", Modified)],
        ));
        assert_eq!(names(&c), ["autograd"]);
        assert_eq!(c.reach.shared, ["core/src/ops.rs"]);
    }

    #[test]
    fn a_new_backend_directory_is_a_backend() {
        let c = classifier().classify(&change(
            "Vulkan",
            &[
                ("core/src/vulkan_backend/mod.rs", Added),
                ("core/src/cpu_backend/mod.rs", Modified),
            ],
        ));
        assert_eq!(names(&c), ["backend"]);
        assert_eq!(c.types[0].also_changes, ["core/src/cpu_backend/mod.rs"]);
        assert_eq!(classifier().counts()["backends"], 1);
        assert_eq!(
            classifier().endpoints()["models"],
            ["models/llama.rs", "models/whisper"]
        );
    }

    #[test]
    fn match_all_needs_the_whole_file_list() {
        let mut item = change("Docs", &[("README.md", Modified)]);
        assert_eq!(names(&classifier().classify(&item)), ["docs"]);
        item.change.as_mut().unwrap().file_count = 2;
        assert!(classifier().classify(&item).types.is_empty());
    }

    #[test]
    fn issues_match_only_title_rules() {
        let mut issue = change("No backward pass for RmsNorm", &[]);
        issue.kind = ItemKind::Issue;
        issue.change = None;
        assert_eq!(names(&classifier().classify(&issue)), ["autograd"]);
    }

    #[test]
    fn a_config_that_does_not_fit_the_tree_is_an_error() {
        let config = Config::parse(&CONFIG.replace("models/*", "model/*")).unwrap();
        let err = Classifier::new(&config, Tree::from_files(["README.md"]))
            .err()
            .unwrap();
        assert!(err.to_string().contains("does not fit this tree"), "{err}");
    }

    /// Facts for `files`, the first of which names `cfgs`.
    fn facts(cfgs: &[&str], files: &[(&str, Option<&str>)]) -> Facts {
        Facts {
            number: 1,
            head: String::new(),
            base: String::new(),
            commits: Vec::new(),
            files: files
                .iter()
                .enumerate()
                .map(|(i, &(path, old_path))| crate::repo::FileFacts {
                    path: path.into(),
                    old_path: old_path.map(String::from),
                    cfgs: match i {
                        0 => cfgs.iter().map(|cfg| cfg.to_string()).collect(),
                        _ => Default::default(),
                    },
                    ..Default::default()
                })
                .collect(),
        }
    }

    #[test]
    fn a_rename_also_edits_the_end_point_it_leaves() {
        let c = classifier();
        let item = change("Move llama", &[("models/llama/mod.rs", Renamed)]);
        let moved = facts(&[], &[("models/llama/mod.rs", Some("models/llama.rs"))]);
        let reach = c.classify_with(&item, Some(&moved)).reach;
        let models = &reach.endpoints["models"];
        assert_eq!(models["models/llama"], Touch::Adds);
        assert_eq!(models["models/llama.rs"], Touch::Edits);
        // Types don't change, and without facts only the destination shows.
        assert_eq!(
            c.classify_with(&item, Some(&moved)).types,
            c.classify(&item).types
        );
        assert!(!c.classify(&item).reach.endpoints["models"].contains_key("models/llama.rs"));
        // A source in no end point adds nothing to reach.
        let shared = facts(&[], &[("models/llama/mod.rs", Some("README.md"))]);
        assert_eq!(
            c.classify_with(&item, Some(&shared)).reach,
            c.classify(&item).reach
        );
    }

    #[test]
    fn machines_come_from_cfg_predicates_and_paths() {
        let c = classifier();
        let neon = facts(&["target_feature=\"neon\""], &[("models/llama.rs", None)]);
        assert_eq!(c.machines(&neon), ["aarch64"]);
        // A file inside the backend directory, or moved out of it.
        let inside = facts(&[], &[("core/src/cpu_backend/utils.rs", None)]);
        assert_eq!(c.machines(&inside), ["cpu"]);
        let moved = facts(
            &[],
            &[("core/src/utils.rs", Some("core/src/cpu_backend/utils.rs"))],
        );
        assert_eq!(c.machines(&moved), ["cpu"]);
        // A key that only shares a value names no machine.
        let other = facts(&["feature=\"neon\""], &[("models/llama.rs", None)]);
        assert!(c.machines(&other).is_empty());
    }

    #[test]
    fn a_file_naming_several_machines_selects_between_them() {
        let c = classifier();
        let both = ["target_feature=\"neon\"", "target_arch=\"x86_64\""];
        // One file names both: a dispatch, for every machine.
        let dispatch = facts(&both, &[("models/llama.rs", None)]);
        assert!(c.machines(&dispatch).is_empty());
        // Two predicates of one machine are still that machine.
        let one = facts(
            &["target_feature=\"neon\"", "target_arch=\"aarch64\""],
            &[("models/llama.rs", None)],
        );
        assert_eq!(c.machines(&one), ["aarch64"]);
        // Each in its own file: both machines.
        let mut split = facts(
            &both[..1],
            &[("models/llama.rs", None), ("models/mod.rs", None)],
        );
        split.files[1].cfgs.insert(both[1].to_string());
        assert_eq!(c.machines(&split), ["aarch64", "x86_64"]);
        // A dispatch file doesn't hide a machine's paths.
        let with_path = facts(&both, &[("core/src/cpu_backend/mod.rs", None)]);
        assert_eq!(c.machines(&with_path), ["cpu"]);
    }
}
