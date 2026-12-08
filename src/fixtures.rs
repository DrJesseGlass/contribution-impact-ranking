//! Frozen test data: items recorded once from the source and committed, so
//! tests never call GitHub and don't drift as the live backlog moves, and
//! facts read from the local clone for those items.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::codegraph::CodeGraph;
use crate::conflicts::Conflicts;
use crate::model::Item;
use crate::repeats::Repeats;
use crate::repo::Facts;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fixture {
    /// `owner/name` the items were recorded from.
    pub repository: String,
    pub recorded_at: Timestamp,
    pub items: Vec<Item>,
}

impl Fixture {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Writes the fixture as ASCII-only JSON (see [`to_ascii_json`]).
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        std::fs::write(path, to_ascii_json(self)?)
            .with_context(|| format!("writing {}", path.display()))
    }

    pub fn item(&self, number: u64) -> Option<&Item> {
        self.items.iter().find(|item| item.number == number)
    }

    /// Which numbers to record into `out` for `repository`: the ones given,
    /// or, when none are, the ones already in `out`. Refuses to overwrite a
    /// fixture recorded from a different repository.
    pub fn numbers_to_record(
        out: &Path,
        repository: &str,
        mut numbers: Vec<u64>,
    ) -> Result<Vec<u64>> {
        let existing = if out.exists() {
            Some(Recorded::peek(out)?)
        } else {
            None
        };
        if let Some(existing) = &existing
            && existing.repository != repository
        {
            bail!(
                "{} holds items from {}, not {repository}; choose another --out",
                out.display(),
                existing.repository
            );
        }
        if numbers.is_empty() {
            numbers = existing
                .context("no numbers given, and no existing fixture to re-record")?
                .numbers;
        }
        numbers.sort_unstable();
        numbers.dedup();
        Ok(numbers)
    }
}

/// What a fixture file holds, read without the full schema, so a fixture
/// can be re-recorded after `Item` changes shape.
#[derive(Debug, PartialEq, Eq)]
pub struct Recorded {
    pub repository: String,
    pub numbers: Vec<u64>,
}

impl Recorded {
    pub fn peek(path: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        struct Loose {
            repository: String,
            items: Vec<LooseItem>,
        }
        #[derive(Deserialize)]
        struct LooseItem {
            number: u64,
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let loose: Loose =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        Ok(Self {
            repository: loose.repository,
            numbers: loose.items.into_iter().map(|item| item.number).collect(),
        })
    }
}

/// What the local clone says about a fixture's pull requests, recorded at
/// the heads that fixture holds, so tests of stacks and machines run
/// offline.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct GitFixture {
    /// `owner/name`, as in the [`Fixture`].
    pub repository: String,
    /// The commit the facts were read against.
    pub rev: String,
    pub facts: Vec<Facts>,
    /// The changes that land on a branch other than `rev`'s, each with
    /// the branch: their facts are compared with it, and they with the
    /// changes that land there too.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub landing: BTreeMap<u64, String>,
    /// Conflicts among them, onto `rev`, or the branch each lands on.
    #[serde(default)]
    pub conflicts: Conflicts,
    /// Code repeated at `rev`.
    #[serde(default)]
    pub repeats: Repeats,
    /// The code graph at `rev`, with the facts' changes' blast radius.
    #[serde(default)]
    pub graph: CodeGraph,
}

impl GitFixture {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Writes ASCII-only JSON, like [`Fixture::save`].
    pub fn save(&self, path: &Path) -> Result<()> {
        std::fs::write(path, to_ascii_json(self)?)
            .with_context(|| format!("writing {}", path.display()))
    }

    pub fn facts(&self, number: u64) -> Option<&Facts> {
        self.facts.iter().find(|facts| facts.number == number)
    }
}

/// Pretty JSON with every non-ASCII character, and DEL, written as a `\u`
/// escape, so text recorded from the source (emoji, dashes, CJK) can be
/// committed to a repository that only accepts ASCII. Lossless: parsing the
/// output gives back the same strings.
pub fn to_ascii_json<T: Serialize>(value: &T) -> Result<String> {
    let pretty = serde_json::to_string_pretty(value)?;
    let mut out = String::with_capacity(pretty.len() + 1);
    // serde_json writes non-ASCII only inside strings, where a `\u` escape
    // means the same thing, so escaping every such character is safe.
    for c in pretty.chars() {
        if c.is_ascii() && c != '\x7f' {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out.push('\n');
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_git_fixture_keeps_where_its_changes_land() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("git.json");
        let fixture = GitFixture {
            landing: [(4, "release".to_string())].into(),
            ..Default::default()
        };
        fixture.save(&path).unwrap();
        assert_eq!(GitFixture::load(&path).unwrap().landing, fixture.landing);
        // None, as Candle's, writes nothing.
        GitFixture::default().save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("landing"), "{text}");
        assert!(GitFixture::load(&path).unwrap().landing.is_empty());
    }

    /// A fixture file in an older shape: extra and missing fields beyond
    /// `repository` and the item numbers must not matter.
    fn old_fixture(dir: &Path, repository: &str) -> std::path::PathBuf {
        let path = dir.join("f.json");
        let text = format!(
            r#"{{"repository":"{repository}","recorded_at":"2026-11-26T00:00:00Z",
               "items":[{{"number":3668,"gone":true}},{{"number":344}}]}}"#
        );
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn re_records_the_numbers_already_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let out = old_fixture(dir.path(), "huggingface/candle");
        let numbers = Fixture::numbers_to_record(&out, "huggingface/candle", vec![]).unwrap();
        assert_eq!(numbers, [344, 3668]);
    }

    #[test]
    fn given_numbers_are_sorted_and_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("new.json");
        let numbers = Fixture::numbers_to_record(&out, "o/n", vec![5, 1, 5]).unwrap();
        assert_eq!(numbers, [1, 5]);
    }

    #[test]
    fn refuses_to_overwrite_another_repositorys_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let out = old_fixture(dir.path(), "huggingface/candle");
        for numbers in [vec![], vec![1]] {
            let err = Fixture::numbers_to_record(&out, "other/repo", numbers).unwrap_err();
            assert!(
                err.to_string()
                    .contains("holds items from huggingface/candle, not other/repo"),
                "{err}"
            );
        }
    }

    #[test]
    fn nothing_to_record_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent.json");
        let err = Fixture::numbers_to_record(&absent, "o/n", vec![]).unwrap_err();
        assert!(err.to_string().contains("no numbers given"), "{err}");
    }

    #[test]
    fn escapes_everything_outside_printable_ascii() {
        let text = "caf\u{e9} \u{2014} \u{1f680} del\u{7f} tab\t";
        let json = to_ascii_json(&text).unwrap();
        assert_eq!(
            json,
            "\"caf\\u00e9 \\u2014 \\ud83d\\ude80 del\\u007f tab\\t\"\n"
        );
        assert!(
            json.bytes()
                .all(|b| b == b'\n' || (0x20..0x7f).contains(&b))
        );
        let back: String = serde_json::from_str(&json).unwrap();
        assert_eq!(back, text);
    }

    #[test]
    fn escapes_keys_too() {
        let mut map = std::collections::BTreeMap::new();
        map.insert("cl\u{e9}", 1);
        let json = to_ascii_json(&map).unwrap();
        assert!(json.contains("\"cl\\u00e9\": 1"), "{json}");
    }
}
