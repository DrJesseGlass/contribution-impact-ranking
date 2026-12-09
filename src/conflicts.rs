//! Conflicts between open changes, as `git merge-tree` finds them: the
//! changes that don't merge cleanly onto the revision, and the pairs that
//! each do but not together. Whichever of such a pair merges first, the
//! other has to be rebased, so a change many others conflict with is worth
//! reviewing early: merging it settles what they share.
//!
//! Each change is merged onto the revision, and each pair of those that
//! merge cleanly and change a file in common there is merged together, with
//! the revision as their base, unless the lines they change are apart in
//! each such file (see [`touching`]): git would merge it with the changes
//! of both. The files are those each changes merged
//! onto the revision, not on its own base: a file the revision renamed
//! since one change branched is at its new path. A change isn't merged
//! with one it is stacked on: with the revision as their base, it would
//! conflict with its base wherever it edits the lines the base adds, which
//! merging the base first settles. Two that share commits otherwise, as two
//! stacked on one base do, are merged each with its history, as a merge of
//! the revision and its head: the commits they share are then in their
//! merge base, so only their own work can conflict.
//!
//! The results are cached in the snapshot, each change's and each pair's,
//! by what a merge depends on rather than by revision (see [`key`]): a
//! revision that moves on merges again only the changes whose files or
//! directories it touched, or whose base has a path it lacks, and their
//! pairs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::local::parallel;
use crate::proposed;
use crate::repo::{Facts, Listing, Merges, Onto, WorkClone};
use crate::store::{Merge, Pair, Store};
use crate::workgraph;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflicts {
    /// Changes that don't merge cleanly onto the revision.
    pub with_rev: Vec<u64>,
    /// Pairs that each merge cleanly onto the revision but conflict when
    /// both do, by pair.
    pub pairs: Vec<Conflict>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    /// The two changes, lower number first.
    pub pair: (u64, u64),
    /// The files they conflict in.
    pub files: Vec<String>,
}

impl Conflicts {
    /// The changes `number` conflicts with, each with the files.
    pub fn of(&self, number: u64) -> impl Iterator<Item = (u64, &Conflict)> {
        self.pairs
            .iter()
            .filter_map(move |conflict| match conflict.pair {
                (a, b) if a == number => Some((b, conflict)),
                (a, b) if b == number => Some((a, conflict)),
                _ => None,
            })
    }
}

/// How many merges a run made, rather than took from the cache: of
/// changes onto the revision, those cached among them merged again for a
/// pair, and with their history for a pair that shares commits, as
/// `changes`; and of pairs. And how many pairs it found clean by their
/// lines, without a merge.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Merged {
    pub changes: usize,
    pub pairs: usize,
    /// Pairs that merge cleanly onto the revision and change a file in
    /// common but share no commits (those that do are merged as before).
    pub share_a_file: usize,
    /// Of those, the ones whose lines are apart in each such file.
    pub lines_apart: usize,
}

/// The conflicts among the changes `facts` describe, at their heads, onto
/// `rev`, a commit in `work`. Merges come from `store`'s cache where it has
/// them, and the rest are merged, in parallel, and cached.
pub fn find(
    work: &WorkClone,
    store: &mut Store,
    repo: &str,
    rev: &str,
    facts: &[&Facts],
) -> Result<Conflicts> {
    Ok(find_counting(work, store, repo, rev, facts)?.0)
}

/// [`find`], with how many merges it made.
pub fn find_counting(
    work: &WorkClone,
    store: &mut Store,
    repo: &str,
    rev: &str,
    facts: &[&Facts],
) -> Result<(Conflicts, Merged)> {
    let merges = work.merges()?;
    let at = At::read(work, rev, facts)?;
    let key = |f: &Facts, onto: Option<&Onto>| key(f, onto, &at);
    let heads: HashMap<u64, &str> = facts.iter().map(|f| (f.number, f.head.as_str())).collect();
    let mut done = Merged::default();

    // Each change onto the revision: the files it changes there, at the
    // paths the revision has them, or none when it conflicts with it.
    let cached = store.merges(repo)?;
    let mut changed: HashMap<u64, Option<Onto>> = HashMap::new();
    let mut keys: HashMap<u64, String> = HashMap::new();
    let mut misses: Vec<&Facts> = Vec::new();
    for f in facts {
        match cached.get(&f.number) {
            Some((_, cached, files)) if *cached == key(f, files.as_ref()) => {
                changed.insert(f.number, files.clone());
                keys.insert(f.number, cached.clone());
            }
            _ => misses.push(f),
        }
    }
    let made = parallel(&misses, |f| {
        let Some(merged) = merges.onto(rev, &f.head)? else {
            return Ok(None);
        };
        let files = merges.changed(rev, &merged)?;
        Ok(Some((merged, files)))
    })?;
    done.changes += misses.len();
    let rows: Vec<Merge> = misses
        .iter()
        .zip(&made)
        .map(|(f, made)| {
            let files = made.as_ref().map(|m| m.1.clone());
            (f.number, key(f, files.as_ref()), files)
        })
        .collect();
    store.save_merges(repo, &kept(&rows))?;
    // Each change merged onto the revision, as a commit on it.
    let mut onto: HashMap<u64, String> = HashMap::new();
    for ((number, at, files), made) in rows.into_iter().zip(made) {
        changed.insert(number, files);
        keys.insert(number, at);
        onto.extend(made.map(|(merged, _)| (number, merged)));
    }
    let clean = |changed: &HashMap<u64, Option<Onto>>, n: &u64| changed[n].is_some();

    // Each pair of those that merge cleanly and change a file in common.
    let cleanly: Vec<(&Facts, &[String])> = facts
        .iter()
        .filter_map(|f| Some((*f, changed[&f.number].as_ref()?.files.as_slice())))
        .collect();
    // Each with whether it shares commits. Of those that don't, only those
    // whose lines touch can conflict.
    let candidates = workgraph::sharing_files(&cleanly);
    let ontos: Vec<(u64, &Onto)> = (facts.iter())
        .filter_map(|f| Some((f.number, changed[&f.number].as_ref()?)))
        .collect();
    let touch = touching(&merges, &ontos)?;
    done.share_a_file = candidates.apart.len();
    let apart: Vec<(u64, u64)> = (candidates.apart.into_iter())
        .filter(|pair| touch.contains(pair))
        .collect();
    done.lines_apart = done.share_a_file - apart.len();
    let candidates: Vec<((u64, u64), bool)> = (apart.into_iter().map(|pair| (pair, false)))
        .chain(candidates.sharing.into_iter().map(|pair| (pair, true)))
        .collect();
    let cached = store.pairs(repo)?;
    // Pairs of these changes cached once but no longer merged, as their
    // lines are apart now, are dropped; those of other branches' changes
    // are left.
    let numbers: HashSet<u64> = facts.iter().map(|f| f.number).collect();
    let wanted: HashSet<(u64, u64)> = candidates.iter().map(|(pair, _)| *pair).collect();
    let stale: Vec<(u64, u64)> = (cached.keys())
        .filter(|(a, b)| numbers.contains(a) && numbers.contains(b))
        .filter(|pair| !wanted.contains(pair))
        .copied()
        .collect();
    store.drop_pairs(repo, &stale)?;
    let mut pairs = Vec::new();
    let mut misses = Vec::new();
    for ((a, b), shared) in candidates {
        match cached.get(&(a, b)) {
            Some(((_, a_key), (_, b_key), files)) if *a_key == keys[&a] && *b_key == keys[&b] => {
                pairs.extend(files.clone().map(|files| Conflict {
                    pair: (a, b),
                    files,
                }));
            }
            _ => misses.push(((a, b), shared)),
        }
    }
    // Changes whose merge was cached are merged again for their pairs: the
    // merges' objects aren't kept. One the cache wrongly says merges
    // cleanly is corrected (another git's merges have other keys). A
    // change in a pair that shares commits is merged with its history too.
    let again: Vec<(u64, bool)> = misses
        .iter()
        .flat_map(|&((a, b), shared)| [(a, shared), (b, shared)])
        .filter(|(n, shared)| *shared || !onto.contains_key(n))
        .collect::<BTreeSet<(u64, bool)>>()
        .into_iter()
        .collect();
    // By path: on the value, `into` would be `Into::into`.
    let made = parallel(&again, |&(n, shared)| match shared {
        true => Merges::into(&merges, rev, heads[&n]),
        false => merges.onto(rev, heads[&n]),
    })?;
    done.changes += again.len();
    // Each change merged with its history, as a merge commit of the
    // revision and its head.
    let mut into: HashMap<u64, String> = HashMap::new();
    let mut wrong: BTreeSet<u64> = BTreeSet::new();
    for ((n, shared), merged) in again.into_iter().zip(made) {
        match merged {
            Some(merged) if shared => {
                into.insert(n, merged);
            }
            Some(merged) => {
                onto.insert(n, merged);
            }
            None => {
                changed.insert(n, None);
                wrong.insert(n);
            }
        }
    }
    let by_number: HashMap<u64, &Facts> = facts.iter().map(|f| (f.number, *f)).collect();
    let wrong: Vec<Merge> = wrong
        .into_iter()
        .map(|n| (n, key(by_number[&n], None), None))
        .collect();
    store.save_merges(repo, &kept(&wrong))?;
    let made = |shared: bool| if shared { &into } else { &onto };
    misses
        .retain(|&((a, b), shared)| made(shared).contains_key(&a) && made(shared).contains_key(&b));
    let merged = parallel(&misses, |&((a, b), shared)| {
        merges.conflicts(&made(shared)[&a], &made(shared)[&b])
    })?;
    done.pairs += misses.len();
    let rows: Vec<Pair> = misses
        .iter()
        .zip(&merged)
        .map(|(&((a, b), _), files)| ((a, keys[&a].clone()), (b, keys[&b].clone()), files.clone()))
        .collect();
    let pairs_kept: Vec<Pair> = rows
        .iter()
        .filter(|((a, _), (b, _), _)| ![*a, *b].contains(&proposed::NUMBER))
        .cloned()
        .collect();
    store.save_pairs(repo, &pairs_kept)?;
    for ((pair, _), files) in misses.into_iter().zip(merged) {
        pairs.extend(files.map(|files| Conflict { pair, files }));
    }
    // A pair with a change that turned out not to merge cleanly is no
    // conflict between the two.
    pairs.retain(|conflict| clean(&changed, &conflict.pair.0) && clean(&changed, &conflict.pair.1));
    pairs.sort_by_key(|conflict| conflict.pair);
    let mut with_rev: Vec<u64> = facts
        .iter()
        .map(|f| f.number)
        .filter(|n| !clean(&changed, n))
        .collect();
    with_rev.sort_unstable();
    Ok((Conflicts { with_rev, pairs }, done))
}

/// Of the pairs of `changes` that change a file in common, those a merge
/// may find a conflict in: in some file both change, one of them doesn't
/// edit it as text in place (see [`Onto::lines`]), an attribute says how
/// to merge or diff it, or the lines they change there overlap or touch.
/// git merges the rest with the revision as their base: each file both
/// change takes the changes of both. Found file by file rather than pair
/// by pair: a file that a thousand changes edit, a line or two each and
/// apart, makes a few such pairs, not half a million.
fn touching(merges: &Merges, changes: &[(u64, &Onto)]) -> Result<HashSet<(u64, u64)>> {
    type Lines<'a> = Option<&'a [(u32, u32)]>;
    let mut by_file: BTreeMap<&str, Vec<(u64, Lines)>> = BTreeMap::new();
    for (number, onto) in changes {
        for path in &onto.files {
            let lines = onto.lines.get(path).map(Vec::as_slice);
            by_file.entry(path).or_default().push((*number, lines));
        }
    }
    by_file.retain(|_, holders| holders.len() > 1);
    let paths: Vec<&str> = by_file.keys().copied().collect();
    let attributed = merges.attributed(&paths)?;
    let pair = |a: u64, b: u64| (a.min(b), a.max(b));
    let mut found = HashSet::new();
    for (path, holders) in &by_file {
        let mut ranges: Vec<(u32, u32, u64)> = Vec::new();
        for &(number, lines) in holders {
            match lines.filter(|_| !attributed.contains(*path)) {
                Some(lines) => {
                    ranges.extend(lines.iter().map(|&(start, end)| (start, end, number)))
                }
                None => found.extend(
                    (holders.iter())
                        .filter(|other| other.0 != number)
                        .map(|other| pair(number, other.0)),
                ),
            }
        }
        // By where they start: each touches those before it that end at or
        // after its start.
        ranges.sort_unstable();
        let mut open: Vec<(u32, u64)> = Vec::new();
        for (start, end, number) in ranges {
            open.retain(|&(until, _)| until >= start);
            found.extend(
                (open.iter())
                    .filter(|other| other.1 != number)
                    .map(|other| pair(number, other.1)),
            );
            open.push((end, number));
        }
    }
    Ok(found)
}

/// What a key is made of: the revision, what it holds at each path, and
/// what each change's head and base hold at its paths.
pub(crate) struct At {
    /// git's version, which makes the merges.
    git: String,
    rev: String,
    listing: Listing,
    /// By `<commit>:<path>`.
    kinds: HashMap<String, Option<String>>,
}

impl At {
    /// For merging `facts` onto `rev`: its commit and listing, and at each
    /// change's head and base, what is at each path it changes and each
    /// directory above them.
    pub(crate) fn read(work: &WorkClone, rev: &str, facts: &[&Facts]) -> Result<Self> {
        let commit = work
            .commit_of(rev)?
            .with_context(|| format!("{rev} is not a commit in {}", work.path().display()))?;
        let listing = work.listing(&commit)?;
        let mut queries: BTreeSet<String> = BTreeSet::new();
        for f in facts {
            for path in own(f).iter().flat_map(|path| with_dirs(path)) {
                if !path.contains('\n') {
                    queries.insert(format!("{}:{path}", f.head));
                    queries.insert(format!("{}:{path}", f.base));
                }
            }
        }
        let queries: Vec<String> = queries.into_iter().collect();
        let kinds = work.kinds(&queries)?;
        Ok(Self {
            git: work.version()?,
            rev: commit,
            listing,
            kinds: queries.into_iter().zip(kinds).collect(),
        })
    }

    /// The revision's entry at `path`, `<mode> <type> <object>`.
    fn entry(&self, path: &str) -> Option<&str> {
        self.listing.get(path).map(String::as_str)
    }

    /// What the revision has at `path`: `blob`, `tree` or `commit`.
    fn kind(&self, path: &str) -> Option<&str> {
        self.entry(path)?.split(' ').nth(1)
    }

    /// What `commit`, a change's head or base, has at `path`.
    fn kind_at(&self, commit: &str, path: &str) -> Option<&str> {
        self.kinds.get(&format!("{commit}:{path}"))?.as_deref()
    }
}

/// The paths of a change's own files, and where it renames them from.
fn own(facts: &Facts) -> BTreeSet<&str> {
    let mut paths = BTreeSet::new();
    for file in &facts.files {
        paths.insert(file.path.as_str());
        paths.extend(file.old_path.as_deref());
    }
    paths
}

/// `path` and each directory above it.
fn with_dirs(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(path), |at| Some(at.rsplit_once('/')?.0))
}

/// What merging a change onto a revision depends on, as a key: git's
/// version, the change's head and merge base, and what the revision holds
/// where the change works:
///
/// - each file it changes, from its base or merged onto the revision
///   (`onto`, which has the paths the revision renamed its files to): the
///   revision's content there, or none;
/// - each directory above those files: whether the revision has one
///   there, a file, or nothing, so that a directory the revision removes
///   is seen;
/// - each directory the change removes, every file under it gone: its
///   content, since git takes such a directory as renamed where its files
///   went, and with it a file the revision adds there.
///
/// git also takes a file or directory the revision removes as renamed to
/// what the revision adds that is most like it, wherever that is, so where
/// the revision lacks, or has as something else, a path the change's base
/// has, the revision itself is in the key: such a change is merged again
/// each time the revision moves.
///
/// The same key makes the same merge onto the revision. Two changes merge
/// together from the revision as their base, with what each merge changes,
/// so the same keys make the same merge of a pair too, and a revision that
/// moves on is merged again only where it meets a change.
pub(crate) fn key(facts: &Facts, onto: Option<&Onto>, at: &At) -> String {
    let own = own(facts);
    let mut paths = own.clone();
    if let Some(onto) = onto {
        paths.extend(onto.files.iter().map(String::as_str));
    }
    let dirs: BTreeSet<&str> = (paths.iter())
        .flat_map(|path| with_dirs(path).skip(1))
        .collect();
    let mut text = format!("{}\0{}\0{}\0", at.git, facts.head, facts.base);
    for path in &paths {
        let entry = at.entry(path).unwrap_or("-");
        text.push_str(&format!("file\0{path}\0{entry}\0"));
    }
    for dir in &dirs {
        let kind = at.kind(dir).unwrap_or("-");
        text.push_str(&format!("dir\0{dir}\0{kind}\0"));
    }
    let head = |path: &str| at.kind_at(&facts.head, path);
    let emptied: BTreeSet<&str> = (own.iter())
        .filter(|path| head(path).is_none())
        .flat_map(|path| with_dirs(path).skip(1))
        .filter(|dir| head(dir) != Some("tree"))
        .collect();
    for dir in emptied {
        let entry = at.entry(dir).unwrap_or("-");
        text.push_str(&format!("emptied\0{dir}\0{entry}\0"));
    }
    let moved = (own.iter().flat_map(|path| with_dirs(path))).any(|path| {
        path.contains('\n')
            || (at.kind_at(&facts.base, path)).is_some_and(|kind| at.kind(path) != Some(kind))
    });
    if moved {
        text.push_str(&format!("rev\0{}\0", at.rev));
    }
    crate::repo::digest(text.as_bytes())
}

/// Of `merges`, those to keep in the cache: not a branch checked as the
/// pull request it would be, which isn't one.
fn kept(merges: &[Merge]) -> Vec<Merge> {
    merges
        .iter()
        .filter(|(number, _, _)| *number != proposed::NUMBER)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::repo::testing::{commit, git, write};

    fn all(facts: &[Facts]) -> Vec<&Facts> {
        facts.iter().collect()
    }

    /// Twelve lines, with the ones in `edit` changed.
    fn lines(edit: &[(usize, &str)]) -> String {
        (1..=12)
            .map(|n| {
                let line = edit.iter().find(|(at, _)| *at == n).map_or("", |e| e.1);
                format!("line {n}{line}\n")
            })
            .collect()
    }

    #[test]
    fn changes_are_compared_by_the_files_they_change_on_the_revision() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "old.txt", &lines(&[]));
        let base = commit(&root, "base");
        // #1 edits old.txt; main then renames it, and #2, after, edits the
        // same line of new.txt.
        git(&root, &["checkout", "-q", "-b", "one", &base]);
        write(&root, "old.txt", &lines(&[(2, " one")]));
        let one = commit(&root, "one");
        git(&root, &["checkout", "-q", "main"]);
        git(&root, &["mv", "old.txt", "new.txt"]);
        let main = commit(&root, "rename");
        git(&root, &["checkout", "-q", "-b", "two", &main]);
        write(&root, "new.txt", &lines(&[(2, " two")]));
        let two = commit(&root, "two");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts = [
            work.facts(1, &one, &main).unwrap().unwrap(),
            work.facts(2, &two, &main).unwrap().unwrap(),
        ];
        // Each from its own base, they change no path in common.
        assert_eq!(facts[0].files[0].path, "old.txt");
        assert_eq!(facts[1].files[0].path, "new.txt");
        let mut store = Store::in_memory().unwrap();
        let found = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(
            found.pairs,
            [Conflict {
                pair: (1, 2),
                files: vec!["new.txt".to_string()]
            }]
        );
        // From the cache too.
        let again = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(again, found);
        // Another git's merges have other keys.
        let mut at = At::read(&work, &main, &all(&facts)).unwrap();
        let ours = key(&facts[0], None, &at);
        at.git = "git version 0".into();
        assert_ne!(key(&facts[0], None, &at), ours);
    }

    #[test]
    fn a_revision_that_moves_on_merges_again_only_where_it_meets_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        for path in ["a.txt", "b.txt", "c.txt", "e.txt", "f.txt", "t.txt"] {
            write(&root, path, &lines(&[]));
        }
        // Unlike the others, so that git finds where it went.
        let p = |edit: &[(usize, &str)]| lines(edit).replace("line", "p");
        write(&root, "p.txt", &p(&[]));
        write(&root, "old/x.txt", "x\n");
        write(&root, "kept/y.txt", "y\n");
        write(&root, "deep/sub/w.txt", "w\n");
        write(&root, "d/old.txt", "old\n");
        let base = commit(&root, "base");
        let change = |name: &str, act: &dyn Fn()| {
            git(&root, &["checkout", "-q", "-B", name, &base]);
            act();
            commit(&root, name)
        };
        // #1 and #2 change a.txt, each its own line and one line the same,
        // so that they touch but merge, and #2 t.txt too; #3 adds a file to
        // old/; #4 renames kept/; #5 changes b.txt.
        let mut heads = vec![
            change("one", &|| {
                write(&root, "a.txt", &lines(&[(2, " one"), (6, " both")]));
            }),
            change("two", &|| {
                write(&root, "a.txt", &lines(&[(6, " both"), (9, " two")]));
                write(&root, "t.txt", &lines(&[(4, " two")]));
            }),
            change("three", &|| write(&root, "old/new.txt", "new\n")),
            change("four", &|| {
                git(&root, &["mv", "kept", "moved"]);
            }),
            change("five", &|| write(&root, "b.txt", &lines(&[(4, " five")]))),
        ];
        // #6 changes a line of e.txt in one commit, then again in another.
        git(&root, &["checkout", "-q", "-B", "six", &base]);
        write(&root, "e.txt", &lines(&[(5, " six")]));
        let six_first = commit(&root, "six");
        write(&root, "e.txt", &lines(&[(5, " six again")]));
        heads.push(commit(&root, "six again"));
        // #7 renames f.txt and changes a line of it; #8 renames deep/sub/,
        // all deep/ holds, so deep/ too; #9 adds a file to d/; #10 changes
        // p.txt; #11 adds a file in a directory of its own.
        heads.extend([
            change("seven", &|| {
                git(&root, &["mv", "f.txt", "g.txt"]);
                write(&root, "g.txt", &lines(&[(3, " seven")]));
            }),
            change("eight", &|| {
                git(&root, &["mv", "deep", "away"]);
            }),
            change("nine", &|| write(&root, "d/new.txt", "new\n")),
            change("ten", &|| write(&root, "p.txt", &p(&[(6, " ten")]))),
            change("eleven", &|| write(&root, "n/f.txt", "f\n")),
        ]);
        git(&root, &["checkout", "-q", "main"]);
        let mut store = Store::in_memory().unwrap();
        // Main moves on by `act`; then the cache must say what a fresh one
        // does, having merged `changes` changes and `pairs` pairs.
        let step = |store: &mut Store, act: &dyn Fn(), changes: usize, pairs: usize| {
            act();
            let main = commit(&root, "main moves");
            let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
            let facts: Vec<Facts> = (1..=heads.len() as u64)
                .map(|n| {
                    work.facts(n, &heads[n as usize - 1], &main)
                        .unwrap()
                        .unwrap()
                })
                .collect();
            let (found, merged) = find_counting(&work, store, "o/n", &main, &all(&facts)).unwrap();
            let mut fresh = Store::in_memory().unwrap();
            assert_eq!(
                found,
                find(&work, &mut fresh, "o/n", &main, &all(&facts)).unwrap()
            );
            assert_eq!((merged.changes, merged.pairs), (changes, pairs));
            found.with_rev
        };
        // At first, all eleven and the pair that shares a.txt.
        let first = step(&mut store, &|| write(&root, "c.txt", "first\n"), 11, 1);
        assert_eq!(first, Vec::<u64>::new());
        // A file none of them changes: nothing.
        step(&mut store, &|| write(&root, "c.txt", "second\n"), 0, 0);
        // A line of a.txt neither changes: #1 and #2 again, and their pair.
        step(
            &mut store,
            &|| write(&root, "a.txt", &lines(&[(12, " main")])),
            2,
            1,
        );
        // A line of t.txt #2 doesn't change: #2, and their pair, for which
        // #1 is merged again.
        step(
            &mut store,
            &|| write(&root, "t.txt", &lines(&[(12, " main")])),
            2,
            1,
        );
        // #1's line: it conflicts now, so it pairs with none.
        let met = step(
            &mut store,
            &|| write(&root, "a.txt", &lines(&[(2, " main"), (12, " main")])),
            2,
            0,
        );
        assert_eq!(met, [1]);
        // old/ renamed away: #3, whose new file would follow it, which git
        // calls a conflict. old/ is #3's base's and not main's now, so #3
        // is merged again each time main moves (below, "and #3").
        let followed = step(
            &mut store,
            &|| {
                git(&root, &["mv", "old", "renamed"]);
            },
            1,
            0,
        );
        assert_eq!(followed, [1, 3]);
        // A file added to kept/, which #4 renames: #4, which conflicts so,
        // and #3.
        let added = step(&mut store, &|| write(&root, "kept/z.txt", "z\n"), 2, 0);
        assert_eq!(added, [1, 3, 4]);
        // b.txt renamed: #5, whose change follows it to the new path, and
        // #3; from now on #5 too each time.
        step(
            &mut store,
            &|| {
                git(&root, &["mv", "b.txt", "h.txt"]);
            },
            2,
            0,
        );
        // And there, a line #5 doesn't change: #5, and #3.
        step(
            &mut store,
            &|| write(&root, "h.txt", &lines(&[(12, " main")])),
            2,
            0,
        );
        // #6's first commit merged, and its line put back: e.txt is as it
        // was, but #6's merge base isn't, and from there main undid the
        // line #6 changes again: #6, which conflicts now, #3 and #5.
        let undone = step(
            &mut store,
            &|| {
                git(
                    &root,
                    &["merge", "-q", "--no-ff", "-m", "merge", &six_first],
                );
                write(&root, "e.txt", &lines(&[]));
            },
            3,
            0,
        );
        assert_eq!(undone, [1, 3, 4, 6]);
        // #7's line, at the path #7 renames: #7, which conflicts now, #3
        // and #5.
        let renamed = step(
            &mut store,
            &|| write(&root, "f.txt", &lines(&[(3, " main")])),
            3,
            0,
        );
        assert_eq!(renamed, [1, 3, 4, 6, 7]);
        // And put back: #7 again, which merges now, #3 and #5.
        let back = step(&mut store, &|| write(&root, "f.txt", &lines(&[])), 3, 0);
        assert_eq!(back, [1, 3, 4, 6]);
        // A file added to deep/, above the directory #8 renames, which
        // goes with it: #8, which conflicts so, #3 and #5.
        let above = step(&mut store, &|| write(&root, "deep/v.txt", "v\n"), 3, 0);
        assert_eq!(above, [1, 3, 4, 6, 8]);
        // n, where #11 adds n/, a file: #11, which conflicts, #3 and #5.
        let file = step(&mut store, &|| write(&root, "n", "n\n"), 3, 0);
        assert_eq!(file, [1, 3, 4, 6, 8, 11]);
        // n a directory instead: #11, which merges now, #3 and #5.
        let directory = step(
            &mut store,
            &|| {
                git(&root, &["rm", "-q", "n"]);
                write(&root, "n/g.txt", "g\n");
            },
            3,
            0,
        );
        assert_eq!(directory, [1, 3, 4, 6, 8]);
        // d/ a file instead: #9, which conflicts, #3 and #5; from now on
        // #9 too.
        let replaced = step(
            &mut store,
            &|| {
                git(&root, &["rm", "-q", "-r", "d"]);
                write(&root, "d", "d\n");
            },
            3,
            0,
        );
        assert_eq!(replaced, [1, 3, 4, 6, 8, 9]);
        // p.txt removed: #10, which conflicts, #3, #5 and #9; from now on
        // #10 too.
        let removed = step(
            &mut store,
            &|| {
                git(&root, &["rm", "-q", "p.txt"]);
            },
            4,
            0,
        );
        assert_eq!(removed, [1, 3, 4, 6, 8, 9, 10]);
        // A file like p.txt was, elsewhere: git takes p.txt as renamed to
        // it, so #10 merges now. #3, #5, #9 and #10.
        let elsewhere = step(&mut store, &|| write(&root, "q/r.txt", &p(&[])), 4, 0);
        assert_eq!(elsewhere, [1, 3, 4, 6, 8, 9]);
    }

    #[test]
    fn a_branch_checked_as_a_pull_request_is_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "b.txt", &lines(&[]));
        let main = commit(&root, "base");
        let branch = |name: &str| {
            git(&root, &["checkout", "-q", "-B", name, &main]);
            write(&root, "b.txt", &lines(&[(2, name)]));
            commit(&root, name)
        };
        let heads = [branch("zero"), branch("one")];
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts = [
            work.facts(proposed::NUMBER, &heads[0], &main)
                .unwrap()
                .unwrap(),
            work.facts(1, &heads[1], &main).unwrap().unwrap(),
        ];
        let mut store = Store::in_memory().unwrap();
        let found = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(found.pairs.len(), 1);
        assert_eq!(found.pairs[0].pair, (0, 1));
        // #1's merge is kept; the branch's, and the pair with it, aren't.
        let merges = store.merges("o/n").unwrap();
        assert_eq!(merges.keys().copied().collect::<Vec<u64>>(), [1]);
        assert!(store.pairs("o/n").unwrap().is_empty());
    }

    #[test]
    fn a_change_wrongly_cached_as_merging_cleanly_conflicts_with_none() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "b.txt", &lines(&[]));
        let base = commit(&root, "base");
        let branch = |name: &str, at: usize| {
            git(&root, &["checkout", "-q", "-B", name, &base]);
            write(&root, "b.txt", &lines(&[(at, name)]));
            commit(&root, name)
        };
        let heads = [branch("one", 2), branch("two", 6), branch("three", 10)];
        git(&root, &["checkout", "-q", "main"]);
        write(&root, "b.txt", &lines(&[(6, " main")]));
        let main = commit(&root, "main");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts: Vec<Facts> = (1..=3)
            .map(|n| {
                work.facts(n, &heads[n as usize - 1], &main)
                    .unwrap()
                    .unwrap()
            })
            .collect();
        // #2 conflicts with main, but the cache says it merges cleanly,
        // and that it conflicts with #1; its pair with #3 isn't cached.
        let mut store = Store::in_memory().unwrap();
        let at = At::read(&work, &main, &all(&facts)).unwrap();
        let b = Onto {
            files: vec!["b.txt".into()],
            ..Onto::default()
        };
        let keys: Vec<String> = (0..2).map(|i| key(&facts[i], Some(&b), &at)).collect();
        store
            .save_merges("o/n", &[(2, keys[1].clone(), Some(b.clone()))])
            .unwrap();
        store
            .save_pairs(
                "o/n",
                &[(
                    (1, keys[0].clone()),
                    (2, keys[1].clone()),
                    Some(vec!["cached".to_string()]),
                )],
            )
            .unwrap();
        let found = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(found.with_rev, [2]);
        assert!(found.pairs.is_empty(), "{:?}", found.pairs);
    }

    #[test]
    fn changes_that_share_commits_conflict_only_in_their_own_work() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "a.txt", &lines(&[]));
        write(&root, "b.txt", &lines(&[]));
        let base = commit(&root, "base");
        let branch = |name: &str, from: &str, path: &str, edit: &[(usize, &str)]| {
            git(&root, &["checkout", "-q", "-B", name, from]);
            write(&root, path, &lines(edit));
            commit(&root, name)
        };
        // #2, #3 and #4 are stacked on #1: #2 and #3 change line 6 each
        // their way, and #4 changes #1's line again.
        let one = branch("one", &base, "a.txt", &[(2, " one")]);
        let two = branch("two", &one, "a.txt", &[(2, " one"), (6, " two")]);
        let three = branch("three", &one, "a.txt", &[(2, " one"), (6, " three")]);
        let four = branch("four", &one, "a.txt", &[(2, " one four")]);
        // #5 and #6 are built on a commit that is no change of its own.
        let shared = branch("shared", &base, "b.txt", &[(2, " shared")]);
        let five = branch("five", &shared, "b.txt", &[(2, " shared"), (6, " five")]);
        let six = branch("six", &shared, "b.txt", &[(2, " shared"), (6, " six")]);
        // Main moves on after.
        git(&root, &["checkout", "-q", "main"]);
        write(&root, "c.txt", "main\n");
        let main = commit(&root, "main");

        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let heads = [
            (1, &one),
            (2, &two),
            (3, &three),
            (4, &four),
            (5, &five),
            (6, &six),
        ];
        let facts: Vec<Facts> = heads
            .iter()
            .map(|(n, head)| work.facts(*n, head, &main).unwrap().unwrap())
            .collect();
        let mut store = Store::in_memory().unwrap();
        let found = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        // Onto the revision alone, #4 would conflict with #2 and #3, which
        // hold #1's line as it was.
        assert_eq!(
            found,
            Conflicts {
                with_rev: vec![],
                pairs: vec![
                    Conflict {
                        pair: (2, 3),
                        files: vec!["a.txt".to_string()]
                    },
                    Conflict {
                        pair: (5, 6),
                        files: vec!["b.txt".to_string()]
                    },
                ],
            }
        );
        // A change isn't merged with the one it is stacked on.
        let pairs = store.pairs("o/n").unwrap();
        let mut merged: Vec<(u64, u64)> = pairs.keys().copied().collect();
        merged.sort_unstable();
        assert_eq!(merged, [(2, 3), (2, 4), (3, 4), (5, 6)]);
        let again = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(again, found);
    }

    #[test]
    fn pairs_whose_lines_are_apart_in_each_file_are_not_merged() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        // A list that most changes add a line to, as Mathlib.lean is.
        let list: Vec<String> = (1..=30).map(|n| format!("import {n}")).collect();
        let listed = |edits: &[(usize, &str)]| -> String {
            let mut out = String::new();
            for (at, line) in list.iter().enumerate() {
                let n = at + 1;
                match edits.iter().find(|(m, _)| *m == n).map(|e| e.1) {
                    Some(new) if new.starts_with('+') => {
                        out.push_str(&format!("{line}\n{}\n", &new[1..]));
                    }
                    Some(new) => out.push_str(&format!("{new}\n")),
                    None => out.push_str(&format!("{line}\n")),
                }
            }
            out
        };
        write(&root, "all.txt", &listed(&[]));
        let base = commit(&root, "base");
        let change = |name: &str, act: &dyn Fn()| {
            git(&root, &["checkout", "-q", "-B", name, &base]);
            act();
            commit(&root, name)
        };
        let add = |edits: &[(usize, &str)]| write(&root, "all.txt", &listed(edits));
        let heads = [
            // A line after line 4.
            change("one", &|| add(&[(4, "+import 4a")])),
            // Two after line 10, each its own.
            change("two", &|| add(&[(10, "+import 10a")])),
            change("three", &|| add(&[(10, "+import 10b")])),
            // Lines 20 and 21 changed, each by one: they touch.
            change("four", &|| add(&[(20, "import 20 four")])),
            change("five", &|| add(&[(21, "import 21 five")])),
            // A line after 27, and a file of its own.
            change("six", &|| {
                add(&[(27, "+import 27a")]);
                write(&root, "new.txt", "new\n");
            }),
            // #1's line again, the same, and one at the end (else it would
            // be the same work as #1's, which shares its commit).
            change("seven", &|| add(&[(4, "+import 4a"), (30, "+import 30a")])),
            // The list's mode, not its lines.
            change("eight", &|| {
                let path = root.join("all.txt");
                let mut permissions = std::fs::metadata(&path).unwrap().permissions();
                std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
                std::fs::set_permissions(&path, permissions).unwrap();
            }),
        ];
        git(&root, &["checkout", "-q", "main"]);
        let main = base.clone();
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts: Vec<Facts> = (1..=heads.len() as u64)
            .map(|n| {
                work.facts(n, &heads[n as usize - 1], &main)
                    .unwrap()
                    .unwrap()
            })
            .collect();
        // What merging every pair finds.
        let every = || -> Vec<(u64, u64)> {
            let merges = work.merges().unwrap();
            let onto: Vec<String> = (heads.iter())
                .map(|head| merges.onto(&main, head).unwrap().unwrap())
                .collect();
            let mut found = Vec::new();
            for a in 0..heads.len() {
                for b in a + 1..heads.len() {
                    if merges.conflicts(&onto[a], &onto[b]).unwrap().is_some() {
                        found.push((a as u64 + 1, b as u64 + 1));
                    }
                }
            }
            found
        };
        let pairs = |conflicts: &Conflicts| -> Vec<(u64, u64)> {
            conflicts.pairs.iter().map(|c| c.pair).collect()
        };

        let mut store = Store::in_memory().unwrap();
        let (found, merged) = find_counting(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(pairs(&found), [(2, 3), (4, 5)]);
        assert_eq!(pairs(&found), every());
        // Of the 28 pairs, those that touch: #2 and #3, #4 and #5, #1 and
        // #7, which merge, and #8 with each, whose lines aren't known.
        assert_eq!(
            merged,
            Merged {
                changes: 8,
                pairs: 10,
                share_a_file: 28,
                lines_apart: 18,
            }
        );

        // Run for #4 and #5 alone, as for the changes on a branch of their
        // own: the other pairs' merges stay cached.
        let cached = |store: &Store| -> Vec<(u64, u64)> {
            let mut cached: Vec<(u64, u64)> = store.pairs("o/n").unwrap().into_keys().collect();
            cached.sort_unstable();
            cached
        };
        let before = cached(&store);
        find(&work, &mut store, "o/n", &main, &all(&facts[3..5])).unwrap();
        assert_eq!(cached(&store), before);
        // #3 moves its line apart from #2's: their pair's merge is dropped.
        {
            let moved = change("three", &|| add(&[(15, "+import 15a")]));
            let mut facts = facts.clone();
            facts[2] = work.facts(3, &moved, &main).unwrap().unwrap();
            let found = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
            assert_eq!(pairs(&found), [(4, 5)]);
            let after: Vec<(u64, u64)> = (before.iter().copied())
                .filter(|&pair| pair != (2, 3))
                .collect();
            assert_eq!(cached(&store), after);
        }

        // Attributes, as the work clone's own file may give them. A diff
        // driver that names functions in hunk headers changes nothing; one
        // that says how to merge the list has every pair merged, and then
        // each conflicts where both change its lines, unless the same; and
        // so does one that has a diff take it as text whatever it holds,
        // set or by a driver git's config says isn't binary.
        let info = work.path().join("info/attributes");
        git(work.path(), &["config", "diff.textual.binary", "false"]);
        for (attributes, apart, conflicts) in [
            ("all.txt diff=rust\n", 18, 2),
            ("all.txt merge=binary\n", 0, 21),
            ("all.txt diff\n", 0, 2),
            ("all.txt diff=textual\n", 0, 2),
        ] {
            std::fs::write(&info, attributes).unwrap();
            let mut fresh = Store::in_memory().unwrap();
            let (found, merged) =
                find_counting(&work, &mut fresh, "o/n", &main, &all(&facts)).unwrap();
            assert_eq!(merged.lines_apart, apart, "{attributes}");
            assert_eq!(merged.pairs, 28 - apart, "{attributes}");
            assert_eq!(found.pairs.len(), conflicts, "{attributes}");
            assert_eq!(pairs(&found), every(), "{attributes}");
        }
    }

    #[test]
    fn pairs_that_merge_onto_the_revision_but_not_together_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "a.txt", &lines(&[]));
        write(&root, "b.txt", &lines(&[]));
        let base = commit(&root, "base");
        let branch = |name: &str, edits: &[(&str, &str)]| {
            git(&root, &["checkout", "-q", "-B", name, &base]);
            for (path, content) in edits {
                write(&root, path, content);
            }
            commit(&root, name)
        };
        let one = branch("one", &[("a.txt", &lines(&[(2, " one")]))]);
        let two = branch("two", &[("a.txt", &lines(&[(2, " two")]))]);
        // Changes a.txt too, but apart from the others.
        let three = branch(
            "three",
            &[
                ("a.txt", &lines(&[(11, " three")])),
                ("b.txt", &lines(&[(2, " three")])),
            ],
        );
        // Changes what main changes after.
        let four = branch("four", &[("b.txt", &lines(&[(6, " four")]))]);
        // Stacked on #1, and changing its line again.
        git(&root, &["checkout", "-q", "-B", "five", &one]);
        write(&root, "a.txt", &lines(&[(2, " five")]));
        let five = commit(&root, "five");
        git(&root, &["checkout", "-q", "main"]);
        write(&root, "b.txt", &lines(&[(6, " main")]));
        let main = commit(&root, "main");

        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let heads = [(1, &one), (2, &two), (3, &three), (4, &four), (5, &five)];
        let facts: Vec<Facts> = heads
            .iter()
            .map(|(n, head)| work.facts(*n, head, &main).unwrap().unwrap())
            .collect();
        let mut store = Store::in_memory().unwrap();
        let found = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        // #1 and #2 change the same line; #5 does too, but shares #1's
        // commit, so it isn't compared with #1; with #2 it conflicts.
        let a = vec!["a.txt".to_string()];
        assert_eq!(
            found,
            Conflicts {
                with_rev: vec![4],
                pairs: vec![
                    Conflict {
                        pair: (1, 2),
                        files: a.clone()
                    },
                    Conflict {
                        pair: (2, 5),
                        files: a.clone()
                    },
                ],
            }
        );
        let of_two: Vec<u64> = found.of(2).map(|(other, _)| other).collect();
        assert_eq!(of_two, [1, 5]);
        // Each pair whose lines touch in a file both change was merged and
        // cached, conflicting or not; #3 changes a.txt apart from #1, #2
        // and #5, so its pairs with them weren't; #4 merged with nothing.
        let pairs = store.pairs("o/n").unwrap();
        let mut merged: Vec<(u64, u64)> = pairs.keys().copied().collect();
        merged.sort_unstable();
        assert_eq!(merged, [(1, 2), (2, 5)]);
        assert!(store.merges("o/n").unwrap()[&4].2.is_none());

        // A second run takes them from the cache: what it says is believed.
        let (a_key, b_key, _) = store.pairs("o/n").unwrap()[&(1, 2)].clone();
        store
            .save_pairs("o/n", &[(a_key, b_key, Some(vec!["cached".to_string()]))])
            .unwrap();
        let again = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert!(
            again
                .pairs
                .iter()
                .any(|c| c.pair == (1, 2) && c.files == ["cached"])
        );

        // A new head is merged again, with the trees of those it pairs with
        // made anew: #3 now changes line 2 as well.
        git(&root, &["checkout", "-q", "three"]);
        write(&root, "a.txt", &lines(&[(2, " three"), (11, " three")]));
        let moved = commit(&root, "three again");
        // And #4 no longer changes what main did, so it merges cleanly.
        let four_again = branch("four", &[("b.txt", &lines(&[(9, " four")]))]);
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let mut facts = facts;
        facts[2] = work.facts(3, &moved, &main).unwrap().unwrap();
        facts[3] = work.facts(4, &four_again, &main).unwrap().unwrap();
        let after = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert!(after.with_rev.is_empty());
        let pairs: Vec<(u64, u64)> = after.pairs.iter().map(|c| c.pair).collect();
        assert_eq!(pairs, [(1, 2), (1, 3), (2, 3), (2, 5), (3, 5)]);
        // In a.txt, but #1 and #2 as the cache still says.
        for conflict in &after.pairs {
            let cached = conflict.pair == (1, 2);
            assert_eq!(conflict.files == a, !cached, "{conflict:?}");
        }
        // #4 and #3 both change b.txt, apart: they weren't merged.
        assert!(!store.pairs("o/n").unwrap().contains_key(&(3, 4)));

        // A cache that says a change merges cleanly when it doesn't is
        // corrected when the change is merged again for a pair: #4 at its
        // first head, cached as clean, with no pairs cached.
        facts[3] = work.facts(4, &four, &main).unwrap().unwrap();
        store.forget_merges("o/n", &HashSet::new()).unwrap();
        let b = Onto {
            files: vec!["b.txt".into()],
            ..Onto::default()
        };
        let at = At::read(&work, &main, &all(&facts)).unwrap();
        let wrong = key(&facts[3], Some(&b), &at);
        store.save_merges("o/n", &[(4, wrong, Some(b))]).unwrap();
        let corrected = find(&work, &mut store, "o/n", &main, &all(&facts)).unwrap();
        assert_eq!(corrected.with_rev, [4]);
        assert!(corrected.of(4).next().is_none());
        assert!(store.merges("o/n").unwrap()[&4].2.is_none());
    }
}
