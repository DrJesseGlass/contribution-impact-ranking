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

use quote::ToTokens;
use syn::spanned::Spanned;
use syn::{ImplItem, Item, TraitItem, Type};

/// One item and the lines it spans, 1-based and inclusive, with its doc
/// comments and attributes. Items don't nest, so at most one holds a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemSpan {
    pub path: String,
    pub start: usize,
    pub end: usize,
}

/// The items of a Rust source file, or `None` if it doesn't parse.
pub fn items(source: &str) -> Option<Vec<ItemSpan>> {
    let items = syn::parse_file(source).ok().map(|file| {
        let mut out = Vec::new();
        for item in &file.items {
            collect(item, "", &mut out);
        }
        out
    });
    // For line numbers, proc-macro2 keeps every source parsed on this
    // thread until the thread ends. The lines are read, so let it go.
    proc_macro2::extra::invalidate_current_thread_spans();
    items
}

/// The item holding `line`, if any.
pub fn item_at(items: &[ItemSpan], line: usize) -> Option<&str> {
    items
        .iter()
        .find(|span| span.start <= line && line <= span.end)
        .map(|span| span.path.as_str())
}

fn collect(item: &Item, prefix: &str, out: &mut Vec<ItemSpan>) {
    let mut push = |path: String, spanned: &dyn Spanned| {
        let span = spanned.span();
        out.push(ItemSpan {
            path,
            start: span.start().line,
            end: span.end().line,
        });
    };
    let named = |name: &dyn std::fmt::Display| format!("{prefix}{name}");
    match item {
        Item::Fn(f) => push(named(&f.sig.ident), f),
        Item::Struct(s) => push(named(&s.ident), s),
        Item::Enum(e) => push(named(&e.ident), e),
        Item::Union(u) => push(named(&u.ident), u),
        Item::Type(t) => push(named(&t.ident), t),
        Item::Const(c) => push(named(&c.ident), c),
        Item::Static(s) => push(named(&s.ident), s),
        Item::TraitAlias(t) => push(named(&t.ident), t),
        Item::Macro(m) => {
            let name = match &m.ident {
                Some(ident) => format!("{ident}!"),
                None => call_name(&m.mac),
            };
            push(named(&name), m);
        }
        Item::Mod(m) => match &m.content {
            None => push(format!("{prefix}mod {}", m.ident), m),
            Some((_, children)) => {
                let inner = format!("{prefix}{}::", m.ident);
                for child in children {
                    collect(child, &inner, out);
                }
            }
        },
        Item::Impl(i) => {
            let ty = type_name(&i.self_ty);
            let owner = match &i.trait_ {
                Some((_, path, _)) => format!("<{ty} as {}>", trait_name(path)),
                None => ty,
            };
            for member in &i.items {
                let name = match member {
                    ImplItem::Fn(f) => f.sig.ident.to_string(),
                    ImplItem::Const(c) => c.ident.to_string(),
                    ImplItem::Type(t) => t.ident.to_string(),
                    ImplItem::Macro(m) => call_name(&m.mac),
                    _ => continue,
                };
                push(format!("{prefix}{owner}::{name}"), member);
            }
        }
        Item::Trait(t) => {
            for member in &t.items {
                let name = match member {
                    TraitItem::Fn(f) => f.sig.ident.to_string(),
                    TraitItem::Const(c) => c.ident.to_string(),
                    TraitItem::Type(ty) => ty.ident.to_string(),
                    TraitItem::Macro(m) => call_name(&m.mac),
                    _ => continue,
                };
                push(format!("{prefix}{}::{name}", t.ident), member);
            }
        }
        Item::ForeignMod(f) => {
            for member in &f.items {
                let name = match member {
                    syn::ForeignItem::Fn(f) => f.sig.ident.to_string(),
                    syn::ForeignItem::Static(s) => s.ident.to_string(),
                    syn::ForeignItem::Type(t) => t.ident.to_string(),
                    _ => continue,
                };
                push(named(&name), member);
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
    }
}
