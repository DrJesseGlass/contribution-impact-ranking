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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::classify::Classifier;
use crate::config;
use crate::items::{self, Module, Unit, Units};
use crate::local::parallel;
use crate::repo::{Facts, WorkClone};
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
                // A file it renames is a copy's by the name it had.
                for path in std::iter::once(&file.path).chain(&file.old_path) {
                    for item in &file.items {
                        editing
                            .entry((path.as_str(), item.as_str()))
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
                .filter_map(|c| editing.get(&(c.file.as_str(), c.item.as_str())))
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
/// file `settings.skip` names.
pub fn read(
    work: &WorkClone,
    rev: &str,
    classifier: &Classifier,
    scorer: &Scorer,
    settings: &config::Repeats,
) -> Result<Repeats> {
    let paths: Vec<&str> = classifier
        .tree()
        .entries()
        .filter(|path| parser(path).is_some())
        .filter(|path| {
            !scorer
                .classes_of(path)
                .any(|class| settings.skip.iter().any(|s| s == class))
        })
        .collect();
    let blobs = work.files(rev, &paths)?;
    let files: Vec<(String, String)> = paths
        .iter()
        .zip(blobs)
        .filter_map(|(path, blob)| {
            Some((
                path.to_string(),
                String::from_utf8_lossy(&blob?).into_owned(),
            ))
        })
        .collect();
    find(&files, settings, |path| {
        classifier
            .endpoint_of(path)
            .map(|(_, endpoint)| endpoint.to_string())
    })
}

/// Reads a file's items with their tokens, and the modules it declares in
/// other files, or `None` if it doesn't parse.
type Parser = fn(&str) -> Option<Units>;

/// The parser for a file, by its extension.
fn parser(path: &str) -> Option<Parser> {
    path.ends_with(".rs").then_some(items::units)
}

/// The files of test modules declared in `files`, and of the modules
/// those declare, and so on.
fn test_files<'a>(
    files: &'a [(String, String)],
    parsed: &[Option<Option<Units>>],
) -> HashSet<&'a str> {
    let index: HashMap<&str, usize> = files
        .iter()
        .enumerate()
        .map(|(i, (path, _))| (path.as_str(), i))
        .collect();
    let modules = |i: usize| match &parsed[i] {
        Some(Some(units)) => units.modules.as_slice(),
        _ => &[],
    };
    let mut declared: Vec<String> = files
        .iter()
        .enumerate()
        .flat_map(|(i, (path, _))| {
            modules(i)
                .iter()
                .filter(|m| m.test)
                .flat_map(move |m| module_files(path, m))
        })
        .collect();
    let mut tests = HashSet::new();
    let mut next = Vec::new();
    loop {
        for path in declared.drain(..) {
            if let Some(&i) = index.get(path.as_str())
                && tests.insert(files[i].0.as_str())
            {
                next.push(i);
            }
        }
        let Some(i) = next.pop() else {
            return tests;
        };
        declared.extend(modules(i).iter().flat_map(|m| module_files(&files[i].0, m)));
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

/// The repeated code in `files`, `(path, source)`; `endpoint` gives the
/// end point a path is in.
pub fn find(
    files: &[(String, String)],
    settings: &config::Repeats,
    endpoint: impl Fn(&str) -> Option<String>,
) -> Result<Repeats> {
    // For each file, none if no parser reads it, else its items if it
    // parses.
    let parsed = parallel(files, |(path, source)| {
        Ok(parser(path).map(|parse| parse(source)))
    })?;
    let tests = test_files(files, &parsed);
    let mut read = 0;
    let mut unparsed = Vec::new();
    // Each item compared, with the file it is in, and its sequences.
    let mut units: Vec<(usize, Unit)> = Vec::new();
    let mut sets: Vec<Vec<u64>> = Vec::new();
    // As many sequences as `min_tokens` tokens make, none repeated.
    let least = settings.min_tokens.max(SEQUENCE) + 1 - SEQUENCE;
    for (i, units_of) in parsed.into_iter().enumerate() {
        if tests.contains(files[i].0.as_str()) {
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
    let file = |i: usize| units[i].0;
    let pairs: Vec<(usize, usize, f64)> = similar_pairs(&sets, settings.similarity)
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
    let mut pieces: BTreeMap<String, Vec<Family>> = BTreeMap::new();
    for indices in members.into_values() {
        let owner = most_common(indices.iter().map(|&i| units[i].1.owner.as_str())).to_string();
        let mut copies: Vec<CodeCopy> = indices
            .iter()
            .map(|&i| {
                let (f, unit) = &units[i];
                let path = &files[*f].0;
                CodeCopy {
                    file: path.clone(),
                    item: unit.path.clone(),
                    start: unit.start,
                    end: unit.end,
                    tokens: unit.tokens.len(),
                    similarity: rounded(best[i]),
                    endpoint: endpoint(path),
                }
            })
            .collect();
        copies.sort_by(|a, b| {
            (a.endpoint.is_some(), &a.file, a.start).cmp(&(b.endpoint.is_some(), &b.file, b.start))
        });
        pieces.entry(owner).or_default().push(Family {
            copies,
            changes: Vec::new(),
        });
    }
    let mut pieces: Vec<Piece> = pieces
        .into_iter()
        .map(|(name, mut families)| {
            families.sort_by(|a, b| {
                b.replaced()
                    .cmp(&a.replaced())
                    .then_with(|| a.name().cmp(b.name()))
            });
            Piece { name, families }
        })
        .collect();
    pieces.sort_by(|a, b| b.replaced().cmp(&a.replaced()).then(a.name.cmp(&b.name)));
    Ok(Repeats {
        settings: settings.clone(),
        files: read,
        unparsed,
        items: units.len(),
        pieces,
        error: None,
    })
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

/// Each pair of sets, by index, lower first, whose Jaccard similarity is
/// at least `threshold`, with it. Sets are sorted and distinct.
fn similar_pairs(sets: &[Vec<u64>], threshold: f64) -> Vec<(usize, usize, f64)> {
    let mut frequency: HashMap<u64, usize> = HashMap::new();
    for set in sets {
        for &h in set {
            *frequency.entry(h).or_default() += 1;
        }
    }
    // The prefix of each set, rarest first, and the sets each holds.
    let mut index: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, set) in sets.iter().enumerate() {
        let mut rarest = set.clone();
        rarest.sort_by_key(|h| (frequency[h], *h));
        let n = set.len();
        // A product that is whole can come out a little over (0.55 x 100
        // is 55.000000000000014), and rounded up it would make the prefix
        // one too short.
        let least = (threshold * n as f64 - 1e-9).ceil() as usize;
        let prefix = n + 1 - least.clamp(1, n.max(1));
        for &h in rarest.iter().take(prefix) {
            index.entry(h).or_default().push(i);
        }
    }
    let mut candidates: Vec<(usize, usize)> = index
        .values()
        .flat_map(|holders| {
            holders.iter().enumerate().flat_map(move |(k, &a)| {
                holders[k + 1..].iter().map(move |&b| (a.min(b), a.max(b)))
            })
        })
        .collect();
    candidates.sort_unstable();
    candidates.dedup();
    candidates
        .into_iter()
        .filter_map(|(a, b)| {
            let similarity = jaccard(&sets[a], &sets[b]);
            (similarity >= threshold).then_some((a, b, similarity))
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
            let found = similar_pairs(&sets, threshold);
            assert!(all.len() >= 5, "{threshold}: only {} pairs", all.len());
            assert_eq!(found, all, "at {threshold}");
        }
        // Alike by just the threshold, whose product with the size comes
        // out over 55: 55 of 100, the 45 only the larger has its rarest.
        let large: Vec<u64> = (0..100).collect();
        let small: Vec<u64> = (45..100).collect();
        assert_eq!(similar_pairs(&[large, small], 0.55), [(0, 1, 0.55)]);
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
        let found = find(&files, &settings, |path| {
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
        let found = find(&files, &strict, |_| None).unwrap();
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
        write(&root, "models/a.rs", &rotate_half("xs"));
        write(&root, "models/b.rs", &rotate_half("q"));
        write(&root, "nn/rotary.rs", &rotate_half("x"));
        // An example's copy is skipped, though as a test it weighs less
        // than as an example, and a file no parser reads isn't read.
        write(&root, "examples/tests/rope.rs", &rotate_half("t"));
        write(&root, "README.md", &rotate_half("md"));
        let rev = commit(&root, "base");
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
        let found = read(&work, &rev, &classifier, &scorer, &config.repeats).unwrap();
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
                "mod helpers;\n".to_string() + &rotate_half("t"),
            ),
            ("src/tests/helpers.rs", rotate_half("h")),
        ]
        .into_iter()
        .map(|(path, source)| (path.to_string(), source))
        .collect();
        let settings = config::Repeats {
            min_tokens: 30,
            ..Default::default()
        };
        let found = find(&files, &settings, |_| None).unwrap();
        assert_eq!(found.files, 3);
        let copies: Vec<&str> = found
            .families()
            .flat_map(|f| &f.copies)
            .map(|c| c.file.as_str())
            .collect();
        assert_eq!(copies, ["src/ops.rs", "src/other.rs"]);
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
        let mut found = find(&files, &settings, |path| Some(path.to_string())).unwrap();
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
}
