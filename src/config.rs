//! Target configuration: one TOML file per target repository, under
//! `targets/`. This is where repository-specific knowledge lives.
//!
//! Patterns are globs relative to the repository root, matched against both
//! files and directories. `*` stays inside one path component; `**` crosses
//! components. Every pattern must match something at the checked revision,
//! and every exclude must remove something its `paths` reach, so the config
//! can't silently go stale as the target's code moves.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobMatcher};
use serde::Deserialize;

use crate::repo::Tree;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub repository: Repository,
    /// End point kinds (e.g. `models`, `examples`, `backends`): the units
    /// blast radius is counted in.
    pub endpoints: BTreeMap<String, EndpointKind>,
    /// Contribution types assigned by path rules.
    #[serde(default)]
    pub types: BTreeMap<String, TypeRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    pub owner: String,
    pub name: String,
}

/// Each path the `paths` patterns match (a file or a directory), minus
/// `exclude`, is one end point. Anything inside a matched directory belongs
/// to that end point rather than being one itself.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointKind {
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypeRule {
    #[serde(rename = "match")]
    pub match_mode: MatchMode,
    pub paths: Vec<String>,
    #[serde(default)]
    pub files: FileStatus,
    /// With `match = "all"`: paths a PR may also change, with any status.
    /// Takes precedence over `paths`, so a file matching both is not held to
    /// `files`.
    #[serde(default)]
    pub allow_edits: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MatchMode {
    /// At least one changed file matches `paths`.
    Any,
    /// Every changed file matches `paths` or `allow_edits`.
    All,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileStatus {
    #[default]
    Any,
    /// The files matching `paths` must be added by the PR.
    New,
    /// The files matching `paths` must already exist.
    Existing,
}

/// One thing wrong with a config, located by its key path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub location: String,
    pub message: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.location, self.message)
    }
}

/// End point paths by kind, in sorted order.
pub type Endpoints = BTreeMap<String, Vec<String>>;

impl Config {
    pub fn parse(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Validates the config against a repository tree and resolves its end
    /// points. On failure, returns every problem found rather than the first.
    pub fn check(&self, tree: &Tree) -> Result<Endpoints, Vec<Problem>> {
        let mut problems = Vec::new();
        let mut endpoints = Endpoints::new();

        let all: Vec<&str> = tree.entries().collect();
        let anywhere = Some(all.as_slice());

        if self.endpoints.is_empty() {
            problems.push(problem("endpoints", "no end point kinds are defined"));
        }
        for (kind, rule) in &self.endpoints {
            let at = format!("endpoints.{kind}");
            let include = compile_all(&at, "paths", &rule.paths, anywhere, NOTHING, &mut problems);
            // An exclude is stale unless it removes something `paths` reaches:
            // a match, or a directory containing one. When `paths` matched
            // nothing, that is already reported, so skip the check.
            let included: Vec<&str> = all
                .iter()
                .copied()
                .filter(|entry| any_match(&include, entry))
                .collect();
            let reach: Vec<&str> = included
                .iter()
                .flat_map(|&entry| ancestors(entry).chain([entry]))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let exclude = compile_all(
                &at,
                "exclude",
                &rule.exclude,
                (!reach.is_empty()).then_some(reach.as_slice()),
                "excludes nothing that `paths` matches",
                &mut problems,
            );
            if rule.paths.is_empty() {
                problems.push(problem(format!("{at}.paths"), "is empty"));
            }
            let found = resolve(&all, &include, &exclude);
            if found.is_empty() && !included.is_empty() {
                problems.push(problem(at, "every match is excluded"));
            }
            endpoints.insert(kind.clone(), found);
        }

        for (name, rule) in &self.types {
            let at = format!("types.{name}");
            compile_all(&at, "paths", &rule.paths, anywhere, NOTHING, &mut problems);
            let allow = &rule.allow_edits;
            compile_all(&at, "allow_edits", allow, anywhere, NOTHING, &mut problems);
            if rule.paths.is_empty() {
                problems.push(problem(format!("{at}.paths"), "is empty"));
            }
            if !rule.allow_edits.is_empty() && rule.match_mode == MatchMode::Any {
                problems.push(problem(
                    format!("{at}.allow_edits"),
                    "only applies with match = \"all\"",
                ));
            }
        }

        if problems.is_empty() {
            Ok(endpoints)
        } else {
            Err(problems)
        }
    }
}

const NOTHING: &str = "matches nothing";

fn problem(location: impl Into<String>, message: impl Into<String>) -> Problem {
    Problem {
        location: location.into(),
        message: message.into(),
    }
}

/// Compiles each pattern, reporting malformed ones. With `candidates`, also
/// reports each pattern that matches none of them, saying `unmatched`.
/// Returns the patterns that compiled, whether or not they matched.
fn compile_all(
    at: &str,
    key: &str,
    patterns: &[String],
    candidates: Option<&[&str]>,
    unmatched: &str,
    problems: &mut Vec<Problem>,
) -> Vec<GlobMatcher> {
    let mut matchers = Vec::new();
    for (i, pattern) in patterns.iter().enumerate() {
        let location = format!("{at}.{key}[{i}]");
        match compile(pattern) {
            Ok(matcher) => {
                if let Some(candidates) = candidates
                    && !candidates.iter().any(|entry| matcher.is_match(entry))
                {
                    problems.push(problem(location, format!("`{pattern}` {unmatched}")));
                }
                matchers.push(matcher);
            }
            Err(message) => problems.push(problem(location, format!("`{pattern}` {message}"))),
        }
    }
    matchers
}

fn compile(pattern: &str) -> Result<GlobMatcher, String> {
    if pattern.is_empty() {
        return Err("is empty".into());
    }
    if pattern.starts_with('/') {
        return Err("starts with `/`; patterns are relative to the repository root".into());
    }
    if pattern.starts_with("./") {
        return Err("starts with `./`; drop it".into());
    }
    if pattern.ends_with('/') {
        return Err("ends with `/`; drop it to match the directory".into());
    }
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|err| format!("is not a valid glob: {}", err.kind()))
}

/// The entries matched by `include`, keeping only the outermost: anything
/// inside a kept directory belongs to it. Excluding a directory excludes
/// everything inside it.
fn resolve(entries: &[&str], include: &[GlobMatcher], exclude: &[GlobMatcher]) -> Vec<String> {
    let mut kept = BTreeSet::new();
    let mut excluded = BTreeSet::new();
    // `entries` is sorted, so every directory comes before its contents.
    for &entry in entries {
        if ancestors(entry).any(|dir| kept.contains(dir) || excluded.contains(dir)) {
            continue;
        }
        if any_match(exclude, entry) {
            excluded.insert(entry);
        } else if any_match(include, entry) {
            kept.insert(entry);
        }
    }
    kept.into_iter().map(String::from).collect()
}

fn any_match(globs: &[GlobMatcher], path: &str) -> bool {
    globs.iter().any(|glob| glob.is_match(path))
}

fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(i, _)| &path[..i])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Tree {
        Tree::from_files([
            "Cargo.toml",
            "README.md",
            "core/Cargo.toml",
            "core/src/backprop.rs",
            "core/src/cpu_backend/mod.rs",
            "models/mod.rs",
            "models/llama.rs",
            "models/whisper/mod.rs",
            "models/whisper/audio.rs",
        ])
    }

    fn check(toml: &str) -> Result<Endpoints, Vec<Problem>> {
        Config::parse(toml)
            .expect("test config parses")
            .check(&tree())
    }

    fn locations(problems: &[Problem]) -> Vec<&str> {
        problems.iter().map(|p| p.location.as_str()).collect()
    }

    const HEADER: &str = "[repository]\nowner = \"o\"\nname = \"n\"\n";

    #[test]
    fn resolves_files_and_directories_as_end_points() {
        let endpoints = check(&format!(
            "{HEADER}
            [endpoints.models]
            paths = [\"models/*\"]
            exclude = [\"models/mod.rs\"]
            [endpoints.backends]
            paths = [\"core/src/cpu_backend\"]"
        ))
        .unwrap();
        assert_eq!(endpoints["models"], ["models/llama.rs", "models/whisper"]);
        assert_eq!(endpoints["backends"], ["core/src/cpu_backend"]);
    }

    #[test]
    fn nested_matches_fold_into_the_outermost() {
        let endpoints = check(&format!(
            "{HEADER}
            [endpoints.models]
            paths = [\"models/**\"]
            exclude = [\"models/mod.rs\"]"
        ))
        .unwrap();
        assert_eq!(endpoints["models"], ["models/llama.rs", "models/whisper"]);
    }

    #[test]
    fn star_stays_in_one_directory_and_double_star_reaches_the_root() {
        let endpoints = check(&format!(
            "{HEADER}
            [endpoints.shallow]
            paths = [\"core/*.toml\"]
            [endpoints.manifests]
            paths = [\"**/Cargo.toml\"]"
        ))
        .unwrap();
        assert_eq!(endpoints["shallow"], ["core/Cargo.toml"]);
        assert_eq!(endpoints["manifests"], ["Cargo.toml", "core/Cargo.toml"]);
    }

    #[test]
    fn reports_every_problem_not_just_the_first() {
        let problems = check(&format!(
            "{HEADER}
            [endpoints.models]
            paths = [\"model/*\", \"models/*\"]
            exclude = [\"models/gone.rs\"]
            [types.autograd]
            match = \"any\"
            paths = [\"core/src/backprop.rs\", \"core/src/backprops.rs\"]"
        ))
        .unwrap_err();
        assert_eq!(
            locations(&problems),
            [
                "endpoints.models.paths[0]",
                "endpoints.models.exclude[0]",
                "types.autograd.paths[1]",
            ]
        );
        assert_eq!(problems[0].message, "`model/*` matches nothing");
    }

    #[test]
    fn rejects_malformed_patterns() {
        let problems = check(&format!(
            "{HEADER}
            [endpoints.models]
            paths = [\"/models/*\", \"./models/*\", \"models/\", \"\", \"models/[\"]"
        ))
        .unwrap_err();
        let messages: Vec<_> = problems.iter().map(|p| p.message.as_str()).collect();
        assert!(messages[0].contains("starts with `/`"), "{messages:?}");
        assert!(messages[1].contains("starts with `./`"), "{messages:?}");
        assert!(messages[2].contains("ends with `/`"), "{messages:?}");
        assert!(messages[3].contains("is empty"), "{messages:?}");
        assert!(messages[4].contains("not a valid glob"), "{messages:?}");
        assert_eq!(problems.len(), 5);
    }

    #[test]
    fn everything_excluded_is_a_problem() {
        let problems = check(&format!(
            "{HEADER}
            [endpoints.models]
            paths = [\"models/mod.rs\"]
            exclude = [\"models/*.rs\"]"
        ))
        .unwrap_err();
        assert_eq!(locations(&problems), ["endpoints.models"]);
    }

    #[test]
    fn allow_edits_requires_match_all() {
        let problems = check(&format!(
            "{HEADER}
            [endpoints.models]
            paths = [\"models/*\"]
            [types.model-add]
            match = \"any\"
            files = \"new\"
            paths = [\"models/**\"]
            allow_edits = [\"models/mod.rs\"]"
        ))
        .unwrap_err();
        assert_eq!(locations(&problems), ["types.model-add.allow_edits"]);
    }

    #[test]
    fn empty_lists_are_problems() {
        let problems = check(&format!(
            "{HEADER}
            [endpoints.models]
            paths = []
            [types.docs]
            match = \"all\"
            paths = []"
        ))
        .unwrap_err();
        assert_eq!(
            locations(&problems),
            ["endpoints.models.paths", "types.docs.paths"]
        );
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = Config::parse(&format!(
            "{HEADER}
            [endpoints.models]
            path = [\"models/*\"]"
        ))
        .unwrap_err();
        assert!(err.to_string().contains("unknown field `path`"), "{err}");
    }

    #[test]
    fn match_mode_is_required() {
        let err = Config::parse(&format!(
            "{HEADER}
            [endpoints.models]
            paths = [\"models/*\"]
            [types.docs]
            paths = [\"**/*.md\"]"
        ))
        .unwrap_err();
        assert!(err.to_string().contains("missing field `match`"), "{err}");
    }

    #[test]
    fn excluding_a_directory_excludes_its_contents() {
        let endpoints = check(&format!(
            "{HEADER}
            [endpoints.models]
            paths = [\"models/**\"]
            exclude = [\"models/whisper\", \"models/mod.rs\"]"
        ))
        .unwrap();
        assert_eq!(endpoints["models"], ["models/llama.rs"]);
    }

    #[test]
    fn excluding_an_ancestor_of_a_match_is_not_stale() {
        let endpoints = check(&format!(
            "{HEADER}
            [endpoints.modules]
            paths = [\"**/mod.rs\"]
            exclude = [\"models\"]"
        ))
        .unwrap();
        assert_eq!(endpoints["modules"], ["core/src/cpu_backend/mod.rs"]);
    }

    #[test]
    fn exclude_must_remove_something_paths_matches() {
        // `core/src/backprop.rs` exists, but `models/*` never reaches it.
        let problems = check(&format!(
            "{HEADER}
            [endpoints.models]
            paths = [\"models/*\"]
            exclude = [\"core/src/backprop.rs\"]"
        ))
        .unwrap_err();
        assert_eq!(locations(&problems), ["endpoints.models.exclude[0]"]);
        assert_eq!(
            problems[0].message,
            "`core/src/backprop.rs` excludes nothing that `paths` matches"
        );
    }

    #[test]
    fn unmatched_paths_are_reported_once() {
        let problems = check(&format!(
            "{HEADER}
            [endpoints.models]
            paths = [\"model/*\"]
            exclude = [\"models/mod.rs\"]"
        ))
        .unwrap_err();
        assert_eq!(locations(&problems), ["endpoints.models.paths[0]"]);
    }
}
