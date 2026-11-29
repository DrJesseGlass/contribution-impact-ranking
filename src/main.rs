use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use contribution_impact_ranking::classify::{Classification, Classifier, Touch};
use contribution_impact_ranking::config::{Config, Repository};
use contribution_impact_ranking::fixes::{Finder, How};
use contribution_impact_ranking::fixtures::{Fixture, GitFixture};
use contribution_impact_ranking::github::{self, GitHub, Http};
use contribution_impact_ranking::local;
use contribution_impact_ranking::model::{Item, ItemKind, ItemState};
use contribution_impact_ranking::repo::{self, WorkClone};
use contribution_impact_ranking::scores::{self, Own, Reason, Risk, Scorer, Size, Tier, Votes};
use contribution_impact_ranking::snapshot;
use contribution_impact_ranking::store::Store;
use contribution_impact_ranking::workgraph::{self, Duplicate, Evidence, Stack, Work};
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
    /// Record what the local clone says about a fixture's pull requests, at
    /// the heads the fixture holds, as a test fixture.
    ///
    /// Fetches the heads into the work clone like `analyze`, and fails if
    /// GitHub's heads have moved on from the fixture's: re-record that first.
    RecordFacts {
        /// The target's TOML file; its [repository] says where to fetch from.
        #[arg(long)]
        target: PathBuf,
        /// A local clone of the target repository.
        #[arg(long)]
        repo: PathBuf,
        /// The revision to compare with, as for `analyze`.
        #[arg(long)]
        rev: String,
        /// The item fixture whose pull requests to record.
        #[arg(long)]
        fixture: PathBuf,
        /// The file to write, e.g. tests/fixtures/huggingface-candle-git.json.
        #[arg(long)]
        out: PathBuf,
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
    /// Show the types, reach, machines and stacks of the pull requests in a
    /// snapshot.
    ///
    /// Each is compared with a revision of a local clone, normally the
    /// target's default branch: an end point that revision lacks is one the
    /// pull request adds. Reach is by path alone for now (L0). Run `snapshot`
    /// first.
    ///
    /// Pull request heads are fetched from GitHub into a work clone beside
    /// the snapshot (data/<owner>-<name>.git), never into the local clone,
    /// and only when the snapshot records a head the work clone lacks.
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
        Command::RecordFacts {
            target,
            repo,
            rev,
            fixture,
            out,
        } => record_facts(&target, &repo, &rev, &fixture, &out),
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
    let mut store = Store::open(&db)?;
    let commit = repo::resolve_commit(repo_path, rev)?;
    let classifier = Classifier::new(&config, repo::tree_at(repo_path, &commit)?)?;
    let scorer = Scorer::new(&config)?;

    let (changes, issues): (Vec<Item>, Vec<Item>) = store
        .items(&repo)?
        .into_iter()
        .partition(|item| item.kind == ItemKind::Change);
    let issues: HashMap<u64, &Item> = issues.iter().map(|issue| (issue.number, issue)).collect();
    let finder = Finder::new(&repo);
    let shown = |item: &&Item| {
        if numbers.is_empty() {
            item.state == ItemState::Open
        } else {
            numbers.contains(&item.number)
        }
    };
    let mut items: Vec<&Item> = changes.iter().filter(shown).collect();
    for number in numbers {
        if !items.iter().any(|item| item.number == *number) {
            eprintln!(
                "warning: #{number} is not a pull request in {}",
                db.display()
            );
        }
    }
    items.sort_by_key(|item| std::cmp::Reverse(item.number));

    // Stacks are found among every open pull request, not just those shown.
    let work = WorkClone::open(&db.with_extension("git"), repo_path)?;
    if work.commit_of(&commit)?.is_none() {
        bail!(
            "{rev} ({commit}) is not reachable from any ref of {}",
            repo_path.display()
        );
    }
    let related: Vec<&Item> = changes
        .iter()
        .filter(|item| item.state == ItemState::Open || shown(item))
        .collect();
    let gathered = local::gather(
        &work,
        &mut store,
        &repo,
        &format!("https://github.com/{repo}"),
        &commit,
        &related,
        |n| {
            eprintln!(
                "fetching {n} pull request heads into {}",
                work.path().display()
            )
        },
    )?;
    for warning in gather_warnings(&gathered, rev) {
        eprintln!("warning: {warning}");
    }
    let stacks = workgraph::stacks(&gathered.facts);
    let series = workgraph::series(&stacks);
    let stacks: BTreeMap<u64, &Stack> = stacks.iter().map(|s| (s.number, s)).collect();
    let mut tops: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for stack in stacks.values() {
        for &base in &stack.bases {
            tops.entry(base).or_default().push(stack.number);
        }
    }
    let by_number: HashMap<u64, &Item> = related.iter().map(|item| (item.number, *item)).collect();
    let works: Vec<Work> = gathered
        .facts
        .iter()
        .map(|facts| {
            let item = by_number[&facts.number];
            Work {
                facts,
                title: &item.title,
                closes: item.change.as_ref().map_or(&[], |change| &change.closes),
            }
        })
        .collect();
    let overlaps = workgraph::overlaps(&gathered.facts);
    let duplicates = workgraph::duplicates(&works);
    let clusters = workgraph::clusters(&duplicates);
    let mut duplicates_of: BTreeMap<u64, Vec<(u64, &Duplicate)>> = BTreeMap::new();
    for duplicate in &duplicates {
        let (a, b) = duplicate.pair;
        duplicates_of.entry(a).or_default().push((b, duplicate));
        duplicates_of.entry(b).or_default().push((a, duplicate));
    }
    let mut overlapping: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    for overlap in &overlaps {
        let (a, b) = overlap.pair;
        overlapping.entry(a).or_default().insert(b);
        overlapping.entry(b).or_default().insert(a);
    }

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
    let mut machine_tally: BTreeMap<String, usize> = BTreeMap::new();
    let mut tiers: BTreeMap<Tier, usize> = BTreeMap::new();
    let (mut fix_edges, mut found_in_text, mut inheriting) = (0, 0, 0);
    for &item in &items {
        let current = gathered.current(item.number);
        let classification = classifier.classify_with(item, current);
        let machines = gathered
            .facts(item.number)
            .map_or_else(Vec::new, |f| classifier.machines(f));
        for line in describe(&classifier, item, &classification, &machines) {
            println!("{line}");
        }
        // Scores are judged on the revision the classification is: a moved
        // head's stack and facts describe a newer one, so they are left out
        // and the snapshot's files stand.
        let stack = stacks.get(&item.number).copied();
        let own = Own::of(item, stack.filter(|_| current.is_some()));
        let risk = scorer.risk(&classifier, &own, &classification, current);
        println!("       {}", describe_risk(&risk));
        println!("       {}", describe_size(&scorer.size(&own), &own));
        let fixes = finder.fixes(item, |number| issues.contains_key(&number));
        let votes = scores::votes(item, &fixes, |issue| {
            (issue.repo == repo)
                .then(|| issues.get(&issue.number).copied())
                .flatten()
        });
        println!("       {}", describe_votes(&votes, &repo));
        *tiers.entry(risk.tier).or_default() += 1;
        let open = votes.through.iter().filter(|i| i.votes.is_some());
        fix_edges += open.clone().count();
        found_in_text += open.filter(|i| i.how != How::Closes).count();
        inheriting += usize::from(votes.inherited() > 0);
        if let Some(stack) = stacks.get(&item.number) {
            println!("       {}", describe_stack(stack));
        }
        if let Some(tops) = tops.get(&item.number) {
            println!("       base of {}", numbered(tops));
        }
        let mut others = overlapping.remove(&item.number).unwrap_or_default();
        for &(other, duplicate) in duplicates_of.get(&item.number).into_iter().flatten() {
            others.remove(&other);
            println!(
                "       duplicates #{other}: {}",
                describe_duplicate(&duplicate.evidence, &repo)
            );
        }
        if !others.is_empty() {
            let others: Vec<u64> = others.into_iter().collect();
            let shown = &others[..others.len().min(12)];
            let more = match others.len() - shown.len() {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            println!("       overlaps {}{more}", numbered(shown));
        }
        for machine in machines {
            *machine_tally.entry(machine).or_default() += 1;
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
    let machine_tally: Vec<String> = machine_tally
        .iter()
        .map(|(name, count)| format!("{name} {count}"))
        .collect();
    if !machine_tally.is_empty() {
        println!("machines: {}", machine_tally.join(", "));
    }
    let tiers: Vec<String> = tiers
        .iter()
        .rev()
        .map(|(tier, count)| format!("{} {count}", tier.name()))
        .collect();
    println!("risk: {}", tiers.join(", "));
    println!(
        "fixes: {fix_edges} edges to open issues, {found_in_text} of them found in titles, \
         bodies and commits; {inheriting} pull requests inherit votes"
    );
    // Series found among all open pull requests, holding one shown here.
    let series: Vec<String> = series
        .iter()
        .filter(|s| s.iter().any(|n| items.iter().any(|item| item.number == *n)))
        .map(|s| numbered(s))
        .collect();
    if !series.is_empty() {
        println!("series: {}", series.join("; "));
    }
    println!(
        "among the {} pull requests compared: {} overlapping pairs, \
         {} duplicate pairs in {} clusters",
        gathered.facts.len(),
        overlaps.len(),
        duplicates.len(),
        clusters.len()
    );
    let clusters: Vec<String> = clusters
        .iter()
        .filter(|c| c.iter().any(|n| items.iter().any(|item| item.number == *n)))
        .map(|c| numbered(c))
        .collect();
    if !clusters.is_empty() {
        println!("clusters: {}", clusters.join("; "));
    }
    Ok(ExitCode::SUCCESS)
}

/// What `gather` could not do, one line each.
fn gather_warnings(gathered: &local::Gathered, rev: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(error) = &gathered.fetch_error {
        warnings.push(format!("fetching stopped: {error}"));
    }
    if !gathered.unfetched.is_empty() {
        warnings.push(format!(
            "could not fetch the head of {}; they have no stacks or machines",
            numbered(&gathered.unfetched)
        ));
    }
    if !gathered.moved.is_empty() {
        warnings.push(format!(
            "{} moved since the snapshot; their stacks and machines are for the new head, \
             and `snapshot` updates the rest",
            numbered(&gathered.moved)
        ));
    }
    if !gathered.unrelated.is_empty() {
        warnings.push(format!(
            "{} share no history with {rev}; they have no stacks or machines",
            numbered(&gathered.unrelated)
        ));
    }
    let unparsed = gathered.unparsed();
    if !unparsed.is_empty() {
        warnings.push(format!(
            "{} have Rust files that don't parse; their items there are not compared",
            numbered(&unparsed)
        ));
    }
    warnings
}

/// `#1, #2, #3`.
fn numbered(numbers: &[u64]) -> String {
    let all: Vec<String> = numbers.iter().map(|n| format!("#{n}")).collect();
    all.join(", ")
}

/// Why two pull requests look like the same work, briefly.
fn describe_duplicate(evidence: &[Evidence], repo: &str) -> String {
    // The first two names, and how many more.
    let some = |names: Vec<String>| match names.len() {
        0..=2 => names.join(", "),
        n => format!("{}, {} and {} more", names[0], names[1], n - 2),
    };
    let mut shared = None;
    let mut issues = Vec::new();
    let mut added = Vec::new();
    let mut files = Vec::new();
    let mut parts = Vec::new();
    for found in evidence {
        match found {
            Evidence::SharedCommits(n) => shared = Some(*n),
            Evidence::Closes(issue) if issue.repo == repo => {
                issues.push(format!("#{}", issue.number))
            }
            Evidence::Closes(issue) => issues.push(format!("{}#{}", issue.repo, issue.number)),
            Evidence::Adds(item) => added.push(item.item.clone()),
            Evidence::SameChange(path) => files.push(path.clone()),
            Evidence::Title { similarity, items } => parts.push(format!(
                "alike titles ({similarity:.2}), both changing {}",
                some(items.iter().map(|i| i.item.clone()).collect())
            )),
        }
    }
    if !files.is_empty() {
        parts.insert(0, format!("the same change to {}", some(files)));
    }
    if !added.is_empty() {
        parts.insert(0, format!("both add {}", some(added)));
    }
    if !issues.is_empty() {
        parts.insert(0, format!("both close {}", issues.join(", ")));
    }
    if let Some(n) = shared {
        let commits = if n == 1 { "commit" } else { "commits" };
        parts.insert(0, format!("they share {n} {commits}"));
    }
    parts.join("; ")
}

/// The risk tier and what set it.
fn describe_risk(risk: &Risk) -> String {
    let some = |paths: &[String]| match paths {
        [one] => format!("careful file {one}"),
        [a, b] => format!("careful files {a}, {b}"),
        [a, b, rest @ ..] => format!("careful files {a}, {b} and {} more", rest.len()),
        [] => String::new(),
    };
    let reasons: Vec<String> = risk
        .reasons
        .iter()
        .map(|reason| match reason {
            Reason::Careful(paths) => format!("changes {}", some(paths)),
            Reason::Wide { kind, edited, of } => format!("edits {edited} of {of} {kind}"),
            Reason::OnlyAdds(kind) => format!("only adds {kind}"),
            Reason::OnlyTypes(names) => format!("only {}", names.join(" and ")),
            Reason::Contained => "edits at most one end point".into(),
        })
        .collect();
    let tier = if risk.lowered {
        format!("{}, lowered from high", risk.tier.name())
    } else {
        risk.tier.name().to_string()
    };
    let lines = risk.shared_source.round();
    let mut parts = vec![format!(
        "{lines} line{} of shared source",
        if lines == 1.0 { "" } else { "s" }
    )];
    parts.push(if risk.tests { "tests" } else { "no tests" }.into());
    match reasons.is_empty() {
        true => format!("risk {tier}: {}", parts.join(", ")),
        false => format!("risk {tier}: {}; {}", reasons.join("; "), parts.join(", ")),
    }
}

/// Effective size, the review time it suggests, and lines by class.
fn describe_size(size: &Size, own: &Own) -> String {
    let minutes = size.hours * 60.0;
    let time = if minutes < 59.5 {
        format!("{} min", minutes.round().max(1.0))
    } else if size.hours < 9.95 {
        format!("{:.1} h", size.hours)
    } else {
        format!("{:.0} h", size.hours)
    };
    let mut classes: Vec<String> = Vec::new();
    if let Some((lines, _)) = size.classes.get(scores::SOURCE) {
        classes.push(format!("{} {lines}", scores::SOURCE));
    }
    for (class, (lines, weight)) in &size.classes {
        if *class != scores::SOURCE {
            classes.push(format!("{class} {lines} at {weight}"));
        }
    }
    let at_least = if own.partial { "at least " } else { "" };
    let commits = if own.own_commits {
        " in its own commits"
    } else {
        ""
    };
    let lines = format!(
        "size {at_least}{:.0} effective lines{commits}, about {time}",
        size.effective
    );
    match classes.is_empty() {
        true => lines,
        false => format!("{lines}: {}", classes.join(", ")),
    }
}

/// Votes of its own and through the issues it fixes.
fn describe_votes(votes: &Votes, repo: &str) -> String {
    let fixes: Vec<String> = votes
        .through
        .iter()
        .map(|inherited| {
            let issue = &inherited.issue;
            let mut text = if issue.repo == repo {
                format!("#{}", issue.number)
            } else {
                format!("{}#{}", issue.repo, issue.number)
            };
            match inherited.votes {
                Some(votes) => text.push_str(&format!(" +{votes}")),
                None => text.push_str(" not open"),
            }
            match inherited.how {
                How::Closes => {}
                How::Title => text.push_str(" (title)"),
                How::Body => text.push_str(" (body)"),
                How::Commit => text.push_str(" (commit)"),
            }
            text
        })
        .collect();
    let mut text = format!("votes {}: own {}", votes.total(), votes.own);
    if !fixes.is_empty() {
        text.push_str(&format!(", fixes {}", fixes.join(", ")));
    }
    text
}

/// What a stacked pull request is built on, and what it adds to that.
fn describe_stack(stack: &Stack) -> String {
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let merges = match stack.new_merges {
        0 => String::new(),
        n => format!(" ({n} merge{})", plural(n)),
    };
    format!(
        "stacked on {}: {} commit{} of its own{merges}, +{} -{}",
        numbered(&stack.bases),
        stack.new_commits,
        plural(stack.new_commits),
        stack.additions,
        stack.deletions
    )
}

/// One line per pull request, plus one per type that also changes more.
fn describe(
    classifier: &Classifier,
    item: &Item,
    c: &Classification,
    machines: &[String],
) -> Vec<String> {
    let types: Vec<&str> = c.types.iter().map(|t| t.name.as_str()).collect();
    let mut types = if types.is_empty() {
        "-".to_string()
    } else {
        types.join(", ")
    };
    if !machines.is_empty() {
        types = format!("{types} [{}]", machines.join(", "));
    }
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

fn record_facts(
    target: &Path,
    repo_path: &Path,
    rev: &str,
    fixture_path: &Path,
    out: &Path,
) -> Result<ExitCode> {
    let config = Config::load(target)?;
    let repo = format!("{}/{}", config.repository.owner, config.repository.name);
    let fixture = Fixture::load(fixture_path)?;
    if fixture.repository != repo {
        bail!(
            "{} holds items from {}, not {repo}",
            fixture_path.display(),
            fixture.repository
        );
    }
    let commit = repo::resolve_commit(repo_path, rev)?;
    let work = WorkClone::open(
        &default_db(&config.repository).with_extension("git"),
        repo_path,
    )?;
    let changes: Vec<&Item> = fixture
        .items
        .iter()
        .filter(|item| item.kind == ItemKind::Change)
        .collect();
    // A throwaway cache, so the facts are read from git now.
    let mut cache = Store::in_memory()?;
    let gathered = local::gather(
        &work,
        &mut cache,
        &repo,
        &format!("https://github.com/{repo}"),
        &commit,
        &changes,
        |n| {
            eprintln!(
                "fetching {n} pull request heads into {}",
                work.path().display()
            )
        },
    )?;
    let warnings = gather_warnings(&gathered, rev);
    if !warnings.is_empty() {
        bail!(
            "the fixture's heads can't all be recorded; re-record {} first if they moved:\n  {}",
            fixture_path.display(),
            warnings.join("\n  ")
        );
    }
    let recorded = GitFixture {
        repository: repo,
        rev: commit,
        facts: gathered.facts,
    };
    recorded.save(out)?;
    println!(
        "{}: facts for {} pull requests, compared with {rev} ({})",
        out.display(),
        recorded.facts.len(),
        &recorded.rev[..12]
    );
    Ok(ExitCode::SUCCESS)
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
