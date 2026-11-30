//! Cargo manifests (M1 step 10): the version each dependency is required
//! at, so a change that bumps one is found from its diff, whoever made it:
//! Dependabot, or someone who bumped it with the code changes it needs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The tables that list dependencies, at the top of a manifest and under
/// each `[target.<cfg>]`.
const TABLES: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// A dependency whose required version a change changes, in one manifest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Bump {
    /// The crate's name, which `package` gives when the key renames it.
    pub name: String,
    pub from: String,
    pub to: String,
    /// What the revision compared with requires now, if it lists the
    /// dependency there: a bump main has caught up with, or moved past.
    pub now: Option<String>,
}

/// Each dependency `text` requires a version of, by the table it is listed
/// in and the crate's name: `("dependencies", "rand")`,
/// `("workspace.dependencies", "half")`. A dependency on a path, a git
/// repository or the workspace's version has none. `None` if `text` isn't
/// TOML.
pub fn requirements(text: &str) -> Option<BTreeMap<(String, String), String>> {
    let manifest: toml::Table = text.parse().ok()?;
    let mut out = BTreeMap::new();
    let mut read = |table: Option<&toml::Value>, at: String| {
        let Some(table) = table.and_then(toml::Value::as_table) else {
            return;
        };
        for (key, spec) in table {
            let (name, version) = match spec {
                toml::Value::String(version) => (key.as_str(), Some(version.as_str())),
                toml::Value::Table(spec) => (
                    spec.get("package")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(key),
                    spec.get("version").and_then(toml::Value::as_str),
                ),
                _ => (key.as_str(), None),
            };
            if let Some(version) = version {
                out.insert((at.clone(), name.to_string()), version.to_string());
            }
        }
    };
    for table in TABLES {
        read(manifest.get(table), table.to_string());
    }
    if let Some(workspace) = manifest.get("workspace").and_then(toml::Value::as_table) {
        read(
            workspace.get("dependencies"),
            "workspace.dependencies".to_string(),
        );
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for (target, tables) in targets {
            for table in TABLES {
                read(tables.get(table), format!("target.{target}.{table}"));
            }
        }
    }
    Some(out)
}

/// The dependencies a change from `before` to `after` bumps: listed in both
/// with a version, and a different one. A dependency added or removed is
/// no bump. `now` is the manifest at the revision compared with, if it has
/// one; a dependency it lists in another table than the bump's has its
/// version from there. `None` if either side isn't TOML.
pub fn bumps(before: &str, after: &str, now: Option<&str>) -> Option<Vec<Bump>> {
    let (before, after) = (requirements(before)?, requirements(after)?);
    let now = now.and_then(requirements).unwrap_or_default();
    let mut bumps: Vec<Bump> = after
        .iter()
        .filter_map(|(key, to)| {
            let from = before.get(key).filter(|from| *from != to)?;
            Some(Bump {
                name: key.1.clone(),
                from: from.clone(),
                to: to.clone(),
                now: now
                    .get(key)
                    .or_else(|| {
                        now.iter()
                            .find(|((_, name), _)| *name == key.1)
                            .map(|(_, version)| version)
                    })
                    .cloned(),
            })
        })
        .collect();
    bumps.sort();
    bumps.dedup();
    Some(bumps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirements_are_read_from_every_dependency_table() {
        let found = requirements(
            r#"
            [package]
            name = "x"
            version = "0.1.0"
            [dependencies]
            rand = "0.9"
            half = { version = "2.5", features = ["num-traits"] }
            core = { package = "candle-core", version = "0.9" }
            local = { path = "../local" }
            shared = { workspace = true }
            [dependencies.serde]
            version = "1"
            [dev-dependencies]
            criterion = "0.5"
            [target.'cfg(unix)'.dependencies]
            libc = "0.2"
            [workspace.dependencies]
            cudarc = "0.19.8"
            "#,
        )
        .unwrap();
        let found: Vec<(&str, &str, &str)> = found
            .iter()
            .map(|((at, name), version)| (at.as_str(), name.as_str(), version.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("dependencies", "candle-core", "0.9"),
                ("dependencies", "half", "2.5"),
                ("dependencies", "rand", "0.9"),
                ("dependencies", "serde", "1"),
                ("dev-dependencies", "criterion", "0.5"),
                ("target.cfg(unix).dependencies", "libc", "0.2"),
                ("workspace.dependencies", "cudarc", "0.19.8"),
            ]
        );
        assert!(requirements("[dependencies\nrand = 1").is_none());
    }

    #[test]
    fn a_bump_changes_a_listed_version() {
        let before = "[dependencies]\nrand = \"0.8\"\nzip = \"1\"\nold = \"1\"\n\
                      [dev-dependencies]\nrand = \"0.8\"\n";
        let after = "[dependencies]\nrand = \"0.9\"\nzip = \"1\"\nnew = \"1\"\n\
                     [dev-dependencies]\nrand = \"0.9\"\n";
        let now = "[dependencies]\nrand = \"0.8.5\"\n";
        // The same bump in two tables is one; adding or removing a
        // dependency is none; what main has now comes along, from another
        // table if need be.
        assert_eq!(
            bumps(before, after, Some(now)).unwrap(),
            [Bump {
                name: "rand".into(),
                from: "0.8".into(),
                to: "0.9".into(),
                now: Some("0.8.5".into()),
            }]
        );
        assert_eq!(bumps(before, after, None).unwrap()[0].now, None);
        assert_eq!(bumps(before, before, None).unwrap(), []);
        assert!(bumps(before, "not toml [", None).is_none());
    }
}
