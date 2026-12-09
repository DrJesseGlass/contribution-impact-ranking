//! The function-level code graph, level L2 of the design: each Rust item at
//! the revision, as [`items::nodes`] reads it, and the items it refers to,
//! found by name. A change's blast radius is the end points whose code
//! refers to an item it edits, directly or through other items.
//!
//! Names are resolved as Rust resolves them, approximately. The crates
//! (L1) come from each `Cargo.toml` at the revision: a crate refers to the
//! crates of the workspace it depends on by path (or through
//! `[workspace.dependencies]`), by the name it gives them. A file's module
//! is its path in its crate (`src/models/llama.rs` is `models::llama`), and
//! an example's, a test's or a bench's is its path in that target. A path
//! (`candle_nn::rotary_emb::rope`, `RotaryEmbedding::new`, `Linear`) names
//! an item of its own file, or one its file imports, or one in a crate or
//! module it names, following the `use`s of that module's file
//! (re-exports, `pub use tensor::Tensor`). A name found no other way names
//! the one item of that name in the crate, if one file holds it: a macro
//! exported at the crate's root, or one brought in by a glob.
//!
//! A method call (`.forward(`) doesn't say its type, so it names the
//! methods of that name of the types in the item's scope: the types it
//! names, those the fields of its own type name (`self.linear.forward(xs)`),
//! those the signatures of the functions it calls name (`let (model, _) =
//! args.build()?; model.forward(..)`, or the `Tensor` that `Func::new`
//! hands the closure it is given), each followed again; the types a type
//! alias stands for; and the traits those types implement, for their
//! default methods. A method refers to its type and to its declaration in
//! its trait, so a change to a type or a trait's method reaches what uses
//! its methods. An item with a type in its scope that calls a trait's
//! method, or calls code that does, refers to that type's impl of it:
//! `xs.apply(&self.fc)` calls `Tensor::apply`, which calls
//! `Module::forward`, so `fc`'s. A trait's name, as a bound, refers only
//! to the methods the item calls.
//!
//! A change reaches what refers to what it edits, and so on, but a type or
//! a trait's declaration reached that way passes nothing on: what holds a
//! type, or names it, runs none of its code. An edited type reaches what
//! names it, its methods, and through them their callers.
//!
//! What is missed: methods of a type nothing in the item's scope says,
//! code a macro generates other than its first name, blanket impls
//! (`impl<M: Module> ModuleT for M`), `#[path]` modules, and what `cfg`
//! leaves out, as every item is read. What is too much: every method of a
//! name a type in scope has counts as called (`self.mlp.forward` calls
//! the `forward` of each field's type), and every path the code has
//! counts, whatever the config: a norm's fallback a model never takes.
//! Tests aren't followed: a test calls code, but nothing calls a test.
//!
//! A tree with a lakefile at its root is Lean's: its graph is of modules
//! and their imports instead (level L1), from [`leangraph`], with the
//! target's tests (`[size.tests]`) left out.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::classify::Classifier;
use crate::items::{self, Import, Node, Nodes, Ref};
use crate::leangraph;
use crate::local::parallel;
use crate::repo::{Facts, WorkClone};
use crate::scores::Scorer;

/// The code graph at a revision, as a report shows it: its size, and each
/// open change's blast radius.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CodeGraph {
    /// What its items are.
    #[serde(default, skip_serializing_if = "Language::is_rust")]
    pub language: Language,
    /// Rust files of the workspace's crates read, or Lean's modules.
    pub files: usize,
    /// Of those, the ones that don't parse.
    pub unparsed: Vec<String>,
    /// Items, outside tests; or Lean's modules.
    pub items: usize,
    /// References between items found; or imports between modules, each
    /// once per module.
    pub edges: usize,
    /// References written outside tests, paths and method calls, each once
    /// per item, and how many name an item of the workspace: the rest name
    /// the standard library's or other crates'. For Lean, the imports the
    /// headers write, and how many name a module of the repository: the
    /// rest name other packages'.
    pub references: usize,
    pub resolved: usize,
    /// Why the code couldn't be read, if it couldn't: the report goes on
    /// without blast radius.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The items on the ways changes reach end points, which their ways
    /// index.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    /// Each change's blast radius, by number; changes that edit no item the
    /// revision has are left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<Radius>,
}

/// The language a graph is of, which says what its items are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    /// Rust's items, and the items their code names (L2).
    #[default]
    Rust,
    /// Lean's modules, and the modules each imports (L1).
    Lean,
}

impl Language {
    fn is_rust(&self) -> bool {
        *self == Language::Rust
    }
}

/// The end points a change reaches through references to the items it
/// edits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Radius {
    pub number: u64,
    /// Items it edits that the revision has, or modules.
    pub edited: usize,
    /// By kind and end point, the way it is reached, in
    /// [`CodeGraph::steps`]: from an item the change edits to the first
    /// item reached in it, each used by the next. The end points the
    /// change's own files are in are left out.
    pub reached: BTreeMap<String, BTreeMap<String, Vec<usize>>>,
    /// Lean only: the modules that import those it edits, directly or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub downstream: Option<usize>,
}

/// An item, by its file and its path there, as [`items`] names it; or a
/// module, by its file and name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub file: String,
    pub item: String,
}

impl Radius {
    /// The end points of `kind` reached.
    pub fn of_kind(&self, kind: &str) -> impl Iterator<Item = &str> {
        self.reached
            .get(kind)
            .into_iter()
            .flat_map(|r| r.keys().map(String::as_str))
    }
}

impl CodeGraph {
    pub fn failed(error: String) -> CodeGraph {
        CodeGraph {
            error: Some(error),
            ..Default::default()
        }
    }

    /// A change's blast radius, if it edits an item the revision has.
    pub fn of(&self, number: u64) -> Option<&Radius> {
        self.changes.iter().find(|r| r.number == number)
    }

    /// Keeps the radii of the changes `keep` holds, and only the steps
    /// their ways take.
    pub fn keep(&mut self, keep: impl Fn(u64) -> bool) {
        self.changes.retain(|r| keep(r.number));
        let mut at: HashMap<usize, usize> = HashMap::new();
        let mut steps = Vec::new();
        for radius in &mut self.changes {
            for way in radius
                .reached
                .values_mut()
                .flat_map(|points| points.values_mut())
            {
                for step in way {
                    *step = *at.entry(*step).or_insert_with(|| {
                        steps.push(self.steps[*step].clone());
                        steps.len() - 1
                    });
                }
            }
        }
        self.steps = steps;
    }
}

/// The files at a tree's root that make it a Lake package, Lean's.
const LAKEFILES: [&str; 2] = ["lakefile.lean", "lakefile.toml"];

/// The code graph at `rev`, a commit in `work` whose tree the classifier
/// holds, with the blast radius of each of `facts`' changes: Lean's when
/// the tree has a lakefile at its root, without the files `scorer` takes as
/// tests, and Rust's otherwise.
pub fn read(
    work: &WorkClone,
    rev: &str,
    classifier: &Classifier,
    scorer: &Scorer,
    facts: &[Facts],
) -> Result<CodeGraph> {
    let tree = classifier.tree();
    let lean = LAKEFILES.iter().any(|file| tree.contains(file));
    let paths: Vec<&str> = tree
        .entries()
        .filter(|path| match lean {
            true => path.ends_with(".lean"),
            false => path.ends_with(".rs") || path.ends_with("Cargo.toml"),
        })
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
            .map(|(kind, endpoint)| (kind.to_string(), endpoint.to_string()))
    };
    if lean {
        let test = |path: &str| scorer.is_test(path);
        return Ok(leangraph::build(&files, &endpoint, &test, facts));
    }
    build(&files, &endpoint, facts)
}

/// The code graph of `files`, `(path, contents)`: the Rust files and the
/// `Cargo.toml`s of a tree, with the blast radius of each of `facts`'
/// changes in the end points `endpoint` places files in, `(kind, end
/// point)`.
pub fn build(
    files: &[(String, String)],
    endpoint: &dyn Fn(&str) -> Option<(String, String)>,
    facts: &[Facts],
) -> Result<CodeGraph> {
    let graph = Graph::build(files)?;
    let points: Vec<Option<(String, String)>> = graph
        .files
        .iter()
        .map(|file| endpoint(&file.path))
        .collect();
    let mut out = graph.summary();
    let mut steps: HashMap<usize, usize> = HashMap::new();
    let mut facts: Vec<&Facts> = facts.iter().collect();
    facts.sort_by_key(|f| f.number);
    for facts in facts {
        let Some((edited, ways)) = graph.radius(facts, endpoint, &points) else {
            continue;
        };
        let mut reached: BTreeMap<String, BTreeMap<String, Vec<usize>>> = BTreeMap::new();
        for ((kind, point), way) in ways {
            let way = way
                .into_iter()
                .map(|id| {
                    *steps.entry(id).or_insert_with(|| {
                        out.steps.push(Step {
                            file: graph.files[graph.node_file[id]].path.clone(),
                            item: graph.nodes[id].path.clone(),
                        });
                        out.steps.len() - 1
                    })
                })
                .collect();
            reached.entry(kind).or_default().insert(point, way);
        }
        out.changes.push(Radius {
            number: facts.number,
            edited,
            reached,
            downstream: None,
        });
    }
    Ok(out)
}

fn text(blob: Vec<u8>) -> String {
    String::from_utf8(blob).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// A crate of the workspace: its directory, the name its code is used by,
/// and the crates of the workspace it depends on, by the names it uses.
#[derive(Debug, Default)]
struct Package {
    dir: String,
    lib: String,
    deps: Vec<(String, String)>,
}

/// A crate's library or binary (`src`), or one of its examples, tests or
/// benches: what `crate::` names.
#[derive(Debug)]
struct Target {
    package: usize,
}

#[derive(Debug)]
struct File {
    path: String,
    target: usize,
    module: Vec<String>,
    nodes: Vec<usize>,
    imports: Vec<Import>,
}

/// A type, by the file that defines it and its name.
type TypeKey = (usize, String);

/// The code graph: items, and for each, the items that refer to it.
pub struct Graph {
    files: Vec<File>,
    nodes: Vec<Node>,
    node_file: Vec<usize>,
    targets: Vec<Target>,
    packages: Vec<Package>,
    /// The library target of each package, if it has one.
    libs: Vec<Option<usize>>,
    /// Per target, the names of the crates its code can use, to their
    /// library targets.
    crates: Vec<HashMap<String, usize>>,
    modules: HashMap<(usize, Vec<String>), Vec<usize>>,
    /// Per target and name, its items outside tests: a free item by its
    /// name, a method by its type's and its own.
    names: HashMap<(usize, String), Vec<usize>>,
    /// Methods by name.
    methods: HashMap<String, Vec<usize>>,
    /// Per method of an impl, the types its owner's name names.
    owners: Vec<Vec<usize>>,
    /// Per member of a trait's impl, the trait.
    traits: Vec<Vec<TypeKey>>,
    /// Members of traits' impls, by their type.
    impls: HashMap<TypeKey, Vec<usize>>,
    /// Per item, the items its paths name.
    named: Vec<Vec<usize>>,
    /// Per function, the items its signature names.
    signatures: Vec<Vec<usize>>,
    by_path: HashMap<(String, String), Vec<usize>>,
    dependents: Vec<Vec<usize>>,
    references: usize,
    resolved: usize,
    unparsed: Vec<String>,
}

/// An end point reached, `(kind, end point)`, and the items on the way
/// to it, from one a change edits.
type Way = ((String, String), Vec<usize>);

/// How many times the types the signatures of an item's callees name are
/// added to its scope, for the calls on what they return.
const ROUNDS: usize = 4;

/// How deep a name is followed through imports and re-exports.
const DEPTH: usize = 6;

/// The paths followed so far in resolving one, by file, so that imports
/// that lead back to each other end.
type Seen = HashSet<(usize, Vec<String>)>;

impl Graph {
    /// The graph of `files`, `(path, contents)`: the Rust files and the
    /// `Cargo.toml`s of a tree.
    pub fn build(files: &[(String, String)]) -> Result<Graph> {
        let packages = packages(files);
        let rust: Vec<&(String, String)> = files
            .iter()
            .filter(|(path, _)| path.ends_with(".rs"))
            .filter(|(path, _)| package_of(&packages, path).is_some())
            .collect();
        let parsed = parallel(&rust, |(_, source)| Ok(items::nodes(source)))?;
        // The files of test modules declared elsewhere (`#[cfg(test)] mod
        // tests;`), and of the modules they declare, are tests too.
        let paths: Vec<&str> = rust.iter().map(|(path, _)| path.as_str()).collect();
        let modules: Vec<&[items::Module]> = parsed
            .iter()
            .map(|nodes| nodes.as_ref().map_or(&[][..], |n| n.modules.as_slice()))
            .collect();
        let tests = items::test_files(&paths, &modules, &|_| false);

        let mut graph = Graph {
            files: Vec::new(),
            nodes: Vec::new(),
            node_file: Vec::new(),
            targets: Vec::new(),
            libs: vec![None; packages.len()],
            crates: Vec::new(),
            packages,
            modules: HashMap::new(),
            names: HashMap::new(),
            methods: HashMap::new(),
            owners: Vec::new(),
            traits: Vec::new(),
            impls: HashMap::new(),
            named: Vec::new(),
            signatures: Vec::new(),
            by_path: HashMap::new(),
            dependents: Vec::new(),
            references: 0,
            resolved: 0,
            unparsed: Vec::new(),
        };
        let mut target_of: HashMap<(usize, String), usize> = HashMap::new();
        for (&(path, _), nodes) in rust.iter().zip(parsed) {
            let Some(Nodes {
                mut items, imports, ..
            }) = nodes
            else {
                graph.unparsed.push(path.clone());
                continue;
            };
            if tests.contains(path.as_str()) {
                for node in &mut items {
                    node.test = true;
                }
            }
            let package = package_of(&graph.packages, path).expect("filtered");
            let dir = &graph.packages[package].dir;
            let within = if dir.is_empty() {
                path.as_str()
            } else {
                &path[dir.len() + 1..]
            };
            let (root, module) = place(within);
            let target = *target_of.entry((package, root.clone())).or_insert_with(|| {
                graph.targets.push(Target { package });
                graph.targets.len() - 1
            });
            if root == "src" {
                graph.libs[package] = Some(target);
            }
            let file = graph.files.len();
            graph
                .modules
                .entry((target, module.clone()))
                .or_default()
                .push(file);
            let mut ids = Vec::new();
            for node in items {
                let id = graph.nodes.len();
                graph
                    .by_path
                    .entry((path.clone(), node.path.clone()))
                    .or_default()
                    .push(id);
                if !node.test {
                    let key = if node.owner == node.name {
                        node.name.clone()
                    } else {
                        graph.methods.entry(node.name.clone()).or_default().push(id);
                        format!("{}::{}", node.owner, node.name)
                    };
                    graph.names.entry((target, key)).or_default().push(id);
                }
                graph.nodes.push(node);
                graph.node_file.push(file);
                ids.push(id);
            }
            graph.files.push(File {
                path: path.clone(),
                target,
                module,
                nodes: ids,
                imports,
            });
        }
        // The crates each target can use: those its package depends on,
        // and its package's library, by the names its code uses.
        graph.crates = graph
            .targets
            .iter()
            .map(|target| {
                let package = &graph.packages[target.package];
                let mut crates = HashMap::new();
                if let Some(lib) = graph.libs[target.package] {
                    crates.insert(package.lib.clone(), lib);
                }
                for (name, dir) in &package.deps {
                    let lib = graph
                        .packages
                        .iter()
                        .position(|p| &p.dir == dir)
                        .and_then(|p| graph.libs[p]);
                    if let Some(lib) = lib {
                        crates.insert(name.clone(), lib);
                    }
                }
                crates
            })
            .collect();

        // The types each method of an impl belongs to.
        let ids: Vec<usize> = (0..graph.nodes.len()).collect();
        graph.owners = parallel(&ids, |&id| {
            let node = &graph.nodes[id];
            if node.owner == node.name || node.test || node.in_trait {
                return Ok(Vec::new());
            }
            let file = graph.node_file[id];
            let found = graph.resolve(file, std::slice::from_ref(&node.owner), 0, &mut Seen::new());
            Ok(found
                .into_iter()
                .filter(|&r| {
                    let ty = &graph.nodes[r];
                    ty.owner == ty.name && ty.name == node.owner
                })
                .collect())
        })?;

        // The trait each member of an impl implements.
        graph.traits = parallel(&ids, |&id| {
            let node = &graph.nodes[id];
            let Some(path) = node.implements.as_ref().filter(|_| !node.test) else {
                return Ok(Vec::new());
            };
            let file = graph.node_file[id];
            let found = graph.resolve(file, path, 0, &mut Seen::new());
            let mut keys: Vec<TypeKey> = found
                .into_iter()
                .filter(|&r| graph.nodes[r].in_trait)
                .flat_map(|r| graph.keys(r))
                .collect();
            keys.sort();
            keys.dedup();
            Ok(keys)
        })?;
        for id in 0..graph.nodes.len() {
            if !graph.traits[id].is_empty() {
                for key in graph.keys(id) {
                    graph.impls.entry(key).or_default().push(id);
                }
            }
        }

        // What each item's paths name, then what its method calls do.
        let files: Vec<usize> = (0..graph.files.len()).collect();
        let named = parallel(&files, |&file| Ok(graph.paths_of(file)))?;
        graph.named = vec![Vec::new(); graph.nodes.len()];
        graph.signatures = vec![Vec::new(); graph.nodes.len()];
        for (found, total, resolved) in named {
            graph.references += total;
            graph.resolved += resolved;
            for (id, to, signature) in found {
                graph.named[id] = to;
                graph.signatures[id] = signature;
            }
        }
        let calls = parallel(&files, |&file| Ok(graph.calls_of(file)))?;
        let mut dependents = vec![Vec::new(); graph.nodes.len()];
        for (from, to) in graph.named.iter().enumerate() {
            for &to in to {
                if graph.uses(from, to) {
                    dependents[to].push(from);
                }
            }
        }
        for (edges, total, resolved) in calls {
            graph.references += total;
            graph.resolved += resolved;
            for (from, to) in edges {
                dependents[to].push(from);
            }
        }
        for list in &mut dependents {
            list.sort_unstable();
            list.dedup();
        }
        graph.dependents = dependents;
        Ok(graph)
    }

    /// Whether an item uses what one of its paths names. A trait's name
    /// names its items, for the methods the item calls on the types it
    /// bounds; of them, the item uses those it calls, by a method call
    /// or a path (`Module::forward(..)`, an impl's own declaration).
    fn uses(&self, from: usize, to: usize) -> bool {
        let declared = &self.nodes[to];
        if !declared.in_trait {
            return true;
        }
        self.nodes[from].refs.iter().any(|r| match r {
            Ref::Method(name) => *name == declared.name,
            Ref::Path(segments) => segments.last() == Some(&declared.name),
        })
    }

    fn summary(&self) -> CodeGraph {
        CodeGraph {
            language: Language::Rust,
            files: self.files.len() + self.unparsed.len(),
            unparsed: self.unparsed.clone(),
            items: self.nodes.iter().filter(|n| !n.test).count(),
            edges: self.dependents.iter().map(Vec::len).sum(),
            references: self.references,
            resolved: self.resolved,
            error: None,
            steps: Vec::new(),
            changes: Vec::new(),
        }
    }

    /// The types of an item: a method's, else its own.
    fn keys(&self, id: usize) -> Vec<TypeKey> {
        let node = &self.nodes[id];
        if node.owner == node.name || node.in_trait {
            return vec![(self.node_file[id], node.owner.clone())];
        }
        self.owners[id]
            .iter()
            .map(|&ty| (self.node_file[ty], self.nodes[ty].owner.clone()))
            .collect()
    }

    /// The types an item in scope brings with it: its own, and for a type
    /// alias, those it stands for (`StorageRef` is a guard of `Storage`).
    fn scope_keys(&self, id: usize) -> Vec<TypeKey> {
        let mut keys = self.keys(id);
        let mut aliases = vec![id];
        let mut seen = HashSet::new();
        while let Some(alias) = aliases.pop() {
            if !self.nodes[alias].alias || !seen.insert(alias) || seen.len() > DEPTH {
                continue;
            }
            for &to in &self.named[alias] {
                keys.extend(self.keys(to));
                aliases.push(to);
            }
        }
        keys
    }

    /// For each item of a file outside tests, the items its paths name and
    /// those its signature names, with how many paths the file writes and
    /// how many were resolved.
    #[allow(clippy::type_complexity)]
    fn paths_of(&self, file: usize) -> (Vec<(usize, Vec<usize>, Vec<usize>)>, usize, usize) {
        let mut cache: HashMap<Vec<String>, Vec<usize>> = HashMap::new();
        let mut out = Vec::new();
        let (mut total, mut resolved) = (0, 0);
        for &id in &self.files[file].nodes {
            let node = &self.nodes[id];
            if node.test {
                continue;
            }
            let mut resolve = |segments: &[String]| -> Vec<usize> {
                let mut segments = segments.to_vec();
                if segments[0] == "Self" {
                    segments[0] = node.owner.clone();
                }
                cache
                    .entry(segments.clone())
                    .or_insert_with(|| self.resolve(file, &segments, 0, &mut Seen::new()))
                    .iter()
                    .copied()
                    .filter(|&to| to != id)
                    .collect()
            };
            let mut named = Vec::new();
            for reference in &node.refs {
                if let Ref::Path(segments) = reference {
                    let found = resolve(segments);
                    total += 1;
                    resolved += usize::from(!found.is_empty());
                    named.extend(found);
                }
            }
            let mut signature = Vec::new();
            for reference in &node.signature {
                if let Ref::Path(segments) = reference {
                    signature.extend(resolve(segments));
                }
            }
            out.push((id, dedup(named), dedup(signature)));
        }
        (out, total, resolved)
    }

    /// The edges `(from, to)` of a file's method calls outside tests, with
    /// how many it writes and how many were resolved. A call names the
    /// methods of its name of the types the item names, or the fields of
    /// its own type do (`self.linear.forward(xs)`), or the signatures of
    /// the code it calls do: what it returns (`let (model, _) =
    /// args.build()?; model.forward(xs)`: the `BertModel` `build` returns),
    /// and what it hands a closure (`Func::new(move |xs| xs.apply(&norm))`:
    /// the `Tensor` its bound names). An item also refers to
    /// the impls of those types of the traits it names, or the code it
    /// calls does: `xs.apply(&self.fc)` calls `Tensor::apply`, which calls
    /// `Module::forward`, so `fc`'s `Linear` implementation of it.
    fn calls_of(&self, file: usize) -> (Vec<(usize, usize)>, usize, usize) {
        let mut edges = Vec::new();
        let (mut total, mut resolved) = (0, 0);
        for &id in &self.files[file].nodes {
            let node = &self.nodes[id];
            if node.test {
                continue;
            }
            let mut scope: HashSet<TypeKey> = HashSet::new();
            let types = std::iter::once(id).chain(self.owners[id].iter().copied());
            for item in types {
                scope.extend(self.keys(item));
                for &to in &self.named[item] {
                    scope.extend(self.scope_keys(to));
                }
            }
            let calls: Vec<&str> = node
                .refs
                .iter()
                .filter_map(|r| match r {
                    Ref::Method(name) => Some(name.as_str()),
                    Ref::Path(_) => None,
                })
                .collect();
            // The types the signatures of the code it calls name join the
            // scope, until they add no more.
            let mut found: Vec<Vec<usize>> = vec![Vec::new(); calls.len()];
            for round in 0..ROUNDS {
                let size = scope.len();
                let callees = self.named[id].iter().chain(found.iter().flatten());
                let signed: Vec<TypeKey> = callees
                    .flat_map(|&callee| &self.signatures[callee])
                    .flat_map(|&ty| self.scope_keys(ty))
                    .collect();
                scope.extend(signed);
                // A type's traits' methods can be called on it, the
                // defaults among them (`opt.backward_step(..)`).
                let implemented: Vec<TypeKey> = scope
                    .iter()
                    .flat_map(|key| self.impls.get(key).into_iter().flatten())
                    .flat_map(|&member| self.traits[member].iter().cloned())
                    .collect();
                scope.extend(implemented);
                if round > 0 && scope.len() == size {
                    break;
                }
                for (name, found) in calls.iter().zip(&mut found) {
                    *found = self
                        .methods
                        .get(*name)
                        .into_iter()
                        .flatten()
                        .copied()
                        .filter(|&to| {
                            to != id && self.keys(to).iter().any(|key| scope.contains(key))
                        })
                        .collect();
                }
            }
            for found in found {
                total += 1;
                resolved += usize::from(!found.is_empty());
                edges.extend(found.into_iter().map(|to| (id, to)));
            }
            // The trait methods it, or the code it calls, calls through a
            // trait it names: `Module::forward` in `Tensor::apply`.
            let calls = edges
                .iter()
                .rev()
                .take_while(|(from, _)| *from == id)
                .map(|&(_, to)| to);
            let mut through: HashSet<(TypeKey, &str)> = HashSet::new();
            for callee in calls.chain(self.named[id].iter().copied()).chain([id]) {
                let called = &self.nodes[callee].refs;
                for &to in &self.named[callee] {
                    let declared = &self.nodes[to];
                    let call = Ref::Method(declared.name.clone());
                    if declared.in_trait && called.contains(&call) {
                        for key in self.keys(to) {
                            through.insert((key, declared.name.as_str()));
                        }
                    }
                }
            }
            let mut impls = Vec::new();
            for key in &scope {
                for &member in self.impls.get(key).into_iter().flatten() {
                    let name = self.nodes[member].name.as_str();
                    let implemented = self.traits[member]
                        .iter()
                        .any(|t| through.contains(&(t.clone(), name)));
                    if member != id && implemented {
                        impls.push(member);
                    }
                }
            }
            edges.extend(impls.into_iter().map(|to| (id, to)));
        }
        (edges, total, resolved)
    }

    /// The items a path written in `file` names.
    fn resolve(
        &self,
        file: usize,
        segments: &[String],
        depth: usize,
        seen: &mut Seen,
    ) -> Vec<usize> {
        if depth > DEPTH || segments.is_empty() || !seen.insert((file, segments.to_vec())) {
            return Vec::new();
        }
        let f = &self.files[file];
        let target = f.target;
        let first = segments[0].as_str();
        let rest = &segments[1..];
        match first {
            "crate" => self.lookup(target, rest, depth, true, seen),
            "self" => self.lookup(target, &[&f.module[..], rest].concat(), depth, true, seen),
            "super" => {
                let ups = segments.iter().take_while(|s| *s == "super").count();
                let keep = f.module.len().saturating_sub(ups);
                let path = [&f.module[..keep], &segments[ups..]].concat();
                self.lookup(target, &path, depth, true, seen)
            }
            "std" | "core" | "alloc" => Vec::new(),
            _ => {
                let here = self.defined(file, segments, false);
                if !here.is_empty() {
                    return here;
                }
                let mut out = Vec::new();
                let mut imported = false;
                for import in &f.imports {
                    if import.alias.as_deref() == Some(first) && import.path != segments {
                        imported = true;
                        let path = [&import.path[..], rest].concat();
                        out.extend(self.resolve(file, &path, depth + 1, seen));
                    }
                }
                if !out.is_empty() {
                    return dedup(out);
                }
                if let Some(&lib) = self.crates[target].get(first) {
                    return self.lookup(lib, rest, depth, true, seen);
                }
                let child = [&f.module[..], segments].concat();
                let found = self.lookup(target, &child, depth, false, seen);
                if !found.is_empty() {
                    return found;
                }
                // A name as written, not one an import leads to, may come
                // from a glob; one the file imports from outside the
                // workspace (`use std::io::Error`) doesn't.
                if depth > 0 || imported {
                    return Vec::new();
                }
                for import in f.imports.iter().filter(|i| i.alias.is_none()) {
                    let path = [&import.path[..], segments].concat();
                    out.extend(self.resolve(file, &path, depth + 1, seen));
                }
                if !out.is_empty() {
                    return dedup(out);
                }
                self.named(target, segments)
            }
        }
    }

    /// The items a path names in `target`, from its root: in the longest
    /// module it starts with, or re-exported there, or else, if `named`,
    /// the one of that name in the target.
    fn lookup(
        &self,
        target: usize,
        segments: &[String],
        depth: usize,
        named: bool,
        seen: &mut Seen,
    ) -> Vec<usize> {
        for k in (0..=segments.len()).rev() {
            let Some(files) = self.modules.get(&(target, segments[..k].to_vec())) else {
                continue;
            };
            let rest = &segments[k..];
            if rest.is_empty() {
                // A module, or an item of its parent of the same name: a
                // function and a module are in different namespaces
                // (`candle_nn::layer_norm`).
                continue;
            }
            let mut out: Vec<usize> = files
                .iter()
                .flat_map(|&file| self.defined(file, rest, true))
                .collect();
            if out.is_empty() && depth < DEPTH {
                for &file in files {
                    for import in &self.files[file].imports {
                        let path = match &import.alias {
                            Some(alias) if alias == &rest[0] => {
                                [&import.path[..], &rest[1..]].concat()
                            }
                            Some(_) => continue,
                            None => [&import.path[..], rest].concat(),
                        };
                        out.extend(self.resolve(file, &path, depth + 1, seen));
                    }
                }
            }
            if !out.is_empty() {
                return dedup(out);
            }
            break;
        }
        if named {
            self.named(target, segments)
        } else {
            Vec::new()
        }
    }

    /// The item of a path's name in `target`, its type's and its own for a
    /// method, if one file holds it: else the name is ambiguous.
    fn named(&self, target: usize, segments: &[String]) -> Vec<usize> {
        let n = segments.len();
        let key = match segments {
            [.., owner, name] if is_type(owner) => format!("{owner}::{name}"),
            [.., name] => name.clone(),
            [] => return Vec::new(),
        };
        let mut found = self.names.get(&(target, key)).cloned().unwrap_or_default();
        if found.is_empty() && n >= 2 && is_type(&segments[n - 2]) {
            // A variant or a constant of a type: the type.
            found = self
                .names
                .get(&(target, segments[n - 2].clone()))
                .cloned()
                .unwrap_or_default();
        }
        let mut files: Vec<usize> = found.iter().map(|&id| self.node_file[id]).collect();
        files.dedup();
        if files.len() == 1 { found } else { Vec::new() }
    }

    /// The items of `file` a path names: in the inline modules it starts
    /// with, if `strict`, else in those it ends with.
    fn defined(&self, file: usize, segments: &[String], strict: bool) -> Vec<usize> {
        let n = segments.len();
        // Its modules as written: all of them, or, from code in them, as
        // many of the innermost as the path names (`attention::new` in
        // `mod attention`, or `new`); `candle_nn::Linear` isn't the file's
        // own `Linear`.
        let within = |node: &Node, k: usize| {
            if strict {
                node.within[..] == segments[..k]
            } else {
                node.within.ends_with(&segments[..k])
            }
        };
        let candidates = || {
            self.files[file]
                .nodes
                .iter()
                .copied()
                .filter(|&id| !self.nodes[id].test)
        };
        // The item itself: a free item, or a type's method.
        let found: Vec<usize> = candidates()
            .filter(|&id| {
                let node = &self.nodes[id];
                if node.owner == node.name {
                    segments[n - 1] == node.name && within(node, n - 1)
                } else {
                    n >= 2
                        && segments[n - 1] == node.name
                        && segments[n - 2] == node.owner
                        && within(node, n - 2)
                }
            })
            .collect();
        if !found.is_empty() {
            return found;
        }
        // A variant, a constant or a method the code doesn't show: the
        // type, if the file defines it.
        if n >= 2 && is_type(&segments[n - 2]) {
            let found: Vec<usize> = candidates()
                .filter(|&id| {
                    let node = &self.nodes[id];
                    node.owner == node.name && segments[n - 2] == node.name && within(node, n - 2)
                })
                .collect();
            if !found.is_empty() {
                return found;
            }
        }
        // A trait: its items.
        candidates()
            .filter(|&id| {
                let node = &self.nodes[id];
                node.in_trait && segments[n - 1] == node.owner && within(node, n - 1)
            })
            .collect()
    }

    /// A change's blast radius: what it edits at the revision, and the end
    /// points of the items that refer to those, directly or through
    /// others, outside the end points of its own files.
    fn radius(
        &self,
        facts: &Facts,
        endpoint: &dyn Fn(&str) -> Option<(String, String)>,
        points: &[Option<(String, String)>],
    ) -> Option<(usize, Vec<Way>)> {
        let mut own = HashSet::new();
        let mut starts = Vec::new();
        for file in &facts.files {
            for path in std::iter::once(&file.path).chain(&file.old_path) {
                own.extend(endpoint(path));
                for item in file.items.difference(&file.added_items) {
                    if let Some(ids) = self.by_path.get(&(path.clone(), item.clone())) {
                        starts.extend(ids.iter().copied());
                    }
                }
            }
        }
        starts.sort_unstable();
        starts.dedup();
        if starts.is_empty() {
            return None;
        }
        let mut from: HashMap<usize, Option<usize>> = starts.iter().map(|&id| (id, None)).collect();
        let mut queue: VecDeque<usize> = starts.iter().copied().collect();
        let mut ways: Vec<Way> = Vec::new();
        let mut seen: HashSet<&(String, String)> = HashSet::new();
        while let Some(id) = queue.pop_front() {
            // A type or a trait's declaration reached through another item
            // holds or names it, but no code of its runs, so passes nothing
            // on.
            if self.nodes[id].declaration && from[&id].is_some() {
                continue;
            }
            for &next in &self.dependents[id] {
                if self.nodes[next].test || from.contains_key(&next) {
                    continue;
                }
                from.insert(next, Some(id));
                queue.push_back(next);
                let Some(at) = &points[self.node_file[next]] else {
                    continue;
                };
                if own.contains(at) || !seen.insert(at) {
                    continue;
                }
                let mut way = vec![next];
                while let Some(&Some(before)) = from.get(way.last().expect("not empty")) {
                    way.push(before);
                }
                way.reverse();
                ways.push((at.clone(), way));
            }
        }
        Some((starts.len(), ways))
    }
}

fn dedup(mut ids: Vec<usize>) -> Vec<usize> {
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// A type's name, by Rust's convention: `Linear`, not `linear`.
fn is_type(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
}

/// The target of a file in its package, and its module there:
/// `src/models/llama.rs` is in `src`, module `models::llama`;
/// `examples/llama/main.rs` is the root of `examples/llama`.
fn place(within: &str) -> (String, Vec<String>) {
    let (root, rest) = match within.split_once('/') {
        Some(("src", rest)) => ("src".to_string(), rest),
        Some((dir @ ("examples" | "tests" | "benches"), rest)) => match rest.split_once('/') {
            Some((name, rest)) => (format!("{dir}/{name}"), rest),
            None => (format!("{dir}/{rest}"), ""),
        },
        _ => (String::new(), within),
    };
    let mut module: Vec<String> = rest
        .strip_suffix(".rs")
        .unwrap_or(rest)
        .split('/')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if module.last().is_some_and(|last| last == "mod")
        || (module.len() == 1 && matches!(module[0].as_str(), "lib" | "main"))
    {
        module.pop();
    }
    (root, module)
}

/// The package a path is in: the one whose directory holds it most
/// closely.
fn package_of(packages: &[Package], path: &str) -> Option<usize> {
    packages
        .iter()
        .enumerate()
        .filter(|(_, p)| p.dir.is_empty() || path.starts_with(&format!("{}/", p.dir)))
        .max_by_key(|(_, p)| p.dir.len())
        .map(|(i, _)| i)
}

/// The packages the `Cargo.toml`s among `files` declare, each with the
/// crates of the workspace it depends on by path, directly or through
/// `[workspace.dependencies]`.
fn packages(files: &[(String, String)]) -> Vec<Package> {
    let manifests: Vec<(String, toml::Table)> = files
        .iter()
        .filter_map(|(path, text)| {
            let dir = path.strip_suffix("Cargo.toml")?;
            if !dir.is_empty() && !dir.ends_with('/') {
                return None;
            }
            let table = text.parse::<toml::Table>().ok()?;
            Some((dir.trim_end_matches('/').to_string(), table))
        })
        .collect();
    // The workspace's dependencies by path, by name.
    let mut workspace: HashMap<String, String> = HashMap::new();
    for (dir, table) in &manifests {
        let deps = table
            .get("workspace")
            .and_then(|w| w.get("dependencies"))
            .and_then(toml::Value::as_table);
        for (name, spec) in deps.into_iter().flatten() {
            if let Some(path) = spec.get("path").and_then(toml::Value::as_str) {
                workspace.insert(name.clone(), joined(dir, path));
            }
        }
    }
    manifests
        .iter()
        .filter_map(|(dir, table)| {
            let package = table.get("package")?;
            let name = package.get("name")?.as_str()?;
            let lib = table
                .get("lib")
                .and_then(|lib| lib.get("name"))
                .and_then(toml::Value::as_str)
                .unwrap_or(name)
                .replace('-', "_");
            let mut sections: Vec<&toml::Table> = Vec::new();
            for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
                sections.extend(table.get(key).and_then(toml::Value::as_table));
            }
            for platform in table
                .get("target")
                .and_then(toml::Value::as_table)
                .into_iter()
                .flat_map(|t| t.values())
            {
                for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    sections.extend(platform.get(key).and_then(toml::Value::as_table));
                }
            }
            let mut deps = Vec::new();
            for (name, spec) in sections.into_iter().flatten() {
                let path = match spec.get("path").and_then(toml::Value::as_str) {
                    Some(path) => Some(joined(dir, path)),
                    None if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) => {
                        workspace.get(name).cloned()
                    }
                    None => None,
                };
                if let Some(path) = path {
                    deps.push((name.replace('-', "_"), path));
                }
            }
            Some(Package {
                dir: dir.clone(),
                lib,
                deps,
            })
        })
        .collect()
}

/// `path`, relative to `dir`, from the tree's root: `../candle-core` from
/// `candle-nn` is `candle-core`.
fn joined(dir: &str, path: &str) -> String {
    let mut out: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::FileFacts;

    /// A workspace like Candle's: a core crate named `candle` by the
    /// others, a layers crate, and models with an example.
    fn workspace() -> Vec<(String, String)> {
        let files = [
            (
                "Cargo.toml",
                r#"
[workspace]
members = ["core", "nn", "models"]
[workspace.dependencies]
candle = { path = "./core", package = "candle-core" }
nn = { path = "./nn" }
serde = "1"
"#,
            ),
            ("core/Cargo.toml", "[package]\nname = \"candle-core\"\n"),
            (
                "core/src/lib.rs",
                r#"
mod shape;
pub mod tensor;
pub use shape::Shape;
pub use tensor::Tensor;
pub trait Module {
    fn forward(&self, xs: &Tensor) -> Tensor;
    fn name(&self) -> String { String::new() }
}
pub trait Optim { fn step(&mut self); fn backward_step(&mut self) { self.step() } }
#[macro_export]
macro_rules! bail { ($($t:tt)*) => {} }
"#,
            ),
            (
                "core/src/shape.rs",
                r#"
pub struct Shape(Vec<usize>);
impl Shape {
    pub fn elem_count(&self) -> usize { self.0.iter().product() }
}
"#,
            ),
            (
                "core/src/tensor.rs",
                r#"
use crate::{Module, Shape};
pub struct Tensor { shape: Shape }
pub type ShapeRef<'a> = &'a Shape;
impl Tensor {
    pub fn dims(&self) -> ShapeRef<'_> { &self.shape }
    pub fn matmul(&self, rhs: &Tensor) -> Tensor { let _ = self.shape.elem_count(); todo!() }
    pub fn reshape(&self) -> Tensor { todo!() }
    pub fn apply<M: Module>(&self, m: &M) -> Tensor { m.forward(self) }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn checks(t: &Tensor) { t.reshape(); }
}
"#,
            ),
            (
                "nn/Cargo.toml",
                "[package]\nname = \"nn\"\n[dependencies]\ncandle = { workspace = true }\nserde = { workspace = true }\n",
            ),
            (
                "nn/src/lib.rs",
                "pub mod linear;\npub use linear::{linear, Linear};\n",
            ),
            (
                "nn/src/linear.rs",
                r#"
use candle::{Module, Optim, Tensor};
pub struct Func;
impl Func { pub fn new<F: Fn(&Tensor) -> Tensor>(f: F) -> Self { Func } }
pub struct Sgd;
impl Optim for Sgd { fn step(&mut self) {} }
pub fn sgd() -> Sgd { Sgd }
pub struct Linear { w: Tensor }
pub fn linear() -> Linear { todo!() }
impl Module for Linear {
    fn forward(&self, xs: &Tensor) -> Tensor { xs.matmul(&self.w) }
    fn name(&self) -> String { "linear".into() }
}
"#,
            ),
            (
                "models/Cargo.toml",
                "[package]\nname = \"models\"\n[dependencies]\ncandle.workspace = true\nnn = { path = \"../nn\" }\n",
            ),
            (
                "models/src/lib.rs",
                "pub mod a;\npub mod b;\npub mod c;\npub mod d;\npub mod e;\npub mod f;\n\
                 #[cfg(test)]\nmod checks;\n",
            ),
            (
                "models/src/f/mod.rs",
                "pub mod g;\nmod inner { pub fn calls() { super::g::go() } }\n",
            ),
            ("models/src/f/g.rs", "pub fn go() {}\n"),
            // A test module in its own file, and one it declares.
            (
                "models/src/checks.rs",
                "mod deeper;\npub fn helper() { crate::f::g::go() }\n",
            ),
            (
                "models/src/checks/deeper.rs",
                "pub fn more() { super::super::f::g::go() }\n",
            ),
            (
                "models/src/a.rs",
                r#"
use candle::Tensor;
use nn::Linear;
pub struct Config;
pub struct Error;
pub struct Mlp { fc: Linear }
pub fn mlp() -> Mlp { Mlp { fc: nn::linear() } }
impl Mlp {
    pub fn forward(&self, xs: &Tensor) -> Tensor { xs.apply(&self.fc) }
}
"#,
            ),
            (
                "models/src/b.rs",
                "pub fn run(xs: &candle::Tensor) -> candle::Tensor { xs.reshape() }\n\
                 pub fn count(xs: &candle::Tensor) -> usize { xs.dims().elem_count() }\n\
                 pub struct Block { l: super::e::Linear }\n\
                 impl Block { pub fn run(&self, xs: &candle::Tensor) -> candle::Tensor { xs.apply(&self.l) } }\n",
            ),
            (
                "models/src/c.rs",
                r#"
use super::a::*;
pub struct Model { mlp: Mlp, cfg: Config }
impl Model {
    pub fn forward(&self, xs: &candle::Tensor) -> candle::Tensor { self.mlp.forward(xs) }
}
"#,
            ),
            (
                "models/src/d.rs",
                r#"
pub struct Linear;
impl Linear { pub fn forward(&self) {} }
pub fn go(l: &Linear) { l.forward(); candle::bail!("no") }
pub enum Kind { Config, Wide(Linear) }
pub fn pick(k: Kind) -> Kind { k }
use std::io::Error;
pub fn fail() -> Error { todo!() }
pub fn layer() -> nn::linear::Func { nn::linear::Func::new(|xs| xs.reshape()) }
"#,
            ),
            (
                "models/src/e.rs",
                r#"
pub struct Linear { inner: nn::Linear }
impl candle::Module for Linear {
    fn forward(&self, xs: &candle::Tensor) -> candle::Tensor { self.inner.forward(xs) }
}
"#,
            ),
            (
                "models/examples/run/main.rs",
                "fn main() { let m: models::c::Model = todo!(); let _ = m.forward(&todo!()); }\n\
                 fn train() { let mut o = nn::linear::sgd(); o.backward_step(); }\n",
            ),
        ];
        files
            .iter()
            .map(|(path, text)| (path.to_string(), text.to_string()))
            .collect()
    }

    fn endpoint(path: &str) -> Option<(String, String)> {
        if let Some(rest) = path.strip_prefix("models/src/") {
            return (rest != "lib.rs").then(|| ("models".into(), path.to_string()));
        }
        let rest = path.strip_prefix("models/examples/")?;
        let name = rest.split('/').next()?;
        Some(("examples".into(), format!("models/examples/{name}")))
    }

    /// A change editing `item` in `file`.
    fn editing(number: u64, file: &str, item: &str) -> Facts {
        Facts {
            number,
            head: String::new(),
            base: String::new(),
            commits: Vec::new(),
            files: vec![FileFacts {
                path: file.to_string(),
                items: [item.to_string()].into_iter().collect(),
                ..Default::default()
            }],
        }
    }

    /// Each end point a change reaches, `kind end point: way`, the way's
    /// items from the edited one.
    fn reached(graph: &CodeGraph, number: u64) -> Vec<String> {
        let Some(radius) = graph.of(number) else {
            return Vec::new();
        };
        radius
            .reached
            .iter()
            .flat_map(|(kind, points)| {
                points.iter().map(move |(point, way)| {
                    let way: Vec<&str> =
                        way.iter().map(|&i| graph.steps[i].item.as_str()).collect();
                    format!("{kind} {point}: {}", way.join(" > "))
                })
            })
            .collect()
    }

    #[test]
    fn a_tree_with_a_lakefile_is_read_as_lean_without_its_tests() {
        use crate::config::Config;
        use crate::repo::testing::{commit, git, write};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("source");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        write(&root, "Lib/A.lean", "module\n");
        write(&root, "Lib/B.lean", "module\npublic import Lib.A\n");
        write(&root, "LibTest/T.lean", "import Lib.A\n");
        // Rust too, which a Lean tree's graph leaves out.
        write(&root, "Cargo.toml", "[package]\nname = \"x\"\n");
        write(&root, "src/lib.rs", "pub fn f() {}\n");
        let rust = commit(&root, "without a lakefile");
        write(&root, "lakefile.toml", "name = \"lib\"\n");
        let lean = commit(&root, "with one");
        git(&root, &["checkout", "-q", "-b", "a"]);
        write(&root, "Lib/A.lean", "module\n-- edited\n");
        write(&root, "src/lib.rs", "pub fn f() { let _ = 1; }\n");
        let edit = commit(&root, "edit A and f");
        let work = WorkClone::open(&dir.path().join("work.git"), &root).unwrap();
        let config = Config::parse(
            "[repository]\nowner = \"o\"\nname = \"r\"\n[endpoints.libs]\npaths = [\"Lib/*\"]\n\
             [size.tests]\nweight = 0.25\npaths = [\"LibTest\"]\n",
        )
        .unwrap();
        let scorer = Scorer::new(&config).unwrap();
        let graph_at = |rev: &str| {
            let tree = crate::repo::tree_at(&root, rev).unwrap();
            let classifier = Classifier::new(&config, tree).unwrap();
            let facts = [work.facts(1, &edit, rev).unwrap().unwrap()];
            read(&work, rev, &classifier, &scorer, &facts).unwrap()
        };
        let graph = graph_at(&lean);
        assert_eq!(graph.language, Language::Lean);
        // A and B; the test is left out.
        assert_eq!((graph.files, graph.edges), (2, 1));
        let radius = graph.of(1).unwrap();
        assert_eq!(radius.downstream, Some(1));
        assert_eq!(radius.of_kind("libs").collect::<Vec<_>>(), ["Lib/B.lean"]);
        // Without the lakefile, Rust's: f is edited, and nothing uses it.
        let graph = graph_at(&rust);
        assert_eq!(graph.language, Language::Rust);
        assert_eq!(graph.files, 1);
        assert_eq!(
            graph.of(1).map(|r| (r.edited, r.downstream)),
            Some((1, None))
        );
    }

    #[test]
    fn a_change_reaches_the_end_points_whose_code_uses_what_it_edits() {
        let changes = [
            editing(1, "core/src/shape.rs", "Shape::elem_count"),
            editing(2, "core/src/tensor.rs", "Tensor::reshape"),
            editing(3, "nn/src/linear.rs", "<Linear as Module>::forward"),
            editing(4, "models/src/a.rs", "Mlp::forward"),
            editing(5, "core/src/lib.rs", "bail!"),
            // Not an item the revision has.
            editing(6, "core/src/tensor.rs", "Tensor::gone"),
            editing(7, "core/src/shape.rs", "Shape"),
            editing(8, "nn/src/linear.rs", "<Linear as Module>::name"),
            editing(9, "models/src/a.rs", "Config"),
            editing(10, "core/src/lib.rs", "Module::name"),
            editing(11, "core/src/lib.rs", "Optim::backward_step"),
            editing(12, "models/src/e.rs", "<Linear as Module>::forward"),
            editing(13, "nn/src/linear.rs", "linear"),
            editing(14, "models/src/a.rs", "Error"),
            editing(15, "models/src/f/g.rs", "go"),
        ];
        let graph = build(&workspace(), &endpoint, &changes).unwrap();
        assert_eq!(graph.files, 16);
        assert!(graph.unparsed.is_empty());
        // Through a method on a field's type, a trait's impl reached
        // through `apply`, a glob import, a crate's own example, and the
        // `Shape` a type alias `dims` returns stands for.
        assert_eq!(
            reached(&graph, 1),
            [
                "examples models/examples/run: Shape::elem_count > Tensor::matmul > \
                 <Linear as Module>::forward > Mlp::forward > Model::forward > main",
                "models models/src/a.rs: Shape::elem_count > Tensor::matmul > \
                 <Linear as Module>::forward > Mlp::forward",
                "models models/src/b.rs: Shape::elem_count > count",
                "models models/src/c.rs: Shape::elem_count > Tensor::matmul > \
                 <Linear as Module>::forward > Mlp::forward > Model::forward",
                "models models/src/e.rs: Shape::elem_count > Tensor::matmul > \
                 <Linear as Module>::forward > <Linear as Module>::forward",
            ]
        );
        // Through a path naming the crate (and a re-export of it), and in
        // a closure handed a `Tensor` by the function it is given to; the
        // test that calls it isn't followed.
        assert_eq!(
            reached(&graph, 2),
            [
                "models models/src/b.rs: Tensor::reshape > run",
                "models models/src/d.rs: Tensor::reshape > layer",
            ]
        );
        // `d`'s own `Linear` isn't the layer's; `e`'s wraps it, as
        // `nn::Linear`, which isn't `e`'s own, and b.rs applies `e`'s.
        assert_eq!(reached(&graph, 3).len(), 5);
        assert!(!reached(&graph, 3).iter().any(|r| r.contains("d.rs")));
        assert!(reached(&graph, 3).contains(
            &"models models/src/e.rs: <Linear as Module>::forward > <Linear as Module>::forward"
                .to_string()
        ));
        // Its own end point is left out.
        assert_eq!(
            reached(&graph, 4),
            [
                "examples models/examples/run: Mlp::forward > Model::forward > main",
                "models models/src/c.rs: Mlp::forward > Model::forward",
            ]
        );
        // An exported macro, by the crate's name.
        assert_eq!(reached(&graph, 5), ["models models/src/d.rs: bail! > go"]);
        assert!(graph.of(6).is_none());
        // A type reaches what uses its methods, through them (b.rs's
        // `count`), but not what only holds it: `Tensor` holds a `Shape`,
        // and b.rs's `run` names `Tensor` but calls a method that doesn't
        // use it.
        let shape: Vec<String> = reached(&graph, 7)
            .into_iter()
            .map(|r| r.split(':').next().unwrap().to_string())
            .collect();
        assert_eq!(
            shape,
            [
                "examples models/examples/run",
                "models models/src/a.rs",
                "models models/src/b.rs",
                "models models/src/c.rs",
                "models models/src/e.rs",
            ]
        );
        // `Mlp::forward` calls `Linear`'s `forward` through `apply`, not its
        // `name`.
        assert_eq!(reached(&graph, 8), Vec::<String>::new());
        // A type reaches the types that hold it, and they stop; the variant
        // `Kind::Config` isn't a use of `Config`.
        assert_eq!(
            reached(&graph, 9),
            ["models models/src/c.rs: Config > Model"]
        );
        // A trait's method reaches its impls, not the impls of its other
        // methods: nothing calls `name`.
        assert_eq!(reached(&graph, 10), Vec::<String>::new());
        // An impl of `candle::Module`, by its path, called through `apply`.
        assert_eq!(
            reached(&graph, 12),
            ["models models/src/b.rs: <Linear as Module>::forward > Block::run"]
        );
        // `super` in an inline module is the file's module; the helpers of
        // a test module's file, and of the files it declares, aren't
        // followed.
        assert_eq!(
            reached(&graph, 15),
            ["models models/src/f/mod.rs: go > inner::calls"]
        );
        // `d`'s `Error` is the one it imports from std, not `a`'s.
        assert_eq!(reached(&graph, 14), Vec::<String>::new());
        // A function named like a module, `nn::linear`.
        assert_eq!(
            reached(&graph, 13),
            ["models models/src/a.rs: linear > mlp"]
        );
        // A trait's default method, called on a type that implements it.
        assert_eq!(
            reached(&graph, 11),
            ["examples models/examples/run: Optim::backward_step > train"]
        );
        // Keeping some changes keeps the steps of their ways only.
        let mut kept = graph.clone();
        kept.keep(|number| number == 4);
        assert_eq!(kept.changes.len(), 1);
        assert_eq!(reached(&kept, 4), reached(&graph, 4));
        assert_eq!(kept.steps.len(), 3);
        assert!(graph.steps.len() > 3);
    }

    #[test]
    fn crates_come_from_the_manifests_and_modules_from_paths() {
        let packages = packages(&workspace());
        let deps: Vec<(&str, Vec<(String, String)>)> = packages
            .iter()
            .map(|p| (p.dir.as_str(), p.deps.clone()))
            .collect();
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            deps,
            [
                ("core", vec![]),
                ("nn", vec![pair("candle", "core")]),
                ("models", vec![pair("candle", "core"), pair("nn", "nn")]),
            ]
        );
        assert_eq!(packages[0].lib, "candle_core");
        assert_eq!(joined("candle-nn", "../candle-core"), "candle-core");
        assert_eq!(joined("", "./candle-core/"), "candle-core");
        let at = |path: &str| {
            let (root, module) = place(path);
            format!("{root}: {}", module.join("::"))
        };
        assert_eq!(at("src/lib.rs"), "src: ");
        assert_eq!(at("src/models/llama.rs"), "src: models::llama");
        assert_eq!(at("src/models/whisper/mod.rs"), "src: models::whisper");
        assert_eq!(at("examples/llama/main.rs"), "examples/llama: ");
        assert_eq!(at("examples/llama/model.rs"), "examples/llama: model");
        assert_eq!(at("examples/one.rs"), "examples/one.rs: ");
        assert_eq!(at("build.rs"), ": build");
    }
}
