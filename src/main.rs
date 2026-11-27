use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use contribution_impact_ranking::config::{Config, Repository};
use contribution_impact_ranking::fixtures::Fixture;
use contribution_impact_ranking::github::{self, GitHub, Http};
use contribution_impact_ranking::model::ItemKind;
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
    }
}

fn snapshot(target: &Path, db: Option<PathBuf>, full: bool) -> Result<ExitCode> {
    let config = Config::load(target)?;
    let Repository { owner, name } = &config.repository;
    let repo = format!("{owner}/{name}");
    let db = db.unwrap_or_else(|| PathBuf::from(format!("data/{owner}-{name}.sqlite")));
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
