use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use contribution_impact_ranking::classify::Classifier;
use contribution_impact_ranking::codegraph;
use contribution_impact_ranking::config::{Config, Repository};
use contribution_impact_ranking::fixtures::{Fixture, GitFixture, to_ascii_json};
use contribution_impact_ranking::github::{self, GitHub, Http};
use contribution_impact_ranking::history;
use contribution_impact_ranking::local;
use contribution_impact_ranking::model::{Item, ItemKind, ItemState};
use contribution_impact_ranking::order::Lane;
use contribution_impact_ranking::project::{self, BoardRef, Sync};
use contribution_impact_ranking::proposed::{self, Proposal};
use contribution_impact_ranking::relations::{self, Related, Relations};
use contribution_impact_ranking::repeats;
use contribution_impact_ranking::repo::{self, WorkClone};
use contribution_impact_ranking::report::{self, Inputs, Report};
use contribution_impact_ranking::scores::Scorer;
use contribution_impact_ranking::snapshot;
use contribution_impact_ranking::store::Store;
use contribution_impact_ranking::topics::{self, Topics};
use contribution_impact_ranking::views::Views;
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
    /// and then. Either way, closed issues that open pull requests close are
    /// fetched too, for the report's checks. Reads the token like
    /// record-fixtures.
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
    /// Write the analysis of every open pull request as a static HTML page,
    /// CSV and JSON.
    ///
    /// Compares and fetches like `analyze`. Each lane lists its pull
    /// requests in review order, with the parts behind every score; the
    /// page needs no server or network, and the JSON is what later views
    /// read. Text from GitHub is escaped, so every file is ASCII.
    Report {
        /// The target's TOML file.
        #[arg(long)]
        target: PathBuf,
        /// A local clone of the target repository.
        #[arg(long)]
        repo: PathBuf,
        /// The revision to compare with, as for `analyze`.
        #[arg(long)]
        rev: String,
        /// The snapshot file. Defaults to data/<owner>-<name>.sqlite.
        #[arg(long)]
        db: Option<PathBuf>,
        /// The directory to write index.html, report.csv and report.json
        /// to. Defaults to data/<owner>-<name>-report.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Say what open work a branch, or an open pull request, relates to:
    /// those it is stacked on or under, duplicates, conflicts with, fixes
    /// the same issues as, changes the same items as, or bumps the same
    /// dependencies as, each with its evidence, lane and place.
    ///
    /// A branch is checked as the pull request it would open, so this also
    /// says where the report would place it and the checks it breaks: run
    /// it before opening one. With no numbers, it checks the local clone's
    /// HEAD. Builds the report like `report`, from the same snapshot.
    Related {
        /// The target's TOML file.
        #[arg(long)]
        target: PathBuf,
        /// A local clone of the target repository; the branch is one of
        /// its branches or commits.
        #[arg(long)]
        repo: PathBuf,
        /// The revision to compare with, as for `analyze`.
        #[arg(long)]
        rev: String,
        /// The snapshot file. Defaults to data/<owner>-<name>.sqlite.
        #[arg(long)]
        db: Option<PathBuf>,
        /// The branch or commit to check. Defaults to HEAD when no numbers
        /// are given.
        #[arg(long)]
        head: Option<String>,
        /// The title the pull request would have. Defaults to the subject
        /// of the branch's first commit.
        #[arg(long)]
        title: Option<String>,
        /// The body it would have, where "Fixes #12" says which issue it
        /// fixes. Defaults to the rest of the branch's commit messages.
        #[arg(long)]
        body: Option<String>,
        /// Check an open pull request's head as if it weren't open yet:
        /// what it would have been told before it was opened. Its title and
        /// body aren't used unless given.
        #[arg(long, value_name = "NUMBER")]
        instead_of: Option<u64>,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
        /// Open pull requests to check, too.
        numbers: Vec<u64>,
    },
    /// Set the day's row of the backlog's history, a CSV: open pull
    /// requests and issues, each lane and each check, on the day the
    /// snapshot was brought up to date (UTC).
    ///
    /// Builds the report like `report`. A row of the same day is replaced,
    /// and the file is made if it doesn't exist.
    Count {
        /// The target's TOML file.
        #[arg(long)]
        target: PathBuf,
        /// A local clone of the target repository.
        #[arg(long)]
        repo: PathBuf,
        /// The revision to compare with, as for `analyze`.
        #[arg(long)]
        rev: String,
        /// The snapshot file. Defaults to data/<owner>-<name>.sqlite.
        #[arg(long)]
        db: Option<PathBuf>,
        /// The history's CSV.
        #[arg(long)]
        history: PathBuf,
    },
    /// Put every open pull request on a GitHub project board, with its lane,
    /// place, risk tier, votes, review hours, types, topics, checks,
    /// cluster, stack and machines as fields.
    ///
    /// Builds the report like `report`. Creates the fields the board lacks,
    /// adds the pull requests it lacks, writes only fields whose value
    /// changed, and archives the items of pull requests no longer open;
    /// other items and fields are left alone. Needs a token with the
    /// project scope, read like record-fixtures: `gh auth refresh -s
    /// project` adds it to the GitHub CLI's.
    SyncProject {
        /// The target's TOML file.
        #[arg(long)]
        target: PathBuf,
        /// A local clone of the target repository.
        #[arg(long)]
        repo: PathBuf,
        /// The revision to compare with, as for `analyze`.
        #[arg(long)]
        rev: String,
        /// The snapshot file. Defaults to data/<owner>-<name>.sqlite.
        #[arg(long)]
        db: Option<PathBuf>,
        /// The board's URL, e.g. https://github.com/users/<login>/projects/<number>.
        #[arg(long)]
        project: BoardRef,
        /// Read the board and say what would change, without changing it.
        #[arg(long)]
        dry_run: bool,
        /// Stop sending changes after this many minutes; the next sync
        /// carries on. A first sync of a large backlog takes most of an hour.
        #[arg(long)]
        minutes: Option<u64>,
        /// The report's page, as Pages serves it: each item's Report field
        /// links to its pull request's row. Without it, the field is left
        /// as it is.
        #[arg(long, value_parser = project::page_url)]
        page: Option<String>,
        /// Archive most of the board's items if the report says so. Without
        /// it, a sync that would archive more than half the open items, and
        /// more than 10, is refused: the report is more likely broken.
        #[arg(long)]
        allow_archive: bool,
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
        Command::Report {
            target,
            repo,
            rev,
            db,
            out,
        } => write_report(&target, &repo, &rev, db, out),
        Command::Related {
            target,
            repo,
            rev,
            db,
            head,
            title,
            body,
            instead_of,
            json,
            numbers,
        } => {
            let given = head.is_some() || title.is_some() || body.is_some() || instead_of.is_some();
            let proposing = (given || numbers.is_empty()).then_some(Proposing {
                head,
                instead_of,
                proposal: Proposal { title, body },
            });
            related(&target, &repo, &rev, db, &numbers, proposing, json)
        }
        Command::Count {
            target,
            repo,
            rev,
            db,
            history,
        } => count(&target, &repo, &rev, db, &history),
        Command::SyncProject {
            target,
            repo,
            rev,
            db,
            project,
            dry_run,
            minutes,
            page,
            allow_archive,
        } => sync_project(
            &target,
            &repo,
            &rev,
            db,
            project,
            SyncRun {
                dry_run,
                minutes,
                page,
                allow_archive,
            },
        ),
    }
}

fn default_db(repository: &Repository) -> PathBuf {
    PathBuf::from(format!(
        "data/{}-{}.sqlite",
        repository.owner, repository.name
    ))
}

/// Builds the report `analyze` prints and `report` writes, with the branch
/// `proposing` names as a pull request if there is one.
fn build_report(
    target: &Path,
    repo_path: &Path,
    rev: &str,
    db: Option<PathBuf>,
    numbers: &[u64],
    proposing: Option<&Proposing>,
) -> Result<Built> {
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
    let topics = Topics::new(&config, &classifier)?;
    let mut items = store.items(&repo)?;
    for number in numbers {
        if !items
            .iter()
            .any(|item| item.kind == ItemKind::Change && item.number == *number)
        {
            eprintln!(
                "warning: #{number} is not a pull request in {}",
                db.display()
            );
        }
    }

    // Edges are found among every open pull request, not just those shown.
    let work = WorkClone::open(&db.with_extension("git"), repo_path)?;
    if work.commit_of(&commit)?.is_none() {
        bail!(
            "{rev} ({commit}) is not reachable from any ref of {}",
            repo_path.display()
        );
    }
    let (asked, branch) = match proposing {
        Some(proposing) => {
            let (number, branch) =
                propose(&work, repo_path, rev, &commit, &repo, &mut items, proposing)?;
            (Some(number), branch)
        }
        None => (None, None),
    };
    let gathered = local::gather(
        &work,
        &mut store,
        &repo,
        &format!("https://github.com/{repo}"),
        &commit,
        &report::related(&items, numbers),
        |n| {
            eprintln!(
                "fetching {n} pull request heads into {}",
                work.path().display()
            )
        },
    )?;
    // The order doesn't need the map, so a map that can't be read is a
    // warning.
    let repeats = repeats::read(
        &work,
        &commit,
        &classifier,
        &scorer,
        &config.repeats,
        &gathered.facts,
    )
    .unwrap_or_else(|error| repeats::Repeats::failed(format!("{error:#}")));
    // Reach by file stands without the graph.
    let graph = codegraph::read(&work, &commit, &classifier, &gathered.facts)
        .unwrap_or_else(|error| codegraph::CodeGraph::failed(format!("{error:#}")));
    let report = Report::build(&Inputs {
        repo: &repo,
        rev,
        commit: &commit,
        synced_at: store.synced_at(&repo)?,
        classifier: &classifier,
        scorer: &scorer,
        topics: &topics,
        unbatched: &config.lanes.unbatched,
        rank: &config.rank,
        items: &items,
        numbers,
        gathered: &gathered,
        repeats: &repeats,
        graph: &graph,
    });
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    Ok(Built {
        report,
        items,
        classifier,
        asked,
        branch,
    })
}

/// A report, and what it was built from that its views need.
struct Built {
    report: Report,
    items: Vec<Item>,
    classifier: Classifier,
    /// The change the branch asked about is: #0, or the open pull request
    /// whose head it is.
    asked: Option<u64>,
    /// The branch, if it is #0.
    branch: Option<relations::Branch>,
}

/// A branch to report as the pull request it would open.
#[derive(Default)]
struct Proposing {
    /// A branch or commit of the local clone; HEAD by default.
    head: Option<String>,
    /// An open pull request to leave out, as if it weren't opened yet. Its
    /// head is the branch, unless `head` says otherwise.
    instead_of: Option<u64>,
    proposal: Proposal,
}

/// Adds the branch `proposing` names to `items` as the open pull request it
/// would be, compared with `commit` (`rev`), and says which change it is:
/// [`proposed::NUMBER`] with the branch, or the open pull request whose
/// head it already is.
fn propose(
    work: &WorkClone,
    repo_path: &Path,
    rev: &str,
    commit: &str,
    repo: &str,
    items: &mut Vec<Item>,
    proposing: &Proposing,
) -> Result<(u64, Option<relations::Branch>)> {
    let open = |item: &Item| item.kind == ItemKind::Change && item.state == ItemState::Open;
    // As given, its commit, and the local branch it is, whose name titles a
    // pull request of several commits.
    let (name, head, branch_name) = match proposing.instead_of {
        Some(number) => {
            let Some(at) = items.iter().position(|i| open(i) && i.number == number) else {
                bail!("#{number} is not an open pull request in the snapshot");
            };
            let item = items.remove(at);
            let head = match &proposing.head {
                Some(head) => repo::resolve_commit(repo_path, head)?,
                None => {
                    let recorded = item.change.map(|c| c.head_sha).unwrap_or_default();
                    match work.present(&[recorded.as_str()])?.contains(&recorded) {
                        true => recorded,
                        false => work
                            .commit_of(&format!("refs/pull/{number}"))?
                            .with_context(|| {
                                format!(
                                    "#{number}'s head isn't in {}; `report` fetches it",
                                    work.path().display()
                                )
                            })?,
                    }
                }
            };
            (format!("#{number}'s head"), head, None)
        }
        None => {
            let spec = proposing.head.clone().unwrap_or_else(|| "HEAD".into());
            let head = repo::resolve_commit(repo_path, &spec)?;
            let branch_name = repo::branch_name(repo_path, &spec)?;
            let name = branch_name.clone().unwrap_or(spec);
            let already = items.iter().find(|item| {
                open(item) && item.change.as_ref().is_some_and(|c| c.head_sha == head)
            });
            if let Some(item) = already {
                eprintln!("{name} is the head of #{}", item.number);
                return Ok((item.number, None));
            }
            (name, head, branch_name)
        }
    };
    // The work clone has every commit on a ref of the local clone.
    if work.commit_of(&head)?.is_none() {
        bail!(
            "{name} ({head}) is on no branch or tag of {}",
            repo_path.display()
        );
    }
    let Some(branch) = work.branch(&head, commit)? else {
        bail!("{name} shares no history with {rev}");
    };
    if branch.commits.is_empty() {
        bail!("{name} has no commits that {rev} lacks");
    }
    let commits = branch.commits.len();
    items.push(proposed::item(
        repo,
        rev,
        &name,
        branch_name.as_deref(),
        &branch,
        &proposing.proposal,
        Timestamp::now(),
    ));
    let branch = relations::Branch {
        name,
        head,
        commits,
    };
    Ok((proposed::NUMBER, Some(branch)))
}

fn related(
    target: &Path,
    repo_path: &Path,
    rev: &str,
    db: Option<PathBuf>,
    numbers: &[u64],
    proposing: Option<Proposing>,
    json: bool,
) -> Result<ExitCode> {
    let built = build_report(target, repo_path, rev, db, &[], proposing.as_ref())?;
    let report = &built.report;
    let mut asked: Vec<u64> = built.asked.into_iter().collect();
    for &number in numbers {
        if report.change(number).is_none() {
            bail!("#{number} is not an open pull request in the snapshot");
        }
        if !asked.contains(&number) {
            asked.push(number);
        }
    }
    let relations = Relations::new(report);
    let related = Related::new(report, &relations, &asked, built.branch.as_ref());
    match json {
        true => println!("{}", to_ascii_json(&related)?),
        false => print!("{}", report::related_text(&related, report)),
    }
    Ok(ExitCode::SUCCESS)
}

fn analyze(
    target: &Path,
    repo_path: &Path,
    rev: &str,
    db: Option<PathBuf>,
    numbers: &[u64],
) -> Result<ExitCode> {
    let report = build_report(target, repo_path, rev, db, numbers, None)?.report;
    print!("{}", report::text(&report));
    Ok(ExitCode::SUCCESS)
}

fn write_report(
    target: &Path,
    repo_path: &Path,
    rev: &str,
    db: Option<PathBuf>,
    out: Option<PathBuf>,
) -> Result<ExitCode> {
    let Built {
        report,
        items,
        classifier,
        ..
    } = build_report(target, repo_path, rev, db, &[], None)?;
    let views = Views::build(&report, &items, &classifier);
    let out = out.unwrap_or_else(|| {
        let (owner, name) = report.repository.split_once('/').unwrap_or(("", ""));
        PathBuf::from(format!("data/{owner}-{name}-report"))
    });
    std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    let files = [
        ("index.html", report::html(&report, &views)?),
        ("report.csv", report::csv(&report)),
        ("report.json", report.json()?),
    ];
    for (name, text) in &files {
        let path = out.join(name);
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    }
    let lanes: Vec<String> = Lane::ALL
        .iter()
        .map(|lane| {
            let count = report.lanes.get(lane).map_or(0, Vec::len);
            format!("{} {count}", lane.name())
        })
        .collect();
    println!(
        "{}: {} pull requests ({}), compared with {rev} ({})",
        out.join("index.html").display(),
        report.changes.len(),
        lanes.join(", "),
        report.short_commit()
    );
    let sizes: Vec<String> = files
        .iter()
        .map(|(name, text)| format!("{name} {} KB", text.len().div_ceil(1024)))
        .collect();
    println!("wrote {}", sizes.join(", "));
    Ok(ExitCode::SUCCESS)
}

fn count(
    target: &Path,
    repo_path: &Path,
    rev: &str,
    db: Option<PathBuf>,
    path: &Path,
) -> Result<ExitCode> {
    let Built { report, items, .. } = build_report(target, repo_path, rev, db, &[], None)?;
    let row = history::counts(&report, &items)?;
    let old = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let new = history::merge(&old, &row).with_context(|| format!("in {}", path.display()))?;
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(path, new).with_context(|| format!("writing {}", path.display()))?;
    println!("{}: {}", path.display(), history::describe(&row));
    Ok(ExitCode::SUCCESS)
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
    let warnings = report::warnings(&gathered, rev);
    if !warnings.is_empty() {
        bail!(
            "the fixture's heads can't all be recorded; re-record {} first if they moved:\n  {}",
            fixture_path.display(),
            warnings.join("\n  ")
        );
    }
    let classifier = Classifier::new(&config, repo::tree_at(repo_path, &commit)?)?;
    let scorer = Scorer::new(&config)?;
    let repeats = repeats::read(
        &work,
        &commit,
        &classifier,
        &scorer,
        &config.repeats,
        &gathered.facts,
    )?;
    let graph = codegraph::read(&work, &commit, &classifier, &gathered.facts)?;
    let recorded = GitFixture {
        repository: repo,
        rev: commit,
        facts: gathered.facts,
        conflicts: gathered.conflicts,
        repeats,
        graph,
    };
    recorded.save(out)?;
    println!(
        "{}: facts for {} pull requests, compared with {rev} ({}); {} conflict with it, \
         and {} pairs with each other; {} families of repeated code; {} items in the code graph",
        out.display(),
        recorded.facts.len(),
        &recorded.rev[..12],
        recorded.conflicts.with_rev.len(),
        recorded.conflicts.pairs.len(),
        recorded.repeats.families().count(),
        recorded.graph.items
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
        if kind.closed_fixed > 0 {
            println!(
                "  and {} closed {noun} that open pull requests close",
                kind.closed_fixed
            );
        }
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

/// How `sync-project` goes about it.
struct SyncRun {
    dry_run: bool,
    minutes: Option<u64>,
    page: Option<String>,
    allow_archive: bool,
}

fn sync_project(
    target: &Path,
    repo_path: &Path,
    rev: &str,
    db: Option<PathBuf>,
    board: BoardRef,
    run: SyncRun,
) -> Result<ExitCode> {
    let report = build_report(target, repo_path, rev, db, &[], None)?.report;
    let wanted = project::wanted(&report, run.page.as_deref());
    let url = format!(
        "https://github.com/{}/{}/projects/{}",
        if board.organization { "orgs" } else { "users" },
        board.login,
        board.number
    );
    let mut sync = Sync::new(Http::new(github::token()?), board, &report.repository);
    if let Some(minutes) = run.minutes {
        sync = sync.with_budget(Duration::from_secs(minutes * 60));
    }
    let mut read = sync.read()?;
    let managed = read.items.iter().filter(|i| i.number.is_some()).count();
    println!(
        "{url} ({:?}): {} items, {managed} of them {} pull requests; {} open in the report",
        read.title,
        read.items.len(),
        report.repository,
        wanted.len()
    );
    let plan = project::plan(&read, &wanted)?;
    if !run.allow_archive {
        plan.check_archive(&read)?;
    }
    if run.dry_run {
        println!("would {}", plan.describe());
    } else if !plan.is_empty() {
        println!("{}", plan.describe());
        let applied = sync.apply(&mut read, &plan)?;
        println!(
            "created {} fields, added {}, brought back {}, wrote {} fields, archived {}",
            applied.created, applied.added, applied.unarchived, applied.written, applied.archived
        );
        if applied.missing > 0 {
            eprintln!(
                "warning: GitHub no longer has {} of the pull requests to add",
                applied.missing
            );
        }
        if applied.stopped {
            println!(
                "stopped after {} minutes; the next sync carries on",
                run.minutes.unwrap_or_default()
            );
        }
    } else {
        println!("nothing to change");
    }
    let (cost, remaining, requests) = sync.usage();
    let remaining = remaining.map_or_else(|| "unknown".to_string(), |n| n.to_string());
    println!(
        "GitHub GraphQL: {requests} requests; reads cost {cost} points, {remaining} left this hour"
    );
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
    let names: Vec<_> = config.topics.keys().map(String::as_str).collect();
    let topics = topics::order(&names);
    if topics.is_empty() {
        println!("topics: one per type");
    } else {
        println!("topics: {}", topics.join(", "));
    }
    Ok(ExitCode::SUCCESS)
}
