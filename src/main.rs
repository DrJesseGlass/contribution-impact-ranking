use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use contribution_impact_ranking::classify::{Classification, Classifier, Touch};
use contribution_impact_ranking::config::{Config, Repository};
use contribution_impact_ranking::fixtures::Fixture;
use contribution_impact_ranking::github::{self, GitHub, Http};
use contribution_impact_ranking::model::{Item, ItemKind, ItemState};
use contribution_impact_ranking::repo;
use contribution_impact_ranking::snapshot;
use contribution_impact_ranking::store::Store;
use jiff::Timestamp;

/// Ranks a GitHub repository's open pull requests and issues by impact.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Validate a target config against a revision of a local clone.
    ///
    /// Every path pattern must match something at that revision. Prints the
    /// number of end points of each kind.
    CheckConfig {
        /// The target's TOML file, e.g. targets/huggingface-candle.toml.
        config: PathBuf,
        /// A local clone of the target repository.
        #[arg(long)]
        repo: PathBuf,
        /// The revision to check against: a branch, tag or commit. Use the
        /// target's default branch, e.g. upstream/main.
        #[arg(long, default_value = "HEAD")]
        rev: String,
        /// Also list every end point.
        #[arg(long)]
        list: bool,
    },
    /// Record issues and pull requests from GitHub as a frozen test fixture.
    ///
    /// Fetches each item with all of its files and commits and writes them
    /// as ASCII-only JSON. With no numbers, re-records the numbers already in
    /// the output file. Reads the token from GITHUB_TOKEN, or else from
    /// `gh auth token`.
    RecordFixtures {
        /// The target's TOML file; its [repository] says where to fetch from.
        #[arg(long)]
        target: PathBuf,
        /// The fixture file to write, e.g. tests/fixtures/huggingface-candle.json.
        #[arg(long)]
        out: PathBuf,
        /// Issue and pull request numbers.
        numbers: Vec<u64>,
    },
    /// Bring a local SQLite snapshot of a target's open issues and pull
    /// requests up to date.
    ///
    /// The first run fetches every open item. Later runs fetch only items
    /// updated since the last run, including ones closed or merged since.
    /// --full fetches every open item again, re-checks tracked items that
    /// are no longer open, and drops those GitHub no longer has. Run it now
    /// and then. Reads the token like record-fixtures.
    Snapshot {
        /// The target's TOML file; its [repository] says where to fetch from.
        #[arg(long)]
        target: PathBuf,
        /// The snapshot file. Defaults to data/<owner>-<name>.sqlite.
        #[arg(long)]
        db: Option<PathBuf>,
        /// Fetch every open item, not just what changed.
        #[arg(long)]
        full: bool,
    },
    /// Show the types and reach of the pull requests in a snapshot.
    ///
    /// Each is compared with a revision of a local clone, normally the
    /// target's default branch: an end point that revision lacks is one the
    /// pull request adds. Reach is by path alone for now (L0). Run `snapshot`
    /// first.
    Analyze {
        /// The target's TOML file.
        #[arg(long)]
        target: PathBuf,
        /// A local clone of the target repository.
        #[arg(long)]
        repo: PathBuf,
        /// The revision to compare with: the target's default branch, e.g.
        /// upstream/main. Required, since a clone's checkout is often a
        /// feature branch, which would make additions look like edits.
        #[arg(long)]
        rev: String,
        /// The snapshot file. Defaults to data/<owner>-<name>.sqlite.
        #[arg(long)]
        db: Option<PathBuf>,
        /// Only these pull requests, in any state. Defaults to every open one.
        numbers: Vec<u64>,
    },
}

fn main() -> Result<ExitCode> {
    match Cli::parse().command {
        Command::CheckConfig {
            config,
            repo,
            rev,
            list,
        } => check_config(&config, &repo, &rev, list),
        Command::RecordFixtures {
            target,
            out,
            numbers,
        } => record_fixtures(&target, &out, numbers),
        Command::Snapshot { target, db, full } => snapshot(&target, db, full),
        Command::Analyze {
            target,
            repo,
            rev,
            db,
            numbers,
        } => analyze(&target, &repo, &rev, db, &numbers),
    }
}

fn default_db(repository: &Repository) -> PathBuf {
    PathBuf::from(format!(
        "data/{}-{}.sqlite",
        repository.owner, repository.name
    ))
}

fn analyze(
    target: &Path,
    repo_path: &Path,
    rev: &str,
    db: Option<PathBuf>,
    numbers: &[u64],
) -> Result<ExitCode> {
    let config = Config::load(target)?;
    let Repository { owner, name } = &config.repository;
    let repo = format!("{owner}/{name}");
    let db = db.unwrap_or_else(|| default_db(&config.repository));
    if !db.exists() {
        bail!("{} does not exist; run `snapshot` first", db.display());
    }
    let store = Store::open(&db)?;
    let commit = repo::resolve_commit(repo_path, rev)?;
    let classifier = Classifier::new(&config, repo::tree_at(repo_path, &commit)?)?;

    let mut items: Vec<Item> = store
        .items(&repo)?
        .into_iter()
        .filter(|item| item.kind == ItemKind::Change)
        .filter(|item| {
            if numbers.is_empty() {
                item.state == ItemState::Open
            } else {
                numbers.contains(&item.number)
            }
        })
        .collect();
    for number in numbers {
        if !items.iter().any(|item| item.number == *number) {
            eprintln!(
                "warning: #{number} is not a pull request in {}",
                db.display()
            );
        }
    }
    items.sort_by_key(|item| std::cmp::Reverse(item.number));

    println!(
        "{repo}: {} pull requests, compared with {rev} ({})",
        items.len(),
        &commit[..12]
    );
    let counts: Vec<String> = classifier
        .counts()
        .iter()
        .map(|(kind, count)| format!("{kind} {count}"))
        .collect();
    println!("end points: {}", counts.join(", "));
    println!("reach: +N end points added, ~N edited\n");

    let mut tally: BTreeMap<String, usize> = BTreeMap::new();
    for item in &items {
        let classification = classifier.classify(item);
        for line in describe(&classifier, item, &classification) {
            println!("{line}");
        }
        let names = classification.types.iter().map(|t| t.name.clone());
        let names: Vec<String> = names.collect();
        if names.is_empty() {
            *tally.entry("(none)".to_string()).or_default() += 1;
        }
        for name in names {
            *tally.entry(name).or_default() += 1;
        }
    }
    let tally: Vec<String> = tally
        .iter()
        .map(|(name, count)| format!("{name} {count}"))
        .collect();
    println!("\ntypes: {}", tally.join(", "));
    Ok(ExitCode::SUCCESS)
}

/// One line per pull request, plus one per type that also changes more.
fn describe(classifier: &Classifier, item: &Item, c: &Classification) -> Vec<String> {
    let types: Vec<&str> = c.types.iter().map(|t| t.name.as_str()).collect();
    let types = if types.is_empty() {
        "-".to_string()
    } else {
        types.join(", ")
    };
    let mut reach: Vec<String> = c
        .reach
        .endpoints
        .keys()
        .map(|kind| {
            let added = c.reach.touching(kind, Touch::Adds).count();
            let edited = c.reach.touching(kind, Touch::Edits).count();
            let mut parts = vec![kind.to_string()];
            if added > 0 {
                parts.push(format!("+{added}"));
            }
            if edited > 0 {
                parts.push(format!("~{edited}"));
            }
            parts.join(" ")
        })
        .collect();
    if !c.reach.shared.is_empty() {
        let n = c.reach.shared.len();
        reach.push(format!("{n} shared file{}", if n == 1 { "" } else { "s" }));
    }
    if let Some(change) = &item.change
        && (change.files.len() as u64) < change.file_count
    {
        // Types that need every file can't match, and reach is partial.
        reach.push(format!(
            "file list incomplete: {} of {}",
            change.files.len(),
            change.file_count
        ));
    }
    let mut lines = vec![format!(
        "#{:<5} {types:<32} {}",
        item.number,
        reach.join(", ")
    )];
    for t in c.types.iter().filter(|t| !t.also_changes.is_empty()) {
        // Group by end point, and other files by top-level directory, so
        // 40 files in one place read as one entry.
        let mut groups: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for path in &t.also_changes {
            let label = match classifier.endpoint_of(path) {
                Some((_, endpoint)) => endpoint.to_string(),
                None => path.split('/').next().unwrap_or(path).to_string(),
            };
            groups.entry(label).or_default().push(path);
        }
        let mut groups: Vec<(String, Vec<&str>)> = groups.into_iter().collect();
        groups.sort_by_key(|(_, paths)| std::cmp::Reverse(paths.len()));
        let mut shown: Vec<String> = groups
            .iter()
            .take(6)
            .map(|(label, paths)| match paths.as_slice() {
                [only] if classifier.endpoint_of(only).is_none() => only.to_string(),
                [_] => label.clone(),
                _ => format!("{label} ({} files)", paths.len()),
            })
            .collect();
        if groups.len() > 6 {
            shown.push(format!("and {} more", groups.len() - 6));
        }
        lines.push(format!(
            "       {} also changes {} file{}: {}",
            t.name,
            t.also_changes.len(),
            if t.also_changes.len() == 1 { "" } else { "s" },
            shown.join(", ")
        ));
    }
    lines
}

fn snapshot(target: &Path, db: Option<PathBuf>, full: bool) -> Result<ExitCode> {
    let config = Config::load(target)?;
    let Repository { owner, name } = &config.repository;
    let repo = format!("{owner}/{name}");
    let db = db.unwrap_or_else(|| default_db(&config.repository));
    let mut store = Store::open(&db)?;
    let github = GitHub::new(Http::new(github::token()?), owner, name);
    let synced = snapshot::sync(&github, &mut store, &repo, full)?;

    println!("{}: {repo}", db.display());
    for kind in &synced {
        let noun = match kind.kind {
            ItemKind::Change => "pull requests",
            ItemKind::Issue => "issues",
        };
        let scope = match kind.since {
            None => "every open item".to_string(),
            Some(since) => format!("updated since {since}"),
        };
        println!(
            "  {noun} ({scope}): fetched {}; {} new, {} updated, {} closed or merged, \
             {} removed, {} skipped; {} open",
            kind.fetched,
            kind.added,
            kind.updated,
            kind.closed,
            kind.removed,
            kind.skipped,
            kind.open
        );
        if let Some(total) = kind.open_per_source
            && total != kind.open
        {
            eprintln!(
                "warning: GitHub reports {total} open {noun}, but the snapshot has {}",
                kind.open
            );
        }
    }
    print_usage(&github);
    Ok(ExitCode::SUCCESS)
}

fn print_usage<T: github::Transport>(github: &GitHub<T>) {
    let usage = github.usage();
    let remaining = usage
        .remaining
        .map_or_else(|| "unknown".to_string(), |n| n.to_string());
    println!(
        "GitHub GraphQL cost: {} points, {remaining} left this hour",
        usage.cost
    );
}

fn record_fixtures(target: &Path, out: &Path, numbers: Vec<u64>) -> Result<ExitCode> {
    let config = Config::load(target)?;
    let Repository { owner, name } = &config.repository;
    let numbers = Fixture::numbers_to_record(out, &format!("{owner}/{name}"), numbers)?;

    let github = GitHub::new(Http::new(github::token()?), owner, name);
    let items = github.items(&numbers)?;
    for item in &items {
        if let Some(change) = &item.change
            && change.is_truncated()
        {
            eprintln!(
                "warning: #{} lists {} of {} files and {} of {} commits; GitHub caps these lists",
                item.number,
                change.files.len(),
                change.file_count,
                change.commits.len(),
                change.commit_count
            );
        }
    }
    let changes = items.iter().filter(|i| i.kind == ItemKind::Change).count();
    let issues = items.len() - changes;
    let fixture = Fixture {
        repository: format!("{owner}/{name}"),
        recorded_at: Timestamp::now(),
        items,
    };
    fixture.save(out)?;

    println!(
        "{}: {changes} pull requests and {issues} issues from {owner}/{name}",
        out.display()
    );
    print_usage(&github);
    Ok(ExitCode::SUCCESS)
}

fn check_config(config_path: &Path, repo_path: &Path, rev: &str, list: bool) -> Result<ExitCode> {
    let config = Config::load(config_path)?;
    let commit = repo::resolve_commit(repo_path, rev)?;
    let tree = repo::tree_at(repo_path, &commit)?;
    let target = format!(
        "{}/{} at {rev} ({}, {} files)",
        config.repository.owner,
        config.repository.name,
        &commit[..12],
        tree.file_count()
    );

    let endpoints = match config.check(&tree) {
        Ok(endpoints) => endpoints,
        Err(problems) => {
            eprintln!(
                "{}: {} problem(s) against {target}",
                config_path.display(),
                problems.len()
            );
            for problem in &problems {
                eprintln!("  {problem}");
            }
            return Ok(ExitCode::FAILURE);
        }
    };

    println!("{}: ok against {target}", config_path.display());
    println!("end points:");
    let width = endpoints.keys().map(String::len).max().unwrap_or(0);
    for (kind, paths) in &endpoints {
        println!("  {kind:<width$}  {}", paths.len());
        if list {
            for path in paths {
                println!("    {path}");
            }
        }
    }
    let types: Vec<_> = config.types.keys().map(String::as_str).collect();
    println!("types: {}", types.join(", "));
    Ok(ExitCode::SUCCESS)
}
