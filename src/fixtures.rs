//! Frozen test data: items recorded once from the source and committed, so
//! tests never call GitHub and don't drift as the live backlog moves.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::model::Item;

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

    /// The item numbers in a fixture file, read without the full schema, so
    /// a fixture can be re-recorded after `Item` changes shape.
    pub fn numbers_in(path: &Path) -> Result<Vec<u64>> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let value: serde_json::Value =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        value
            .get("items")
            .and_then(|items| items.as_array())
            .with_context(|| format!("{}: no `items` list", path.display()))?
            .iter()
            .map(|item| {
                item.get("number")
                    .and_then(|n| n.as_u64())
                    .with_context(|| format!("{}: an item has no `number`", path.display()))
            })
            .collect()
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
