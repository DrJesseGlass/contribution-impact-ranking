//! Repeated code: items written in several files that one shared version
//! could replace, such as the `RotaryEmbedding` Candle's models each define.
//!
//! Each file at the revision is parsed into items ([`items::units`]), and
//! each item of at least `min_tokens` tokens is compared with the items of
//! other files, a sequence repeated within an item counting once: a list of
//! settings, `name: number` over and over, is short. Tests aren't compared:
//! not the items of a test module, nor the files of a test module declared
//! in another file (`#[cfg(test)] mod tests;`), nor what those declare.
//! Two are copies when they share at least `similarity` of
//! their sequences of [`SEQUENCE`] tokens (the Jaccard similarity of the
//! two sets), the names a copy renames replaced ([`items::normalized`]).
//! Copies joined by similarity are a family, and families are grouped by
//! the type their items belong to, the most lines one version would
//! replace first. A copy in no end point is a shared version the others
//! could call.
//!
//! Pairs are found with a prefix filter, as in AllPairs (Bayardo, Ma and
//! Srikant, 2007): with each item's sequences ordered rarest first, two
//! items whose similarity is at least `t` share one among the first
//! `n - ceil(t * n) + 1` of each one's `n`, so only those are indexed. It
//! finds every pair a comparison of all of them would, and compares few.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::classify::Classifier;
use crate::config;
use crate::items::{self, Module, Unit, Units};
use crate::local::parallel;
use crate::repo::{Facts, FileFacts, WorkClone};
use crate::scores::Scorer;

/// The length of the token sequences compared.
pub const SEQUENCE: usize = 8;

/// The repeated code at a revision.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Repeats {
    /// What was compared, as the target set it.
    pub settings: config::Repeats,
    /// Files read.
    pub files: usize,
    /// Of those, the ones that don't parse.
    pub unparsed: Vec<String>,
    /// Items long enough to compare.
    pub items: usize,
    /// The most lines one version would replace first.
    pub pieces: Vec<Piece>,
    /// Why the code couldn't be read, if it couldn't: the report goes on
    /// without the map.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What changes do to the code compared, at their heads: those that
    /// copy it or replace copies of it, by number.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<ChangeCopies>,
}

/// What a change does at its head to the code compared at the revision.
///
/// For each piece of code it adds a copy of, or cuts a copy of: it *adds*
/// an item like it (by `similarity`, in another file), it *cuts* a copy
/// it removes from a file it keeps or leaves with half the lines it had at
/// the change's base or fewer, and a copy is *gone* with a file it deletes.
/// Each copy removed pairs with an item added, a move: first a cut with an
/// item added in its own file, then a gone copy, then any other cut. An
/// item added to a test or a file not compared can only be a move. Items
/// added and left unpaired copy the code; cut copies of repeated code left
/// unpaired are replaced: a shared version added and twenty copies cut to
/// call it replace 19.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChangeCopies {
    pub number: u64,
    /// The items it adds that copy code, not moving it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adds: Vec<Added>,
    /// By family, the copies of repeated code it replaces, most first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replaces: Vec<Replaced>,
}

impl ChangeCopies {
    /// The copies of repeated code it replaces, all families together.
    pub fn replaced(&self) -> usize {
        self.replaces.iter().map(|r| r.count).sum()
    }
}

/// An item a change adds that copies code at the revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Added {
    /// Where it is at the change's head.
    pub file: String,
    pub item: String,
    pub start: usize,
    pub end: usize,
    /// The code at the revision most like it, and how alike they are.
    pub like: CodeCopy,
    /// The family that code is a copy in, if it is repeated already.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<FamilyRef>,
}

/// The copies of one family a change replaces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Replaced {
    pub family: FamilyRef,
    /// The copies it cuts: removed from files it keeps, or left with half
    /// their lines or fewer, but not moved within their file.
    pub cuts: Vec<Cut>,
    /// Those an item it adds doesn't take the place of.
    pub count: usize,
}

/// A copy a change cuts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    /// Where it is at the revision.
    pub file: String,
    pub item: String,
    /// Its lines at the change's base, and at its head: 0 if it removes
    /// it.
    pub lines: usize,
    pub left: usize,
}

/// A family, as what a change does names it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FamilyRef {
    /// The piece it is in, as [`Piece::name`].
    pub piece: String,
    /// As [`Family::name`].
    pub name: String,
    pub copies: usize,
    /// Its shared versions, which the others could call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared: Vec<CodeCopy>,
}

/// A change's files at its head, as [`find`] reads them.
#[derive(Debug, Clone, Default)]
pub struct Head {
    pub number: u64,
    pub files: Vec<HeadFile>,
}

/// A file a change adds items to, or edits compared items in.
#[derive(Debug, Clone, Default)]
pub struct HeadFile {
    /// Where it is at the head, and where a rename took it from.
    pub path: String,
    pub old_path: Option<String>,
    /// In a class of file not compared: read only for the code a change
    /// moves there.
    pub skipped: bool,
    /// Its source at the head; none if the change deletes it.
    pub source: Option<String>,
    /// Its source at the change's base, where it edits compared items.
    pub base: Option<String>,
    /// The items whose lines the change adds or removes, and of those,
    /// the ones it adds, as [`crate::repo::FileFacts`] has them.
    pub items: BTreeSet<String>,
    pub added_items: BTreeSet<String>,
}

/// Families whose items belong to one type, or one free function's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Piece {
    /// The type (or function) most of its copies belong to.
    pub name: String,
    /// The most lines one version would replace first.
    pub families: Vec<Family>,
}

/// Copies of one item, joined by similarity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Family {
    /// Shared versions first, then by file.
    pub copies: Vec<CodeCopy>,
    /// Open changes that edit a copy, which the report adds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<u64>,
}

/// One copy: an item, where it is, and how like the others it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodeCopy {
    pub file: String,
    /// Named as [`items`] names it.
    pub item: String,
    /// Its lines, 1-based and inclusive, with its doc comment.
    pub start: usize,
    pub end: usize,
    pub tokens: usize,
    /// Its similarity to the copy most like it, from 0 to 1.
    pub similarity: f64,
    /// The end point it is in; none for shared code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

impl CodeCopy {
    pub fn lines(&self) -> usize {
        self.end + 1 - self.start
    }
}

impl Family {
    /// The name most of its copies have.
    pub fn name(&self) -> &str {
        most_common(self.copies.iter().map(|c| c.item.as_str()))
    }

    /// The other names its copies have, by how many have each.
    pub fn other_names(&self) -> Vec<&str> {
        let name = self.name();
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for copy in &self.copies {
            if copy.item != name {
                *counts.entry(&copy.item).or_default() += 1;
            }
        }
        let mut names: Vec<(&str, usize)> = counts.into_iter().collect();
        names.sort_by_key(|&(name, count)| (std::cmp::Reverse(count), name));
        names.into_iter().map(|(name, _)| name).collect()
    }

    /// The files its copies are in.
    pub fn files(&self) -> usize {
        let mut files: Vec<&str> = self.copies.iter().map(|c| c.file.as_str()).collect();
        files.dedup();
        files.len()
    }

    /// Its copies in no end point, when others are in one: the version
    /// those could call.
    pub fn shared(&self) -> Vec<&CodeCopy> {
        if self.copies.iter().all(|c| c.endpoint.is_none()) {
            return Vec::new();
        }
        self.copies
            .iter()
            .filter(|c| c.endpoint.is_none())
            .collect()
    }

    /// The lines of every copy but the one kept: the longest shared
    /// version, or else the longest copy.
    pub fn replaced(&self) -> usize {
        let shared = self.shared();
        let kept = match shared.iter().map(|c| c.lines()).max() {
            Some(lines) => lines,
            None => self.copies.iter().map(|c| c.lines()).max().unwrap_or(0),
        };
        self.copies.iter().map(|c| c.lines()).sum::<usize>() - kept
    }
}

impl Piece {
    pub fn replaced(&self) -> usize {
        self.families.iter().map(Family::replaced).sum()
    }

    pub fn copies(&self) -> usize {
        self.families.iter().map(|f| f.copies.len()).sum()
    }
}

impl Repeats {
    pub fn families(&self) -> impl Iterator<Item = &Family> {
        self.pieces.iter().flat_map(|p| &p.families)
    }

    pub fn replaced(&self) -> usize {
        self.pieces.iter().map(Piece::replaced).sum()
    }

    /// Sets each family's changes: of `facts`, those whose diff changes
    /// a copy's lines, by its file and item.
    pub fn edited_by(&mut self, facts: &[&Facts]) {
        let mut editing: HashMap<(&str, &str), Vec<u64>> = HashMap::new();
        for change in facts {
            for file in &change.files {
                // A file it renames is a copy's by the name it had, and
                // one the revision moved to or from `mod.rs` is the same.
                for path in std::iter::once(&file.path).chain(&file.old_path) {
                    for item in &file.items {
                        editing
                            .entry((module(path), item.as_str()))
                            .or_default()
                            .push(change.number);
                    }
                }
            }
        }
        for family in self.pieces.iter_mut().flat_map(|p| &mut p.families) {
            let mut changes: Vec<u64> = family
                .copies
                .iter()
                .filter_map(|c| editing.get(&(module(&c.file), c.item.as_str())))
                .flatten()
                .copied()
                .collect();
            changes.sort_unstable();
            changes.dedup();
            family.changes = changes;
        }
    }
}

impl Repeats {
    /// What change `number` does to the code compared, if anything.
    pub fn of(&self, number: u64) -> Option<&ChangeCopies> {
        self.changes.iter().find(|c| c.number == number)
    }

    /// No map, for this reason.
    pub fn failed(error: String) -> Repeats {
        Repeats {
            error: Some(error),
            ..Default::default()
        }
    }
}

/// The repeated code at `rev`, a commit in `work` whose tree the
/// classifier has: in the files a parser reads, outside the classes of
/// file `settings.skip` names. With it, what the changes of `facts` do to
/// that code, read at their heads, which `work` has.
pub fn read(
    work: &WorkClone,
    rev: &str,
    classifier: &Classifier,
    scorer: &Scorer,
    settings: &config::Repeats,
    facts: &[Facts],
) -> Result<Repeats> {
    let compared = |path: &str| {
        parser(path).is_some()
            && !scorer
                .classes_of(path)
                .any(|class| settings.skip.iter().any(|s| s == class))
    };
    let paths: Vec<&str> = classifier
        .tree()
        .entries()
        .filter(|path| compared(path))
        .collect();
    let blobs = work.files(rev, &paths)?;
    let files: Vec<(String, String)> = paths
        .iter()
        .zip(blobs)
        .filter_map(|(path, blob)| Some((path.to_string(), text(blob?))))
        .collect();
    let endpoint = |path: &str| {
        classifier
            .endpoint_of(path)
            .map(|(_, endpoint)| endpoint.to_string())
    };
    let (mut repeats, map) = build(&files, settings, &endpoint)?;

    // Each change's files that add items or edit compared ones, at its
    // head, and those that edit them also at its base. A file not compared
    // is read for code moved there, if the change edits compared code.
    let edits = |file: &FileFacts| {
        file.items.iter().any(|item| {
            std::iter::once(&file.path)
                .chain(&file.old_path)
                .any(|path| map.has(path, item))
        })
    };
    let mut wanted: Vec<(usize, &FileFacts, bool)> = Vec::new();
    for (i, change) in facts.iter().enumerate() {
        let cuts = change.files.iter().any(edits);
        for file in &change.files {
            let added = !file.added_items.is_empty();
            let read = if compared(&file.path) {
                added || edits(file)
            } else {
                parser(&file.path).is_some() && ((added && cuts) || edits(file))
            };
            if read {
                wanted.push((i, file, edits(file)));
            }
        }
    }
    let mut specs: Vec<(&str, &str)> = wanted
        .iter()
        .map(|&(i, file, _)| (facts[i].head.as_str(), file.path.as_str()))
        .collect();
    specs.extend(
        wanted
            .iter()
            .filter(|&&(_, _, edits)| edits)
            .map(|&(i, file, _)| {
                let path = file.old_path.as_deref().unwrap_or(&file.path);
                (facts[i].base.as_str(), path)
            }),
    );
    let mut blobs = work.files_at(&specs)?.into_iter();
    let at_head: Vec<Option<Vec<u8>>> = blobs.by_ref().take(wanted.len()).collect();
    let mut heads: Vec<Head> = facts
        .iter()
        .map(|change| Head {
            number: change.number,
            files: Vec::new(),
        })
        .collect();
    for ((i, file, edits), blob) in wanted.into_iter().zip(at_head) {
        heads[i].files.push(HeadFile {
            path: file.path.clone(),
            old_path: file.old_path.clone(),
            skipped: !compared(&file.path),
            source: blob.map(text),
            base: if edits {
                blobs.next().flatten().map(text)
            } else {
                None
            },
            items: file.items.clone(),
            added_items: file.added_items.clone(),
        });
    }
    repeats.changes = map.changes(&heads)?;
    Ok(repeats)
}

/// A file's bytes as text.
fn text(blob: Vec<u8>) -> String {
    String::from_utf8(blob).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Reads a file's items, with tokens for those the second argument names
/// (by path, and whether they're in tests), and the modules it declares in
/// other files, or `None` if it doesn't parse.
type Parser = fn(&str, &dyn Fn(&str, bool) -> bool) -> Option<Units>;

/// The parser for a file, by its extension.
fn parser(path: &str) -> Option<Parser> {
    path.ends_with(".rs").then_some(items::units_where)
}

/// Of `paths`, those `seeded` says are tests, the files of test modules
/// they declare (`modules`, by path), and of the modules those declare,
/// and so on.
fn test_files<'a>(
    paths: &[&'a str],
    modules: &[&[Module]],
    seeded: &dyn Fn(&str) -> bool,
) -> HashSet<&'a str> {
    let index: HashMap<&str, usize> = paths.iter().enumerate().map(|(i, &p)| (p, i)).collect();
    let mut declared: Vec<String> = paths
        .iter()
        .zip(modules)
        .flat_map(|(path, modules)| {
            modules
                .iter()
                .filter(|m| m.test)
                .flat_map(move |m| module_files(path, m))
        })
        .collect();
    let mut tests = HashSet::new();
    let mut next = Vec::new();
    for (i, &path) in paths.iter().enumerate() {
        if seeded(path) {
            tests.insert(path);
            next.push(i);
        }
    }
    loop {
        for path in declared.drain(..) {
            if let Some(&i) = index.get(path.as_str())
                && tests.insert(paths[i])
            {
                next.push(i);
            }
        }
        let Some(i) = next.pop() else {
            return tests;
        };
        declared.extend(modules[i].iter().flat_map(|m| module_files(paths[i], m)));
    }
}

/// The files a module declared in `file` may be in, as Rust finds them:
/// `name.rs` or `name/mod.rs` in the directory of `file`'s modules (its own
/// for `mod.rs`, `lib.rs` and `main.rs`, else one named for it), within the
/// inline modules it is declared in; or its `#[path]`, from `file`'s
/// directory, or from that of its modules if declared in an inline one.
fn module_files(file: &str, module: &Module) -> Vec<String> {
    let (dir, name) = file.rsplit_once('/').unwrap_or(("", file));
    let mut base: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    if module.path.is_none() || !module.within.is_empty() {
        if !matches!(name, "mod.rs" | "lib.rs" | "main.rs") {
            base.push(name.strip_suffix(".rs").unwrap_or(name));
        }
        base.extend(module.within.iter().map(String::as_str));
    }
    let candidates = match &module.path {
        Some(path) => vec![path.clone()],
        None => vec![
            format!("{}.rs", module.name),
            format!("{}/mod.rs", module.name),
        ],
    };
    candidates
        .iter()
        .map(|candidate| {
            let mut parts = base.clone();
            for part in candidate.split('/') {
                match part {
                    "" | "." => {}
                    ".." => {
                        parts.pop();
                    }
                    part => parts.push(part),
                }
            }
            parts.join("/")
        })
        .collect()
}

/// The repeated code in `files`, `(path, source)`, and what the changes of
/// `heads` do to it; `endpoint` gives the end point a path is in.
pub fn find(
    files: &[(String, String)],
    heads: &[Head],
    settings: &config::Repeats,
    endpoint: impl Fn(&str) -> Option<String>,
) -> Result<Repeats> {
    let (mut repeats, map) = build(files, settings, &endpoint)?;
    repeats.changes = map.changes(heads)?;
    Ok(repeats)
}

/// The code compared at the revision, kept to compare changes with.
struct Map<'a> {
    files: &'a [(String, String)],
    settings: config::Repeats,
    /// Each item compared, with the file it is in, and its sequences.
    units: Vec<(usize, Unit)>,
    sets: Vec<Vec<u64>>,
    index: Index,
    /// Each file's end point.
    endpoints: Vec<Option<String>>,
    /// The modules in tests at the revision, as [`module`] names their
    /// files: those test modules and test files declare. A file a change
    /// adds in one, or beneath one, is test code too.
    test_modules: HashSet<String>,
    /// Each unit's family, if it is a copy in one, by index into `refs`.
    family: Vec<Option<usize>>,
    refs: Vec<FamilyRef>,
    /// Units by file, as [`module`] names it, then item.
    by_item: HashMap<&'a str, HashMap<String, Vec<usize>>>,
}

/// The repeated code in `files`, and the map it comes from.
fn build<'a>(
    files: &'a [(String, String)],
    settings: &config::Repeats,
    endpoint: &dyn Fn(&str) -> Option<String>,
) -> Result<(Repeats, Map<'a>)> {
    // For each file, none if no parser reads it, else its items if it
    // parses.
    let parsed = parallel(files, |(path, source)| {
        // Tests aren't compared.
        Ok(parser(path).map(|parse| parse(source, &|_, test| !test)))
    })?;
    let paths: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
    let modules: Vec<&[Module]> = parsed
        .iter()
        .map(|p| match p {
            Some(Some(units)) => units.modules.as_slice(),
            _ => &[],
        })
        .collect();
    let tests = test_files(&paths, &modules, &|_| false);
    let mut test_modules: HashSet<String> = HashSet::new();
    for (path, declared) in paths.iter().zip(&modules) {
        // A test file is itself declared by one of these.
        let test = tests.contains(path);
        for declared in declared.iter().filter(|m| test || m.test) {
            test_modules.extend(
                module_files(path, declared)
                    .iter()
                    .map(|f| module(f).to_string()),
            );
        }
    }
    let mut read = 0;
    let mut unparsed = Vec::new();
    let mut units: Vec<(usize, Unit)> = Vec::new();
    let mut sets: Vec<Vec<u64>> = Vec::new();
    let least = least_sequences(settings);
    for (i, units_of) in parsed.into_iter().enumerate() {
        if tests.contains(paths[i]) {
            continue;
        }
        match units_of {
            None => continue,
            Some(None) => unparsed.push(files[i].0.clone()),
            Some(Some(found)) => {
                for unit in found.items {
                    let set = sequences(&unit.tokens);
                    if set.len() >= least {
                        units.push((i, unit));
                        sets.push(set);
                    }
                }
            }
        }
        read += 1;
    }
    let endpoints: Vec<Option<String>> = paths.iter().map(|path| endpoint(path)).collect();
    let index = Index::new(&sets, settings.similarity);
    let file = |i: usize| units[i].0;
    let pairs: Vec<(usize, usize, f64)> = similar_pairs(&index, &sets)
        .into_iter()
        .filter(|&(a, b, _)| file(a) != file(b))
        .collect();

    // Families: the copies pairs join.
    let mut parent: Vec<usize> = (0..units.len()).collect();
    let mut best = vec![0.0f64; units.len()];
    for &(a, b, similarity) in &pairs {
        let (ra, rb) = (root(&mut parent, a), root(&mut parent, b));
        parent[ra] = rb;
        best[a] = best[a].max(similarity);
        best[b] = best[b].max(similarity);
    }
    let mut members: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, &similarity) in best.iter().enumerate() {
        if similarity > 0.0 {
            let r = root(&mut parent, i);
            members.entry(r).or_default().push(i);
        }
    }
    let copy = |i: usize, similarity: f64| code_copy(files, &endpoints, &units[i], similarity);
    let mut pieces: BTreeMap<String, Vec<(Family, Vec<usize>)>> = BTreeMap::new();
    for indices in members.into_values() {
        let owner = most_common(indices.iter().map(|&i| units[i].1.owner.as_str())).to_string();
        let mut copies: Vec<(CodeCopy, usize)> =
            indices.iter().map(|&i| (copy(i, best[i]), i)).collect();
        copies.sort_by(|(a, _), (b, _)| {
            (a.endpoint.is_some(), &a.file, a.start).cmp(&(b.endpoint.is_some(), &b.file, b.start))
        });
        let (copies, indices): (Vec<CodeCopy>, Vec<usize>) = copies.into_iter().unzip();
        pieces.entry(owner).or_default().push((
            Family {
                copies,
                changes: Vec::new(),
            },
            indices,
        ));
    }
    let mut pieces: Vec<(Piece, Vec<Vec<usize>>)> = pieces
        .into_iter()
        .map(|(name, mut families)| {
            families.sort_by(|(a, _), (b, _)| {
                b.replaced()
                    .cmp(&a.replaced())
                    .then_with(|| a.name().cmp(b.name()))
            });
            let (families, indices) = families.into_iter().unzip();
            (Piece { name, families }, indices)
        })
        .collect();
    pieces.sort_by(|(a, _), (b, _)| b.replaced().cmp(&a.replaced()).then(a.name.cmp(&b.name)));

    let mut family = vec![None; units.len()];
    let mut refs = Vec::new();
    for (piece, indices) in &pieces {
        for (f, indices) in piece.families.iter().zip(indices) {
            for &i in indices {
                family[i] = Some(refs.len());
            }
            refs.push(FamilyRef {
                piece: piece.name.clone(),
                name: f.name().to_string(),
                copies: f.copies.len(),
                shared: f.shared().into_iter().cloned().collect(),
            });
        }
    }
    let mut by_item: HashMap<&'a str, HashMap<String, Vec<usize>>> = HashMap::new();
    for (i, (f, unit)) in units.iter().enumerate() {
        by_item
            .entry(module(paths[*f]))
            .or_default()
            .entry(unit.path.clone())
            .or_default()
            .push(i);
    }
    let repeats = Repeats {
        settings: settings.clone(),
        files: read,
        unparsed,
        items: units.len(),
        pieces: pieces.into_iter().map(|(piece, _)| piece).collect(),
        error: None,
        changes: Vec::new(),
    };
    let map = Map {
        files,
        settings: settings.clone(),
        units,
        sets,
        index,
        endpoints,
        test_modules,
        family,
        refs,
        by_item,
    };
    Ok((repeats, map))
}

/// A unit of `files` as a copy, alike to another by `similarity`.
fn code_copy(
    files: &[(String, String)],
    endpoints: &[Option<String>],
    (f, unit): &(usize, Unit),
    similarity: f64,
) -> CodeCopy {
    CodeCopy {
        file: files[*f].0.clone(),
        item: unit.path.clone(),
        start: unit.start,
        end: unit.end,
        tokens: unit.tokens.len(),
        similarity: rounded(similarity),
        endpoint: endpoints[*f].clone(),
    }
}

impl Map<'_> {
    /// Whether a file at `path` is test code by what the revision declares:
    /// it is in a module in tests, or beneath one.
    fn in_tests(&self, path: &str) -> bool {
        let at = module(path);
        at.match_indices('/')
            .map(|(i, _)| &at[..i])
            .chain([at])
            .any(|within| self.test_modules.contains(within))
    }

    /// Whether item `item` of `path` is compared.
    fn has(&self, path: &str, item: &str) -> bool {
        !self.units_in(module(path), item).is_empty()
    }

    /// The units compared that are item `item` of the file holding
    /// `module`.
    fn units_in(&self, module: &str, item: &str) -> &[usize] {
        self.by_item
            .get(module)
            .and_then(|items| items.get(item))
            .map_or(&[], Vec::as_slice)
    }

    /// What the changes of `heads` do to the code compared: those that
    /// copy it or replace copies of it, by number.
    fn changes(&self, heads: &[Head]) -> Result<Vec<ChangeCopies>> {
        let files: Vec<(usize, usize)> = heads
            .iter()
            .enumerate()
            .flat_map(|(h, head)| (0..head.files.len()).map(move |f| (h, f)))
            .collect();
        // Each file at the head, with tokens for the items the change adds,
        // and at its base, for lines alone.
        let parsed = parallel(&files, |&(h, f)| {
            let file = &heads[h].files[f];
            let parse = |source: &Option<String>, tokens: &dyn Fn(&str, bool) -> bool| match (
                source,
                parser(&file.path),
            ) {
                (Some(source), Some(parse)) => parse(source, tokens),
                _ => None,
            };
            Ok((
                parse(&file.source, &|item, _| file.added_items.contains(item)),
                parse(&file.base, &|_, _| false),
            ))
        })?;
        let mut out = Vec::new();
        let mut at = 0;
        for head in heads {
            let copies = self.change(head, &parsed[at..at + head.files.len()]);
            at += head.files.len();
            if !copies.adds.is_empty() || !copies.replaces.is_empty() {
                out.push(copies);
            }
        }
        out.sort_by_key(|c| c.number);
        Ok(out)
    }

    /// What `head` does, with its files as parsed at the head and at the
    /// change's base: none where they don't parse or aren't there.
    fn change(&self, head: &Head, parsed: &[(Option<Units>, Option<Units>)]) -> ChangeCopies {
        // The code something is a copy of: a family, or an item no family
        // has.
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Code {
            Family(usize),
            Lone(usize),
        }
        // An item the change adds like the code, in the file it holds (by
        // `module`) and the one a rename took it from: a copy, unless it
        // pairs with a copy the change removes. Without `added`, it is in a
        // test or a file not compared, or like the code only in its own
        // file, so it can only be such a move.
        struct Candidate<'h> {
            at: &'h str,
            was: Option<&'h str>,
            set: Vec<u64>,
            added: Option<Added>,
        }
        #[derive(Default)]
        struct Tally<'h> {
            candidates: Vec<Candidate<'h>>,
            /// Copies it cuts, each with its unit, and those gone with a
            /// file it deletes.
            cuts: Vec<(usize, Cut)>,
            gone: Vec<usize>,
        }
        let code = |u: usize| self.family[u].map_or(Code::Lone(u), Code::Family);
        let paths: Vec<&str> = head.files.iter().map(|f| f.path.as_str()).collect();
        let modules: Vec<&[Module]> = parsed
            .iter()
            .map(|(at_head, _)| {
                at_head
                    .as_ref()
                    .map_or(&[][..], |units| units.modules.as_slice())
            })
            .collect();
        let tests = test_files(&paths, &modules, &|path| self.in_tests(path));
        let least = least_sequences(&self.settings);
        let mut tally: BTreeMap<Code, Tally> = BTreeMap::new();

        // The items it adds, each with the code most like it in another
        // file: a copy, if the file is compared.
        for (file, (at_head, _)) in head.files.iter().zip(parsed) {
            let Some(units) = at_head else {
                continue;
            };
            let only_moves = file.skipped || tests.contains(file.path.as_str());
            let at = module(&file.path);
            let was = file.old_path.as_deref().map(module);
            let elsewhere = |u: usize| {
                let of = module(&self.files[self.units[u].0].0);
                of != at && Some(of) != was
            };
            // The most alike, a shared version of those, the first.
            let shared = |u: usize| self.endpoints[self.units[u].0].is_none();
            let best = |similar: &mut dyn Iterator<Item = (usize, f64)>| {
                similar.max_by(|a, b| {
                    a.1.total_cmp(&b.1)
                        .then(shared(a.0).cmp(&shared(b.0)))
                        .then(b.0.cmp(&a.0))
                })
            };
            let added = (units.items.iter().map(|unit| (unit, !only_moves)))
                .chain(units.tests.iter().map(|unit| (unit, false)))
                .filter(|(unit, _)| file.added_items.contains(&unit.path));
            for (unit, copies) in added {
                let set = sequences(&unit.tokens);
                if set.len() < least {
                    continue;
                }
                let similar = self.index.similar(&self.sets, &set);
                let copied = copies
                    .then(|| best(&mut similar.iter().copied().filter(|&(u, _)| elsewhere(u))))
                    .flatten();
                let (u, added) = match copied {
                    Some((u, similarity)) => (
                        u,
                        Some(Added {
                            file: file.path.clone(),
                            item: unit.path.clone(),
                            start: unit.start,
                            end: unit.end,
                            like: code_copy(
                                self.files,
                                &self.endpoints,
                                &self.units[u],
                                similarity,
                            ),
                            family: self.family[u].map(|f| self.refs[f].clone()),
                        }),
                    ),
                    None => match best(&mut similar.into_iter()) {
                        Some((u, _)) => (u, None),
                        None => continue,
                    },
                };
                tally
                    .entry(code(u))
                    .or_default()
                    .candidates
                    .push(Candidate {
                        at,
                        was,
                        set,
                        added,
                    });
            }
        }

        // The items it edits that were compared, cut or gone. A cut is what
        // the change does: the item's lines at its head against those at its
        // base, since the revision may have grown it after the change
        // branched.
        for (file, (at_head, at_base)) in head.files.iter().zip(parsed) {
            let mut at: Vec<&str> = std::iter::once(&file.path)
                .chain(&file.old_path)
                .map(|path| module(path))
                .collect();
            // A rename to or from `mod.rs` is one file.
            at.dedup();
            let lines = |units: &Units, item: &str| {
                units
                    .items
                    .iter()
                    .filter(|unit| unit.path == item)
                    .map(|unit| unit.end + 1 - unit.start)
                    .max()
            };
            for item in &file.items {
                for &u in at.iter().flat_map(|at| self.units_in(at, item)) {
                    let entry = tally.entry(code(u)).or_default();
                    if file.source.is_none() {
                        entry.gone.push(u);
                        continue;
                    }
                    let (Some(at_head), Some(at_base)) = (at_head, at_base) else {
                        continue;
                    };
                    let Some(before) = lines(at_base, item) else {
                        continue;
                    };
                    let left = lines(at_head, item);
                    if left.is_none_or(|left| left * 2 <= before) {
                        entry.cuts.push((
                            u,
                            Cut {
                                file: self.files[self.units[u].0].0.clone(),
                                item: item.clone(),
                                lines: before,
                                left: left.unwrap_or(0),
                            },
                        ));
                    }
                }
            }
        }

        // Each copy it removes pairs with an item it adds, a move: first a
        // cut with an item added in its file, then a copy gone with a file
        // it deletes, then any other cut, the most alike first. Items left
        // copy the code, and cuts left of a family are replaced.
        let mut out = ChangeCopies {
            number: head.number,
            ..Default::default()
        };
        for (of, tally) in tally {
            let Tally {
                candidates,
                cuts,
                gone,
            } = tally;
            let mut paired = vec![false; candidates.len()];
            let alike = |c: usize, u: usize| jaccard(&candidates[c].set, &self.sets[u]);
            let mut cut = Vec::new();
            for (u, copy) in cuts {
                let file = module(&copy.file);
                let within = (0..candidates.len())
                    .filter(|&c| {
                        !paired[c] && (candidates[c].at == file || candidates[c].was == Some(file))
                    })
                    .max_by(|&a, &b| alike(a, u).total_cmp(&alike(b, u)).then(b.cmp(&a)));
                match within {
                    Some(c) => paired[c] = true,
                    None => cut.push((u, copy)),
                }
            }
            pair(&mut paired, &gone, &alike);
            let units: Vec<usize> = cut.iter().map(|&(u, _)| u).collect();
            let replaced = pair(&mut paired, &units, &alike);
            if let Code::Family(f) = of
                && replaced > 0
            {
                out.replaces.push(Replaced {
                    family: self.refs[f].clone(),
                    cuts: cut.into_iter().map(|(_, copy)| copy).collect(),
                    count: replaced,
                });
            }
            out.adds.extend(
                candidates
                    .into_iter()
                    .zip(paired)
                    .filter(|(_, paired)| !paired)
                    .filter_map(|(candidate, _)| candidate.added),
            );
        }
        out.adds
            .sort_by(|a, b| (&a.file, a.start).cmp(&(&b.file, b.start)));
        out.replaces.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.family.name.cmp(&b.family.name))
        });
        out
    }
}

/// Pairs each unit of `removed` with a candidate not `paired`, the most
/// alike pairs first; how many are left unpaired.
fn pair(paired: &mut [bool], removed: &[usize], alike: &dyn Fn(usize, usize) -> f64) -> usize {
    let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
    for (r, &u) in removed.iter().enumerate() {
        for c in (0..paired.len()).filter(|&c| !paired[c]) {
            pairs.push((alike(c, u), r, c));
        }
    }
    pairs.sort_by(|a, b| b.0.total_cmp(&a.0).then((a.1, a.2).cmp(&(b.1, b.2))));
    let mut done = vec![false; removed.len()];
    for (_, r, c) in pairs {
        if !done[r] && !paired[c] {
            done[r] = true;
            paired[c] = true;
        }
    }
    done.iter().filter(|done| !**done).count()
}

/// A file by the module it holds: `a/b` for `a/b.rs` and `a/b/mod.rs`,
/// which Rust takes for the same module (a crate can't have both), so a
/// file the revision moved from one to the other since a change branched
/// is still the file the change edits.
fn module(path: &str) -> &str {
    let path = path.strip_suffix(".rs").unwrap_or(path);
    path.strip_suffix("/mod").unwrap_or(path)
}

/// As many sequences as `min_tokens` tokens make, none repeated: the
/// fewest an item compared has.
fn least_sequences(settings: &config::Repeats) -> usize {
    settings.min_tokens.max(SEQUENCE) + 1 - SEQUENCE
}

/// The distinct sequences of [`SEQUENCE`] tokens, hashed, sorted.
fn sequences(tokens: &[String]) -> Vec<u64> {
    let mut hashes: Vec<u64> = tokens
        .windows(SEQUENCE)
        .map(|window| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            window.hash(&mut hasher);
            hasher.finish()
        })
        .collect();
    hashes.sort_unstable();
    hashes.dedup();
    hashes
}

/// A similarity to the hundredth, as copies show it, but 1 only if the
/// sequences are the same.
fn rounded(similarity: f64) -> f64 {
    if similarity < 1.0 {
        ((similarity * 100.0).round() / 100.0).min(0.99)
    } else {
        1.0
    }
}

/// The sets' prefixes, rarest sequence first, for finding the sets alike
/// to one by at least a threshold, as in AllPairs.
struct Index {
    threshold: f64,
    /// How many sets hold each sequence, which orders them, rarest first.
    frequency: HashMap<u64, usize>,
    /// For each sequence, the sets whose prefix holds it.
    holders: HashMap<u64, Vec<usize>>,
}

impl Index {
    fn new(sets: &[Vec<u64>], threshold: f64) -> Index {
        let mut frequency: HashMap<u64, usize> = HashMap::new();
        for set in sets {
            for &h in set {
                *frequency.entry(h).or_default() += 1;
            }
        }
        let mut index = Index {
            threshold,
            frequency,
            holders: HashMap::new(),
        };
        for (i, set) in sets.iter().enumerate() {
            for h in index.prefix(set) {
                index.holders.entry(h).or_default().push(i);
            }
        }
        index
    }

    /// The first `n - ceil(t * n) + 1` of a set's `n` sequences, rarest
    /// first, among which a set alike to it by `t` shares one.
    fn prefix(&self, set: &[u64]) -> Vec<u64> {
        let mut rarest = set.to_vec();
        rarest.sort_by_key(|h| (self.frequency.get(h).copied().unwrap_or(0), *h));
        let n = set.len();
        // A product that is whole can come out a little over (0.55 x 100
        // is 55.000000000000014), and rounded up it would make the prefix
        // one too short.
        let least = (self.threshold * n as f64 - 1e-9).ceil() as usize;
        rarest.truncate(n + 1 - least.clamp(1, n.max(1)));
        rarest
    }

    /// Of `sets`, those indexed, the ones alike to `set` by at least the
    /// threshold, by index, with how alike.
    fn similar(&self, sets: &[Vec<u64>], set: &[u64]) -> Vec<(usize, f64)> {
        let mut candidates: Vec<usize> = self
            .prefix(set)
            .iter()
            .filter_map(|h| self.holders.get(h))
            .flatten()
            .copied()
            .collect();
        candidates.sort_unstable();
        candidates.dedup();
        candidates
            .into_iter()
            .filter_map(|i| {
                let similarity = jaccard(&sets[i], set);
                (similarity >= self.threshold).then_some((i, similarity))
            })
            .collect()
    }
}

/// Each pair of the sets `index` holds, by index, lower first, alike by
/// at least its threshold, with how alike.
fn similar_pairs(index: &Index, sets: &[Vec<u64>]) -> Vec<(usize, usize, f64)> {
    sets.iter()
        .enumerate()
        .flat_map(|(a, set)| {
            index
                .similar(sets, set)
                .into_iter()
                .filter(move |&(b, _)| b > a)
                .map(move |(b, similarity)| (a, b, similarity))
        })
        .collect()
}

/// The Jaccard similarity of two sorted, distinct sets.
fn jaccard(a: &[u64], b: &[u64]) -> f64 {
    let (mut i, mut j, mut shared) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                shared += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let union = a.len() + b.len() - shared;
    if union == 0 {
        0.0
    } else {
        shared as f64 / union as f64
    }
}

fn root(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

/// The most common of `names`; of those as common, the first in order.
fn most_common<'a>(names: impl Iterator<Item = &'a str>) -> &'a str {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for name in names {
        *counts.entry(name).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(a.0)))
        .map_or("", |(name, _)| name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::repo::testing::{commit, git, write};

    #[test]
    fn the_prefix_filter_finds_every_pair_a_full_comparison_does() {
        // Sets drawn around a few bases, so that many pairs are alike.
        let mut state: u64 = 7;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 33
        };
        let bases: Vec<Vec<u64>> = (0..6)
            .map(|_| (0..60).map(|_| next() % 500).collect())
            .collect();
        let sets: Vec<Vec<u64>> = (0..120)
            .map(|i| {
                let base = &bases[i % bases.len()];
                let keep = 1 + (i as u64 % 10);
                let mut set: Vec<u64> = Vec::new();
                for &h in base {
                    if next() % 10 < 10 - keep.min(9) + 3 {
                        set.push(h);
                    }
                }
                for _ in 0..(i % 25) {
                    set.push(next() % 500);
                }
                set.sort_unstable();
                set.dedup();
                set
            })
            .collect();
        // And some the same, for a threshold of 1.
        let mut sets = sets;
        for i in 0..5 {
            sets.push(sets[i * 7].clone());
        }
        for threshold in [0.3, 0.5, 0.6, 0.8, 1.0] {
            let mut all = Vec::new();
            for a in 0..sets.len() {
                for b in a + 1..sets.len() {
                    let similarity = jaccard(&sets[a], &sets[b]);
                    if similarity >= threshold {
                        all.push((a, b, similarity));
                    }
                }
            }
            let found = similar_pairs(&Index::new(&sets, threshold), &sets);
            assert!(all.len() >= 5, "{threshold}: only {} pairs", all.len());
            assert_eq!(found, all, "at {threshold}");
        }
        // Alike by just the threshold, whose product with the size comes
        // out over 55: 55 of 100, the 45 only the larger has its rarest.
        let large: Vec<u64> = (0..100).collect();
        let small: Vec<u64> = (45..100).collect();
        let sets = [large, small];
        assert_eq!(
            similar_pairs(&Index::new(&sets, 0.55), &sets),
            [(0, 1, 0.55)]
        );
    }

    fn rope(name: &str, theta: &str, xs: &str, extra: &str) -> String {
        format!(
            "pub struct {name} {{ sin: Tensor, cos: Tensor }}
impl {name} {{
    pub fn new(cfg: &Config, dev: &Device) -> Result<Self> {{
        let dim = cfg.head_dim;
        let inv: Vec<f32> = (0..dim).step_by(2).map(|i| 1f32 / cfg.{theta}.powf(i as f32 / dim as f32)).collect();
        let inv = Tensor::new(inv.as_slice(), dev)?;
        let t = Tensor::arange(0u32, cfg.max_position_embeddings as u32, dev)?.to_dtype(DType::F32)?;
        let freqs = t.unsqueeze(1)?.matmul(&inv.unsqueeze(0)?)?;
        Ok(Self {{ sin: freqs.sin()?, cos: freqs.cos()? }})
    }}

    pub fn apply(&self, {xs}: &Tensor, offset: usize) -> Result<Tensor> {{
        let (_b, _h, seq_len, _d) = {xs}.dims4()?;{extra}
        let cos = self.cos.narrow(0, offset, seq_len)?;
        let sin = self.sin.narrow(0, offset, seq_len)?;
        candle_nn::rotary_emb::rope({xs}, &cos, &sin)
    }}
}}
"
        )
    }

    fn rotate_half(xs: &str) -> String {
        format!(
            "
/// Rotates half the hidden dims.
pub fn rotate_half({xs}: &Tensor) -> Result<Tensor> {{
    let last_dim = {xs}.dim(D::Minus1)?;
    let {xs}1 = {xs}.narrow(D::Minus1, 0, last_dim / 2)?;
    let {xs}2 = {xs}.narrow(D::Minus1, last_dim / 2, last_dim - last_dim / 2)?;
    Tensor::cat(&[&{xs}2.neg()?, &{xs}1], D::Minus1)
}}
"
        )
    }

    const TINY: &str = "\nfn tiny(x: usize) -> usize { x + 1 }\n";

    /// A piece whose name sorts between the other two, and which replaces
    /// the fewest lines.
    const SOFTMAX: &str = "
fn attention_softmax(xs: &Tensor) -> Result<Tensor> {
    let max = xs.max_keepdim(D::Minus1)?;
    let diff = xs.broadcast_sub(&max)?;
    let num = diff.exp()?;
    let den = num.sum_keepdim(D::Minus1)?;
    num.broadcast_div(&den)
}
";

    /// Settings, `name: number` over and over: long, but a few sequences.
    fn preset(n: usize) -> String {
        let fields: String = (0..30).map(|i| format!("f{i}: {},", i * n)).collect();
        format!("\nfn preset() -> Config {{ Config {{ {fields} }} }}\n")
    }

    #[test]
    fn copies_in_other_files_are_families_grouped_by_type_with_a_shared_version() {
        let twins = "fn mask_a(t: usize, dev: &Device) -> Result<Tensor> {
    let mask: Vec<u8> = (0..t).flat_map(|i| (0..t).map(move |j| u8::from(j > i))).collect();
    Tensor::from_slice(&mask, (t, t), dev)
}
fn mask_b(n: usize, device: &Device) -> Result<Tensor> {
    let m: Vec<u8> = (0..n).flat_map(|i| (0..n).map(move |j| u8::from(j > i))).collect();
    Tensor::from_slice(&m, (n, n), device)
}
";
        let files: Vec<(String, String)> = [
            (
                "models/a.rs",
                rope("RotaryEmbedding", "rope_theta", "xs", "")
                    + &rotate_half("xs")
                    + TINY
                    + &preset(1),
            ),
            (
                "models/b.rs",
                rope("RotaryEmbedding", "rope_base", "q", "") + &rotate_half("q") + SOFTMAX,
            ),
            (
                "models/c.rs",
                rope(
                    "CRotaryEmbedding",
                    "theta",
                    "x",
                    "\n        let x = x.contiguous()?;",
                ) + SOFTMAX,
            ),
            ("models/d.rs", twins.to_string() + TINY + &preset(2)),
            ("models/broken.rs", "fn broken( {".to_string()),
            ("nn/rotary.rs", rotate_half("xs")),
            ("README.md", "# fn readme() {}".to_string()),
        ]
        .into_iter()
        .map(|(path, source)| (path.to_string(), source))
        .collect();
        // A list of 30 settings has 17 sequences, fewer than 30 tokens
        // make.
        let settings = config::Repeats {
            min_tokens: 30,
            ..Default::default()
        };
        let found = find(&files, &[], &settings, |path| {
            path.starts_with("models/").then(|| path.to_string())
        })
        .unwrap();
        assert_eq!(found.files, 6);
        assert_eq!(found.unparsed, ["models/broken.rs"]);
        type Shape<'a> = Vec<(&'a str, Vec<(&'a str, Vec<&'a str>)>)>;
        let shape: Shape = found
            .pieces
            .iter()
            .map(|piece| {
                (
                    piece.name.as_str(),
                    piece
                        .families
                        .iter()
                        .map(|f| (f.name(), f.copies.iter().map(|c| c.file.as_str()).collect()))
                        .collect(),
                )
            })
            .collect();
        let models = vec!["models/a.rs", "models/b.rs", "models/c.rs"];
        assert_eq!(
            shape,
            [
                (
                    "RotaryEmbedding",
                    vec![
                        ("RotaryEmbedding::new", models.clone()),
                        ("RotaryEmbedding::apply", models),
                    ]
                ),
                (
                    "rotate_half",
                    vec![(
                        "rotate_half",
                        vec!["nn/rotary.rs", "models/a.rs", "models/b.rs"]
                    )]
                ),
                (
                    "attention_softmax",
                    vec![("attention_softmax", vec!["models/b.rs", "models/c.rs"])]
                ),
            ]
        );
        let new = &found.pieces[0].families[0];
        assert_eq!(new.other_names(), ["CRotaryEmbedding::new"]);
        assert_eq!(new.copies[0].item, "RotaryEmbedding::new");
        assert_eq!((new.copies[0].start, new.copies[0].end), (3, 10));
        // Renamed, the same; with a line more, less alike.
        assert!(new.copies.iter().all(|c| c.similarity == 1.0));
        let apply = &found.pieces[0].families[1];
        let similarity: Vec<f64> = apply.copies.iter().map(|c| c.similarity).collect();
        assert_eq!(similarity[..2], [1.0, 1.0]);
        assert!(
            similarity[2] < 1.0 && similarity[2] >= 0.6,
            "{similarity:?}"
        );
        // No shared version: one copy is kept.
        assert!(new.shared().is_empty());
        assert_eq!(new.replaced(), 2 * 8);
        // rotate_half has one, which the models' two could call.
        let half = &found.pieces[1].families[0];
        let shared: Vec<&str> = half.shared().iter().map(|c| c.file.as_str()).collect();
        assert_eq!(shared, ["nn/rotary.rs"]);
        assert_eq!(half.copies[0].lines(), 7);
        assert_eq!(half.replaced(), 2 * 7);
        // The longest copy of apply, with its line more, is kept.
        assert_eq!(found.pieces[0].replaced(), 2 * 8 + 2 * 6);
        assert_eq!(found.replaced(), found.pieces[0].replaced() + 2 * 7 + 7);
        // The twins are in one file; `tiny` is short, and the presets
        // repeat a few sequences.
        assert!(
            found
                .families()
                .all(|f| !["mask_a", "tiny", "preset"].contains(&f.name()))
        );
        // Thirteen items are long enough: two in each RoPE, the twins, the
        // three rotate_halfs and the two softmaxes.
        assert_eq!(found.items, 3 * 2 + 2 + 3 + 2);

        // A higher bar leaves the copy with a line more out.
        let strict = config::Repeats {
            similarity: 1.0,
            ..settings
        };
        let found = find(&files, &[], &strict, |_| None).unwrap();
        // With nothing in an end point, nothing is the shared version.
        assert!(found.families().all(|f| f.shared().is_empty()));
        let apply = found
            .families()
            .find(|f| f.name() == "RotaryEmbedding::apply");
        assert_eq!(apply.unwrap().copies.len(), 2);
    }

    #[test]
    fn the_revisions_files_are_read_outside_the_skipped_classes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        let call =
            "pub fn rotate_half(q: &Tensor) -> Result<Tensor> {\n    rotary::rotate_half(q)\n}\n";
        // #4 branches when b's rotate_half was a call, and edits it.
        write(&root, "models/b.rs", call);
        commit(&root, "start");
        git(&root, &["checkout", "-q", "-b", "old"]);
        write(
            &root,
            "models/b.rs",
            &call.replace("rotary::", "crate::rotary::"),
        );
        let old = commit(&root, "old");
        git(&root, &["checkout", "-q", "main"]);
        // So that git sees b renamed when its rotate_half is cut.
        let notes: String = (1..=20)
            .map(|i| format!("// Note {i} on the model.\n"))
            .collect();
        write(&root, "models/a.rs", &rotate_half("xs"));
        write(&root, "models/b.rs", &(rotate_half("q") + &notes));
        write(&root, "nn/rotary.rs", &rotate_half("x"));
        // An example's copy is skipped, though as a test it weighs less
        // than as an example, and a file no parser reads isn't read.
        write(&root, "examples/tests/rope.rs", &rotate_half("t"));
        write(&root, "README.md", &rotate_half("md"));
        let rev = commit(&root, "base");
        // #1 adds a model with its own rotate_half; #2 has one call the
        // shared version.
        git(&root, &["checkout", "-q", "-b", "copy"]);
        write(&root, "models/c.rs", &rotate_half("y"));
        let copy = commit(&root, "copy");
        git(&root, &["checkout", "-q", "-b", "cut", "main"]);
        write(&root, "models/b.rs", call);
        let cut = commit(&root, "cut");
        // #3 moves b's into an example, a file not compared.
        git(&root, &["checkout", "-q", "-b", "moved", "main"]);
        write(&root, "models/b.rs", &(call.to_string() + &notes));
        write(&root, "examples/rope_b.rs", &rotate_half("e"));
        let moved = commit(&root, "moved");
        // #5 renames b, cutting its rotate_half.
        git(&root, &["checkout", "-q", "-b", "renamed", "main"]);
        git(&root, &["mv", "models/b.rs", "models/bb.rs"]);
        write(&root, "models/bb.rs", &(call.to_string() + &notes));
        let renamed = commit(&root, "renamed");
        git(&root, &["checkout", "-q", "main"]);
        let config = Config::parse(
            "[repository]
owner = \"o\"
name = \"n\"
[endpoints.models]
paths = [\"models/*\"]
[size.tests]
weight = 0.25
paths = [\"**/tests\"]
[size.examples]
weight = 0.5
paths = [\"examples\"]
[repeats]
skip = [\"examples\"]
min_tokens = 30
",
        )
        .unwrap();
        let classifier =
            Classifier::new(&config, crate::repo::tree_at(&root, &rev).unwrap()).unwrap();
        let scorer = Scorer::new(&config).unwrap();
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let facts = [
            work.facts(1, &copy, &rev).unwrap().unwrap(),
            work.facts(2, &cut, &rev).unwrap().unwrap(),
            work.facts(3, &moved, &rev).unwrap().unwrap(),
            work.facts(4, &old, &rev).unwrap().unwrap(),
            work.facts(5, &renamed, &rev).unwrap().unwrap(),
        ];
        assert_eq!(
            facts[4].files[0].old_path.as_deref(),
            Some("models/b.rs"),
            "{:?}",
            facts[4].files
        );
        let found = read(&work, &rev, &classifier, &scorer, &config.repeats, &facts).unwrap();
        assert_eq!(found.files, 3);
        let copies: Vec<(&str, Option<&str>)> = found
            .families()
            .flat_map(|f| &f.copies)
            .map(|c| (c.file.as_str(), c.endpoint.as_deref()))
            .collect();
        assert_eq!(
            copies,
            [
                ("nn/rotary.rs", None),
                ("models/a.rs", Some("models/a.rs")),
                ("models/b.rs", Some("models/b.rs")),
            ]
        );
        // At their heads: #1 copies the shared version, which it could
        // call; #2 cuts its copy to a call, and #5 too, renaming its file;
        // #3 moves its copy, and #4 cuts nothing it had at its base.
        let numbers: Vec<u64> = found.changes.iter().map(|c| c.number).collect();
        assert_eq!(numbers, [1, 2, 5]);
        assert_eq!(
            found.changes[2].replaces[0].cuts,
            found.changes[1].replaces[0].cuts
        );
        let added = &found.changes[0].adds;
        assert_eq!(added.len(), 1);
        assert_eq!(
            (added[0].file.as_str(), added[0].item.as_str()),
            ("models/c.rs", "rotate_half")
        );
        assert_eq!(
            (added[0].like.file.as_str(), added[0].like.similarity),
            ("nn/rotary.rs", 1.0)
        );
        let family = added[0].family.as_ref().unwrap();
        assert_eq!((family.name.as_str(), family.copies), ("rotate_half", 3));
        assert_eq!(family.shared[0].file, "nn/rotary.rs");
        assert!(found.changes[0].replaces.is_empty());
        let replaced = &found.changes[1];
        assert!(replaced.adds.is_empty());
        assert_eq!(replaced.replaced(), 1);
        assert_eq!(
            replaced.replaces[0].cuts,
            [Cut {
                file: "models/b.rs".into(),
                item: "rotate_half".into(),
                lines: 7,
                left: 3,
            }]
        );
    }

    #[test]
    fn a_test_modules_files_and_what_they_declare_arent_compared() {
        let module = |within: &[&str], path: Option<&str>| Module {
            within: within.iter().map(|s| s.to_string()).collect(),
            name: "t".to_string(),
            path: path.map(String::from),
            test: true,
        };
        // Where Rust looks for `mod t;`.
        let files = |file: &str, within: &[&str], path: Option<&str>| {
            module_files(file, &module(within, path))
        };
        assert_eq!(files("src/lib.rs", &[], None), ["src/t.rs", "src/t/mod.rs"]);
        assert_eq!(files("lib.rs", &[], None), ["t.rs", "t/mod.rs"]);
        assert_eq!(
            files("src/a/mod.rs", &[], None),
            ["src/a/t.rs", "src/a/t/mod.rs"]
        );
        assert_eq!(
            files("src/ops.rs", &[], None),
            ["src/ops/t.rs", "src/ops/t/mod.rs"]
        );
        assert_eq!(
            files("src/ops.rs", &["inner"], None),
            ["src/ops/inner/t.rs", "src/ops/inner/t/mod.rs"]
        );
        assert_eq!(files("src/ops.rs", &[], Some("../x/t.rs")), ["x/t.rs"]);
        assert_eq!(
            files("src/main.rs", &["inner"], Some("t.rs")),
            ["src/inner/t.rs"]
        );
        assert_eq!(
            files("src/ops.rs", &["inner"], Some("t.rs")),
            ["src/ops/inner/t.rs"]
        );

        // The library's tests in a file of their own, with a helper module.
        let files: Vec<(String, String)> = [
            (
                "src/lib.rs",
                "mod ops;\n#[cfg(test)]\nmod tests;\n".to_string(),
            ),
            ("src/ops.rs", rotate_half("xs")),
            ("src/other.rs", rotate_half("q")),
            (
                "src/tests.rs",
                "mod helpers;\n#[path = \"testdata/fixture.rs\"]\nmod fixture;\n".to_string()
                    + &rotate_half("t"),
            ),
            ("src/tests/helpers.rs", rotate_half("h")),
            ("src/testdata/fixture.rs", rotate_half("f")),
        ]
        .into_iter()
        .map(|(path, source)| (path.to_string(), source))
        .collect();
        let settings = config::Repeats {
            min_tokens: 30,
            ..Default::default()
        };
        // Changes that add a copy: in a file of the tests that only the
        // tests' own file, unchanged, would declare; deeper in them; in
        // the tests' file; and, a copy, in the library.
        let adding = |number: u64, path: &str| Head {
            number,
            files: vec![HeadFile {
                path: path.into(),
                source: Some(rotate_half("n")),
                items: ["rotate_half".to_string()].into(),
                added_items: ["rotate_half".to_string()].into(),
                ..Default::default()
            }],
        };
        let heads = [
            adding(1, "src/tests/extra.rs"),
            adding(2, "src/tests/helpers/deep.rs"),
            adding(3, "src/tests.rs"),
            adding(4, "src/new.rs"),
            adding(5, "src/tests_util.rs"),
            adding(6, "src/testdata/fixture.rs"),
        ];
        let found = find(&files, &heads, &settings, |_| None).unwrap();
        assert_eq!(found.files, 3);
        let copies: Vec<&str> = found
            .families()
            .flat_map(|f| &f.copies)
            .map(|c| c.file.as_str())
            .collect();
        assert_eq!(copies, ["src/ops.rs", "src/other.rs"]);
        let numbers: Vec<u64> = found.changes.iter().map(|c| c.number).collect();
        assert_eq!(numbers, [4, 5]);
    }

    #[test]
    fn only_the_same_sequences_are_shown_as_alike_in_full() {
        assert_eq!(rounded(1.0), 1.0);
        assert_eq!(rounded(0.996), 0.99);
        assert_eq!(rounded(0.614), 0.61);
        assert_eq!(rounded(0.6), 0.6);
    }

    #[test]
    fn a_change_edits_a_copy_in_a_file_it_renames() {
        let files: Vec<(String, String)> = [("models/a.rs", "xs"), ("models/b.rs", "q")]
            .into_iter()
            .map(|(path, name)| (path.to_string(), rotate_half(name)))
            .collect();
        let settings = config::Repeats {
            min_tokens: 30,
            ..Default::default()
        };
        let mut found = find(&files, &[], &settings, |path| Some(path.to_string())).unwrap();
        let file = |path: &str, old_path: Option<&str>, item: &str| crate::repo::FileFacts {
            path: path.into(),
            old_path: old_path.map(String::from),
            items: [item.to_string()].into(),
            ..Default::default()
        };
        let facts = [
            // Renames b.rs and edits its copy.
            Facts {
                number: 7,
                files: vec![file("models/c.rs", Some("models/b.rs"), "rotate_half")],
                ..Default::default()
            },
            // Edits another item.
            Facts {
                number: 8,
                files: vec![file("models/a.rs", None, "other")],
                ..Default::default()
            },
        ];
        found.edited_by(&facts.iter().collect::<Vec<_>>());
        assert_eq!(found.pieces[0].families[0].changes, [7]);
    }

    #[test]
    fn what_a_change_does_is_netted_by_the_code_it_copies() {
        // rotate_half in three models, a family with no shared version;
        // a softmax in one, a family of none.
        let files: Vec<(String, String)> = [
            ("models/a.rs", rotate_half("xs") + SOFTMAX),
            ("models/b.rs", rotate_half("q")),
            ("models/c.rs", rotate_half("x")),
        ]
        .into_iter()
        .map(|(path, source)| (path.to_string(), source))
        .collect();
        // At the change's base, each file is as at the revision.
        let at_base = |path: &str| {
            files
                .iter()
                .find(|(at, _)| at == path)
                .map(|(_, source)| source.clone())
        };
        let file = |path: &str, source: Option<String>, items: &[&str], added: &[&str]| HeadFile {
            path: path.into(),
            source,
            base: at_base(path),
            items: items.iter().map(|s| s.to_string()).collect(),
            added_items: added.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let call = || {
            Some("pub fn rotate_half(q: &Tensor) -> Result<Tensor> {\n    rotary::rotate_half(q)\n}\n".to_string())
        };
        let half = |name: &str| Some(rotate_half(name));
        // b's rotate_half as a call of rotate_last, its code with a line
        // more: less like b's than another copy, but in its file.
        let moved_in_b = || {
            "pub fn rotate_half(q: &Tensor) -> Result<Tensor> {\n    rotate_last(q)\n}\n"
                .to_string()
                + &rotate_half("q")
                    .replace("fn rotate_half(", "fn rotate_last(")
                    .replace(
                        "    let last_dim",
                        "    let q = q.contiguous()?;\n    let last_dim",
                    )
        };
        let heads = [
            // A copy of code no family has.
            Head {
                number: 1,
                files: vec![file(
                    "models/d.rs",
                    Some(SOFTMAX.into()),
                    &["attention_softmax"],
                    &["attention_softmax"],
                )],
            },
            // Moves c's to another file, which it keeps.
            Head {
                number: 2,
                files: vec![
                    file("models/c.rs", Some(String::new()), &["rotate_half"], &[]),
                    file("models/e.rs", half("z"), &["rotate_half"], &["rotate_half"]),
                ],
            },
            // Moves it by deleting the file.
            Head {
                number: 3,
                files: vec![
                    file("models/c.rs", None, &["rotate_half"], &[]),
                    file("models/f.rs", half("z"), &["rotate_half"], &["rotate_half"]),
                ],
            },
            // Adds a shared version, and has two models call it.
            Head {
                number: 4,
                files: vec![
                    file("nn/rope.rs", half("t"), &["rotate_half"], &["rotate_half"]),
                    file(
                        "models/a.rs",
                        call().map(|c| c + SOFTMAX),
                        &["rotate_half"],
                        &[],
                    ),
                    file("models/b.rs", call(), &["rotate_half"], &[]),
                ],
            },
            // Deletes a model.
            Head {
                number: 5,
                files: vec![file("models/c.rs", None, &["rotate_half"], &[])],
            },
            // Edits a copy, keeping most of it.
            Head {
                number: 6,
                files: vec![file(
                    "models/b.rs",
                    Some(
                        rotate_half("q")
                            .replace("let last_dim", "let unused = 0;\n    let last_dim"),
                    ),
                    &["rotate_half"],
                    &[],
                )],
            },
            // Copies it into the file of a test module.
            Head {
                number: 7,
                files: vec![
                    file(
                        "models/b.rs",
                        Some(rotate_half("q") + "\n#[cfg(test)]\nmod tests;\n"),
                        &["mod tests"],
                        &["mod tests"],
                    ),
                    file(
                        "models/b/tests.rs",
                        half("t"),
                        &["rotate_half"],
                        &["rotate_half"],
                    ),
                ],
            },
            // Copies it twice.
            Head {
                number: 8,
                files: vec![
                    file("models/g.rs", half("g"), &["rotate_half"], &["rotate_half"]),
                    file("models/h.rs", half("h"), &["rotate_half"], &["rotate_half"]),
                ],
            },
            // Moves b's into a new function of its own file, as #3684
            // moves from_gguf into from_source.
            Head {
                number: 9,
                files: vec![file(
                    "models/b.rs",
                    Some(moved_in_b()),
                    &["rotate_half", "rotate_last"],
                    &["rotate_last"],
                )],
            },
            // Moves b's in its file, and copies it to another.
            Head {
                number: 10,
                files: vec![
                    file(
                        "models/b.rs",
                        Some(moved_in_b()),
                        &["rotate_half", "rotate_last"],
                        &["rotate_last"],
                    ),
                    file("models/g.rs", half("g"), &["rotate_half"], &["rotate_half"]),
                ],
            },
            // Adds a's softmax to a's module, at the path it moved to since
            // the change branched, as #1466's cpu_backend.rs moved.
            Head {
                number: 11,
                files: vec![file(
                    "models/a/mod.rs",
                    Some(SOFTMAX.into()),
                    &["attention_softmax"],
                    &["attention_softmax"],
                )],
            },
            // Adds it to a, renamed.
            Head {
                number: 12,
                files: vec![HeadFile {
                    old_path: Some("models/a.rs".into()),
                    ..file(
                        "models/z.rs",
                        Some(SOFTMAX.into()),
                        &["attention_softmax"],
                        &["attention_softmax"],
                    )
                }],
            },
            // As 10, with b renamed.
            Head {
                number: 13,
                files: vec![
                    HeadFile {
                        old_path: Some("models/b.rs".into()),
                        base: at_base("models/b.rs"),
                        ..file(
                            "models/y.rs",
                            Some(moved_in_b()),
                            &["rotate_half", "rotate_last"],
                            &["rotate_last"],
                        )
                    },
                    file("models/g.rs", half("g"), &["rotate_half"], &["rotate_half"]),
                ],
            },
            // Moves c's by deleting the file, and cuts b's to call a shared
            // version: the move nets out, and b's is replaced.
            Head {
                number: 14,
                files: vec![
                    file("models/c.rs", None, &["rotate_half"], &[]),
                    file("models/f.rs", half("z"), &["rotate_half"], &["rotate_half"]),
                    file("models/b.rs", call(), &["rotate_half"], &[]),
                ],
            },
            // Shortens a copy by a line, keeping most of it.
            Head {
                number: 15,
                files: vec![file(
                    "models/b.rs",
                    Some(rotate_half("q").replace("?;\n    let q2", "?; let q2")),
                    &["rotate_half"],
                    &[],
                )],
            },
            // Moves b to b/mod.rs, and cuts its copy: one cut, not one for
            // each path.
            Head {
                number: 16,
                files: vec![HeadFile {
                    old_path: Some("models/b.rs".into()),
                    base: at_base("models/b.rs"),
                    ..file("models/b/mod.rs", call(), &["rotate_half"], &[])
                }],
            },
            // Edits a line of b's, which was a call when the change
            // branched: the revision grew it since, and the change cut
            // nothing.
            Head {
                number: 17,
                files: vec![HeadFile {
                    base: call(),
                    ..file(
                        "models/b.rs",
                        call().map(|c| c.replace("rotary::", "crate::rotary::")),
                        &["rotate_half"],
                        &[],
                    )
                }],
            },
            // Moves b's to an example, a file not compared.
            Head {
                number: 18,
                files: vec![
                    file("models/b.rs", call(), &["rotate_half"], &[]),
                    HeadFile {
                        skipped: true,
                        ..file(
                            "examples/e.rs",
                            half("e"),
                            &["rotate_half"],
                            &["rotate_half"],
                        )
                    },
                ],
            },
            // Adds an example with a copy, which isn't compared.
            Head {
                number: 20,
                files: vec![HeadFile {
                    skipped: true,
                    ..file(
                        "examples/f.rs",
                        half("f"),
                        &["rotate_half"],
                        &["rotate_half"],
                    )
                }],
            },
            // Moves b's into its file's tests.
            Head {
                number: 19,
                files: vec![file(
                    "models/b.rs",
                    call().map(|c| c + "#[cfg(test)]\nmod tests {\n" + &rotate_half("t") + "}\n"),
                    &["rotate_half", "tests::rotate_half"],
                    &["tests::rotate_half"],
                )],
            },
        ];
        let settings = config::Repeats {
            min_tokens: 30,
            ..Default::default()
        };
        let found = find(&files, &heads, &settings, |path| {
            path.starts_with("models/").then(|| path.to_string())
        })
        .unwrap();
        let numbers: Vec<u64> = found.changes.iter().map(|c| c.number).collect();
        assert_eq!(numbers, [1, 4, 8, 10, 13, 14, 16]);
        let lone = &found.of(1).unwrap().adds;
        assert_eq!(lone.len(), 1);
        assert_eq!(lone[0].like.file, "models/a.rs");
        assert!(lone[0].family.is_none());
        let extracted = found.of(4).unwrap();
        assert!(extracted.adds.is_empty());
        assert_eq!(extracted.replaced(), 1);
        let cut: Vec<&str> = extracted.replaces[0]
            .cuts
            .iter()
            .map(|c| c.file.as_str())
            .collect();
        assert_eq!(cut, ["models/a.rs", "models/b.rs"]);
        let twice = found.of(8).unwrap();
        assert_eq!(twice.adds.len(), 2);
        assert_eq!(twice.adds[0].family.as_ref().unwrap().copies, 3);
        for number in [10, 13] {
            let copied = found.of(number).unwrap();
            let added: Vec<&str> = copied.adds.iter().map(|a| a.file.as_str()).collect();
            assert_eq!(added, ["models/g.rs"], "{number}");
            assert_eq!(copied.replaced(), 0, "{number}");
        }
        let moved = found.of(14).unwrap();
        assert!(moved.adds.is_empty());
        assert_eq!(moved.replaced(), 1);
        assert_eq!(moved.replaces[0].cuts[0].file, "models/b.rs");
        let renamed = &found.of(16).unwrap().replaces;
        assert_eq!(renamed.len(), 1);
        assert_eq!(
            renamed[0].cuts,
            [Cut {
                file: "models/b.rs".into(),
                item: "rotate_half".into(),
                lines: 7,
                left: 3,
            }]
        );
        assert_eq!(renamed[0].count, 1);
    }

    #[test]
    fn code_moved_within_its_file_is_neither_a_copy_nor_replaced() {
        // A family of two that differ: a's pipeline runs f1 to f10 and
        // then g1 to g5, b's only f1 to f10 (0.66 alike).
        fn body(name: &str, calls: &[String]) -> String {
            let mut out = format!("pub fn {name}(x: Tensor) -> Result<Tensor> {{\n");
            for call in calls {
                out += &format!("    let x = {call}(&x)?;\n");
            }
            out + "    Ok(x)\n}\n"
        }
        let f: Vec<String> = (1..=10).map(|i| format!("f{i}")).collect();
        let g: Vec<String> = (1..=5).map(|i| format!("g{i}")).collect();
        let files = vec![
            (
                "models/a.rs".to_string(),
                body("pipeline", &[&f[..], &g[..]].concat()),
            ),
            ("models/b.rs".to_string(), body("pipeline", &f)),
        ];
        // a's moves into a new function of its file, running f1 to f6 and
        // g1 to g5: 0.74 like a's, and 0.41 like b's, too little to be a
        // copy of it. So #3684 moves from_gguf into from_source.
        let staged = body("staged", &[&f[..6], &g[..]].concat());
        let head = Head {
            number: 1,
            files: vec![HeadFile {
                path: "models/a.rs".into(),
                base: Some(files[0].1.clone()),
                source: Some(
                    "pub fn pipeline(x: Tensor) -> Result<Tensor> {\n    staged(x)\n}\n"
                        .to_string()
                        + &staged,
                ),
                items: ["pipeline", "staged"].map(String::from).into(),
                added_items: ["staged"].map(String::from).into(),
                ..Default::default()
            }],
        };
        let settings = config::Repeats {
            min_tokens: 30,
            ..Default::default()
        };
        let found = find(&files, &[head], &settings, |path| Some(path.to_string())).unwrap();
        assert_eq!(found.families().count(), 1);
        assert!(found.changes.is_empty(), "{:?}", found.changes);
    }
}
