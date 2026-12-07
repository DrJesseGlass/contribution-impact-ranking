//! Rust items and their line spans, for telling which items a diff changes.
//!
//! An item is named by its path in the file: `softmax_last_dim` for a free
//! function, `<SoftmaxLastDim as CustomOp1>::bwd` for a trait method (with
//! the trait's arguments, `<Shape as From<usize>>::from`, since a type can
//! implement a trait several times), `Tensor::matmul` for an inherent one,
//! `quantized::k_quants::BlockQ4K` inside inline modules, `mod gemma4` for a
//! module declaration, `test_device!(conv1d)` for a macro call, by the
//! first name among its arguments, since a test file calls `test_device!`
//! once per test.
//! Function bodies are not entered: a function nested in another belongs
//! to it.
//! Imports (`use`, `extern crate`) are not items.
//!
//! Impls, traits, inline modules and extern blocks are not items either,
//! only what they hold: their own lines (the header, the closing brace, the
//! blank lines between methods) belong to nothing. Diffs move those lines
//! around when an item is added at the end of a block, and two changes that
//! each add a `mod tests` block are not the same work.
//!
//! For finding repeated code, [`units`] gives each item outside tests with
//! its tokens, the names that vary between copies replaced, and the modules
//! declared in other files, so that a test module's file is known too.

use std::collections::{HashMap, HashSet};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use syn::spanned::Spanned;
use syn::{Attribute, ImplItem, Item, TraitItem, Type};

/// One item and the lines it spans, 1-based and inclusive, with its doc
/// comments and attributes. Items don't nest, so at most one holds a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemSpan {
    pub path: String,
    pub start: usize,
    pub end: usize,
}

/// An item outside tests, with its tokens: what [`crate::repeats`]
/// compares. A parser for another language gives the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub path: String,
    /// The type or trait a method belongs to, else the item's own name:
    /// `RotaryEmbedding` for `<RotaryEmbedding as Module>::forward`.
    pub owner: String,
    pub start: usize,
    pub end: usize,
    /// Its tokens without attributes or comments, as [`normalized`] gives
    /// them: a function's body only, since every implementation of a
    /// trait's method shares its signature.
    pub tokens: Vec<String>,
}

/// A module a file declares, `mod name;`, whose code is in another file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
    /// The inline modules it is declared in, outermost first.
    pub within: Vec<String>,
    pub name: String,
    /// Its `#[path = ".."]`, if it has one.
    pub path: Option<String>,
    /// Declared as a test module (`#[cfg(test)] mod tests;`), or in one.
    pub test: bool,
}

/// What [`units`] reads in a file: its items outside tests, and the
/// modules it declares in other files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Units {
    pub items: Vec<Unit>,
    pub modules: Vec<Module>,
    /// Its items in tests, which aren't compared, but code a change moves
    /// there isn't gone.
    pub tests: Vec<Unit>,
}

/// The items of a Rust source file, or `None` if it doesn't parse.
pub fn items(source: &str) -> Option<Vec<ItemSpan>> {
    parsed(source, |found, out: &mut Vec<ItemSpan>| {
        let span = found.node.span();
        out.push(ItemSpan {
            path: found.path,
            start: span.start().line,
            end: span.end().line,
        });
    })
}

/// The items of a Rust source file that have code, with their tokens,
/// those in tests (a `#[cfg(test)]` module or file, or a `#[test]`
/// function) apart, and the modules it declares in other files, or `None`
/// if it doesn't parse. A trait's method without a default body has no
/// code.
pub fn units(source: &str) -> Option<Units> {
    units_where(source, &|_, _| true)
}

/// [`units`], with tokens only for the items `tokens` names, by path and
/// whether they're in tests: the others have their lines alone, which is
/// quicker.
pub fn units_where(source: &str, tokens: &dyn Fn(&str, bool) -> bool) -> Option<Units> {
    let mut modules = Vec::new();
    let mut tests = Vec::new();
    let items = parsed(source, |found, out: &mut Vec<Unit>| {
        if let Some(module) = found.module {
            modules.push(Module {
                test: found.test,
                ..module
            });
            return;
        }
        let Some(code) = found.code else {
            return;
        };
        let span = found.node.span();
        let tokens = if tokens(&found.path, found.test) {
            normalized(code.to_token_stream())
        } else {
            Vec::new()
        };
        let unit = Unit {
            path: found.path,
            owner: found.owner,
            start: span.start().line,
            end: span.end().line,
            tokens,
        };
        if found.test {
            tests.push(unit);
        } else {
            out.push(unit);
        }
    })?;
    Some(Units {
        items,
        modules,
        tests,
    })
}

/// What an item refers to, by name, as written: a path
/// (`candle_nn::rotary_emb::rope`, `RotaryEmbedding::new`, `Linear`, or a
/// macro, whose last name ends in `!`), or a method it calls
/// (`.forward(`), whose type the code doesn't say.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Ref {
    Path(Vec<String>),
    Method(String),
}

/// An item that others can refer to, with what it refers to in its
/// signature and code: a node of [`crate::codegraph`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// As [`items`] names it, its type (or trait) and its own name:
    /// `Tensor::matmul`, `Tensor` and `matmul`; a free item's owner is its
    /// name.
    pub path: String,
    pub owner: String,
    pub name: String,
    /// The inline modules it is in, outermost first.
    pub within: Vec<String>,
    /// Declared in a trait, so its owner is the trait.
    pub in_trait: bool,
    /// For a member of a trait's impl, the trait's path, as written there
    /// without its arguments (`candle::Module`).
    pub implements: Option<Vec<String>>,
    pub test: bool,
    /// A type, or a trait's member without a body: it declares, and no
    /// code of its runs.
    pub declaration: bool,
    /// A type alias: a name for the types it refers to.
    pub alias: bool,
    pub refs: Vec<Ref>,
    /// For a function, what its signature refers to: the types of the
    /// values it gives its caller, and of those it hands the closures given
    /// to it.
    pub signature: Vec<Ref>,
}

/// A name a file's `use` brings in: `alias` for `path`
/// (`use candle_nn::linear as lin`), or each name in module `path` for a
/// glob (`use super::*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    pub path: Vec<String>,
    pub alias: Option<String>,
}

/// What [`nodes`] reads in a file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Nodes {
    pub items: Vec<Node>,
    /// Its imports, in any of its modules.
    pub imports: Vec<Import>,
    /// The modules it declares in other files.
    pub modules: Vec<Module>,
}

/// The items of a Rust source file that others can refer to, each with what
/// it refers to, and the file's imports, or `None` if it doesn't parse.
/// Module declarations aren't nodes. A macro call is, as what it defines,
/// by its first argument (`binary_op!(add)` in `impl Tensor` is
/// `Tensor`'s `add`), and refers to the macro; one without a name among
/// its arguments isn't. A member of an impl refers to its type, and to its
/// declaration in the trait it implements.
pub fn nodes(source: &str) -> Option<Nodes> {
    let file = syn::parse_file(source).ok();
    let out = file.map(|file| {
        let mut imports = Vec::new();
        uses(&file.items, &[], &mut imports);
        let test = is_test(&file.attrs);
        let mut items = Vec::new();
        let mut modules = Vec::new();
        for item in &file.items {
            collect(item, "", test, &mut |found| {
                if let Some(module) = found.module {
                    modules.push(Module {
                        test: found.test,
                        ..module
                    });
                    return;
                }
                let own = &found.path[found.within.len()..];
                let mut owner = found.owner;
                let name = match own.rfind("::") {
                    Some(at) => own[at + 2..].to_string(),
                    None => own.to_string(),
                };
                let name = if found.call {
                    // `Tensor::binary_op!(add)` is `add`; a call without a
                    // name defines nothing others name.
                    let Some(first) = name.strip_suffix(')').and_then(|n| n.split_once("!("))
                    else {
                        return;
                    };
                    if owner == own {
                        owner = first.1.to_string();
                    }
                    first.1.to_string()
                } else {
                    name
                };
                let tokens = found.node.to_token_stream();
                // Paths as the file's module would write them, as its
                // imports are.
                let within = modules_of(found.within);
                let from_here = |refs: Vec<Ref>| -> Vec<Ref> {
                    refs.into_iter()
                        .map(|r| match r {
                            Ref::Path(path) => Ref::Path(from_file(path, &within)),
                            method => method,
                        })
                        .collect()
                };
                let signature = from_here(signature(tokens.clone()));
                let mut refs = from_here(references(found.refers.unwrap_or(tokens)));
                if owner != name {
                    let mut parents = vec![Ref::Path(vec![owner.clone()])];
                    // Its declaration in the trait, not the trait's other
                    // items.
                    if let Some(implements) = &found.implements {
                        let declared = [&implements[..], std::slice::from_ref(&name)].concat();
                        parents.push(Ref::Path(declared));
                    }
                    for parent in parents {
                        if !refs.contains(&parent) {
                            refs.push(parent);
                        }
                    }
                }
                items.push(Node {
                    refs,
                    owner,
                    name,
                    within,
                    in_trait: found.in_trait,
                    implements: found.implements,
                    test: found.test,
                    declaration: found.declaration,
                    alias: found.alias,
                    path: found.path,
                    signature,
                });
            });
        }
        Nodes {
            items,
            imports,
            modules,
        }
    });
    proc_macro2::extra::invalidate_current_thread_spans();
    out
}

/// Of `paths`, those `seeded` says are tests, the files of test modules
/// they declare (`modules`, by path), and of the modules those declare,
/// and so on.
pub fn test_files<'a>(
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
pub fn module_files(file: &str, module: &Module) -> Vec<String> {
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

fn modules_of(within: &str) -> Vec<String> {
    within
        .split("::")
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// The imports of `items`, and of the inline modules among them.
fn uses(items: &[Item], within: &[String], out: &mut Vec<Import>) {
    for item in items {
        match item {
            Item::Use(u) => {
                let mut found = Vec::new();
                use_tree(&u.tree, &mut Vec::new(), &mut found);
                out.extend(found.into_iter().map(|import| Import {
                    path: from_file(import.path, within),
                    ..import
                }));
            }
            Item::ExternCrate(e) => out.push(Import {
                path: vec![e.ident.to_string()],
                alias: Some(
                    e.rename
                        .as_ref()
                        .map_or_else(|| e.ident.to_string(), |(_, alias)| alias.to_string()),
                ),
            }),
            // A test module's imports are for tests, which aren't followed.
            Item::Mod(m) if !is_test(&m.attrs) => {
                if let Some((_, children)) = &m.content {
                    let inner = [within, &[m.ident.to_string()]].concat();
                    uses(children, &inner, out);
                }
            }
            _ => {}
        }
    }
}

/// A path written in the inline modules `within`, as the file's own
/// module would write it: `super::x` in `mod a` is `self::x`, and
/// `self::x` there is `self::a::x`.
fn from_file(path: Vec<String>, within: &[String]) -> Vec<String> {
    let ups = path.iter().take_while(|s| *s == "super").count();
    if within.is_empty() || (ups == 0 && path.first().is_none_or(|s| s != "self")) {
        return path;
    }
    let rest = if ups == 0 { &path[1..] } else { &path[ups..] };
    if ups > within.len() {
        let supers = vec!["super".to_string(); ups - within.len()];
        return [&supers[..], rest].concat();
    }
    let modules = &within[..within.len() - ups];
    [&["self".to_string()][..], modules, rest].concat()
}

fn use_tree(tree: &syn::UseTree, prefix: &mut Vec<String>, out: &mut Vec<Import>) {
    match tree {
        syn::UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            use_tree(&p.tree, prefix, out);
            prefix.pop();
        }
        // `use a::b::{self}` brings in `b`.
        syn::UseTree::Name(n) if n.ident == "self" => out.push(Import {
            path: prefix.clone(),
            alias: prefix.last().cloned(),
        }),
        syn::UseTree::Name(n) => {
            let mut path = prefix.clone();
            path.push(n.ident.to_string());
            out.push(Import {
                path,
                alias: Some(n.ident.to_string()),
            });
        }
        syn::UseTree::Rename(r) => {
            let mut path = prefix.clone();
            if r.ident != "self" {
                path.push(r.ident.to_string());
            }
            out.push(Import {
                path,
                alias: Some(r.rename.to_string()),
            });
        }
        syn::UseTree::Glob(_) => out.push(Import {
            path: prefix.clone(),
            alias: None,
        }),
        syn::UseTree::Group(g) => {
            for tree in &g.items {
                use_tree(tree, prefix, out);
            }
        }
    }
}

/// What a function's signature refers to: its parameters, bounds and
/// return type, the tokens after its name up to its body. What it returns
/// is what a value it gives its caller can be; what its parameters and
/// bounds name, what the values it hands a closure given to it can be
/// (`Func::new(move |xs| xs.apply(&norm))`).
fn signature(tokens: TokenStream) -> Vec<Ref> {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    let Some(at) = tokens
        .iter()
        .position(|t| matches!(t, TokenTree::Ident(i) if i == "fn"))
    else {
        return Vec::new();
    };
    // A function, not a type alias, constant or static of a function's
    // type (`type F = fn(&Tensor) -> Tensor`).
    if tokens[..at]
        .iter()
        .any(|t| matches!(t, TokenTree::Punct(p) if matches!(p.as_char(), '=' | ':')))
    {
        return Vec::new();
    }
    let signature: TokenStream = tokens[(at + 2).min(tokens.len())..]
        .iter()
        .take_while(|token| match token {
            TokenTree::Group(g) => g.delimiter() != Delimiter::Brace,
            TokenTree::Punct(p) => p.as_char() != ';',
            _ => true,
        })
        .cloned()
        .collect();
    let mut flat = Vec::new();
    flatten(signature.clone(), &mut flat);
    let mut refs = references(signature);
    // `Self` alone is the type the function belongs to.
    if flat.iter().any(|(token, _)| token == "Self") {
        refs.push(Ref::Path(vec!["Self".to_string()]));
    }
    refs
}

/// What tokens refer to: each path (`a::b::C`, turbofish skipped), method
/// call (`.m(`) and macro call (`m!(`), in order, each once. A path of one
/// lowercase name is kept only when called, as a variable is the same; a
/// path that starts with a keyword other than `crate`, `self`, `super` or
/// `Self` isn't one, nor the name an item defines (`fn forward`).
pub fn references(tokens: TokenStream) -> Vec<Ref> {
    let mut flat = Vec::new();
    flatten(tokens, &mut flat);
    let text = |i: usize| {
        flat.get(i)
            .map_or("", |(text, _): &(String, bool)| text.as_str())
    };
    let name = |i: usize| flat.get(i).is_some_and(|(_, ident)| *ident);
    // Past a `<..>` that starts at `i`.
    let past_angles = |mut i: usize| {
        let mut depth = 0;
        while i < flat.len() {
            match text(i) {
                "<" => depth += 1,
                // The arrow of `fn() -> T` doesn't close one.
                ">" if text(i - 1) == "-" => {}
                ">" => {
                    depth -= 1;
                    if depth == 0 {
                        return i + 1;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        i
    };
    let mut refs: Vec<Ref> = Vec::new();
    let mut i = 0;
    while i < flat.len() {
        let first = text(i);
        let path_start = matches!(first, "crate" | "self" | "super" | "Self");
        // What an item defines is its name, not a reference.
        let defined = i > 0
            && matches!(
                text(i - 1),
                "fn" | "struct" | "enum" | "union" | "trait" | "type" | "mod" | "const" | "static"
            );
        if !name(i) || defined || (KEYWORDS.contains(&first) && !path_start) {
            i += 1;
            continue;
        }
        let method = i > 0 && text(i - 1) == "." && !(i > 1 && text(i - 2) == ".");
        let mut segments = vec![first.to_string()];
        let mut j = i + 1;
        while text(j) == ":" && text(j + 1) == ":" {
            if name(j + 2) {
                segments.push(text(j + 2).to_string());
                j += 3;
            } else if text(j + 2) == "<" {
                j = past_angles(j + 2);
            } else {
                break;
            }
        }
        let called = text(j) == "(";
        let found = if method {
            (segments.len() == 1 && called).then(|| Ref::Method(segments.remove(0)))
        } else if text(j) == "!" && matches!(text(j + 1), "(" | "[" | "{") {
            if let Some(last) = segments.last_mut() {
                last.push('!');
            }
            Some(Ref::Path(segments))
        } else {
            let last = segments.last().map_or("", String::as_str);
            let kept =
                segments.len() > 1 || called || last.starts_with(|c: char| c.is_ascii_uppercase());
            (kept && !(segments.len() == 1 && path_start)).then_some(Ref::Path(segments))
        };
        if let Some(found) = found
            && !refs.contains(&found)
        {
            refs.push(found);
        }
        i = j.max(i + 1);
    }
    refs
}

fn parsed<T>(source: &str, mut keep: impl FnMut(Found, &mut Vec<T>)) -> Option<Vec<T>> {
    let out = syn::parse_file(source).ok().map(|file| {
        let mut out = Vec::new();
        // A file that is all tests, `#![cfg(test)]`.
        let test = is_test(&file.attrs);
        for item in &file.items {
            collect(item, "", test, &mut |found| keep(found, &mut out));
        }
        out
    });
    // For line numbers, proc-macro2 keeps every source parsed on this
    // thread until the thread ends. The lines are read, so let it go.
    proc_macro2::extra::invalidate_current_thread_spans();
    out
}

/// Tokens as copies are compared: without attributes (so without doc
/// comments), each group's delimiters as tokens of their own, literals as
/// `L`, and the names of variables, fields and parameters as `I`. Kept are
/// keywords and primitive types, type names (UpperCamelCase, by Rust's
/// naming convention), and the names of what is called: before `(` or
/// `::`, before `!` and a group (a macro, not `!=`), or after `::`. Those
/// say what the code does; the rest is what a copy renames.
pub fn normalized(tokens: TokenStream) -> Vec<String> {
    let mut flat = Vec::new();
    flatten(tokens, &mut flat);
    let text = |i: usize| {
        flat.get(i)
            .map_or("", |(text, _): &(String, bool)| text.as_str())
    };
    (0..flat.len())
        .map(|i| {
            let (token, ident) = &flat[i];
            let called = text(i + 1) == "("
                || (text(i + 1) == "!" && matches!(text(i + 2), "(" | "[" | "{"))
                || (text(i + 1) == ":" && text(i + 2) == ":")
                || (i >= 2 && text(i - 1) == ":" && text(i - 2) == ":");
            if !ident
                || called
                || KEYWORDS.contains(&token.as_str())
                || PRIMITIVES.contains(&token.as_str())
                || token.starts_with(|c: char| c.is_ascii_uppercase())
            {
                token.clone()
            } else {
                "I".to_string()
            }
        })
        .collect()
}

/// Each token, and whether it is a name, skipping attributes; a literal of
/// any kind (`1.0`, `"a"`, `b'a'`, `r#"a"#`) is `L`.
fn flatten(tokens: TokenStream, out: &mut Vec<(String, bool)>) {
    let mut tokens = tokens.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Punct(p) if p.as_char() == '#' => {
                // `#[..]` or `#![..]`.
                if matches!(tokens.peek(), Some(TokenTree::Punct(p)) if p.as_char() == '!') {
                    tokens.next();
                }
                match tokens.peek() {
                    Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Bracket => {
                        tokens.next();
                    }
                    _ => out.push(("#".to_string(), false)),
                }
            }
            TokenTree::Group(g) => {
                let (open, close) = match g.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace => ("{", "}"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::None => ("", ""),
                };
                if !open.is_empty() {
                    out.push((open.to_string(), false));
                }
                flatten(g.stream(), out);
                if !close.is_empty() {
                    out.push((close.to_string(), false));
                }
            }
            TokenTree::Ident(ident) => out.push((ident.to_string(), true)),
            TokenTree::Punct(p) => out.push((p.as_char().to_string(), false)),
            TokenTree::Literal(_) => out.push(("L".to_string(), false)),
        }
    }
}

/// What a free item [`collect`] finds is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A function, constant, static or macro.
    Code,
    /// A macro call (`binary_op!(add)`).
    Call,
    /// A struct, enum, union or trait alias.
    Type,
    /// A type alias.
    Alias,
}

/// An item as [`collect`] finds it.
struct Found<'a> {
    path: String,
    owner: String,
    node: &'a dyn ToTokens,
    /// What copies of it share: a function's body, else the whole item;
    /// none for a trait's method without a default body.
    code: Option<&'a dyn ToTokens>,
    /// In a `#[cfg(test)]` module, or a `#[test]` function.
    test: bool,
    /// A module declared here whose code is in another file.
    module: Option<Module>,
    /// A macro call (`binary_op!(add)`), named by its first argument.
    call: bool,
    /// The inline modules it is in, `a::b::`.
    within: &'a str,
    /// For a member of a trait's impl, the trait's path, without its
    /// arguments.
    implements: Option<Vec<String>>,
    /// Declared in a trait.
    in_trait: bool,
    /// A type, or a trait's member without a body.
    declaration: bool,
    /// A type alias.
    alias: bool,
    /// The tokens what it refers to is read from, when not all of `node`'s:
    /// an enum's variants' fields, not the variants' names.
    refers: Option<TokenStream>,
}

/// A test, `#[test]` or another crate's (`#[tokio::test]`), or under a
/// `cfg` that holds only in tests: `#[cfg(test)]`, `#[cfg(all(test, ..))]`.
fn is_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|s| s.ident == "test")
            || matches!(&attr.meta, syn::Meta::List(list)
                if list.path.is_ident("cfg") && only_in_tests(list.tokens.clone()))
    })
}

/// Whether a `cfg` predicate holds only in tests: `test`, or `all(..)` of
/// one that does.
fn only_in_tests(predicate: TokenStream) -> bool {
    let tokens: Vec<TokenTree> = predicate.into_iter().collect();
    match tokens.as_slice() {
        [TokenTree::Ident(name)] => name == "test",
        [TokenTree::Ident(name), TokenTree::Group(args)]
            if name == "all" && args.delimiter() == Delimiter::Parenthesis =>
        {
            let mut parts = vec![Vec::new()];
            for token in args.stream() {
                match token {
                    TokenTree::Punct(p) if p.as_char() == ',' => parts.push(Vec::new()),
                    token => parts.last_mut().unwrap().push(token),
                }
            }
            parts
                .into_iter()
                .any(|part| only_in_tests(part.into_iter().collect()))
        }
        _ => false,
    }
}

/// The file a module's `#[path = ".."]` names.
fn path_attr(attrs: &[Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| match &attr.meta {
        syn::Meta::NameValue(pair) if pair.path.is_ident("path") => match &pair.value {
            syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(path),
                ..
            }) => Some(path.value()),
            _ => None,
        },
        _ => None,
    })
}

/// The item holding `line`, if any.
pub fn item_at(items: &[ItemSpan], line: usize) -> Option<&str> {
    items
        .iter()
        .find(|span| span.start <= line && line <= span.end)
        .map(|span| span.path.as_str())
}

fn collect(item: &Item, prefix: &str, test: bool, found: &mut dyn FnMut(Found)) {
    let mut push = |name: String,
                    owner: Option<&str>,
                    node: &dyn ToTokens,
                    code: Option<&dyn ToTokens>,
                    attrs: &[Attribute],
                    kind: Kind,
                    refers: Option<TokenStream>| {
        let path = match owner {
            Some(owner) => format!("{prefix}{owner}::{name}"),
            None => format!("{prefix}{name}"),
        };
        found(Found {
            owner: owner.map_or_else(|| name.clone(), String::from),
            path,
            node,
            code,
            test: test || is_test(attrs),
            module: None,
            call: kind == Kind::Call,
            within: prefix,
            implements: None,
            in_trait: false,
            declaration: matches!(kind, Kind::Type | Kind::Alias),
            alias: kind == Kind::Alias,
            refers,
        });
    };
    match item {
        Item::Fn(f) => push(
            f.sig.ident.to_string(),
            None,
            f,
            Some(&f.block),
            &f.attrs,
            Kind::Code,
            None,
        ),
        Item::Struct(s) => {
            let name = s.ident.to_string();
            push(name, None, s, Some(s), &s.attrs, Kind::Type, None);
        }
        Item::Enum(e) => {
            // A variant's name is not a use of what else has that name.
            let mut fields = e.generics.to_token_stream();
            for variant in &e.variants {
                variant.fields.to_tokens(&mut fields);
                if let Some((_, value)) = &variant.discriminant {
                    value.to_tokens(&mut fields);
                }
            }
            let name = e.ident.to_string();
            push(name, None, e, Some(e), &e.attrs, Kind::Type, Some(fields));
        }
        Item::Union(u) => {
            let name = u.ident.to_string();
            push(name, None, u, Some(u), &u.attrs, Kind::Type, None);
        }
        Item::Type(t) => {
            let name = t.ident.to_string();
            push(name, None, t, Some(t), &t.attrs, Kind::Alias, None);
        }
        Item::Const(c) => {
            let name = c.ident.to_string();
            push(name, None, c, Some(c), &c.attrs, Kind::Code, None);
        }
        Item::Static(s) => {
            let name = s.ident.to_string();
            push(name, None, s, Some(s), &s.attrs, Kind::Code, None);
        }
        Item::TraitAlias(t) => {
            let name = t.ident.to_string();
            push(name, None, t, Some(t), &t.attrs, Kind::Type, None);
        }
        Item::Macro(m) => {
            let name = match &m.ident {
                Some(ident) => format!("{ident}!"),
                None => call_name(&m.mac),
            };
            let kind = if m.ident.is_none() {
                Kind::Call
            } else {
                Kind::Code
            };
            push(name, None, m, Some(m), &m.attrs, kind, None);
        }
        Item::Mod(m) => match &m.content {
            None => found(Found {
                path: format!("{prefix}mod {}", m.ident),
                owner: format!("mod {}", m.ident),
                node: m,
                code: None,
                test: test || is_test(&m.attrs),
                module: Some(Module {
                    within: prefix
                        .split("::")
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect(),
                    name: m.ident.to_string(),
                    path: path_attr(&m.attrs),
                    test: false,
                }),
                call: false,
                within: prefix,
                implements: None,
                in_trait: false,
                declaration: false,
                alias: false,
                refers: None,
            }),
            Some((_, children)) => {
                let inner = format!("{prefix}{}::", m.ident);
                let test = test || is_test(&m.attrs);
                for child in children {
                    collect(child, &inner, test, found);
                }
            }
        },
        Item::Impl(i) => {
            let ty = type_name(&i.self_ty);
            let implements = i.trait_.as_ref().map(|(_, path, _)| {
                path.segments
                    .iter()
                    .map(|segment| segment.ident.to_string())
                    .collect::<Vec<_>>()
            });
            let owner = match &i.trait_ {
                Some((_, path, _)) => format!("<{ty} as {}>", trait_name(path)),
                None => ty.clone(),
            };
            let test = test || is_test(&i.attrs);
            for member in &i.items {
                let (name, code, attrs): (String, &dyn ToTokens, _) = match member {
                    ImplItem::Fn(f) => (f.sig.ident.to_string(), &f.block, &f.attrs),
                    ImplItem::Const(c) => (c.ident.to_string(), c, &c.attrs),
                    ImplItem::Type(t) => (t.ident.to_string(), t, &t.attrs),
                    ImplItem::Macro(m) => (call_name(&m.mac), m, &m.attrs),
                    _ => continue,
                };
                found(Found {
                    path: format!("{prefix}{owner}::{name}"),
                    owner: ty.clone(),
                    node: member,
                    code: Some(code),
                    test: test || is_test(attrs),
                    module: None,
                    call: matches!(member, ImplItem::Macro(_)),
                    within: prefix,
                    implements: implements.clone(),
                    in_trait: false,
                    declaration: matches!(member, ImplItem::Type(_)),
                    alias: matches!(member, ImplItem::Type(_)),
                    refers: None,
                });
            }
        }
        Item::Trait(t) => {
            let test = test || is_test(&t.attrs);
            for member in &t.items {
                let (name, code, attrs): (String, Option<&dyn ToTokens>, _) = match member {
                    TraitItem::Fn(f) => (
                        f.sig.ident.to_string(),
                        f.default.as_ref().map(|block| block as &dyn ToTokens),
                        &f.attrs,
                    ),
                    TraitItem::Const(c) => (c.ident.to_string(), Some(c), &c.attrs),
                    TraitItem::Type(ty) => (ty.ident.to_string(), Some(ty), &ty.attrs),
                    TraitItem::Macro(m) => (call_name(&m.mac), Some(m), &m.attrs),
                    _ => continue,
                };
                found(Found {
                    path: format!("{prefix}{}::{name}", t.ident),
                    owner: t.ident.to_string(),
                    node: member,
                    code,
                    test: test || is_test(attrs),
                    module: None,
                    call: matches!(member, TraitItem::Macro(_)),
                    within: prefix,
                    implements: None,
                    in_trait: true,
                    declaration: match member {
                        TraitItem::Fn(f) => f.default.is_none(),
                        TraitItem::Const(c) => c.default.is_none(),
                        TraitItem::Type(_) => true,
                        _ => false,
                    },
                    alias: false,
                    refers: None,
                });
            }
        }
        Item::ForeignMod(f) => {
            let test = test || is_test(&f.attrs);
            for member in &f.items {
                let (name, attrs) = match member {
                    syn::ForeignItem::Fn(f) => (f.sig.ident.to_string(), &f.attrs),
                    syn::ForeignItem::Static(s) => (s.ident.to_string(), &s.attrs),
                    syn::ForeignItem::Type(t) => (t.ident.to_string(), &t.attrs),
                    _ => continue,
                };
                // Declarations, with no code.
                found(Found {
                    path: format!("{prefix}{name}"),
                    owner: name,
                    node: member,
                    code: None,
                    test: test || is_test(attrs),
                    module: None,
                    call: false,
                    within: prefix,
                    implements: None,
                    in_trait: false,
                    declaration: true,
                    alias: false,
                    refers: None,
                });
            }
        }
        // Imports, and what syn keeps as raw tokens.
        _ => {}
    }
}

/// `name!(first)` for a macro call, by the first name among its arguments
/// that isn't a keyword (`lazy_static! { static ref FOO: .. }` is
/// `lazy_static!(FOO)`), else `name!`.
fn call_name(mac: &syn::Macro) -> String {
    let name = last_segment(&mac.path);
    let first = mac
        .tokens
        .clone()
        .into_iter()
        .find_map(|token| match token {
            proc_macro2::TokenTree::Ident(ident) if !KEYWORDS.contains(&&*ident.to_string()) => {
                Some(ident)
            }
            _ => None,
        });
    match first {
        Some(first) => format!("{name}!({first})"),
        None => format!("{name}!"),
    }
}

/// Rust's primitive types, kept like type names.
const PRIMITIVES: &[&str] = &[
    "bool", "char", "str", "f16", "f32", "f64", "i8", "i16", "i32", "i64", "i128", "isize", "u8",
    "u16", "u32", "u64", "u128", "usize",
];

/// Rust's strict and reserved keywords.
const KEYWORDS: &[&str] = &[
    "Self", "abstract", "as", "async", "await", "become", "box", "break", "const", "continue",
    "crate", "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if",
    "impl", "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub",
    "ref", "return", "self", "static", "struct", "super", "trait", "true", "try", "type", "typeof",
    "union", "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// The name of a type: a path without its prefix or generic arguments
/// (`Holder` for `crate::Holder<T>`), a reference with its `&`, and any
/// other type as written (`[T]`, `(usize,usize)`).
fn type_name(ty: &Type) -> String {
    match ty {
        Type::Path(p) => last_segment(&p.path),
        Type::Reference(r) => {
            let mutability = if r.mutability.is_some() { "mut " } else { "" };
            format!("&{mutability}{}", type_name(&r.elem))
        }
        Type::Paren(p) => type_name(&p.elem),
        Type::Group(g) => type_name(&g.elem),
        other => written(other),
    }
}

/// A trait by its last segment and generic arguments: `From<f32>`.
fn trait_name(path: &syn::Path) -> String {
    match path.segments.last() {
        None => "_".to_string(),
        Some(last) if last.arguments.is_none() => last.ident.to_string(),
        Some(last) => format!("{}{}", last.ident, written(&last.arguments)),
    }
}

/// Tokens as written, with a space only between two words:
/// `From<&'a str>`.
fn written(tokens: &impl ToTokens) -> String {
    let text: Vec<char> = tokens.to_token_stream().to_string().chars().collect();
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '\'';
    let mut out = String::new();
    for (i, &c) in text.iter().enumerate() {
        let between_words = i > 0 && i + 1 < text.len() && word(text[i - 1]) && word(text[i + 1]);
        if c != ' ' || between_words {
            out.push(c);
        }
    }
    out
}

fn last_segment(path: &syn::Path) -> String {
    path.segments
        .last()
        .map_or_else(|| "_".to_string(), |s| s.ident.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"use std::fmt;

pub fn softmax_last_dim(xs: &Tensor) -> Result<Tensor> {
    xs.apply_op1_no_bwd(&SoftmaxLastDim)
}

impl candle::CustomOp1 for SoftmaxLastDim {
    fn name(&self) -> &'static str {
        "softmax"
    }

    // the CPU path
    /// Runs on the CPU.
    #[cfg(feature = "cpu")]
    fn cpu_fwd(&self) {
        fn softmax<T>() {}
    }
    const N: usize = 1;
}

impl<T> Holder<T> {
    pub fn new() -> Self { todo!() }
}

mod inner {
    pub struct Block;
}

pub mod gemma4;
macro_rules! bail { () => {} }
test_device!(conv1d, conv1d_cpu, conv1d_gpu);
test_device!(conv2d, conv2d_cpu, conv2d_gpu);
candle::bail!("x");
"#;

    #[test]
    fn names_items_by_path_and_skips_imports_and_blocks() {
        let items = items(SOURCE).unwrap();
        let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "softmax_last_dim",
                "<SoftmaxLastDim as CustomOp1>::name",
                "<SoftmaxLastDim as CustomOp1>::cpu_fwd",
                "<SoftmaxLastDim as CustomOp1>::N",
                "Holder::new",
                "inner::Block",
                "mod gemma4",
                "bail!",
                "test_device!(conv1d)",
                "test_device!(conv2d)",
                "bail!",
            ]
        );
        let span = |path: &str| {
            let i = items.iter().find(|i| i.path == path).unwrap();
            (i.start, i.end)
        };
        assert_eq!(span("softmax_last_dim"), (3, 5));
        // From the doc comment to the closing brace.
        assert_eq!(span("<SoftmaxLastDim as CustomOp1>::cpu_fwd"), (13, 17));
    }

    #[test]
    fn a_line_belongs_to_the_item_holding_it() {
        let items = items(SOURCE).unwrap();
        let at = |line| item_at(&items, line);
        let cpu_fwd = Some("<SoftmaxLastDim as CustomOp1>::cpu_fwd");
        // A nested function, a doc comment and an attribute belong to the
        // method.
        for line in [16, 13, 14] {
            assert_eq!(at(line), cpu_fwd, "line {line}");
        }
        // The impl's own lines, a plain comment between methods and an
        // import belong to nothing.
        for line in [7, 11, 12, 19, 1] {
            assert_eq!(at(line), None, "line {line}");
        }
    }

    #[test]
    fn impls_of_one_trait_are_told_apart() {
        let source = "impl From<f32> for Shape { fn from(x: f32) -> Self { todo!() } }
impl From<usize> for Shape { fn from(x: usize) -> Self { todo!() } }
impl<'a> From<&'a str> for Shape { fn from(x: &'a str) -> Self { todo!() } }
impl<T> Dims for [T] { fn dims(&self) {} }
impl Dims for (usize, usize) { fn dims(&self) {} }
impl Add<&Tensor> for &mut Tensor { fn add(self) {} }
";
        let items = items(source).unwrap();
        let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "<Shape as From<f32>>::from",
                "<Shape as From<usize>>::from",
                "<Shape as From<&'a str>>::from",
                "<[T] as Dims>::dims",
                "<(usize,usize) as Dims>::dims",
                "<&mut Tensor as Add<&Tensor>>::add",
            ]
        );
    }

    #[test]
    fn macro_calls_are_named_by_their_first_name_that_is_no_keyword() {
        let source = "lazy_static! { static ref FOO: u32 = 1; }
thread_local! { pub static BAR: u32 = 2; }
bail!(\"{}\", reason);
bail!(\"plain\");
";
        let items = items(source).unwrap();
        let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "lazy_static!(FOO)",
                "thread_local!(BAR)",
                "bail!(reason)",
                "bail!"
            ]
        );
    }

    #[test]
    fn a_file_that_does_not_parse_has_no_items() {
        assert_eq!(items("fn broken( {"), None);
        assert_eq!(units("fn broken( {"), None);
    }

    #[test]
    fn units_are_the_items_outside_tests_with_their_owners() {
        let source = "pub fn masked_fill() {}
impl<T> RotaryEmbedding<T> {
    fn new() {}
}
impl Module for RmsNorm {
    fn forward(&self) {}
}
trait Cache {
    fn mask(&self) {}
}
#[test]
fn checks() {}
#[cfg(test)]
mod tests {
    fn helper() {}
}
#[cfg(test)]
impl Fixture {
    fn build() {}
}
mod inner {
    pub struct Block;
}
#[cfg(test)]
trait Fixture {
    fn make() {}
}
#[cfg(all(test, feature = \"cuda\"))]
mod cuda_tests {
    fn helper() {}
}
#[tokio::test]
async fn runs() {}
#[cfg(not(test))]
fn real() {}
#[cfg(any(test, feature = \"cuda\"))]
fn maybe() {}
#[cfg(test)]
mod tests_file;
mod layers;
mod nested {
    #[path = \"x/y.rs\"]
    mod z;
}
";
        let Units {
            items: units,
            modules,
            tests,
        } = units(source).unwrap();
        let tested: Vec<&str> = tests.iter().map(|u| u.path.as_str()).collect();
        assert_eq!(
            tested,
            [
                "checks",
                "tests::helper",
                "Fixture::build",
                "Fixture::make",
                "cuda_tests::helper",
                "runs"
            ]
        );
        let named: Vec<(&str, &str)> = units
            .iter()
            .map(|u| (u.path.as_str(), u.owner.as_str()))
            .collect();
        assert_eq!(
            named,
            [
                ("masked_fill", "masked_fill"),
                ("RotaryEmbedding::new", "RotaryEmbedding"),
                ("<RmsNorm as Module>::forward", "RmsNorm"),
                ("Cache::mask", "Cache"),
                ("inner::Block", "Block"),
                ("real", "real"),
                ("maybe", "maybe"),
            ]
        );
        // The modules declared in other files, and whether they're tests.
        let module = |within: &[&str], name: &str, path: Option<&str>, test| Module {
            within: within.iter().map(|s| s.to_string()).collect(),
            name: name.to_string(),
            path: path.map(String::from),
            test,
        };
        assert_eq!(
            modules,
            [
                module(&[], "tests_file", None, true),
                module(&[], "layers", None, false),
                module(&["nested"], "z", Some("x/y.rs"), false),
            ]
        );
        // A method by its body, a type whole.
        assert_eq!(units[1].tokens, ["{", "}"]);
        assert_eq!(units[4].tokens, ["pub", "struct", "Block", ";"]);
        // The same items as `items` names, and the same lines.
        let spans = items(source).unwrap();
        for unit in &units {
            let span = spans.iter().find(|s| s.path == unit.path).unwrap();
            assert_eq!((span.start, span.end), (unit.start, unit.end));
        }
    }

    #[test]
    fn tokens_keep_what_code_does_and_replace_what_a_copy_renames() {
        let tokens = |source: &str| units(source).unwrap().items.remove(0).tokens.join(" ");
        let one = tokens(
            "/// Applies the rotation.
#[inline]
fn apply(&self, xs: &Tensor, offset: usize) -> Result<Tensor> {
    let cos = self.cos.narrow(0, offset, 4)?;
    candle_nn::rotary_emb::rope(xs, &cos, &vec![1.5])
}",
        );
        // The body: every implementation of a trait's method has the
        // signature.
        assert_eq!(
            one,
            "{ let I = self . I . narrow ( L , I , L ) ? ; \
             candle_nn : : rotary_emb : : rope ( I , & I , & vec ! [ L ] ) }"
        );
        // A copy with other names and numbers is the same, whatever it
        // takes.
        let renamed = tokens(
            "fn apply(&mut self, q: &Tensor, mask: Option<&Tensor>) -> Result<Tensor> {
    let c = self.cos_table.narrow(1, pos, 8)?;
    candle_nn::rotary_emb::rope(q, &c, &vec![2.0])
}",
        );
        assert_eq!(renamed, one);
        // Calling something else is not.
        let other = tokens(
            "fn apply(&self, xs: &Tensor, offset: usize) -> Result<Tensor> {
    let cos = self.cos.narrow(0, offset, 4)?;
    candle_nn::rotary_emb::rope_i(xs, &cos, &vec![1.5])
}",
        );
        assert_ne!(other, one);
        // A type is compared whole, without its attributes.
        assert_eq!(
            tokens("#[derive(Debug)]\npub struct Rope { sin: Tensor, cos: Tensor }"),
            "pub struct Rope { I : Tensor , I : Tensor }"
        );
        // `!=` isn't a macro's `!`, and every kind of literal is `L`.
        assert_eq!(
            tokens("fn f() { if offset != 0 { load(b\"w\", r#\"k\"#, b'x', 1e-6) } }"),
            "{ if I ! = L { load ( L , L , L , L ) } }"
        );
    }

    #[test]
    fn a_file_of_tests_has_nothing_to_compare_and_declares_test_modules() {
        let source = "#![cfg(test)]
use super::*;
fn helper(x: usize) -> usize { x + 1 }
mod more;
";
        let found = units(source).unwrap();
        assert!(found.items.is_empty());
        assert_eq!(
            found.modules,
            [Module {
                within: Vec::new(),
                name: "more".into(),
                path: None,
                test: true,
            }]
        );
        let tested: Vec<&str> = found.tests.iter().map(|u| u.path.as_str()).collect();
        assert_eq!(tested, ["helper"]);
        // Its items are still items, for diffs.
        assert_eq!(items(source).unwrap().len(), 2);
    }

    #[test]
    fn a_traits_method_without_a_body_has_no_code_to_compare() {
        let source = "trait Module {
    fn forward(&self, xs: &Tensor) -> Result<Tensor>;
    fn name(&self) -> String { String::from(\"module\") }
}
extern \"C\" {
    fn launch(n: usize);
}
";
        let units = units(source).unwrap().items;
        let paths: Vec<&str> = units.iter().map(|u| u.path.as_str()).collect();
        assert_eq!(paths, ["Module::name"]);
        // Every one is still an item, for diffs.
        assert_eq!(items(source).unwrap().len(), 3);
    }

    #[test]
    fn references_are_paths_called_names_methods_and_macros() {
        let tokens: TokenStream = r#"fn forward(&self, xs: &Tensor) -> Result<Tensor> {
            let q = self.q_proj.forward(xs)?;
            let (b, l) = xs.dims2()?;
            let cos = candle_nn::rotary_emb::rope(&q, &self.cos, 0..l)?;
            let x = Tensor::zeros((b, l), DType::F32, xs.device())?.to_dtype::<f32>()?;
            let n = Self::helper(b);
            let v: Vec<_> = q.iter().collect::<Vec<_>>();
            bail!("no {}", v.len());
            crate::utils::repeat_kv(x, n)
        }"#
        .parse()
        .unwrap();
        let paths: Vec<String> = references(tokens)
            .into_iter()
            .map(|r| match r {
                Ref::Path(p) => p.join("::"),
                Ref::Method(m) => format!(".{m}"),
            })
            .collect();
        assert_eq!(
            paths,
            [
                "Tensor",
                "Result",
                ".forward",
                ".dims2",
                "candle_nn::rotary_emb::rope",
                "Tensor::zeros",
                "DType::F32",
                ".device",
                ".to_dtype",
                "Self::helper",
                "Vec",
                ".iter",
                ".collect",
                "bail!",
                ".len",
                "crate::utils::repeat_kv",
            ]
        );
    }

    #[test]
    fn nodes_have_their_references_and_files_their_imports() {
        let source = r#"
use candle::{DType, Tensor as T, Module};
use candle_nn::linear as lin;
use super::*;
use crate::models::{self as m};

pub struct Mlp { up: Linear }

impl Module for Mlp {
    fn forward(&self, xs: &T) -> candle::Result<T> { self.up.forward(xs) }
}

impl Tensor {
    binary_op!(add, Add);
    pub fn zeros() -> Self { todo!() }
}

trait Shaped { fn dims(&self) -> Vec<usize>; }

mod inner { use super::Mlp; use self::below::X; pub fn deep(m: super::Mlp) -> self::below::X { super::zeros() } mod below {} }

lazy_static! { static ref TABLE: u8 = 1; }
candle::bail!("x");

#[cfg(test)]
mod tests { use super::*; fn helper() {} }
"#;
        let Nodes { items, imports, .. } = nodes(source).unwrap();
        let imported: Vec<(String, Option<&str>)> = imports
            .iter()
            .map(|i| (i.path.join("::"), i.alias.as_deref()))
            .collect();
        assert_eq!(
            imported,
            [
                ("candle::DType".to_string(), Some("DType")),
                ("candle::Tensor".to_string(), Some("T")),
                ("candle::Module".to_string(), Some("Module")),
                ("candle_nn::linear".to_string(), Some("lin")),
                ("super".to_string(), None),
                ("crate::models".to_string(), Some("m")),
                // An inline module's, as the file would write them; a test
                // module's are left out.
                ("self::Mlp".to_string(), Some("Mlp")),
                ("self::inner::below::X".to_string(), Some("X")),
            ]
        );
        let shown: Vec<String> = items
            .iter()
            .map(|n| {
                format!(
                    "{} [{}::{}{}{}{}]",
                    n.path,
                    n.owner,
                    n.name,
                    if n.within.is_empty() {
                        String::new()
                    } else {
                        format!(" in {}", n.within.join("::"))
                    },
                    if n.in_trait { " trait" } else { "" },
                    if n.test { " test" } else { "" },
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                "Mlp [Mlp::Mlp]",
                "<Mlp as Module>::forward [Mlp::forward]",
                "Tensor::binary_op!(add) [Tensor::add]",
                "Tensor::zeros [Tensor::zeros]",
                "Shaped::dims [Shaped::dims trait]",
                "inner::deep [deep::deep in inner]",
                "lazy_static!(TABLE) [TABLE::TABLE]",
                "tests::helper [helper::helper in tests test]",
            ]
        );
        let refs = |path: &str| -> Vec<Ref> {
            items.iter().find(|n| n.path == path).unwrap().refs.clone()
        };
        let p = |s: &str| Ref::Path(s.split("::").map(String::from).collect());
        assert_eq!(refs("Mlp"), [p("Linear")]);
        // A method refers to its type and its declaration in its trait.
        assert_eq!(
            refs("<Mlp as Module>::forward"),
            [
                p("T"),
                p("candle::Result"),
                Ref::Method("forward".into()),
                p("Mlp"),
                p("Module::forward")
            ]
        );
        // A macro call refers to the macro.
        assert_eq!(
            refs("Tensor::binary_op!(add)"),
            [p("binary_op!"), p("Add"), p("Tensor")]
        );
        assert_eq!(refs("Tensor::zeros"), [p("todo!"), p("Tensor")]);
        // An inline module's `self` and `super`, as the file writes them.
        assert_eq!(
            refs("inner::deep"),
            [p("self::Mlp"), p("self::inner::below::X"), p("self::zeros")]
        );
        // An enum refers to what its variants hold, not to what shares a
        // variant's name; a type and a trait's method without a body only
        // declare.
        let device = nodes(
            "enum Device { Cpu, Cuda(CudaDevice), Metal { dev: MetalDevice } }\n\
             trait Run { fn run(&self); fn twice(&self) { self.run() } }\n\
             type Op = fn(&Tensor) -> Shape;\n\
             const ID: fn(u8) -> Shape = id;\n\
             fn each(xs: Xs) { xs.map::<fn(&Tensor) -> Result<Tensor>>(g); }",
        )
        .unwrap()
        .items;
        // Only a function has a signature, not a type of a function.
        assert!(device[3..5].iter().all(|n| n.signature.is_empty()));
        // A turbofish ends at its last `>`, not an arrow's.
        assert_eq!(device[5].refs, [p("Xs"), Ref::Method("map".into())]);
        assert_eq!(device[0].refs, [p("CudaDevice"), p("MetalDevice")]);
        let declares: Vec<(&str, bool)> = device
            .iter()
            .map(|n| (n.path.as_str(), n.declaration))
            .collect();
        assert_eq!(
            declares,
            [
                ("Device", true),
                ("Run::run", true),
                ("Run::twice", false),
                ("Op", true),
                ("ID", false),
                ("each", false)
            ]
        );
        // What a function's signature names, for what its callers' values
        // can be.
        let signature = |path: &str| {
            items
                .iter()
                .find(|n| n.path == path)
                .unwrap()
                .signature
                .clone()
        };
        assert_eq!(
            signature("<Mlp as Module>::forward"),
            [p("T"), p("candle::Result")]
        );
        assert_eq!(signature("Tensor::zeros"), [p("Self")]);
        assert_eq!(signature("Mlp"), []);
        assert_eq!(
            signature("inner::deep"),
            [p("self::Mlp"), p("self::inner::below::X")]
        );
    }
}
