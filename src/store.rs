//! The local SQLite snapshot: every tracked item, how far each kind has been
//! synced, and facts read from the work clone. It is a cache of the source,
//! so an unknown schema version is fixed by deleting the file and running
//! `snapshot` again.
//!
//! Item tables are normalized so the snapshot can be queried directly, e.g.
//! `SELECT path, count(*) FROM files GROUP BY path ORDER BY 2 DESC`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::model::{Change, ChangedFile, Commit, Item, ItemKind, ItemRef, ItemState};
use crate::repo::{FACTS_VERSION, Facts, Onto};

const SCHEMA_VERSION: i64 = 6;

const SCHEMA: &str = "
CREATE TABLE items (
    repo TEXT NOT NULL,
    number INTEGER NOT NULL,
    kind TEXT NOT NULL,
    url TEXT NOT NULL,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    author TEXT,
    state TEXT NOT NULL,
    state_reason TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    closed_at TEXT,
    thumbs_up INTEGER NOT NULL,
    comment_count INTEGER NOT NULL,
    PRIMARY KEY (repo, number)
);
CREATE TABLE labels (
    repo TEXT NOT NULL,
    number INTEGER NOT NULL,
    position INTEGER NOT NULL,
    name TEXT NOT NULL,
    PRIMARY KEY (repo, number, position),
    FOREIGN KEY (repo, number) REFERENCES items (repo, number) ON DELETE CASCADE
);
CREATE TABLE changes (
    repo TEXT NOT NULL,
    number INTEGER NOT NULL,
    draft INTEGER NOT NULL,
    merged_at TEXT,
    base_ref TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    head_ref TEXT NOT NULL,
    head_sha TEXT NOT NULL,
    head_repo TEXT,
    additions INTEGER NOT NULL,
    deletions INTEGER NOT NULL,
    file_count INTEGER NOT NULL,
    commit_count INTEGER NOT NULL,
    PRIMARY KEY (repo, number),
    FOREIGN KEY (repo, number) REFERENCES items (repo, number) ON DELETE CASCADE
);
CREATE TABLE files (
    repo TEXT NOT NULL,
    number INTEGER NOT NULL,
    position INTEGER NOT NULL,
    path TEXT NOT NULL,
    status TEXT NOT NULL,
    additions INTEGER NOT NULL,
    deletions INTEGER NOT NULL,
    PRIMARY KEY (repo, number, position),
    FOREIGN KEY (repo, number) REFERENCES items (repo, number) ON DELETE CASCADE
);
CREATE INDEX files_by_path ON files (path);
CREATE TABLE commits (
    repo TEXT NOT NULL,
    number INTEGER NOT NULL,
    position INTEGER NOT NULL,
    sha TEXT NOT NULL,
    headline TEXT NOT NULL,
    author TEXT,
    authored_at TEXT NOT NULL,
    PRIMARY KEY (repo, number, position),
    FOREIGN KEY (repo, number) REFERENCES items (repo, number) ON DELETE CASCADE
);
CREATE INDEX commits_by_sha ON commits (sha);
CREATE TABLE closes (
    repo TEXT NOT NULL,
    number INTEGER NOT NULL,
    position INTEGER NOT NULL,
    target_repo TEXT NOT NULL,
    target_number INTEGER NOT NULL,
    PRIMARY KEY (repo, number, position),
    FOREIGN KEY (repo, number) REFERENCES items (repo, number) ON DELETE CASCADE
);
-- How far each kind of item has been synced: `watermark` is the latest
-- `updatedAt` seen. The next sync lists from it, inclusive, since another
-- update can share its second.
CREATE TABLE sync (
    repo TEXT NOT NULL,
    kind TEXT NOT NULL,
    watermark TEXT NOT NULL,
    synced_at TEXT NOT NULL,
    PRIMARY KEY (repo, kind)
);
";

/// Added in version 2; a version 1 file gains it in place.
const SCHEMA_2: &str = "
-- What the work clone says about a change (repo::Facts, as JSON), for the
-- head and revision it was read at. A cache: a row whose head, revision or
-- format version differs is read again from git and replaced.
CREATE TABLE facts (
    repo TEXT NOT NULL,
    number INTEGER NOT NULL,
    head TEXT NOT NULL,
    rev TEXT NOT NULL,
    version INTEGER NOT NULL,
    facts TEXT NOT NULL,
    PRIMARY KEY (repo, number)
);
";

/// Added in version 3, like version 2's in place.
const SCHEMA_3: &str = "
-- Each change merged onto a revision with git merge-tree: the files it
-- changes there, as a JSON array, or NULL when it conflicts with the
-- revision. A cache, like facts.
CREATE TABLE merges (
    repo TEXT NOT NULL,
    number INTEGER NOT NULL,
    head TEXT NOT NULL,
    rev TEXT NOT NULL,
    files TEXT,
    PRIMARY KEY (repo, number)
);

-- Each pair of changes that merge cleanly onto a revision, merged together
-- (a the lower number): the files they conflict in, as a JSON array, or
-- NULL when they merge cleanly.
CREATE TABLE conflicts (
    repo TEXT NOT NULL,
    a INTEGER NOT NULL,
    a_head TEXT NOT NULL,
    b INTEGER NOT NULL,
    b_head TEXT NOT NULL,
    rev TEXT NOT NULL,
    files TEXT,
    PRIMARY KEY (repo, a, b)
);
";

/// Version 4, for every file: `sync` rebuilt so that a kind is synced
/// before its listing has seen an item (none open yet, or issues turned
/// off), with no watermark.
const SCHEMA_4: &str = "
-- How far each kind of item has been synced: `watermark` is the latest
-- `updatedAt` seen, or NULL until a listing has seen one; `snapshot --full`
-- keeps the one it had. The next sync lists from it, inclusive, since
-- another update can share its second.
CREATE TABLE sync_4 (
    repo TEXT NOT NULL,
    kind TEXT NOT NULL,
    watermark TEXT,
    synced_at TEXT NOT NULL,
    PRIMARY KEY (repo, kind)
);
INSERT INTO sync_4 SELECT repo, kind, watermark, synced_at FROM sync;
DROP TABLE sync;
ALTER TABLE sync_4 RENAME TO sync;
";

/// Version 5, for every file: merges cached by what they depend on rather
/// than by revision, so a revision that moves on merges again only the
/// changes whose files it touched. The old rows are dropped.
const SCHEMA_5: &str = "
DROP TABLE merges;
DROP TABLE conflicts;

-- Each change merged with git merge-tree onto the commit it is compared
-- with, at a key that says what the merge depends on (conflicts::key):
-- what it changes there, as JSON (repo::Onto), or NULL when it conflicts.
-- A cache: a row whose key differs is merged again.
CREATE TABLE merges (
    repo TEXT NOT NULL,
    number INTEGER NOT NULL,
    key TEXT NOT NULL,
    files TEXT,
    PRIMARY KEY (repo, number)
);

-- Each pair of changes that merge cleanly onto that commit, merged
-- together (a the lower number), at the keys of both: the files they
-- conflict in, as a JSON array, or NULL when they merge cleanly.
CREATE TABLE conflicts (
    repo TEXT NOT NULL,
    a INTEGER NOT NULL,
    a_key TEXT NOT NULL,
    b INTEGER NOT NULL,
    b_key TEXT NOT NULL,
    files TEXT,
    PRIMARY KEY (repo, a, b)
);
";

/// Version 6, for every file: a change merged onto a revision keeps the
/// lines it changes in each file (repo::Onto's `lines`), which rows
/// written before lack, and keys hold git's version, so merges and pairs
/// cached before are dropped and merged again.
const SCHEMA_6: &str = "
DELETE FROM merges;
DELETE FROM conflicts;
";

/// A pair of changes merged together, each with its key (see
/// [`crate::conflicts`]), and the files they conflict in, if they do.
pub type Pair = ((u64, String), (u64, String), Option<Vec<String>>);

/// A change merged onto a revision, with its key, and what it changes
/// there, or none when it conflicts with the revision.
pub type Merge = (u64, String, Option<Onto>);

pub struct Store {
    conn: Connection,
}

impl Store {
    /// Opens the snapshot at `path`, creating it (and its directory) if
    /// needed.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::init(conn).with_context(|| format!("opening {}", path.display()))
    }

    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", true)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match version {
            0 => {
                // Version 0 is a new, empty file, or some other database,
                // which this must not write into.
                let tables: i64 =
                    conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))?;
                if tables > 0 {
                    bail!("not a snapshot: it has tables but no snapshot schema version");
                }
                // One transaction, so an interrupted first run leaves an
                // empty file, not tables without a version.
                let tx = conn.transaction()?;
                tx.execute_batch(SCHEMA)?;
                tx.execute_batch(SCHEMA_2)?;
                tx.execute_batch(SCHEMA_3)?;
                tx.execute_batch(SCHEMA_4)?;
                tx.execute_batch(SCHEMA_5)?;
                tx.execute_batch(SCHEMA_6)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                tx.commit()?;
            }
            1..=5 => {
                let tx = conn.transaction()?;
                if version == 1 {
                    tx.execute_batch(SCHEMA_2)?;
                }
                if version <= 2 {
                    tx.execute_batch(SCHEMA_3)?;
                }
                if version <= 3 {
                    tx.execute_batch(SCHEMA_4)?;
                }
                if version <= 4 {
                    tx.execute_batch(SCHEMA_5)?;
                }
                tx.execute_batch(SCHEMA_6)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                tx.commit()?;
            }
            SCHEMA_VERSION => {}
            other => bail!(
                "snapshot schema version {other}, but this build reads {SCHEMA_VERSION}; \
                 delete the file and run `snapshot` again"
            ),
        }
        Ok(Self { conn })
    }

    /// The cached facts for `number`, if they were read at `head` in the
    /// current format, with the commit they were compared with.
    pub fn facts(&self, repo: &str, number: u64, head: &str) -> Result<Option<(String, Facts)>> {
        let row: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT rev, facts FROM facts
                 WHERE repo = ?1 AND number = ?2 AND head = ?3 AND version = ?4",
                params![repo, number, head, FACTS_VERSION],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        // A row that no longer parses is a miss, not an error.
        Ok(row.and_then(|(rev, text)| Some((rev, serde_json::from_str(&text).ok()?))))
    }

    /// Caches facts read at `rev`, replacing what each change had.
    pub fn save_facts(&mut self, repo: &str, rev: &str, facts: &[Facts]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut insert = tx.prepare(
                "INSERT OR REPLACE INTO facts (repo, number, head, rev, version, facts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for f in facts {
                let json = serde_json::to_string(f)?;
                insert.execute(params![repo, f.number, f.head, rev, FACTS_VERSION, json])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Each change merged onto the commit it is compared with, by number.
    pub fn merges(&self, repo: &str) -> Result<HashMap<u64, Merge>> {
        let mut query = self
            .conn
            .prepare("SELECT number, key, files FROM merges WHERE repo = ?1")?;
        let rows = query.query_map(params![repo], |row| {
            let files: Option<String> = row.get(2)?;
            Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?, files))
        })?;
        let mut merges = HashMap::new();
        for row in rows {
            let (number, key, files) = row?;
            // A row that no longer parses is a miss, not an error.
            let files = match files.map(|text| serde_json::from_str(&text)) {
                None => None,
                Some(Ok(files)) => Some(files),
                Some(Err(_)) => continue,
            };
            merges.insert(number, (number, key, files));
        }
        Ok(merges)
    }

    /// Caches merges, replacing what each change had.
    pub fn save_merges(&mut self, repo: &str, merges: &[Merge]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut insert = tx.prepare(
                "INSERT OR REPLACE INTO merges (repo, number, key, files)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (number, key, files) in merges {
                let files = files.as_ref().map(serde_json::to_string).transpose()?;
                insert.execute(params![repo, number, key, files])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Each pair merged together, by numbers.
    pub fn pairs(&self, repo: &str) -> Result<HashMap<(u64, u64), Pair>> {
        let mut query = self
            .conn
            .prepare("SELECT a, a_key, b, b_key, files FROM conflicts WHERE repo = ?1")?;
        let rows = query.query_map(params![repo], |row| {
            let (a, b): (u64, u64) = (row.get(0)?, row.get(2)?);
            let files: Option<String> = row.get(4)?;
            Ok(((a, b), ((a, row.get(1)?), (b, row.get(3)?), files)))
        })?;
        let mut pairs = HashMap::new();
        for row in rows {
            let (key, (a, b, files)) = row?;
            // A row that no longer parses is a miss, not an error.
            let files = match files.map(|text| serde_json::from_str(&text)) {
                None => None,
                Some(Ok(files)) => Some(files),
                Some(Err(_)) => continue,
            };
            pairs.insert(key, (a, b, files));
        }
        Ok(pairs)
    }

    /// Caches pairs merged together, each lower number first, replacing
    /// what each pair had.
    pub fn save_pairs(&mut self, repo: &str, pairs: &[Pair]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut insert = tx.prepare(
                "INSERT OR REPLACE INTO conflicts (repo, a, a_key, b, b_key, files)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for ((a, a_key), (b, b_key), files) in pairs {
                let files = files.as_ref().map(serde_json::to_string).transpose()?;
                insert.execute(params![repo, a, a_key, b, b_key, files])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Drops the cached merges of `pairs`.
    pub fn drop_pairs(&mut self, repo: &str, pairs: &[(u64, u64)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut pair =
                tx.prepare("DELETE FROM conflicts WHERE repo = ?1 AND a = ?2 AND b = ?3")?;
            for (a, b) in pairs {
                pair.execute(params![repo, a, b])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Drops the merges of changes not in `keep`, such as those closed
    /// since, and the pairs with them: the rest are kept whatever
    /// revision they were merged onto.
    pub fn forget_merges(&mut self, repo: &str, keep: &HashSet<u64>) -> Result<()> {
        let tx = self.conn.transaction()?;
        let numbers: Vec<u64> = tx
            .prepare("SELECT number FROM merges WHERE repo = ?1")?
            .query_map(params![repo], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let pairs: Vec<(u64, u64)> = tx
            .prepare("SELECT a, b FROM conflicts WHERE repo = ?1")?
            .query_map(params![repo], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        {
            let mut merge = tx.prepare("DELETE FROM merges WHERE repo = ?1 AND number = ?2")?;
            for number in numbers.iter().filter(|n| !keep.contains(n)) {
                merge.execute(params![repo, number])?;
            }
            let mut pair =
                tx.prepare("DELETE FROM conflicts WHERE repo = ?1 AND a = ?2 AND b = ?3")?;
            for (a, b) in pairs
                .iter()
                .filter(|(a, b)| !keep.contains(a) || !keep.contains(b))
            {
                pair.execute(params![repo, a, b])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Replaces each item and everything recorded under it.
    pub fn upsert(&mut self, items: &[Item]) -> Result<()> {
        let tx = self.conn.transaction()?;
        write_items(&tx, items)?;
        tx.commit()?;
        Ok(())
    }

    /// Replaces `items`, deletes the `removed` numbers of `kind`, and marks
    /// `kind` synced now, all together: if any of it fails, none happens.
    /// `watermark` moves `kind`'s; without one, it keeps any it had.
    pub fn save_sync(
        &mut self,
        repo: &str,
        kind: ItemKind,
        items: &[Item],
        removed: &[u64],
        watermark: Option<Timestamp>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        write_items(&tx, items)?;
        for number in removed {
            tx.execute(
                "DELETE FROM items WHERE repo = ?1 AND number = ?2 AND kind = ?3",
                params![repo, number, text(&kind)],
            )?;
        }
        tx.execute(
            "INSERT INTO sync (repo, kind, watermark, synced_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (repo, kind) DO UPDATE
             SET watermark = coalesce(?3, watermark), synced_at = ?4",
            params![
                repo,
                text(&kind),
                watermark.map(|w| w.to_string()),
                Timestamp::now().to_string()
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Where the next sync of `kind` starts, or `None` if no listing of it
    /// has seen an item yet.
    pub fn watermark(&self, repo: &str, kind: ItemKind) -> Result<Option<Timestamp>> {
        let watermark: Option<String> = self
            .conn
            .query_row(
                "SELECT watermark FROM sync WHERE repo = ?1 AND kind = ?2",
                params![repo, text(&kind)],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        watermark.map(|w| parse_time(&w)).transpose()
    }

    /// When `repo` was last synced: the older of its kinds' last syncs, so
    /// the snapshot is at least that fresh. `None` unless every kind was
    /// synced: changes without their issues miss inherited votes.
    pub fn synced_at(&self, repo: &str) -> Result<Option<Timestamp>> {
        let mut oldest: Option<Timestamp> = None;
        for kind in [ItemKind::Change, ItemKind::Issue] {
            let synced: Option<String> = self
                .conn
                .query_row(
                    "SELECT synced_at FROM sync WHERE repo = ?1 AND kind = ?2",
                    params![repo, text(&kind)],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(synced) = synced else {
                return Ok(None);
            };
            // Compared as times: the text has as many fractional digits as
            // it needs, so it doesn't sort.
            let synced = parse_time(&synced)?;
            oldest = Some(oldest.map_or(synced, |o| o.min(synced)));
        }
        Ok(oldest)
    }

    /// The state of every stored item of `kind`.
    pub fn states(&self, repo: &str, kind: ItemKind) -> Result<HashMap<u64, ItemState>> {
        let mut statement = self
            .conn
            .prepare("SELECT number, state FROM items WHERE repo = ?1 AND kind = ?2")?;
        let rows = statement.query_map(params![repo, text(&kind)], |row| {
            Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut states = HashMap::new();
        for row in rows {
            let (number, state) = row?;
            states.insert(number, from_text(&state)?);
        }
        Ok(states)
    }

    /// The issues of `repo` that its open changes close and the snapshot
    /// lacks, in number order: issues that were closed before it tracked
    /// them.
    pub fn untracked_closes(&self, repo: &str) -> Result<Vec<u64>> {
        let mut numbers = Vec::new();
        self.each(
            repo,
            "SELECT DISTINCT c.target_number FROM closes c
             JOIN items p ON p.repo = c.repo AND p.number = c.number
             WHERE c.repo = ?1 AND c.target_repo = ?1 AND p.state = 'open'
               AND NOT EXISTS (SELECT 1 FROM items i
                               WHERE i.repo = c.target_repo AND i.number = c.target_number)
             ORDER BY c.target_number",
            |row| {
                numbers.push(row.get(0)?);
                Ok(())
            },
        )?;
        Ok(numbers)
    }

    pub fn count(&self, repo: &str, kind: ItemKind, state: ItemState) -> Result<u64> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM items WHERE repo = ?1 AND kind = ?2 AND state = ?3",
            params![repo, text(&kind), text(&state)],
            |row| row.get(0),
        )?)
    }

    /// Every stored item of `repo`, in number order.
    pub fn items(&self, repo: &str) -> Result<Vec<Item>> {
        let mut items = BTreeMap::new();
        let mut statement = self.conn.prepare(
            "SELECT number, kind, url, title, body, author, state, state_reason, created_at,
                    updated_at, closed_at, thumbs_up, comment_count
             FROM items WHERE repo = ?1",
        )?;
        let mut rows = statement.query(params![repo])?;
        while let Some(row) = rows.next()? {
            let number: u64 = row.get(0)?;
            items.insert(
                number,
                Item {
                    repo: repo.to_string(),
                    number,
                    kind: from_text(&row.get::<_, String>(1)?)?,
                    url: row.get(2)?,
                    title: row.get(3)?,
                    body: row.get(4)?,
                    author: row.get(5)?,
                    state: from_text(&row.get::<_, String>(6)?)?,
                    state_reason: row.get(7)?,
                    created_at: time(row, 8)?,
                    updated_at: time(row, 9)?,
                    closed_at: optional_time(row, 10)?,
                    labels: Vec::new(),
                    thumbs_up: row.get(11)?,
                    comment_count: row.get(12)?,
                    change: None,
                },
            );
        }

        self.each(
            repo,
            "SELECT number, name FROM labels WHERE repo = ?1 ORDER BY number, position",
            |row| {
                item(&mut items, row)?.labels.push(row.get(1)?);
                Ok(())
            },
        )?;
        self.each(
            repo,
            "SELECT number, draft, merged_at, base_ref, base_sha, head_ref, head_sha, head_repo,
                    additions, deletions, file_count, commit_count
             FROM changes WHERE repo = ?1",
            |row| {
                item(&mut items, row)?.change = Some(Change {
                    draft: row.get(1)?,
                    merged_at: optional_time(row, 2)?,
                    base_ref: row.get(3)?,
                    base_sha: row.get(4)?,
                    head_ref: row.get(5)?,
                    head_sha: row.get(6)?,
                    head_repo: row.get(7)?,
                    additions: row.get(8)?,
                    deletions: row.get(9)?,
                    file_count: row.get(10)?,
                    commit_count: row.get(11)?,
                    files: Vec::new(),
                    commits: Vec::new(),
                    closes: Vec::new(),
                });
                Ok(())
            },
        )?;
        self.each(
            repo,
            "SELECT number, path, status, additions, deletions FROM files
             WHERE repo = ?1 ORDER BY number, position",
            |row| {
                change(&mut items, row)?.files.push(ChangedFile {
                    path: row.get(1)?,
                    status: from_text(&row.get::<_, String>(2)?)?,
                    additions: row.get(3)?,
                    deletions: row.get(4)?,
                });
                Ok(())
            },
        )?;
        self.each(
            repo,
            "SELECT number, sha, headline, author, authored_at FROM commits
             WHERE repo = ?1 ORDER BY number, position",
            |row| {
                change(&mut items, row)?.commits.push(Commit {
                    sha: row.get(1)?,
                    headline: row.get(2)?,
                    author: row.get(3)?,
                    authored_at: time(row, 4)?,
                });
                Ok(())
            },
        )?;
        self.each(
            repo,
            "SELECT number, target_repo, target_number FROM closes
             WHERE repo = ?1 ORDER BY number, position",
            |row| {
                change(&mut items, row)?.closes.push(ItemRef {
                    repo: row.get(1)?,
                    number: row.get(2)?,
                });
                Ok(())
            },
        )?;
        Ok(items.into_values().collect())
    }

    /// Runs `sql`, with `repo` as `?1`, calling `f` on each row.
    fn each(&self, repo: &str, sql: &str, mut f: impl FnMut(&Row) -> Result<()>) -> Result<()> {
        let mut statement = self.conn.prepare(sql)?;
        let mut rows = statement.query(params![repo])?;
        while let Some(row) = rows.next()? {
            f(row)?;
        }
        Ok(())
    }
}

fn write_items(tx: &Transaction, items: &[Item]) -> Result<()> {
    for item in items {
        let key = params![item.repo, item.number];
        // Children go with it (ON DELETE CASCADE).
        tx.execute("DELETE FROM items WHERE repo = ?1 AND number = ?2", key)?;
        tx.execute(
            "INSERT INTO items (repo, number, kind, url, title, body, author, state, state_reason,
                                created_at, updated_at, closed_at, thumbs_up, comment_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                item.repo,
                item.number,
                text(&item.kind),
                item.url,
                item.title,
                item.body,
                item.author,
                text(&item.state),
                item.state_reason,
                item.created_at.to_string(),
                item.updated_at.to_string(),
                item.closed_at.map(|t| t.to_string()),
                item.thumbs_up,
                item.comment_count,
            ],
        )?;
        for (position, label) in item.labels.iter().enumerate() {
            tx.execute(
                "INSERT INTO labels (repo, number, position, name) VALUES (?1, ?2, ?3, ?4)",
                params![item.repo, item.number, position, label],
            )?;
        }
        let Some(change) = &item.change else {
            continue;
        };
        tx.execute(
            "INSERT INTO changes (repo, number, draft, merged_at, base_ref, base_sha, head_ref,
                                  head_sha, head_repo, additions, deletions, file_count,
                                  commit_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                item.repo,
                item.number,
                change.draft,
                change.merged_at.map(|t| t.to_string()),
                change.base_ref,
                change.base_sha,
                change.head_ref,
                change.head_sha,
                change.head_repo,
                change.additions,
                change.deletions,
                change.file_count,
                change.commit_count,
            ],
        )?;
        for (position, file) in change.files.iter().enumerate() {
            tx.execute(
                "INSERT INTO files (repo, number, position, path, status, additions, deletions)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    item.repo,
                    item.number,
                    position,
                    file.path,
                    text(&file.status),
                    file.additions,
                    file.deletions,
                ],
            )?;
        }
        for (position, commit) in change.commits.iter().enumerate() {
            tx.execute(
                "INSERT INTO commits (repo, number, position, sha, headline, author, authored_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    item.repo,
                    item.number,
                    position,
                    commit.sha,
                    commit.headline,
                    commit.author,
                    commit.authored_at.to_string(),
                ],
            )?;
        }
        for (position, target) in change.closes.iter().enumerate() {
            tx.execute(
                "INSERT INTO closes (repo, number, position, target_repo, target_number)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![item.repo, item.number, position, target.repo, target.number],
            )?;
        }
    }
    Ok(())
}

/// An enum's name as the fixtures spell it (`change`, `merged`, ...).
fn text<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => name,
        _ => unreachable!("model enums serialize as strings"),
    }
}

fn from_text<T: DeserializeOwned>(name: &str) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(name.to_string()))
        .with_context(|| format!("unknown value `{name}` in the snapshot"))
}

fn parse_time(text: &str) -> Result<Timestamp> {
    text.parse()
        .with_context(|| format!("bad timestamp `{text}` in the snapshot"))
}

fn time(row: &Row, column: usize) -> Result<Timestamp> {
    parse_time(&row.get::<_, String>(column)?)
}

fn optional_time(row: &Row, column: usize) -> Result<Option<Timestamp>> {
    row.get::<_, Option<String>>(column)?
        .map(|t| parse_time(&t))
        .transpose()
}

fn item<'a>(items: &'a mut BTreeMap<u64, Item>, row: &Row) -> Result<&'a mut Item> {
    let number: u64 = row.get(0)?;
    items
        .get_mut(&number)
        .with_context(|| format!("snapshot has rows for #{number} but no item"))
}

fn change<'a>(items: &'a mut BTreeMap<u64, Item>, row: &Row) -> Result<&'a mut Change> {
    let item = item(items, row)?;
    let number = item.number;
    item.change
        .as_mut()
        .with_context(|| format!("snapshot has change rows for #{number}, which is no change"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::Fixture;

    fn candle() -> Vec<Item> {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/huggingface-candle.json");
        Fixture::load(&path).unwrap().items
    }

    #[test]
    fn items_round_trip_exactly() {
        let items = candle();
        let mut store = Store::in_memory().unwrap();
        store.upsert(&items).unwrap();
        assert_eq!(store.items("huggingface/candle").unwrap(), items);
        assert!(store.items("other/repo").unwrap().is_empty());
    }

    #[test]
    fn upsert_replaces_an_item_and_everything_under_it() {
        let mut items = candle();
        let mut store = Store::in_memory().unwrap();
        store.upsert(&items).unwrap();

        let stack = items.iter_mut().find(|i| i.number == 3668).unwrap();
        stack.state = ItemState::Merged;
        stack.labels = vec!["merged".into()];
        let change = stack.change.as_mut().unwrap();
        change.files.truncate(1);
        change.commits.clear();
        let stack = stack.clone();
        store.upsert(std::slice::from_ref(&stack)).unwrap();

        let stored = store.items("huggingface/candle").unwrap();
        assert_eq!(stored.len(), items.len());
        assert_eq!(stored.iter().find(|i| i.number == 3668).unwrap(), &stack);
        let repo = "huggingface/candle";
        assert_eq!(
            store
                .count(repo, ItemKind::Change, ItemState::Merged)
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .count(repo, ItemKind::Change, ItemState::Open)
                .unwrap(),
            45
        );
    }

    #[test]
    fn issues_open_changes_close_are_untracked_until_stored() {
        let mut items = candle();
        let mut store = Store::in_memory().unwrap();
        let repo = "huggingface/candle";
        store.upsert(&items).unwrap();
        // #3582 is closed and stored; the others the fixture doesn't hold.
        assert_eq!(
            store.untracked_closes(repo).unwrap(),
            [3011, 3568, 3569, 4064]
        );
        // A change that merged no longer counts, nor does a stored issue.
        for item in items
            .iter_mut()
            .filter(|i| [4079, 4082].contains(&i.number))
        {
            item.state = ItemState::Merged;
        }
        let issue = items.iter().find(|i| i.number == 3515).unwrap();
        let stored = Item {
            number: 3568,
            ..issue.clone()
        };
        items.push(stored);
        store.upsert(&items).unwrap();
        assert_eq!(store.untracked_closes(repo).unwrap(), [3011, 3569]);
        assert!(store.untracked_closes("other/repo").unwrap().is_empty());
    }

    #[test]
    fn watermarks_and_states_are_per_kind() {
        let items = candle();
        let mut store = Store::in_memory().unwrap();
        let repo = "huggingface/candle";
        assert_eq!(store.watermark(repo, ItemKind::Change).unwrap(), None);
        assert_eq!(store.synced_at(repo).unwrap(), None);

        let mark: Timestamp = "2026-11-26T12:00:00Z".parse().unwrap();
        let (changes, issues): (Vec<Item>, Vec<Item>) =
            items.into_iter().partition(|i| i.kind == ItemKind::Change);
        let before = Timestamp::now();
        store
            .save_sync(repo, ItemKind::Change, &changes, &[], Some(mark))
            .unwrap();
        assert_eq!(store.watermark(repo, ItemKind::Change).unwrap(), Some(mark));
        assert_eq!(store.watermark(repo, ItemKind::Issue).unwrap(), None);
        // Changes without issues are half a snapshot.
        assert_eq!(store.synced_at(repo).unwrap(), None);

        store
            .save_sync(repo, ItemKind::Issue, &issues, &[], None)
            .unwrap();
        let states = store.states(repo, ItemKind::Issue).unwrap();
        assert_eq!(states.len(), 10);
        assert_eq!(states[&346], ItemState::Open);
        assert_eq!(store.states(repo, ItemKind::Change).unwrap().len(), 46);

        // Removing deletes the item and its rows, and only for its kind.
        store
            .save_sync(repo, ItemKind::Change, &[], &[3668, 346], None)
            .unwrap();
        assert_eq!(store.states(repo, ItemKind::Change).unwrap().len(), 45);
        assert!(
            store
                .states(repo, ItemKind::Issue)
                .unwrap()
                .contains_key(&346)
        );
        let files: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM files WHERE number = 3668",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(files, 0);
        assert_eq!(store.watermark(repo, ItemKind::Change).unwrap(), Some(mark));

        // The snapshot is as fresh as its older kind, compared as times:
        // text with fewer fractional digits in the same second sorts wrongly.
        store
            .save_sync(repo, ItemKind::Issue, &[], &[], Some(mark))
            .unwrap();
        let synced = store.synced_at(repo).unwrap().unwrap();
        assert!(before <= synced && synced <= Timestamp::now());
        for (kind, at) in [
            (ItemKind::Change, "2026-11-27T01:07:37.6757Z"),
            (ItemKind::Issue, "2026-11-27T01:07:37.675704Z"),
        ] {
            store
                .conn
                .execute(
                    "UPDATE sync SET synced_at = ?3 WHERE repo = ?1 AND kind = ?2",
                    params![repo, text(&kind), at],
                )
                .unwrap();
        }
        assert_eq!(
            store.synced_at(repo).unwrap(),
            Some("2026-11-27T01:07:37.6757Z".parse().unwrap())
        );
    }

    #[test]
    fn reopening_keeps_the_data_and_rejects_unknown_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/snapshot.sqlite");
        Store::open(&path).unwrap().upsert(&candle()).unwrap();
        assert_eq!(
            Store::open(&path)
                .unwrap()
                .items("huggingface/candle")
                .unwrap()
                .len(),
            56
        );

        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 99)
            .unwrap();
        let err = Store::open(&path).err().unwrap();
        assert!(format!("{err:#}").contains("schema version 99"), "{err:#}");
    }

    use crate::repo::FileFacts;

    #[test]
    fn a_kind_with_nothing_listed_is_still_synced() {
        // A repository with no open issues, or with issues turned off.
        let mut store = Store::in_memory().unwrap();
        let mark: Timestamp = "2026-11-26T12:00:00Z".parse().unwrap();
        store
            .save_sync("o/n", ItemKind::Change, &[], &[], Some(mark))
            .unwrap();
        store
            .save_sync("o/n", ItemKind::Issue, &[], &[], None)
            .unwrap();
        assert!(store.synced_at("o/n").unwrap().is_some());
        assert_eq!(store.watermark("o/n", ItemKind::Issue).unwrap(), None);
        // A sync without a watermark keeps the one there was.
        store
            .save_sync("o/n", ItemKind::Change, &[], &[], None)
            .unwrap();
        assert_eq!(
            store.watermark("o/n", ItemKind::Change).unwrap(),
            Some(mark)
        );
    }

    #[test]
    fn an_older_file_gains_the_caches_and_keeps_its_data() {
        // Every older version has version 1's `sync`, which needs a
        // watermark.
        let sync_1 = "DROP TABLE sync; CREATE TABLE sync (repo TEXT NOT NULL, \
                      kind TEXT NOT NULL, watermark TEXT NOT NULL, synced_at TEXT NOT NULL, \
                      PRIMARY KEY (repo, kind)); INSERT INTO sync VALUES \
                      ('o/n', 'change', '2026-11-26T12:00:00Z', '2026-11-26T12:00:01Z');";
        for (version, dropped) in [
            (
                1,
                "DROP TABLE facts; DROP TABLE merges; DROP TABLE conflicts;",
            ),
            (2, "DROP TABLE merges; DROP TABLE conflicts;"),
            (3, ""),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("snapshot.sqlite");
            Store::open(&path).unwrap().upsert(&candle()).unwrap();
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{dropped} {sync_1} PRAGMA user_version = {version};"
            ))
            .unwrap();
            drop(conn);

            let mut store = Store::open(&path).unwrap();
            assert_eq!(store.items("huggingface/candle").unwrap().len(), 56);
            let mark: Timestamp = "2026-11-26T12:00:00Z".parse().unwrap();
            assert_eq!(
                store.watermark("o/n", ItemKind::Change).unwrap(),
                Some(mark)
            );
            store
                .save_sync("o/n", ItemKind::Issue, &[], &[], None)
                .unwrap();
            assert!(store.synced_at("o/n").unwrap().is_some(), "{version}");
            let now: i64 = store
                .conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(now, SCHEMA_VERSION);
            store.save_facts("o/n", "rev", &[facts(7, "head")]).unwrap();
            store
                .save_merges("o/n", &[(7, "key".into(), Some(Onto::default()))])
                .unwrap();
            store.save_pairs("o/n", &[]).unwrap();
        }
    }

    #[test]
    fn version_4_s_merges_by_revision_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.sqlite");
        Store::open(&path).unwrap().upsert(&candle()).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "DROP TABLE merges; DROP TABLE conflicts; {SCHEMA_3} \
             INSERT INTO merges VALUES ('o/n', 7, 'head', 'rev', NULL); \
             INSERT INTO conflicts VALUES ('o/n', 7, 'h7', 8, 'h8', 'rev', NULL); \
             PRAGMA user_version = 4;"
        ))
        .unwrap();
        drop(conn);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.items("huggingface/candle").unwrap().len(), 56);
        assert!(store.merges("o/n").unwrap().is_empty());
        assert!(store.pairs("o/n").unwrap().is_empty());
        store
            .save_merges("o/n", &[(7, "key".into(), None)])
            .unwrap();
        assert_eq!(store.merges("o/n").unwrap().len(), 1);
    }

    #[test]
    fn version_5_s_merges_and_pairs_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.sqlite");
        let mut store = Store::open(&path).unwrap();
        store.upsert(&candle()).unwrap();
        let onto = Onto {
            files: vec!["a.rs".into()],
            ..Onto::default()
        };
        store
            .save_merges("o/n", &[(7, "k7".into(), Some(onto))])
            .unwrap();
        store
            .save_pairs("o/n", &[((7, "k7".into()), (8, "k8".into()), None)])
            .unwrap();
        drop(store);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA user_version = 5;").unwrap();
        drop(conn);
        let store = Store::open(&path).unwrap();
        assert_eq!(store.items("huggingface/candle").unwrap().len(), 56);
        assert!(store.merges("o/n").unwrap().is_empty());
        assert!(store.pairs("o/n").unwrap().is_empty());
    }

    #[test]
    fn merges_and_pairs_are_cached_by_key_until_forgotten() {
        let mut store = Store::in_memory().unwrap();
        let repo = "o/n";
        let merge = |n: u64, files: Option<&[&str]>| -> Merge {
            let onto = files.map(|files| Onto {
                files: files.iter().map(|f| f.to_string()).collect(),
                lines: [("a.rs".to_string(), vec![(2, 3), (9, 9)])].into(),
            });
            (n, format!("k{n}"), onto)
        };
        store
            .save_merges(
                repo,
                &[merge(7, Some(&["a.rs", "gone.rs"])), merge(8, None)],
            )
            .unwrap();
        let pair = |a: u64, b: u64, files: Option<&[&str]>| -> Pair {
            (
                (a, format!("k{a}")),
                (b, format!("k{b}")),
                files.map(|files| files.iter().map(|f| f.to_string()).collect()),
            )
        };
        store
            .save_pairs(
                repo,
                &[pair(7, 9, Some(&["a.rs", "b.rs"])), pair(7, 10, None)],
            )
            .unwrap();
        let merges = store.merges(repo).unwrap();
        assert_eq!(merges[&7], merge(7, Some(&["a.rs", "gone.rs"])));
        assert_eq!(merges[&8], merge(8, None));
        assert!(store.merges("o/other").unwrap().is_empty());
        let pairs = store.pairs(repo).unwrap();
        assert_eq!(pairs[&(7, 9)], pair(7, 9, Some(&["a.rs", "b.rs"])));
        assert_eq!(pairs[&(7, 10)], pair(7, 10, None));
        // Another key replaces a change's row.
        store
            .save_merges(repo, &[(8, "k8 again".into(), None)])
            .unwrap();
        assert_eq!(store.merges(repo).unwrap()[&8].1, "k8 again");

        // Forgetting #8 and #10, closed, keeps the rest, whatever revision
        // they were merged onto.
        store.forget_merges(repo, &HashSet::from([7, 9])).unwrap();
        let mut numbers: Vec<u64> = store.merges(repo).unwrap().into_keys().collect();
        numbers.sort_unstable();
        assert_eq!(numbers, [7]);
        let pairs: Vec<(u64, u64)> = store.pairs(repo).unwrap().into_keys().collect();
        assert_eq!(pairs, [(7, 9)]);

        // A row that no longer parses is a miss.
        store
            .conn
            .execute("UPDATE conflicts SET files = 'x' WHERE b = 9", [])
            .unwrap();
        assert!(!store.pairs(repo).unwrap().contains_key(&(7, 9)));
        store
            .conn
            .execute("UPDATE merges SET files = 'x' WHERE number = 7", [])
            .unwrap();
        assert!(!store.merges(repo).unwrap().contains_key(&7));
    }

    fn facts(number: u64, head: &str) -> Facts {
        Facts {
            number,
            head: head.into(),
            base: "base".into(),
            commits: Vec::new(),
            files: vec![FileFacts {
                path: "src/lib.rs".into(),
                old_path: None,
                items: ["neon_dot".to_string()].into(),
                cfgs: ["target_arch=\"aarch64\"".to_string()].into(),
                ..FileFacts::default()
            }],
        }
    }

    #[test]
    fn cached_facts_hit_for_the_same_head_with_the_commit_compared_with() {
        let mut store = Store::in_memory().unwrap();
        let repo = "o/n";
        store.save_facts(repo, "rev1", &[facts(7, "h1")]).unwrap();
        let hit = Some(("rev1".to_string(), facts(7, "h1")));
        assert_eq!(store.facts(repo, 7, "h1").unwrap(), hit);
        assert_eq!(store.facts(repo, 7, "h2").unwrap(), None);
        assert_eq!(store.facts("o/other", 7, "h1").unwrap(), None);
        // Carried to another commit, the row says so.
        store.save_facts(repo, "rev2", &[facts(7, "h1")]).unwrap();
        let hit = Some(("rev2".to_string(), facts(7, "h1")));
        assert_eq!(store.facts(repo, 7, "h1").unwrap(), hit);
        // A new head replaces the row rather than adding one.
        store.save_facts(repo, "rev1", &[facts(7, "h2")]).unwrap();
        assert_eq!(store.facts(repo, 7, "h1").unwrap(), None);
        let rows: i64 = store
            .conn
            .query_row("SELECT count(*) FROM facts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1);
        // Another format version, or a row that no longer parses, is a miss.
        store
            .conn
            .execute("UPDATE facts SET version = version + 1", [])
            .unwrap();
        assert_eq!(store.facts(repo, 7, "h2").unwrap(), None);
        store
            .conn
            .execute(
                "UPDATE facts SET version = ?1, facts = '{}'",
                [FACTS_VERSION],
            )
            .unwrap();
        assert_eq!(store.facts(repo, 7, "h2").unwrap(), None);
    }

    #[test]
    fn never_writes_into_another_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("other.sqlite");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE notes (text TEXT)")
            .unwrap();
        let err = Store::open(&path).err().unwrap();
        assert!(format!("{err:#}").contains("not a snapshot"), "{err:#}");
        let tables: i64 = Connection::open(&path)
            .unwrap()
            .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
            .unwrap();
        assert_eq!(tables, 1);
    }
}
