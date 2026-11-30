//! Topics (M1 step 9): tags people follow and filter the report by, such
//! as `add-model` or `core-training`, from rules in the target config.
//!
//! Types drive the mechanics (risk and lanes); topics only choose what the
//! report shows. An item can have several, and issues have them as well
//! as changes: issues have no files, so the words of a title carry more,
//! and `mentions` finds the model an issue is about without a label.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, anyhow};
use globset::GlobMatcher;
use regex::Regex;

use crate::classify::Classifier;
use crate::config::{self, Config, TopicRule};
use crate::model::{Item, ItemKind};

pub struct Topics {
    topics: Vec<(String, Vec<Rule>)>,
    /// By end point kind, the names its end points go by in titles.
    names: BTreeMap<String, BTreeSet<String>>,
}

struct Rule {
    kind: Option<ItemKind>,
    types: Vec<String>,
    machines: Vec<String>,
    paths: Vec<GlobMatcher>,
    title: Option<Regex>,
    title_not: Option<Regex>,
    labels: Vec<String>,
    /// Lowercase: logins are compared in any case.
    authors: Vec<String>,
    mentions: Option<String>,
}

/// The words a title runs together, joined, that `mentions` looks for: a
/// model named in two words ("Qwen3 VL") or three ("quantized qwen3 moe").
const JOINED: usize = 3;

impl Topics {
    /// The topics of `config`, or one per type when it has none. `classifier`
    /// gives the base tree's end points, for `mentions`.
    pub fn new(config: &Config, classifier: &Classifier) -> Result<Self> {
        let topics = if config.topics.is_empty() {
            config
                .types
                .keys()
                .map(|name| {
                    let rule = TopicRule {
                        types: vec![name.clone()],
                        ..TopicRule::default()
                    };
                    Ok((name.clone(), vec![Rule::new(&rule)?]))
                })
                .collect::<Result<_>>()?
        } else {
            config
                .topics
                .iter()
                .map(|(name, rules)| {
                    let rules = rules.iter().map(Rule::new).collect::<Result<_>>()?;
                    Ok((name.clone(), rules))
                })
                .collect::<Result<_>>()?
        };
        let names = classifier
            .endpoints()
            .into_iter()
            .map(|(kind, endpoints)| {
                let names = endpoints.iter().map(|path| name_of(path)).collect();
                (kind.to_string(), names)
            })
            .collect();
        Ok(Self { topics, names })
    }

    /// Every topic, by name.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.topics.iter().map(|(name, _)| name.as_str())
    }

    /// The topics `item`'s own rules give it, by name. A change's `types`
    /// and `machines` are the classifier's; an issue has none.
    pub fn of(&self, item: &Item, types: &[&str], machines: &[String]) -> Vec<String> {
        self.topics
            .iter()
            .filter(|(_, rules)| {
                rules
                    .iter()
                    .any(|rule| self.matches(rule, item, types, machines))
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn matches(&self, rule: &Rule, item: &Item, types: &[&str], machines: &[String]) -> bool {
        let title = item.title.as_str();
        let files = item.change.as_ref().map_or(&[][..], |c| c.files.as_slice());
        rule.kind.is_none_or(|kind| kind == item.kind)
            && (rule.types.is_empty() || types.iter().any(|t| rule.types.iter().any(|r| r == t)))
            && (rule.machines.is_empty() || machines.iter().any(|m| rule.machines.contains(m)))
            && (rule.paths.is_empty()
                || files
                    .iter()
                    .any(|file| config::matches_within(&rule.paths, &file.path)))
            && rule.title.as_ref().is_none_or(|re| re.is_match(title))
            && rule.title_not.as_ref().is_none_or(|re| !re.is_match(title))
            && (rule.labels.is_empty() || item.labels.iter().any(|l| rule.labels.contains(l)))
            && (rule.authors.is_empty()
                || item
                    .author
                    .as_ref()
                    .is_some_and(|a| rule.authors.contains(&a.to_ascii_lowercase())))
            && rule
                .mentions
                .as_ref()
                .is_none_or(|kind| self.names.get(kind).is_some_and(|n| mentions(title, n)))
    }
}

impl Rule {
    fn new(rule: &TopicRule) -> Result<Self> {
        let regex = |pattern: &Option<String>| -> Result<Option<Regex>> {
            pattern
                .as_deref()
                .map(|p| config::title_regex(p).map_err(|err| anyhow!("`{p}` {err}")))
                .transpose()
        };
        Ok(Self {
            kind: rule.kind,
            types: rule.types.clone(),
            machines: rule.machines.clone(),
            paths: config::globs(&rule.paths)?,
            title: regex(&rule.title)?,
            title_not: regex(&rule.title_not)?,
            labels: rule.labels.clone(),
            authors: rule
                .authors
                .iter()
                .map(|a| a.to_ascii_lowercase())
                .collect(),
            mentions: rule.mentions.clone(),
        })
    }
}

/// The name an end point goes by: its path's last part, without a file's
/// extension, as [`folded`].
fn name_of(path: &str) -> String {
    let last = path.rsplit('/').next().unwrap_or(path);
    let stem = match last.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && ext.bytes().all(|b| b.is_ascii_alphabetic()) => {
            stem
        }
        _ => last,
    };
    folded(stem)
}

/// Lowercase, without the separators names are written with: `Qwen3-VL`,
/// `qwen3_vl` and `qwen3.vl` are all `qwen3vl`.
fn folded(word: &str) -> String {
    word.chars()
        .filter(|c| !matches!(c, '.' | '_' | '-'))
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Whether `title` names one of `names`: a word of it, or up to [`JOINED`]
/// words in a row run together, is one, whole.
fn mentions(title: &str, names: &BTreeSet<String>) -> bool {
    let words: Vec<String> = title
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
        .map(|word| folded(word.trim_matches(|c| matches!(c, '.' | '_' | '-'))))
        .filter(|word| !word.is_empty())
        .collect();
    (0..words.len()).any(|i| {
        (i + 1..=(i + JOINED).min(words.len())).any(|end| names.contains(&words[i..end].concat()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Change, ChangedFile, FileStatus, ItemState};
    use crate::repo::Tree;

    const CONFIG: &str = r#"
        [repository]
        owner = "o"
        name = "n"
        [endpoints.models]
        paths = ["models/*"]
        [machines.cuda]
        cfg = ['feature = "cuda"']
        [[types.model-add]]
        adds = "models"
        [[types.docs]]
        match = "all"
        paths = ["**/*.md"]

        [[topics.add-model]]
        types = ["model-add"]
        [[topics.add-model]]
        kind = "issue"
        title = '(?i)support$'
        [[topics.model-bug]]
        mentions = "models"
        title_not = '(?i)support$'
        [[topics.gpu]]
        machines = ["cuda"]
        [[topics.gpu]]
        paths = ["kernels"]
        [[topics.deps]]
        authors = ["Dependabot"]
        [[topics.deps]]
        labels = ["dependencies"]
    "#;

    fn topics(config: &str) -> Topics {
        let config = Config::parse(config).unwrap();
        let tree = Tree::from_files([
            "models/llama.rs",
            "models/qwen3_vl/mod.rs",
            "models/quantized_qwen3_moe.rs",
            "kernels/x.cu",
            "README.md",
        ]);
        Topics::new(&config, &Classifier::new(&config, tree).unwrap()).unwrap()
    }

    fn item(kind: ItemKind, title: &str, files: &[&str]) -> Item {
        Item {
            repo: "o/n".into(),
            number: 1,
            kind,
            url: String::new(),
            title: title.into(),
            body: String::new(),
            author: None,
            state: ItemState::Open,
            state_reason: None,
            created_at: jiff::Timestamp::UNIX_EPOCH,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            closed_at: None,
            labels: Vec::new(),
            thumbs_up: 0,
            comment_count: 0,
            change: (kind == ItemKind::Change).then(|| Change {
                draft: false,
                merged_at: None,
                base_ref: "main".into(),
                base_sha: String::new(),
                head_ref: String::new(),
                head_sha: String::new(),
                head_repo: None,
                additions: 1,
                deletions: 0,
                file_count: files.len() as u64,
                commit_count: 1,
                files: files
                    .iter()
                    .map(|path| ChangedFile {
                        path: path.to_string(),
                        status: FileStatus::Modified,
                        additions: 1,
                        deletions: 0,
                    })
                    .collect(),
                commits: Vec::new(),
                closes: Vec::new(),
            }),
        }
    }

    #[test]
    fn a_title_names_a_model_however_it_is_written() {
        let names: BTreeSet<String> = ["llama", "qwen3vl", "quantizedqwen3moe", "t5"]
            .map(String::from)
            .into();
        for title in [
            "qwen3_vl: no way to reset the KV cache",
            "Qwen3 VL forward pass",
            "Fix Qwen3-VL multimodal RoPE",
            "add quantized qwen3 moe module",
            "[Tracking] FLUX T5 XXL model produces NaN",
            "\u{2060}fix(llama): rope\u{2060}",
        ] {
            assert!(mentions(title, &names), "{title}");
        }
        // Whole words only: `t5` is not in `rt5` or `t5x`, nor `llama` in
        // `llamas`.
        for title in ["rt5 and t5x", "llamas", "qwen3 and the vl crate below it"] {
            assert!(!mentions(title, &names), "{title}");
        }
        assert_eq!(
            name_of("models/quantized_qwen3_moe.rs"),
            "quantizedqwen3moe"
        );
        assert_eq!(name_of("models/qwen3_vl"), "qwen3vl");
        assert_eq!(name_of("models/qwen2.5"), "qwen25");
    }

    #[test]
    fn each_condition_of_a_rule_must_hold() {
        let t = topics(CONFIG);
        let change = item(ItemKind::Change, "Add a model", &["models/new.rs"]);
        assert_eq!(t.of(&change, &["model-add"], &[]), ["add-model"]);
        assert!(t.of(&change, &[], &[]).is_empty());
        // `kind`: a change titled as a request is not one.
        let request = item(ItemKind::Change, "Gemma 9 support", &[]);
        assert!(t.of(&request, &[], &[]).is_empty());
        let issue = item(ItemKind::Issue, "Gemma 9 support", &[]);
        assert_eq!(t.of(&issue, &[], &[]), ["add-model"]);
        // `mentions` and `title_not`.
        let bug = item(ItemKind::Issue, "Qwen3 VL gives NaN", &[]);
        assert_eq!(t.of(&bug, &[], &[]), ["model-bug"]);
        let wish = item(ItemKind::Issue, "Qwen3 VL support", &[]);
        assert_eq!(t.of(&wish, &[], &[]), ["add-model"]);
        // `machines`, and `paths` naming a directory.
        let kernel = item(ItemKind::Change, "Tune", &["kernels/x.cu"]);
        assert_eq!(t.of(&kernel, &[], &[]), ["gpu"]);
        assert_eq!(t.of(&change, &[], &["cuda".into()]), ["gpu"]);
        // `authors` in any case, and `labels`.
        let mut bump = item(ItemKind::Change, "chore(deps): bump", &["Cargo.toml"]);
        bump.author = Some("dependabot".into());
        assert_eq!(t.of(&bump, &[], &[]), ["deps"]);
        bump.author = None;
        assert!(t.of(&bump, &[], &[]).is_empty());
        bump.labels = vec!["dependencies".into()];
        assert_eq!(t.of(&bump, &[], &[]), ["deps"]);
    }

    #[test]
    fn without_topics_each_type_is_one() {
        let config = CONFIG.split("[[topics.").next().unwrap();
        let t = topics(config);
        assert_eq!(t.names().collect::<Vec<_>>(), ["docs", "model-add"]);
        let change = item(ItemKind::Change, "Add a model", &["models/new.rs"]);
        assert_eq!(t.of(&change, &["model-add"], &[]), ["model-add"]);
    }
}
