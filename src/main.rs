use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use contribution_impact_ranking::config::{Config, Repository};
use contribution_impact_ranking::fixtures::Fixture;
use contribution_impact_ranking::github::{self, GitHub, Http};
use contribution_impact_ranking::model::ItemKind;
use contribution_impact_ranking::repo;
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
    }
}

fn record_fixtures(target: &Path, out: &Path, mut numbers: Vec<u64>) -> Result<ExitCode> {
    let config = Config::load(target)?;
    let Repository { owner, name } = &config.repository;
    if numbers.is_empty() {
        numbers = Fixture::numbers_in(out)
            .context("no numbers given, and no existing fixture to re-record")?;
    }
    numbers.sort_unstable();
    numbers.dedup();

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
    let usage = github.usage();
    let remaining = usage
        .remaining
        .map_or_else(|| "unknown".to_string(), |n| n.to_string());
    println!(
        "GitHub GraphQL cost: {} points, {remaining} left this hour",
        usage.cost
    );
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
