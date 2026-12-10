//! Edges between changes: `stacked-on`, from shared commits, and the
//! series that stacks form; `overlaps` and `duplicates`, from the items and
//! lines changes change, and the clusters duplicates form.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::Serialize;

use crate::model::ItemRef;
use crate::repo::{CommitFacts, Facts, FileFacts};

/// A change built on other open changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stack {
    pub number: u64,
    /// The changes it is directly stacked on, in number order. A base of a
    /// base is left out.
    pub bases: Vec<u64>,
    /// Its own commits: those found in none of its bases, direct or not.
    pub new_commits: usize,
    /// How many of those are merges.
    pub new_merges: usize,
    /// Lines added and deleted by its own non-merge commits.
    pub additions: u64,
    pub deletions: u64,
    /// Lines its own commits add and delete, by path, summed over them.
    pub files: BTreeMap<String, u64>,
}

/// The changes each change declares itself built on, by number, as its
/// description says (see [`crate::config::Stacks`]).
pub type Declared = BTreeMap<u64, Vec<u64>>;

/// Finds every change stacked on another.
///
/// B is stacked on A when B holds A's commits, matched by SHA or by patch
/// id (so a rebased base still matches), and B has commits of its own. A
/// base keeps moving after a stack is cut: #3667 has 10 commits, and #3668
/// holds 8 of them. So B may miss some of A's commits, taken to be ones added
/// later, as long as it holds at least half and at least two: one shared
/// commit of two is as likely common history as a stack. Two changes that
/// each hold the other this way only share history, and neither is stacked.
pub fn stacks(facts: &[Facts]) -> Vec<Stack> {
    stacks_of(&facts.iter().collect::<Vec<_>>(), &Declared::new())
}

/// [`stacks`] of borrowed facts, with the stacks changes declare (see
/// [`stacked_on`]).
pub fn stacks_of(facts: &[&Facts], declared: &Declared) -> Vec<Stack> {
    let sets: Vec<Commits> = facts.iter().map(|facts| Commits::new(facts)).collect();
    let on = stacked_on(facts, &sets, declared);
    on.iter()
        .map(|(&b, all_bases)| {
            // A base of another base is implied.
            let direct: Vec<u64> = all_bases
                .iter()
                .filter(|&&a| {
                    !all_bases
                        .iter()
                        .any(|&c| c != a && on.get(&c).is_some_and(|of_c| of_c.contains(&a)))
                })
                .map(|&a| facts[a].number)
                .collect();
            let own: Vec<&CommitFacts> = facts[b]
                .commits
                .iter()
                .filter(|commit| !all_bases.iter().any(|&a| sets[a].has(commit)))
                .collect();
            let mut files: BTreeMap<String, u64> = BTreeMap::new();
            for (path, lines) in own.iter().flat_map(|commit| &commit.files) {
                *files.entry(path.clone()).or_default() += lines;
            }
            Stack {
                number: facts[b].number,
                bases: direct,
                new_commits: own.len(),
                new_merges: own.iter().filter(|commit| commit.merge).count(),
                additions: own.iter().map(|commit| commit.additions).sum(),
                deletions: own.iter().map(|commit| commit.deletions).sum(),
                files,
            }
        })
        .collect()
}

/// For each change stacked on others, by index into `facts` (whose commits
/// `sets` holds), every change it is stacked on, directly or through
/// others: by their commits, and as `declared`. A change declared built on
/// another is stacked on it, as when the two hold each other's commits,
/// which the commits alone leave unstacked, or none: Mathlib's #46356 holds
/// 10 of the 11 commits of #45721, which it depends on, and has 3 of its
/// own. A declaration of a change not among `facts`, or one the commits
/// contradict or that would close a cycle, is left out: declarations are
/// read in the order of the changes' numbers, so of a cycle, the one read
/// last.
fn stacked_on(
    facts: &[&Facts],
    sets: &[Commits],
    declared: &Declared,
) -> BTreeMap<usize, BTreeSet<usize>> {
    let mut on = stacked_by_commits(sets);
    let index: HashMap<u64, usize> = facts
        .iter()
        .enumerate()
        .map(|(i, facts)| (facts.number, i))
        .collect();
    for (number, bases) in declared {
        let Some(&b) = index.get(number) else {
            continue;
        };
        for base in bases {
            let Some(&a) = index.get(base) else {
                continue;
            };
            if a != b && !reaches(&on, a, b) {
                on.entry(b).or_default().insert(a);
            }
        }
    }
    // Each change's bases' bases are its own.
    let changes: Vec<usize> = on.keys().copied().collect();
    for b in changes {
        let mut all = BTreeSet::new();
        let mut todo: Vec<usize> = on[&b].iter().copied().collect();
        while let Some(a) = todo.pop() {
            if a != b && all.insert(a) {
                todo.extend(on.get(&a).into_iter().flatten().copied());
            }
        }
        on.insert(b, all);
    }
    on
}

/// Whether `from` is stacked on `to`, by `on`, directly or not.
fn reaches(on: &BTreeMap<usize, BTreeSet<usize>>, from: usize, to: usize) -> bool {
    let mut seen = HashSet::new();
    let mut todo = vec![from];
    while let Some(at) = todo.pop() {
        if at == to {
            return true;
        }
        if seen.insert(at) {
            todo.extend(on.get(&at).into_iter().flatten().copied());
        }
    }
    false
}

/// [`stacked_on`] by commits alone.
fn stacked_by_commits(sets: &[Commits]) -> BTreeMap<usize, BTreeSet<usize>> {
    // Only changes sharing a commit or a patch id can be related.
    let mut holders: HashMap<&str, BTreeSet<usize>> = HashMap::new();
    for (i, set) in sets.iter().enumerate() {
        for key in set.shas.iter().chain(&set.patch_ids) {
            holders.entry(key.as_str()).or_default().insert(i);
        }
    }
    let mut on: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for (b, set) in sets.iter().enumerate() {
        let candidates: BTreeSet<usize> = set
            .shas
            .iter()
            .chain(&set.patch_ids)
            .flat_map(|key| holders[key.as_str()].iter().copied())
            .filter(|&a| a != b)
            .collect();
        for a in candidates {
            if contains(&sets[b], &sets[a]) && !contains(&sets[a], &sets[b]) {
                on.entry(b).or_default().insert(a);
            }
        }
    }
    on
}

/// Series: groups of changes connected by stacking, each in number order,
/// ordered by their first change.
pub fn series(stacks: &[Stack]) -> Vec<Vec<u64>> {
    components(
        stacks
            .iter()
            .flat_map(|stack| stack.bases.iter().map(|&base| (stack.number, base))),
    )
}

/// An item in a file, named as [`crate::items`] names it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct FileItem {
    pub path: String,
    pub item: String,
}

/// Two changes that change the same items, so that merging one may make
/// the other conflict. Of sampled Candle pairs that each merge cleanly onto
/// `main`, 17 of 65 that share an item conflict with each other, against 3
/// of 63 that share only a Rust file, so a shared file alone doesn't count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Overlap {
    /// The two changes, lower number first.
    pub pair: (u64, u64),
    pub items: Vec<FileItem>,
}

/// Changes that share commits are not compared: the same commits merge
/// cleanly, so the items they share predict no conflict. A stack is
/// reported by [`stacks`], and other shared commits by [`duplicates`].
/// Two changes stacked on one base share its commits too, so they aren't
/// compared either, though their own work may overlap: that needs the
/// items of each one's own commits, which facts don't keep. Candle has no
/// base with two changes stacked on it.
pub fn overlaps(facts: &[Facts]) -> Vec<Overlap> {
    let mut by_item: BTreeMap<FileItem, BTreeSet<usize>> = BTreeMap::new();
    for (i, change) in facts.iter().enumerate() {
        for key in changed_items(change) {
            by_item.entry(key).or_default().insert(i);
        }
    }
    let unrelated = Unrelated::new(facts);
    let mut overlaps: Vec<Overlap> = pairs(&by_item)
        .into_iter()
        .filter(|&((a, b), _)| unrelated.check(a, b))
        .map(|((a, b), items)| Overlap {
            pair: ordered(facts[a].number, facts[b].number),
            items: items.into_iter().cloned().collect(),
        })
        .collect();
    overlaps.sort_by_key(|overlap| overlap.pair);
    overlaps
}

/// Pairs of changes, lower number first, that change a file in common: those
/// that may conflict, by whether they share commits. Each change comes with
/// the files it changes, which for conflicts are those it changes merged
/// onto the revision, so at the paths the revision has them. Not a change
/// and one it is stacked on, directly or not: merging the base first
/// settles what they share. Nor pairs where one adds a file at a path the
/// other makes a directory, which git also calls a conflict: rare, and
/// finding them would compare each change with every other in its
/// directories.
pub fn sharing_files(changes: &[(&Facts, &[String])]) -> FilePairs {
    let mut by_file: BTreeMap<&str, BTreeSet<usize>> = BTreeMap::new();
    for (i, (_, files)) in changes.iter().enumerate() {
        for path in *files {
            by_file.entry(path).or_default().insert(i);
        }
    }
    let facts: Vec<&Facts> = changes.iter().map(|(facts, _)| *facts).collect();
    let unrelated = Unrelated::new(facts.iter().copied());
    let stacked = stacked_pairs(&facts, &Declared::new());
    let mut found = FilePairs::default();
    for (a, b) in pairs(&by_file).into_keys() {
        let pair = ordered(facts[a].number, facts[b].number);
        if unrelated.check(a, b) {
            found.apart.push(pair);
        } else if !stacked.contains(&pair) {
            found.sharing.push(pair);
        }
    }
    found.apart.sort_unstable();
    found.sharing.sort_unstable();
    found
}

/// Pairs that change a file in common (see [`sharing_files`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FilePairs {
    /// Those that share no commit.
    pub apart: Vec<(u64, u64)>,
    /// Those that share commits though neither is stacked on the other, as
    /// two changes stacked on one base do, or two built on the same
    /// commits.
    pub sharing: Vec<(u64, u64)>,
}

/// What duplicate detection reads of a change.
#[derive(Debug, Clone, Copy)]
pub struct Work<'a> {
    pub facts: &'a Facts,
    pub title: &'a str,
    /// Issues it says it closes.
    pub closes: &'a [ItemRef],
    /// The changes it declares itself built on (see [`stacked_on`]).
    pub declares: &'a [u64],
}

/// Why two changes look like the same work.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    /// Both hold this many of the same commits, by SHA or patch id, and
    /// neither is stacked on the other: the same work submitted twice, or
    /// two changes built on the same unmerged commits. Commits of an open
    /// change both are stacked on don't count: they are its work.
    SharedCommits(usize),
    /// Both say they close this issue.
    Closes(ItemRef),
    /// Both add this item, which neither base has.
    Adds(FileItem),
    /// Both make this change to the file (see
    /// [`crate::repo::FileFacts::change`]).
    SameChange(String),
    /// Their titles are alike (see [`TITLE_SIMILARITY`]), and both change
    /// these items, which few other changes do.
    Title {
        similarity: f64,
        items: Vec<FileItem>,
    },
}

/// Two changes that look like the same work, and why.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Duplicate {
    /// The two changes, lower number first.
    pub pair: (u64, u64),
    pub evidence: Vec<Evidence>,
}

/// How alike two titles must be, for changes that also change a rare item:
/// the weight of the words they share over the weight of all their words,
/// a word weighing the log of one more than how many changes there are over
/// how many have it in the title. The one more keeps a word in every title
/// from weighing nothing, which with two changes would be every word they
/// share. On Candle's 467 open pull requests this adds ten
/// pairs, each by title and items the same fix or rival work on one
/// feature; without the rare item, template titles ("candle-onnx:
/// Implement X operator") over a shared dispatch function pass too.
pub const TITLE_SIMILARITY: f64 = 0.25;

/// An item is rare when at most this many of the changes compared change it.
pub const RARE_ITEM: usize = 4;

/// Finds changes that look like the same work: they hold the same commits,
/// close the same issue, add the same item, make the same change to a file,
/// or have alike titles and change the same rare item. A change and one it
/// is stacked on, directly or through others, are not compared: [`stacks`]
/// reports them.
pub fn duplicates(works: &[Work]) -> Vec<Duplicate> {
    let facts: Vec<&Facts> = works.iter().map(|work| work.facts).collect();
    let declared: Declared = works
        .iter()
        .filter(|work| !work.declares.is_empty())
        .map(|work| (work.facts.number, work.declares.to_vec()))
        .collect();
    let sets: Vec<Commits> = facts.iter().map(|facts| Commits::new(facts)).collect();
    let mut by_commit: BTreeMap<(bool, &str), BTreeSet<usize>> = BTreeMap::new();
    for (i, set) in sets.iter().enumerate() {
        let keys = set.shas.iter().map(|sha| (false, sha.as_str()));
        let keys = keys.chain(set.patch_ids.iter().map(|id| (true, id.as_str())));
        for key in keys {
            by_commit.entry(key).or_default().insert(i);
        }
    }
    let mut by_issue: BTreeMap<&ItemRef, BTreeSet<usize>> = BTreeMap::new();
    let mut by_added: BTreeMap<FileItem, BTreeSet<usize>> = BTreeMap::new();
    let mut by_change: BTreeMap<(&str, &str), BTreeSet<usize>> = BTreeMap::new();
    let mut by_item: BTreeMap<FileItem, BTreeSet<usize>> = BTreeMap::new();
    for (i, work) in works.iter().enumerate() {
        for issue in work.closes {
            by_issue.entry(issue).or_default().insert(i);
        }
        for file in &work.facts.files {
            for path in paths(file) {
                for item in &file.added_items {
                    by_added.entry(file_item(path, item)).or_default().insert(i);
                }
                if let Some(change) = &file.change {
                    by_change.entry((path, change)).or_default().insert(i);
                }
            }
        }
        for key in changed_items(work.facts) {
            by_item.entry(key).or_default().insert(i);
        }
    }

    let mut evidence: BTreeMap<(usize, usize), Vec<Evidence>> = BTreeMap::new();
    let on = stacked_on(&facts, &sets, &declared);
    let no_bases = BTreeSet::new();
    let bases = |i: usize| on.get(&i).unwrap_or(&no_bases);
    for ((a, b), _) in pairs(&by_commit) {
        // Two changes stacked on the same base hold its commits, which are
        // that base's work, not a copy of each other's.
        let common: Vec<usize> = bases(a).intersection(bases(b)).copied().collect();
        let shared = sets[a]
            .commits
            .iter()
            .filter(|c| sets[b].has(c) && !common.iter().any(|&base| sets[base].has(c)))
            .count();
        if shared > 0 {
            evidence
                .entry((a, b))
                .or_default()
                .push(Evidence::SharedCommits(shared));
        }
    }
    for (pair, issues) in pairs(&by_issue) {
        let found = issues
            .into_iter()
            .map(|issue| Evidence::Closes((*issue).clone()));
        evidence.entry(pair).or_default().extend(found);
    }
    for (pair, items) in pairs(&by_added) {
        let found = items.into_iter().map(|item| Evidence::Adds(item.clone()));
        evidence.entry(pair).or_default().extend(found);
    }
    for (pair, files) in pairs(&by_change) {
        let found = files
            .into_iter()
            .map(|(path, _)| Evidence::SameChange(path.to_string()));
        evidence.entry(pair).or_default().extend(found);
    }
    by_item.retain(|_, holders| holders.len() <= RARE_ITEM);
    let titles = Titles::new(works.iter().map(|work| work.title));
    for ((a, b), items) in pairs(&by_item) {
        let similarity = titles.similarity(a, b);
        if similarity >= TITLE_SIMILARITY {
            evidence.entry((a, b)).or_default().push(Evidence::Title {
                similarity,
                items: items.into_iter().cloned().collect(),
            });
        }
    }

    let stacked = stacked_pairs(&facts, &declared);
    let mut duplicates: Vec<Duplicate> = evidence
        .into_iter()
        .map(|((a, b), evidence)| Duplicate {
            pair: ordered(facts[a].number, facts[b].number),
            evidence,
        })
        .filter(|duplicate| !stacked.contains(&duplicate.pair))
        .collect();
    duplicates.sort_by_key(|duplicate| duplicate.pair);
    duplicates
}

/// [`duplicates`] within each group of `works`, as `group` gives each
/// number one. Changes that land on different branches never merge into
/// one: a change on one branch is no base of a change on another, and
/// doesn't make an item less rare, or a title's word more common, for it.
pub fn duplicates_by<K: Ord>(works: &[Work], group: impl Fn(u64) -> K) -> Vec<Duplicate> {
    let mut groups: BTreeMap<K, Vec<Work>> = BTreeMap::new();
    for work in works {
        groups
            .entry(group(work.facts.number))
            .or_default()
            .push(*work);
    }
    let mut found: Vec<Duplicate> = groups
        .values()
        .flat_map(|works| duplicates(works))
        .collect();
    found.sort_by_key(|duplicate| duplicate.pair);
    found
}

/// Clusters: groups of changes connected by `duplicates`, each in number
/// order, ordered by their first change. Overlaps don't join clusters: on
/// Candle, the fused-op backward passes would join the pinned-memory work
/// through one CPU kernel both edit, and 25 changes would join through
/// `Tensor::backward`.
pub fn clusters(duplicates: &[Duplicate]) -> Vec<Vec<u64>> {
    components(duplicates.iter().map(|duplicate| duplicate.pair))
}

/// Groups of numbers connected by `edges`, each in order, ordered by their
/// first number.
fn components(edges: impl Iterator<Item = (u64, u64)>) -> Vec<Vec<u64>> {
    let mut parent: HashMap<u64, u64> = HashMap::new();
    fn root(parent: &mut HashMap<u64, u64>, x: u64) -> u64 {
        let p = *parent.entry(x).or_insert(x);
        if p == x {
            return x;
        }
        let r = root(parent, p);
        parent.insert(x, r);
        r
    }
    for (one, other) in edges {
        let (a, b) = (root(&mut parent, one), root(&mut parent, other));
        parent.insert(a, b);
    }
    let members: Vec<u64> = parent.keys().copied().collect();
    let mut groups: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    for x in members {
        let r = root(&mut parent, x);
        groups.entry(r).or_default().insert(x);
    }
    let mut groups: Vec<Vec<u64>> = groups
        .into_values()
        .map(|group| group.into_iter().collect())
        .collect();
    groups.sort();
    groups
}

fn file_item(path: &str, item: &str) -> FileItem {
    FileItem {
        path: path.to_string(),
        item: item.to_string(),
    }
}

/// The items a change changes, in a file at each of its [`paths`].
fn changed_items(facts: &Facts) -> impl Iterator<Item = FileItem> + '_ {
    facts.files.iter().flat_map(|file| {
        paths(file).flat_map(move |path| file.items.iter().map(move |item| file_item(path, item)))
    })
}

/// A file's paths: a renamed file is at both its old path, where a change
/// that edits it in place has it, and its new one, where a change that
/// adds the file has it. Two changes that rename it alike meet at both.
fn paths(file: &FileFacts) -> impl Iterator<Item = &str> {
    file.old_path
        .as_deref()
        .into_iter()
        .chain([file.path.as_str()])
}

fn ordered(a: u64, b: u64) -> (u64, u64) {
    (a.min(b), a.max(b))
}

/// Every pair of holders of a key, lower index first, with the keys they
/// share in key order.
fn pairs<K: Ord>(index: &BTreeMap<K, BTreeSet<usize>>) -> BTreeMap<(usize, usize), Vec<&K>> {
    let mut pairs: BTreeMap<(usize, usize), Vec<&K>> = BTreeMap::new();
    for (key, holders) in index {
        let holders: Vec<usize> = holders.iter().copied().collect();
        for (n, &a) in holders.iter().enumerate() {
            for &b in &holders[n + 1..] {
                pairs.entry((a, b)).or_default().push(key);
            }
        }
    }
    pairs
}

/// Each change paired with every change it is stacked on, directly or
/// through others, lower number first.
fn stacked_pairs(facts: &[&Facts], declared: &Declared) -> HashSet<(u64, u64)> {
    let stacks = stacks_of(facts, declared);
    let bases: HashMap<u64, &[u64]> = stacks
        .iter()
        .map(|stack| (stack.number, stack.bases.as_slice()))
        .collect();
    let mut pairs = HashSet::new();
    for stack in &stacks {
        let mut todo: Vec<u64> = stack.bases.clone();
        let mut seen = HashSet::new();
        while let Some(base) = todo.pop() {
            if seen.insert(base) {
                pairs.insert(ordered(stack.number, base));
                todo.extend(bases.get(&base).copied().unwrap_or_default());
            }
        }
    }
    pairs
}

/// Tells changes that share no commit.
struct Unrelated<'a> {
    sets: Vec<Commits<'a>>,
}

impl<'a> Unrelated<'a> {
    fn new(facts: impl IntoIterator<Item = &'a Facts>) -> Self {
        Self {
            sets: facts.into_iter().map(Commits::new).collect(),
        }
    }

    fn check(&self, a: usize, b: usize) -> bool {
        !self.sets[a].commits.iter().any(|c| self.sets[b].has(c))
    }
}

/// Title words and their weights, for [`TITLE_SIMILARITY`].
struct Titles {
    words: Vec<BTreeSet<String>>,
    weight: HashMap<String, f64>,
}

impl Titles {
    fn new<'a>(titles: impl Iterator<Item = &'a str>) -> Self {
        let words: Vec<BTreeSet<String>> = titles.map(title_words).collect();
        let mut count: HashMap<&str, usize> = HashMap::new();
        for title in &words {
            for word in title {
                *count.entry(word).or_default() += 1;
            }
        }
        let n = words.len() as f64;
        let weight = count
            .into_iter()
            .map(|(word, count)| (word.to_string(), ((n + 1.0) / count as f64).ln()))
            .collect();
        Self { words, weight }
    }

    fn similarity(&self, a: usize, b: usize) -> f64 {
        let weigh = |words: &mut dyn Iterator<Item = &String>| -> f64 {
            words.map(|word| self.weight[word]).sum()
        };
        let (a, b) = (&self.words[a], &self.words[b]);
        let all = weigh(&mut a.union(b));
        if all == 0.0 {
            return 0.0;
        }
        weigh(&mut a.intersection(b)) / all
    }
}

/// Lowercase words of two or more letters or digits.
fn title_words(title: &str) -> BTreeSet<String> {
    title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() > 1)
        .map(str::to_lowercase)
        .collect()
}

/// A change's commits, for matching against another's.
struct Commits<'a> {
    commits: &'a [CommitFacts],
    shas: HashSet<String>,
    patch_ids: HashSet<String>,
}

impl<'a> Commits<'a> {
    fn new(facts: &'a Facts) -> Self {
        Self {
            commits: &facts.commits,
            shas: facts.commits.iter().map(|c| c.sha.clone()).collect(),
            patch_ids: facts
                .commits
                .iter()
                .filter_map(|c| c.patch_id.clone())
                .collect(),
        }
    }

    fn has(&self, commit: &CommitFacts) -> bool {
        self.shas.contains(&commit.sha)
            || commit
                .patch_id
                .as_ref()
                .is_some_and(|id| self.patch_ids.contains(id))
    }
}

/// Whether `outer` holds `inner`'s commits (all, or at least half and at
/// least two) and has some of its own.
fn contains(outer: &Commits, inner: &Commits) -> bool {
    let total = inner.commits.len();
    let held = inner.commits.iter().filter(|c| outer.has(c)).count();
    let holds = held > 0 && (held == total || (held >= 2 && held * 2 >= total));
    holds && outer.commits.iter().any(|c| !inner.has(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_sharing_a_file_may_conflict_unless_one_is_stacked_on_the_other() {
        let change = |number: u64, commits: &[&str]| Facts {
            number,
            head: commits.last().unwrap().to_string(),
            commits: commits
                .iter()
                .map(|sha| crate::repo::CommitFacts {
                    sha: sha.to_string(),
                    merge: false,
                    patch_id: None,
                    additions: 1,
                    deletions: 1,
                    files: BTreeMap::new(),
                })
                .collect(),
            ..Default::default()
        };
        let files = |paths: &[&str]| paths.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let (moved, edited, apart) = (change(1, &["c1"]), change(2, &["c2"]), change(3, &["c3"]));
        // #4 is #1's commit again. #5 and #6 are stacked on #1, and so on
        // #4, which holds its commit: they share it with each other.
        let (copy, stacked, beside) = (
            change(4, &["c1"]),
            change(5, &["c1", "c5"]),
            change(6, &["c1", "c6"]),
        );
        // A renamed file is at both its paths.
        let (both, old, other, new) = (
            files(&["new.rs", "old.rs"]),
            files(&["old.rs"]),
            files(&["other.rs"]),
            files(&["new.rs"]),
        );
        assert_eq!(
            sharing_files(&[
                (&moved, &both),
                (&edited, &old),
                (&apart, &other),
                (&copy, &new),
                (&stacked, &new),
                (&beside, &both),
            ]),
            FilePairs {
                apart: vec![(1, 2), (2, 6)],
                sharing: vec![(1, 4), (5, 6)],
            }
        );
    }
    use crate::repo::FileFacts;

    fn commit(sha: &str, patch_id: Option<&str>) -> CommitFacts {
        CommitFacts {
            sha: sha.into(),
            merge: patch_id.is_none(),
            patch_id: patch_id.map(String::from),
            additions: 10,
            deletions: 1,
            // Merges have no files of their own.
            files: match patch_id {
                Some(_) => BTreeMap::from([(format!("{sha}.rs"), 11), ("lib.rs".into(), 1)]),
                None => BTreeMap::new(),
            },
        }
    }

    fn change(number: u64, commits: Vec<CommitFacts>) -> Facts {
        Facts {
            number,
            head: String::new(),
            base: String::new(),
            commits,
            files: Vec::new(),
        }
    }

    #[test]
    fn a_change_holding_most_of_another_is_stacked_on_it() {
        let facts = [
            change(1, vec![commit("a1", Some("p1")), commit("a2", Some("p2"))]),
            // Holds a1 by SHA and a2 rebased (same patch id), plus its own.
            change(
                2,
                vec![
                    commit("a1", Some("p1")),
                    commit("b2", Some("p2")),
                    commit("b3", Some("p3")),
                    commit("m", None),
                ],
            ),
            change(3, vec![commit("c1", Some("p9"))]),
        ];
        let stacks = stacks(&facts);
        assert_eq!(
            stacks,
            [Stack {
                number: 2,
                bases: vec![1],
                new_commits: 2,
                new_merges: 1,
                additions: 20,
                deletions: 2,
                // b2 is a1's rebase, so only b3 is its own.
                files: BTreeMap::from([("b3.rs".into(), 11), ("lib.rs".into(), 1)]),
            }]
        );
        assert_eq!(series(&stacks), [vec![1, 2]]);
    }

    #[test]
    fn a_base_that_moved_on_still_counts_if_most_is_held() {
        // The base gained a3 after the stack was cut; the stack has more
        // work of its own than the base has commits it lacks.
        let base = change(
            1,
            vec![
                commit("a1", Some("p1")),
                commit("a2", Some("p2")),
                commit("a3", Some("p3")),
            ],
        );
        let head = change(
            2,
            vec![
                commit("a1", Some("p1")),
                commit("a2", Some("p2")),
                commit("b1", Some("q1")),
                commit("b2", Some("q2")),
                commit("b3", Some("q3")),
            ],
        );
        let found = stacks(&[base.clone(), head]);
        assert_eq!(found[0].bases, [1]);
        assert_eq!(found[0].new_commits, 3);
        // With as little work of its own as the base gained, each holds
        // most of the other, and neither is called a stack.
        let even = change(
            2,
            vec![
                commit("a1", Some("p1")),
                commit("a2", Some("p2")),
                commit("b1", Some("q1")),
            ],
        );
        assert!(stacks(&[base, even]).is_empty());
    }

    #[test]
    fn one_shared_commit_of_two_is_not_enough() {
        // Both build on an unmerged commit `s`; neither holds the other's
        // work.
        let a = change(
            1,
            vec![
                commit("s", Some("ps")),
                commit("a1", Some("p1")),
                commit("a2", Some("p2")),
            ],
        );
        let b = change(2, vec![commit("s", Some("ps")), commit("b1", Some("q1"))]);
        assert!(stacks(&[a, b]).is_empty());
        // A one-commit base, held whole, is a stack.
        let c = change(3, vec![commit("x", Some("px"))]);
        let d = change(4, vec![commit("x", Some("px")), commit("y", Some("py"))]);
        assert_eq!(stacks(&[c, d])[0].bases, [3]);
    }

    #[test]
    fn changes_holding_each_other_only_share_history() {
        let a = change(
            1,
            vec![
                commit("s1", Some("p1")),
                commit("s2", Some("p2")),
                commit("a", Some("pa")),
            ],
        );
        let b = change(
            2,
            vec![
                commit("s1", Some("p1")),
                commit("s2", Some("p2")),
                commit("b", Some("pb")),
            ],
        );
        assert!(stacks(&[a, b]).is_empty());
        // The same commits twice: neither has work of its own.
        let c = change(3, vec![commit("x", Some("px"))]);
        let d = change(4, vec![commit("x", Some("px"))]);
        assert!(stacks(&[c, d]).is_empty());
    }

    #[test]
    fn a_base_of_a_base_is_not_a_direct_base() {
        let one = change(1, vec![commit("a", Some("pa"))]);
        let two = change(2, vec![commit("a", Some("pa")), commit("b", Some("pb"))]);
        let three = change(
            3,
            vec![
                commit("a", Some("pa")),
                commit("b", Some("pb")),
                commit("c", Some("pc")),
            ],
        );
        let found = stacks(&[one, two, three]);
        let three = found.iter().find(|s| s.number == 3).unwrap();
        assert_eq!(three.bases, [2]);
        // Its own work excludes the base's base too.
        assert_eq!(three.new_commits, 1);
        assert_eq!(series(&found), [vec![1, 2, 3]]);
    }

    /// A change with one commit of its own and one file.
    fn touching(number: u64, path: &str, items: &[&str], added: &[&str]) -> Facts {
        let sha = format!("c{number}");
        let mut facts = change(number, vec![commit(&sha, Some(&sha))]);
        facts.files.push(FileFacts {
            path: path.into(),
            items: items.iter().map(|i| i.to_string()).collect(),
            added_items: added.iter().map(|i| i.to_string()).collect(),
            ..FileFacts::default()
        });
        facts
    }

    fn at(path: &str, item: &str) -> FileItem {
        file_item(path, item)
    }

    fn works<'a>(facts: &'a [Facts], titles: &[&'a str]) -> Vec<Work<'a>> {
        facts
            .iter()
            .zip(titles)
            .map(|(facts, title)| Work {
                facts,
                title,
                closes: &[],
                declares: &[],
            })
            .collect()
    }

    #[test]
    fn a_change_declared_built_on_another_is_stacked_on_it() {
        // #2 holds 3 of #1's 4 commits and has 2 of its own, so each holds
        // most of the other: by commits alone, they only share history.
        let base = vec![
            commit("a1", Some("p1")),
            commit("a2", Some("p2")),
            commit("a3", Some("p3")),
            commit("a4", Some("p4")),
        ];
        let head: Vec<CommitFacts> = base[..3]
            .iter()
            .cloned()
            .chain([commit("b1", Some("q1")), commit("m", None)])
            .collect();
        let facts = [
            change(1, base),
            change(2, head),
            // #3 holds nothing of anyone's, nor #4; #5 holds #4's commit.
            change(3, vec![commit("c1", Some("r1"))]),
            change(4, vec![commit("d1", Some("s1"))]),
            change(
                5,
                vec![
                    commit("d1", Some("s1")),
                    commit("e1", Some("t1")),
                    commit("e2", Some("t2")),
                ],
            ),
        ];
        let refs: Vec<&Facts> = facts.iter().collect();
        assert_eq!(stacks(&facts).len(), 1);
        let titles = ["a", "b", "c", "d", "e"];
        assert_eq!(duplicates(&works(&facts, &titles))[0].pair, (1, 2));

        // #2 declares #1; #3 declares #2, #4 and #9, which isn't compared.
        // #4 declares itself, #3, which would close a cycle with #3's,
        // read first, and #5, which its commits say is stacked on #4.
        let declared = Declared::from([(2, vec![1]), (3, vec![2, 4, 9]), (4, vec![4, 3, 5])]);
        let found = stacks_of(&refs, &declared);
        let own = |number, bases: Vec<u64>, shas: &[&str], merges| Stack {
            number,
            bases,
            new_commits: shas.len(),
            new_merges: merges,
            additions: 10 * shas.len() as u64,
            deletions: shas.len() as u64,
            files: shas
                .iter()
                .filter(|sha| **sha != "m")
                .map(|sha| (format!("{sha}.rs"), 11))
                .chain([("lib.rs".to_string(), (shas.len() - merges) as u64)])
                .collect(),
        };
        assert_eq!(
            found,
            [
                // Its own commits are those #1 lacks.
                own(2, vec![1], &["b1", "m"], 1),
                // On #2 and #4 directly, and #1 through #2.
                own(3, vec![2, 4], &["c1"], 0),
                own(5, vec![4], &["e1", "e2"], 0),
            ]
        );
        assert_eq!(series(&found), [vec![1, 2, 3, 4, 5]]);

        // #7 and #8 each hold #1's first commit, and say they are built on
        // #6, which says it is built on #1: that commit is #1's work, not a
        // copy, once bases' bases count as theirs.
        let one: Vec<CommitFacts> = facts[0].commits.clone();
        let more = [
            facts[0].clone(),
            change(6, vec![commit("f1", Some("u1"))]),
            change(7, vec![one[0].clone(), commit("g1", Some("v1"))]),
            change(8, vec![one[0].clone(), commit("h1", Some("w1"))]),
        ];
        let mut built = works(&more, &["a", "f", "g", "h"]);
        let pairs = |works: &[Work]| -> Vec<(u64, u64)> {
            duplicates(works).iter().map(|d| d.pair).collect()
        };
        assert_eq!(pairs(&built), [(1, 7), (1, 8), (7, 8)]);
        built[1].declares = &[1];
        built[2].declares = &[6];
        built[3].declares = &[6];
        assert!(pairs(&built).is_empty());

        // Stacked, #1 and #2 are no longer the same work.
        let mut declaring = works(&facts, &titles);
        declaring[1].declares = &[1];
        assert!(duplicates(&declaring).is_empty());
    }

    #[test]
    fn changes_sharing_an_item_overlap() {
        let mut stacked = touching(4, "ops.rs", &["f"], &[]);
        stacked.commits.push(commit("c1", Some("c1")));
        let facts = [
            touching(2, "ops.rs", &["g", "h"], &[]),
            touching(1, "ops.rs", &["f", "g"], &[]),
            // The same file, another item.
            touching(3, "ops.rs", &["k"], &[]),
            // Holds #1's commit, so their shared item is that history.
            stacked,
        ];
        assert_eq!(
            overlaps(&facts),
            [Overlap {
                pair: (1, 2),
                items: vec![at("ops.rs", "g")],
            }]
        );
    }

    #[test]
    fn a_renamed_file_is_compared_at_both_its_paths() {
        // #4 moves old.rs to new.rs; #5 edits old.rs in place, and #6 adds
        // a new.rs of its own.
        let mut moved = touching(4, "new.rs", &["f"], &["f"]);
        moved.files[0].old_path = Some("old.rs".into());
        let mut facts = [
            moved,
            touching(5, "old.rs", &["f"], &["f"]),
            touching(6, "new.rs", &["f"], &["f"]),
        ];
        assert_eq!(
            overlaps(&facts),
            [
                Overlap {
                    pair: (4, 5),
                    items: vec![at("old.rs", "f")],
                },
                Overlap {
                    pair: (4, 6),
                    items: vec![at("new.rs", "f")],
                },
            ]
        );
        // The same item added at each path, and the same change in place.
        for file in facts[..2].iter_mut().map(|f| &mut f.files[0]) {
            file.change = Some("abc".into());
        }
        assert_eq!(
            duplicates(&works(&facts, &["moved", "edited", "added"])),
            [
                Duplicate {
                    pair: (4, 5),
                    evidence: vec![
                        Evidence::Adds(at("old.rs", "f")),
                        Evidence::SameChange("old.rs".into()),
                    ],
                },
                Duplicate {
                    pair: (4, 6),
                    evidence: vec![Evidence::Adds(at("new.rs", "f"))],
                },
            ]
        );
    }

    #[test]
    fn changes_stacked_on_one_base_are_not_copies_of_each_other() {
        // #2, #3 and #4 are each stacked on #1, so each holds its commits.
        let base = vec![commit("a1", Some("p1")), commit("a2", Some("p2"))];
        let on_base = |number, own: Vec<CommitFacts>| {
            change(number, base.iter().cloned().chain(own).collect())
        };
        let facts = [
            change(1, base.clone()),
            on_base(2, vec![commit("b", Some("pb")), commit("x", Some("px"))]),
            on_base(3, vec![commit("c", Some("pc"))]),
            // And #4 holds #2's `b` too, rebased.
            on_base(4, vec![commit("b2", Some("pb")), commit("d", Some("pd"))]),
        ];
        let found = stacks(&facts);
        assert_eq!(found.len(), 3);
        assert!(found.iter().all(|stack| stack.bases == [1]), "{found:?}");
        assert_eq!(
            duplicates(&works(&facts, &["a", "b", "c", "d"])),
            [Duplicate {
                pair: (2, 4),
                evidence: vec![Evidence::SharedCommits(1)],
            }]
        );
    }

    #[test]
    fn duplicates_are_found_within_each_group() {
        // #2 and #3 hold #1's commits, each with its own: stacked on #1,
        // they are no copies of each other. Without #1, as on another
        // branch, they hold the same commits.
        let base = vec![commit("a1", Some("p1")), commit("a2", Some("p2"))];
        let on_base = |number, own: Vec<CommitFacts>| {
            change(number, base.iter().cloned().chain(own).collect())
        };
        let facts = [
            change(1, base.clone()),
            on_base(2, vec![commit("b", Some("pb"))]),
            on_base(3, vec![commit("c", Some("pc"))]),
        ];
        let stacked = works(&facts, &["a", "b", "c"]);
        assert_eq!(duplicates(&stacked), []);
        assert_eq!(duplicates_by(&stacked, |_| ()), []);
        assert_eq!(
            duplicates_by(&stacked, |n| n == 1),
            [Duplicate {
                pair: (2, 3),
                evidence: vec![Evidence::SharedCommits(2)],
            }]
        );
        // Each by itself, none is the same work as another.
        assert_eq!(duplicates_by(&stacked, |n| n), []);
        // Two groups' duplicates, in number order, not the groups'.
        let facts = [
            change(4, vec![commit("s", Some("ps")), commit("d4", Some("p4"))]),
            change(5, vec![commit("s", Some("ps")), commit("d5", Some("p5"))]),
            change(6, vec![commit("t", Some("pt")), commit("d6", Some("p6"))]),
            change(7, vec![commit("t", Some("pt")), commit("d7", Some("p7"))]),
        ];
        let two = works(&facts, &["d", "e", "f", "g"]);
        let pairs: Vec<(u64, u64)> = duplicates_by(&two, |n| n < 6)
            .iter()
            .map(|duplicate| duplicate.pair)
            .collect();
        assert_eq!(pairs, [(4, 5), (6, 7)]);
    }

    #[test]
    fn the_same_issue_item_or_file_change_is_a_duplicate() {
        let issue = ItemRef {
            repo: "o/n".into(),
            number: 9,
        };
        let mut facts = vec![
            touching(1, "a.rs", &["x"], &["x"]),
            touching(2, "a.rs", &["x"], &["x"]),
            touching(3, "README.md", &[], &[]),
            touching(4, "README.md", &[], &[]),
            touching(5, "b.rs", &["y"], &[]),
            touching(6, "c.rs", &["z"], &[]),
        ];
        for facts in &mut facts[2..4] {
            facts.files[0].change = Some("abc".into());
        }
        // Editing the same item is an overlap, not a duplicate.
        facts[5].files[0].path = "b.rs".into();
        facts[5].files[0].items = ["y".to_string()].into();
        let closes = std::slice::from_ref(&issue);
        let mut works = works(&facts, &["one", "two", "three", "four", "five", "six"]);
        works[0].closes = closes;
        works[4].closes = closes;
        let found = duplicates(&works);
        assert_eq!(
            found,
            [
                Duplicate {
                    pair: (1, 2),
                    evidence: vec![Evidence::Adds(at("a.rs", "x"))],
                },
                Duplicate {
                    pair: (1, 5),
                    evidence: vec![Evidence::Closes(issue.clone())],
                },
                Duplicate {
                    pair: (3, 4),
                    evidence: vec![Evidence::SameChange("README.md".into())],
                },
            ]
        );
        assert_eq!(clusters(&found), [vec![1, 2, 5], vec![3, 4]]);
        assert_eq!(overlaps(&facts).len(), 2);
    }

    #[test]
    fn alike_titles_count_only_over_a_rare_item() {
        let mut facts = vec![
            touching(1, "qwen3.rs", &["mask"], &[]),
            touching(2, "qwen3.rs", &["mask"], &[]),
        ];
        let mut titles = vec![
            "Fix Qwen3 causal mask for batch size > 1",
            "Fix the causal mask of Qwen3 when batch_size > 1",
        ];
        // Template titles, over an item five changes edit.
        for number in 3..8 {
            facts.push(touching(number, "eval.rs", &["simple_eval"], &[]));
        }
        titles.extend([
            "candle-onnx: Implement LRN operator",
            "candle-onnx: Implement EyeLike operator",
            "candle-onnx: Implement Pad operator",
            "candle-onnx: Implement Mod operator",
            "Add Gemma 4",
        ]);
        let found = duplicates(&works(&facts, &titles));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].pair, (1, 2));
        let Evidence::Title { similarity, items } = &found[0].evidence[0] else {
            panic!("{found:?}");
        };
        assert!(*similarity >= TITLE_SIMILARITY);
        assert_eq!(items, &[at("qwen3.rs", "mask")]);

        // With one change fewer editing it, the item is rare, and the
        // template titles are alike enough.
        facts.pop();
        titles.pop();
        assert!(duplicates(&works(&facts, &titles)).len() > 1);
    }

    #[test]
    fn the_same_commits_without_a_stack_are_a_duplicate() {
        // A one-commit fix submitted twice: the same patch, another SHA.
        let one = touching(1, "ops.rs", &["f"], &[]);
        let mut two = touching(2, "ops.rs", &["f"], &[]);
        two.commits[0].patch_id = Some("c1".into());
        // #3 is stacked on both, and #4 on #3.
        let mut three = touching(3, "ops.rs", &["f"], &[]);
        three.commits.insert(0, commit("c1", Some("c1")));
        let mut four = touching(4, "ops.rs", &["f"], &[]);
        four.commits.splice(0..0, three.commits.clone());
        let facts = [one, two, three, four];
        let found = duplicates(&works(&facts, &["a", "b", "c", "d"]));
        assert_eq!(
            found,
            [Duplicate {
                pair: (1, 2),
                evidence: vec![Evidence::SharedCommits(1)],
            }]
        );
        // The same commits merge cleanly, so they overlap nothing.
        assert!(overlaps(&facts).is_empty());
        let stacked = stacked_pairs(&facts.iter().collect::<Vec<_>>(), &Declared::new());
        assert!(stacked.contains(&(1, 4)) && stacked.contains(&(3, 4)));
    }

    #[test]
    fn two_changes_alone_can_have_alike_titles() {
        // Every word the titles share is in every title compared.
        let facts = [
            touching(1, "qwen3.rs", &["mask"], &[]),
            touching(2, "qwen3.rs", &["mask"], &[]),
        ];
        let title = "Fix Qwen3 causal mask for batch size > 1";
        let found = duplicates(&works(&facts, &[title, title]));
        let [
            Duplicate {
                pair: (1, 2),
                evidence,
            },
        ] = &found[..]
        else {
            panic!("{found:?}");
        };
        let [Evidence::Title { similarity, .. }] = &evidence[..] else {
            panic!("{evidence:?}");
        };
        assert!((similarity - 1.0).abs() < 1e-9, "{similarity}");
    }

    #[test]
    fn title_words_are_lowercase_and_longer_than_one() {
        let words = title_words("Fix Qwen3 mask (#3582) for batch_size > 1");
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        assert_eq!(
            words,
            ["3582", "batch", "fix", "for", "mask", "qwen3", "size"]
        );
    }
}
