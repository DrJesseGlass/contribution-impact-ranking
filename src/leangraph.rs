//! The module graph of Lean code, level L1 of the design for Lean: each
//! `.lean` file at the revision is a module, which imports the modules its
//! header names. A module's file is its name's path from the repository's
//! root, as Lake finds Mathlib's and Batteries' modules:
//! `Mathlib.Algebra.Group.Basic` is `Mathlib/Algebra/Group/Basic.lean`. A
//! name with no file there is another package's, such as Lean's own,
//! Batteries' or Aesop's.
//!
//! A change reaches the modules that import those it edits, directly or
//! not, and the end points they are in. Each is built after what it
//! imports, so a build of the repository may build these again after the
//! change, though a change that leaves what a module exports as it was may
//! spare some, which its files don't say. A change to what every module is
//! built with, such as `lean-toolchain`, the lakefile or
//! `lake-manifest.json`, builds them all again, which isn't counted here:
//! those aren't modules, or are imported by none.
//!
//! Modules are found from the repository's root only: a package whose
//! modules lie under a `srcDir`, as Lean's own do under `src/`, resolves
//! few of its imports, and the report's count of those that name a module
//! of the repository says so.
//!
//! A test imports code, but no code imports a test, so the target's tests
//! are left out, as Rust's are: a change to one reaches nothing, and none
//! is counted as reached.
//!
//! The header is read as Lean reads it: `module` and `prelude`, then the
//! imports, each an `import`, after `public`, `private` or `meta` if any
//! and before `all` if any, naming one module, with comments anywhere
//! between; the first other word ends it. How a module is imported doesn't
//! matter here: a module that imports another in any way is built after it.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use crate::codegraph::{CodeGraph, Language, Radius, Step};
use crate::repo::Facts;

/// The modules a Lean file's header imports, by name, in order. A byte
/// order mark before it is passed over.
pub fn imports(source: &str) -> Vec<String> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut words = Words { rest: source };
    let mut out = Vec::new();
    while let Some(word) = words.next() {
        match word {
            "module" | "prelude" | "public" | "private" | "meta" => {}
            "import" => {
                let mut name = words.next();
                if name == Some("all") {
                    name = words.next();
                }
                match name {
                    Some(name) => out.push(name.to_string()),
                    None => break,
                }
            }
            _ => break,
        }
    }
    out
}

/// The file of the module `name`, from the repository's root: a part in
/// guillemets keeps its dots.
pub fn module_path(name: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    for c in name.chars() {
        match c {
            '\u{ab}' => quoted = true,
            '\u{bb}' => quoted = false,
            '.' if !quoted => out.push('/'),
            c => out.push(c),
        }
    }
    out.push_str(".lean");
    out
}

/// The module a file is, by name: a part with a dot or a space in it is
/// in guillemets, as [`module_path`] reads it.
fn module_name(path: &str) -> String {
    let path = path.strip_suffix(".lean").unwrap_or(path);
    let parts: Vec<String> = path
        .split('/')
        .map(|part| match part.contains(['.', ' ']) {
            true => format!("\u{ab}{part}\u{bb}"),
            false => part.to_string(),
        })
        .collect();
    parts.join(".")
}

/// The words of Lean source, past whitespace and comments: `-- ...` to the
/// end of the line, and `/- ... -/`, which nest.
struct Words<'a> {
    rest: &'a str,
}

impl<'a> Iterator for Words<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        loop {
            self.rest = self.rest.trim_start();
            if let Some(after) = self.rest.strip_prefix("--") {
                self.rest = after.split_once('\n').map_or("", |(_, rest)| rest);
            } else if self.rest.starts_with("/-") {
                self.rest = past_block(self.rest);
            } else {
                break;
            }
        }
        if self.rest.is_empty() {
            return None;
        }
        let (word, rest) = self.rest.split_at(word_end(self.rest));
        self.rest = rest;
        Some(word)
    }
}

/// `text` past the block comment it starts with, or nothing if the comment
/// doesn't end.
fn past_block(text: &str) -> &str {
    let bytes = text.as_bytes();
    let mut depth = 0;
    let mut at = 0;
    while at + 1 < bytes.len() {
        match (bytes[at], bytes[at + 1]) {
            (b'/', b'-') => {
                depth += 1;
                at += 2;
            }
            (b'-', b'/') => {
                depth -= 1;
                at += 2;
                if depth == 0 {
                    return &text[at..];
                }
            }
            _ => at += 1,
        }
    }
    ""
}

/// Where the word `text` starts with ends: at whitespace or a comment,
/// outside guillemets.
fn word_end(text: &str) -> usize {
    let mut quoted = false;
    for (at, c) in text.char_indices() {
        match c {
            '\u{ab}' => quoted = true,
            '\u{bb}' => quoted = false,
            _ if quoted => {}
            c if c.is_whitespace() => return at,
            '-' if text[at..].starts_with("--") => return at,
            '/' if text[at..].starts_with("/-") => return at,
            _ => {}
        }
    }
    text.len()
}

/// An end point reached, `(kind, end point)`, and the modules on the way
/// to it, from one a change edits.
type Way = ((String, String), Vec<usize>);

/// The module graph: each module, and the modules that import it.
pub struct Graph {
    paths: Vec<String>,
    by_path: HashMap<String, usize>,
    dependents: Vec<Vec<usize>>,
    /// Imports the headers write, and of those, the ones that name a
    /// module of the repository.
    references: usize,
    resolved: usize,
}

impl Graph {
    /// The graph of the `.lean` files of `files`, `(path, contents)`, but
    /// those `test` holds.
    pub fn build(files: &[(String, String)], test: &dyn Fn(&str) -> bool) -> Graph {
        let lean: Vec<&(String, String)> = files
            .iter()
            .filter(|(path, _)| path.ends_with(".lean") && !test(path))
            .collect();
        let by_path: HashMap<String, usize> = lean
            .iter()
            .enumerate()
            .map(|(at, (path, _))| (path.clone(), at))
            .collect();
        let mut dependents = vec![Vec::new(); lean.len()];
        let mut references = 0;
        let mut resolved = 0;
        for (at, (_, source)) in lean.iter().enumerate() {
            let mut seen = HashSet::new();
            for name in imports(source) {
                references += 1;
                let Some(&imported) = by_path.get(&module_path(&name)) else {
                    continue;
                };
                resolved += 1;
                if seen.insert(imported) {
                    dependents[imported].push(at);
                }
            }
        }
        Graph {
            paths: lean.iter().map(|(path, _)| path.clone()).collect(),
            by_path,
            dependents,
            references,
            resolved,
        }
    }

    /// For `facts`' change, the modules it edits that the revision has,
    /// how many modules import them, directly or not, and the end points
    /// those are in, each with the way it is reached: from a module it
    /// edits to the first module reached in it, each imported by the next.
    /// The end points its own files are in are left out. None if it edits
    /// no module the revision has.
    fn radius(
        &self,
        facts: &Facts,
        endpoint: &dyn Fn(&str) -> Option<(String, String)>,
        points: &[Option<(String, String)>],
    ) -> Option<(usize, usize, Vec<Way>)> {
        let mut own = HashSet::new();
        let mut starts = Vec::new();
        for file in &facts.files {
            for path in std::iter::once(&file.path).chain(&file.old_path) {
                own.extend(endpoint(path));
                starts.extend(self.by_path.get(path).copied());
            }
        }
        starts.sort_unstable();
        starts.dedup();
        if starts.is_empty() {
            return None;
        }
        // Per module, the one it was reached from (which it imports), or
        // itself for one the change edits; none for one not reached.
        let mut from = vec![usize::MAX; self.paths.len()];
        for &start in &starts {
            from[start] = start;
        }
        let mut queue: VecDeque<usize> = starts.iter().copied().collect();
        let mut downstream = 0;
        let mut ways = Vec::new();
        let mut seen = HashSet::new();
        while let Some(id) = queue.pop_front() {
            for &next in &self.dependents[id] {
                if from[next] != usize::MAX {
                    continue;
                }
                from[next] = id;
                downstream += 1;
                queue.push_back(next);
                let Some(at) = &points[next] else {
                    continue;
                };
                if own.contains(at) || !seen.insert(at) {
                    continue;
                }
                let mut way = vec![next];
                let mut on = next;
                while from[on] != on {
                    on = from[on];
                    way.push(on);
                }
                way.reverse();
                ways.push((at.clone(), way));
            }
        }
        Some((starts.len(), downstream, ways))
    }
}

/// The module graph of `files`, `(path, contents)`: the `.lean` files of a
/// tree, but the tests `test` holds, with the reach of each of `facts`'
/// changes in the end points `endpoint` places files in, `(kind, end
/// point)`.
pub fn build(
    files: &[(String, String)],
    endpoint: &dyn Fn(&str) -> Option<(String, String)>,
    test: &dyn Fn(&str) -> bool,
    facts: &[Facts],
) -> CodeGraph {
    let graph = Graph::build(files, test);
    let points: Vec<Option<(String, String)>> =
        graph.paths.iter().map(|path| endpoint(path)).collect();
    let mut out = CodeGraph {
        language: Language::Lean,
        files: graph.paths.len(),
        items: graph.paths.len(),
        edges: graph.dependents.iter().map(Vec::len).sum(),
        references: graph.references,
        resolved: graph.resolved,
        ..Default::default()
    };
    let mut steps: HashMap<usize, usize> = HashMap::new();
    let mut facts: Vec<&Facts> = facts.iter().collect();
    facts.sort_by_key(|f| f.number);
    for facts in facts {
        let Some((edited, downstream, ways)) = graph.radius(facts, endpoint, &points) else {
            continue;
        };
        let mut reached: BTreeMap<String, BTreeMap<String, Vec<usize>>> = BTreeMap::new();
        for ((kind, point), way) in ways {
            let way = way
                .into_iter()
                .map(|id| {
                    *steps.entry(id).or_insert_with(|| {
                        out.steps.push(Step {
                            file: graph.paths[id].clone(),
                            item: module_name(&graph.paths[id]),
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
            downstream: Some(downstream),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::FileFacts;

    #[test]
    fn a_header_imports_the_modules_it_names() {
        let source = "/-\nCopyright (c) 2014. /- nested -/ import Not.This\n-/\n\
            module -- shake: keep-all\n\n\
            public meta import Aesop\n\
            public import Mathlib.Algebra.Group.Defs  -- shake: keep\n\
            import all Mathlib.Logic.Basic\n\
            meta import Mathlib.Tactic.Ring/- a comment -/import Mathlib.Order.Basic\n\
            private import \u{ab}Odd.Name\u{bb}.Part\n\
            import \u{ab}With space\u{bb}.Part\n\
            import Mathlib.Order.Lattice-- no space before the comment\n\
            \n/-!\n# Basic lemmas\n\nimport Not.This.Either\n-/\n\n\
            @[expose] public section\nimport Not.After\n";
        assert_eq!(
            imports(source),
            [
                "Aesop",
                "Mathlib.Algebra.Group.Defs",
                "Mathlib.Logic.Basic",
                "Mathlib.Tactic.Ring",
                "Mathlib.Order.Basic",
                "\u{ab}Odd.Name\u{bb}.Part",
                "\u{ab}With space\u{bb}.Part",
                "Mathlib.Order.Lattice",
            ]
        );
        assert_eq!(
            imports("prelude\nimport Init.Core\r\nimport Init.Data\r\n"),
            ["Init.Core", "Init.Data"]
        );
        assert_eq!(imports("\u{feff}/- (c) -/\nmodule\nimport A.B\n"), ["A.B"]);
        // Without the module system, and a header that stops mid-way.
        assert_eq!(
            imports("import Mathlib\n\nexample : 1 = 1 := rfl\n"),
            ["Mathlib"]
        );
        assert_eq!(imports("import all"), Vec::<String>::new());
        assert_eq!(imports("/- never ends\nimport A"), Vec::<String>::new());
        assert_eq!(
            imports("theorem t : True := trivial\nimport A"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_module_is_its_path_from_the_root() {
        assert_eq!(
            module_path("Mathlib.Algebra.Group.Basic"),
            "Mathlib/Algebra/Group/Basic.lean"
        );
        assert_eq!(
            module_path("\u{ab}Odd.Name\u{bb}.Part"),
            "Odd.Name/Part.lean"
        );
        assert_eq!(
            module_name("Mathlib/Algebra/Group/Basic.lean"),
            "Mathlib.Algebra.Group.Basic"
        );
        for name in ["\u{ab}Odd.Name\u{bb}.Part", "A.\u{ab}With space\u{bb}"] {
            assert_eq!(module_name(&module_path(name)), name);
        }
    }

    /// A small Mathlib: `Mathlib.lean` imports every module, and a test
    /// imports all of it.
    fn library() -> Vec<(String, String)> {
        let files = [
            ("lakefile.lean", "import Lake\nopen Lake DSL\n"),
            (
                "Mathlib.lean",
                "module\npublic import Mathlib.Logic.Basic\npublic import Mathlib.Order.Basic\n\
                 public import Mathlib.Order.Lattice\npublic import Mathlib.Algebra.Group\n\
                 public import Mathlib.Topology.Basic\npublic import Mathlib.Tactic.Ring\n",
            ),
            (
                "Mathlib/Logic/Basic.lean",
                "module\npublic import Batteries.Logic\n",
            ),
            (
                "Mathlib/Order/Basic.lean",
                "module\npublic import Mathlib.Logic.Basic\npublic import Mathlib.Logic.Basic\n",
            ),
            (
                "Mathlib/Order/Lattice.lean",
                "module\npublic import Mathlib.Order.Basic\n",
            ),
            (
                "Mathlib/Algebra/Group.lean",
                "module\npublic import Mathlib.Logic.Basic\nmeta import Mathlib.Tactic.Ring\n",
            ),
            (
                "Mathlib/Topology/Basic.lean",
                "module\npublic import Mathlib.Order.Lattice\npublic import Mathlib.Algebra.Group\n\
                 import Mathlib.Gone\n",
            ),
            (
                "Mathlib/Tactic/Ring.lean",
                "module\npublic meta import Lean.Elab\n",
            ),
            ("MathlibTest/ring.lean", "import Mathlib\n"),
            ("README.md", "import Mathlib.Logic.Basic\n"),
        ];
        files
            .iter()
            .map(|(path, source)| (path.to_string(), source.to_string()))
            .collect()
    }

    /// The areas: each directory under `Mathlib/`.
    fn area(path: &str) -> Option<(String, String)> {
        let rest = path.strip_prefix("Mathlib/")?;
        let (dir, _) = rest.split_once('/')?;
        Some(("areas".into(), format!("Mathlib/{dir}")))
    }

    /// A change to `files`, the first renamed from `from` if given.
    fn changing(number: u64, files: &[&str], from: Option<&str>) -> Facts {
        Facts {
            number,
            head: String::new(),
            base: String::new(),
            commits: Vec::new(),
            files: files
                .iter()
                .enumerate()
                .map(|(at, path)| FileFacts {
                    path: path.to_string(),
                    old_path: from.filter(|_| at == 0).map(String::from),
                    ..Default::default()
                })
                .collect(),
        }
    }

    /// Each end point a change reaches, `kind end point: way`, the way's
    /// modules from the edited one.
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
    fn a_change_reaches_the_modules_that_import_what_it_edits() {
        let changes = [
            changing(1, &["Mathlib/Logic/Basic.lean"], None),
            changing(2, &["Mathlib/Order/Lattice.lean"], None),
            changing(
                3,
                &["Mathlib/Order/Basic.lean", "Mathlib/Order/New.lean"],
                None,
            ),
            // Renamed: its old module is the one others import.
            changing(
                4,
                &["Mathlib/Tactic/Ring/Basic.lean"],
                Some("Mathlib/Tactic/Ring.lean"),
            ),
            // A new module, and the list that imports every one.
            changing(5, &["Mathlib/Order/New.lean", "Mathlib.lean"], None),
            changing(6, &["Mathlib/Order/New.lean", "README.md"], None),
            changing(7, &["MathlibTest/ring.lean"], None),
        ];
        let test = |path: &str| path.starts_with("MathlibTest/");
        let graph = build(&library(), &area, &test, &changes);
        assert_eq!(graph.language, Language::Lean);
        // Every Lean file but the test is a module, the lakefile too, which
        // nothing imports; README.md isn't one.
        assert_eq!((graph.files, graph.items), (8, 8));
        // Imports written, by file: 1 (Lake), 6, 1, 2, 1, 2, 3, 1; of them,
        // those of the repository's modules: 6, 2, 1, 2, 2.
        assert_eq!((graph.references, graph.resolved), (17, 13));
        // The same import twice is one edge.
        assert_eq!(graph.edges, 12);
        assert_eq!(
            reached(&graph, 1),
            [
                "areas Mathlib/Algebra: Mathlib.Logic.Basic > Mathlib.Algebra.Group",
                "areas Mathlib/Order: Mathlib.Logic.Basic > Mathlib.Order.Basic",
                "areas Mathlib/Topology: Mathlib.Logic.Basic > Mathlib.Algebra.Group > Mathlib.Topology.Basic",
            ]
        );
        let downstream = |number| graph.of(number).and_then(|r| r.downstream);
        // Everything but itself, Ring, the lakefile and the test.
        assert_eq!(downstream(1), Some(5));
        // Its own area, Order, is left out, though Lattice is reached.
        assert_eq!(
            reached(&graph, 3),
            [
                "areas Mathlib/Topology: Mathlib.Order.Basic > Mathlib.Order.Lattice > Mathlib.Topology.Basic"
            ]
        );
        assert_eq!(downstream(3), Some(3));
        assert_eq!(
            reached(&graph, 4),
            [
                "areas Mathlib/Algebra: Mathlib.Tactic.Ring > Mathlib.Algebra.Group",
                "areas Mathlib/Topology: Mathlib.Tactic.Ring > Mathlib.Algebra.Group > Mathlib.Topology.Basic",
            ]
        );
        assert_eq!(graph.of(4).map(|r| r.edited), Some(1));
        // Only the test imports all of it, and isn't counted.
        assert_eq!(reached(&graph, 5), Vec::<String>::new());
        assert_eq!(downstream(5), Some(0));
        assert_eq!(downstream(2), Some(2));
        // No module the revision has, or a test.
        assert!(graph.of(6).is_none());
        assert!(graph.of(7).is_none());
        // A step is kept once, whichever change takes it, with its file.
        assert_eq!(graph.steps.len(), 6);
        assert_eq!(
            graph
                .steps
                .iter()
                .find(|s| s.item == "Mathlib.Topology.Basic")
                .map(|s| s.file.as_str()),
            Some("Mathlib/Topology/Basic.lean")
        );
    }
}
