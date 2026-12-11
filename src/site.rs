//! The site the daily run publishes: a folder per target, named by its
//! slug (`owner-name`), holding its report, and at the root a page that
//! lists them.
//!
//! The workflow runs once per target that [`targets`] lists, and [`build`]
//! puts their reports together.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::config::Config;
use crate::order::Lane;

/// A target, as the workflow's matrix takes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Target {
    /// Its TOML file, as given.
    pub target: String,
    /// `owner-name`: its page's folder, and what its snapshot, history and
    /// cache are named by.
    pub slug: String,
    /// `owner/name`.
    pub repository: String,
    /// The branch its revision is, as `[repository] branch` says.
    pub branch: String,
    /// Its board's URL, or empty: an expression in a workflow reads a
    /// missing value as equal to an empty one.
    pub board: String,
    /// The lanes whose plans the workflow builds, each in a job of its own:
    /// each review lane, for a target with `[fork]` steps and a sandbox to
    /// run them in; else none.
    pub lanes: Vec<String>,
}

/// The targets of `files`, each a target's TOML, in the order given. Two
/// targets of one repository would share a folder, so they are refused,
/// as is a slug that isn't a plain name.
pub fn targets(files: &[PathBuf]) -> Result<Vec<Target>> {
    let mut found: Vec<Target> = Vec::new();
    for file in files {
        let config = Config::load(file)?;
        let slug = config.repository.slug();
        if !plain(&slug) {
            bail!(
                "{}: {slug} is not a plain name, of letters, digits, `-`, `_` and `.`",
                file.display()
            );
        }
        if let Some(other) = found.iter().find(|t| t.slug == slug) {
            bail!("{} and {} are both {slug}", other.target, file.display());
        }
        config
            .board()
            .with_context(|| format!("{}: [board]", file.display()))?;
        found.push(Target {
            target: file.display().to_string(),
            slug,
            repository: format!("{}/{}", config.repository.owner, config.repository.name),
            branch: config.repository.branch.clone(),
            board: config
                .board
                .as_ref()
                .map_or(String::new(), |b| b.url.clone()),
            lanes: match config.fork.steps.is_empty() || config.fork.sandbox.is_none() {
                true => Vec::new(),
                false => (Lane::REVIEW.iter())
                    .map(|lane| lane.name().to_string())
                    .collect(),
            },
        });
    }
    Ok(found)
}

/// A name GitHub would give a repository or its owner, and not `.` or
/// `..`: safe in a path, a URL and a script's string alike.
fn plain(slug: &str) -> bool {
    !slug.is_empty()
        && !slug.starts_with('.')
        && slug
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// Puts the site together in `out`: each target's report, the files of
/// `reports/<slug>/` as the workflow downloads them, in `out/<slug>/`, and the page listing them in `out/index.html`. A target
/// without a report stops it, so that no page goes missing from the site.
/// With `forward`, a target's slug, a link to the root with a fragment goes
/// on to that target's page: from when its report was the whole site.
pub fn build(targets: &[Target], reports: &Path, out: &Path, forward: Option<&str>) -> Result<()> {
    if let Some(slug) = forward
        && !targets.iter().any(|t| t.slug == slug)
    {
        bail!("{slug}, to forward the root's links to, is not one of the targets");
    }
    let from = |target: &Target| reports.join(&target.slug);
    let missing: Vec<&str> = targets
        .iter()
        .filter(|target| !from(target).join("index.html").is_file())
        .map(|target| target.slug.as_str())
        .collect();
    if !missing.is_empty() {
        bail!(
            "no report for {}, in {}: the site is left as it was",
            missing.join(", "),
            reports.display()
        );
    }
    let mut summaries = BTreeMap::new();
    for target in targets {
        let folder = out.join(&target.slug);
        copy(&from(target), &folder)?;
        if let Some(summary) = summary(&folder.join("report.json")) {
            summaries.insert(target.slug.as_str(), summary);
        }
    }
    let page = index(targets, &summaries, forward);
    let path = out.join("index.html");
    std::fs::write(&path, page).with_context(|| format!("writing {}", path.display()))
}

/// Copies the files of `from` into `to`, and those of its folders.
fn copy(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for entry in std::fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let path = entry.path();
        let into = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy(&path, &into)?;
        } else {
            std::fs::copy(&path, &into)
                .with_context(|| format!("copying {} to {}", path.display(), into.display()))?;
        }
    }
    Ok(())
}

/// What the root page says of a report: its open pull requests and issues
/// (all of them, as the history counts them), the day its snapshot was
/// brought up to date, and the commit compared with. None when its JSON
/// can't be read.
fn summary(json: &Path) -> Option<String> {
    let text = std::fs::read_to_string(json).ok()?;
    let report: serde_json::Value = serde_json::from_str(&text).ok()?;
    let changes = report.get("changes")?.as_array()?.len();
    let issues = usize::try_from(report.get("open_issues")?.as_u64()?).ok()?;
    let plural = |n: usize, one: &str| match n {
        1 => format!("1 {one}"),
        n => format!("{n} {one}s"),
    };
    let mut summary = format!(
        "{} and {} open",
        plural(changes, "pull request"),
        plural(issues, "issue")
    );
    if let Some(day) = report
        .get("synced_at")
        .and_then(|at| at.as_str())
        .and_then(|at| at.get(..10))
    {
        let _ = write!(summary, " on {day}");
    }
    if let (Some(rev), Some(commit)) = (
        report.get("rev").and_then(|rev| rev.as_str()),
        report.get("commit").and_then(|commit| commit.as_str()),
    ) {
        let _ = write!(
            summary,
            ", compared with {rev} ({})",
            commit.get(..12).unwrap_or(commit)
        );
    }
    Some(summary)
}

const STYLE: &str = "
:root { color-scheme: light dark; --text: #1f2328; --muted: #59636e; --link: #0969da;
  --page: #ffffff; --line: #d1d9e0; }
@media (prefers-color-scheme: dark) {
  :root { --text: #f0f6fc; --muted: #9198a1; --link: #4493f8; --page: #0d1117;
    --line: #3d444d; }
}
body { margin: 0; background: var(--page); color: var(--text);
  font: 16px/1.5 -apple-system, BlinkMacSystemFont, 'Segoe UI', Helvetica, Arial, sans-serif; }
main { max-width: 720px; margin: 0 auto; padding: 32px 16px; }
h1 { font-size: 24px; margin: 0 0 8px; }
p { color: var(--muted); margin: 0 0 24px; }
ul { list-style: none; padding: 0; margin: 0; }
li { border-top: 1px solid var(--line); padding: 12px 0; }
li:last-child { border-bottom: 1px solid var(--line); }
a { color: var(--link); font-weight: 600; text-decoration: none; }
a:hover { text-decoration: underline; }
small { display: block; color: var(--muted); font-size: 14px; }
";

/// The root page: each target's name, linking to its folder, with what its
/// report says.
fn index(targets: &[Target], summaries: &BTreeMap<&str, String>, forward: Option<&str>) -> String {
    let mut page = String::from(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>Contribution impact ranking</title>\n",
    );
    if let Some(slug) = forward {
        // A plain name: safe in the script's string.
        let _ = writeln!(
            page,
            "<script>\n// A link to a row of the page that was once the whole site.\n\
             if (location.hash.length > 1) location.replace('{slug}/' + location.hash);\n\
             </script>"
        );
    }
    let _ = writeln!(
        page,
        "<style>{STYLE}</style>\n</head>\n<body>\n<main>\n<h1>Contribution impact ranking</h1>\n\
         <p>Each repository's open pull requests in review order, from a report brought up to \
         date daily.</p>\n<ul>"
    );
    for target in targets {
        let _ = write!(
            page,
            "<li><a href=\"{}/\">{}</a>",
            target.slug,
            esc(&target.repository)
        );
        if let Some(summary) = summaries.get(target.slug.as_str()) {
            let _ = write!(page, "<small>{}</small>", esc(summary));
        }
        let _ = writeln!(page, "</li>");
    }
    let _ = writeln!(page, "</ul>\n</main>\n</body>\n</html>");
    page
}

fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toml(dir: &Path, file: &str, repository: &str, extra: &str) -> PathBuf {
        let path = dir.join(file);
        std::fs::write(
            &path,
            format!("[repository]\n{repository}\n{extra}\n[endpoints.models]\npaths = [\"m/*\"]\n"),
        )
        .unwrap();
        path
    }

    #[test]
    fn each_target_is_listed_with_its_branch_and_board() {
        let dir = tempfile::tempdir().unwrap();
        let candle = toml(
            dir.path(),
            "candle.toml",
            "owner = \"huggingface\"\nname = \"candle\"",
            "[board]\nurl = \"https://github.com/users/someone/projects/2\"\n\
             [fork.sandbox]\nimage = \"rust:1\"\n[[fork.steps]]\nname = \"check\"\n\
             run = [\"cargo\", \"check\"]",
        );
        let lean = toml(
            dir.path(),
            "lean.toml",
            "owner = \"leanprover\"\nname = \"lean4\"\nbranch = \"master\"",
            "",
        );
        let found = targets(&[candle.clone(), lean.clone()]).unwrap();
        assert_eq!(
            found,
            [
                Target {
                    target: candle.display().to_string(),
                    slug: "huggingface-candle".into(),
                    repository: "huggingface/candle".into(),
                    branch: "main".into(),
                    board: "https://github.com/users/someone/projects/2".into(),
                    lanes: vec!["fast".into(), "standard".into(), "careful".into()],
                },
                Target {
                    target: lean.display().to_string(),
                    slug: "leanprover-lean4".into(),
                    repository: "leanprover/lean4".into(),
                    branch: "master".into(),
                    board: String::new(),
                    lanes: Vec::new(),
                },
            ]
        );
        // As the workflow's matrix reads them.
        let json = serde_json::to_string(&found[1]).unwrap();
        assert!(json.contains("\"slug\":\"leanprover-lean4\""), "{json}");
        assert!(json.contains("\"board\":\"\""), "{json}");
        assert!(json.contains("\"lanes\":[]"), "{json}");
        // Steps without a sandbox aren't built in the workflow.
        let unsandboxed = toml(
            dir.path(),
            "unsandboxed.toml",
            "owner = \"o\"\nname = \"n\"",
            "[[fork.steps]]\nname = \"check\"\nrun = [\"cargo\", \"check\"]",
        );
        assert_eq!(
            targets(&[unsandboxed]).unwrap()[0].lanes,
            Vec::<String>::new()
        );
    }

    #[test]
    fn two_targets_of_one_repository_or_a_bad_board_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let one = toml(dir.path(), "a.toml", "owner = \"o\"\nname = \"n\"", "");
        let two = toml(dir.path(), "b.toml", "owner = \"o\"\nname = \"n\"", "");
        let err = targets(&[one.clone(), two]).unwrap_err().to_string();
        assert!(err.contains("are both o-n"), "{err}");
        let board = toml(
            dir.path(),
            "c.toml",
            "owner = \"o\"\nname = \"c\"",
            "[board]\nurl = \"https://example.com/board\"",
        );
        let err = format!("{:#}", targets(&[one.clone(), board]).unwrap_err());
        assert!(err.contains("[board]"), "{err}");
        let odd = toml(dir.path(), "d.toml", "owner = \"o\"\nname = \"x'y\"", "");
        let err = targets(&[odd]).unwrap_err().to_string();
        assert!(err.contains("not a plain name"), "{err}");
        assert!(plain("a-b_c.d") && !plain("..") && !plain("") && !plain("a/b"));
    }

    #[test]
    fn this_repository_s_targets_are_listed() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files: Vec<PathBuf> = std::fs::read_dir(root.join("targets"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "toml"))
            .collect();
        files.sort();
        let found = targets(&files).unwrap();
        let candle = found
            .iter()
            .find(|t| t.slug == "huggingface-candle")
            .unwrap();
        assert_eq!(candle.branch, "main");
        assert_eq!(
            candle.board,
            "https://github.com/users/DrJesseGlass/projects/2"
        );
        // Candle's picks are built, sandboxed; those of targets without
        // steps aren't.
        assert_eq!(candle.lanes, ["fast", "standard", "careful"]);
        assert!(found.iter().any(|t| t.lanes.is_empty()));
    }

    fn target(slug: &str, repository: &str) -> Target {
        Target {
            target: format!("targets/{slug}.toml"),
            slug: slug.into(),
            repository: repository.into(),
            branch: "main".into(),
            board: String::new(),
            lanes: Vec::new(),
        }
    }

    fn report(reports: &Path, slug: &str, json: &str) {
        let dir = reports.join(slug);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), format!("<p>{slug}</p>")).unwrap();
        std::fs::write(dir.join("report.json"), json).unwrap();
    }

    #[test]
    fn the_site_has_a_folder_per_target_and_a_page_listing_them() {
        let dir = tempfile::tempdir().unwrap();
        let (reports, out) = (dir.path().join("reports"), dir.path().join("site"));
        report(
            &reports,
            "o-candle",
            r#"{"rev": "origin/main", "commit": "27c71477232e245c413d7f8d8ce8d466d97fe5a5",
                "synced_at": "2026-12-08T05:30:00Z", "changes": [1, 2], "issues": [],
                "open_issues": 1}"#,
        );
        report(&reports, "o-lean", "not json");
        let both = [target("o-candle", "o/candle"), target("o-lean", "o/<lean>")];
        build(&both, &reports, &out, Some("o-candle")).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("o-lean/index.html")).unwrap(),
            "<p>o-lean</p>"
        );
        assert!(out.join("o-candle/report.json").is_file());
        let page = std::fs::read_to_string(out.join("index.html")).unwrap();
        assert!(page.contains(
            "<li><a href=\"o-candle/\">o/candle</a><small>2 pull requests and 1 issue open on \
             2026-12-08, compared with origin/main (27c71477232e)</small></li>"
        ));
        // A report whose JSON can't be read is listed without a summary.
        assert!(page.contains("<li><a href=\"o-lean/\">o/&lt;lean&gt;</a></li>"));
        assert!(page.contains("location.replace('o-candle/' + location.hash)"));
        assert!(page.is_ascii());

        // Without forwarding, the root keeps its links.
        build(&both, &reports, &out, None).unwrap();
        let page = std::fs::read_to_string(out.join("index.html")).unwrap();
        assert!(!page.contains("<script>"));
    }

    #[test]
    fn a_target_without_a_report_leaves_the_site_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let (reports, out) = (dir.path().join("reports"), dir.path().join("site"));
        report(&reports, "o-a", "{}");
        let both = [target("o-a", "o/a"), target("o-b", "o/b")];
        let err = build(&both, &reports, &out, None).unwrap_err().to_string();
        assert!(err.contains("no report for o-b"), "{err}");
        assert!(!out.join("index.html").exists());
        let err = build(&both[..1], &reports, &out, Some("o-b"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not one of the targets"), "{err}");
    }
}
