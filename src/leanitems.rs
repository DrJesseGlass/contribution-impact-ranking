//! Lean declarations and their line spans, level L2 of the design for
//! Lean, for telling which declarations a diff changes, as [`crate::items`]
//! tells Rust's items.
//!
//! Lean's syntax is extensible, so a file isn't parsed as Lean parses it:
//! its commands are found by where they start. Each starts a line, at its
//! first column, as Mathlib writes them, with a doc comment, an attribute,
//! a modifier, a `#` command or a command's keyword; a line that starts
//! with anything else (a match arm `|`, `where`, `deriving`, a proof that
//! isn't indented) goes on with the command before it. Words in comments
//! and strings are passed over.
//!
//! A declaration (`theorem`, `lemma`, `def`, `instance`, `structure`,
//! `class`, `inductive`, `abbrev` and the like) is named by its full name:
//! its name under the namespaces it is in, as `namespace` and `end` open
//! and close them, unless it starts with `_root_`. One without a name, an
//! anonymous `instance`, an `example`, is named by its header, the words
//! from its keyword to `:=`, `where` or `|`: `Nat.instance : Inhabited
//! Foo`. Declarations of one name in a file, as examples of one statement
//! are, are told apart by their order: the second is `name (2)`. A
//! declaration spans its doc comment, attributes and modifiers,
//! and its lines up to the last with code before the next command, so the
//! blank lines and comments between declarations belong to none. A command
//! that ends with `in`, as `open Foo in` and `set_option x 1 in` do, is the
//! first line of the declaration after it.
//!
//! Other commands (`namespace`, `open`, `variable`, `attribute`, notation
//! and macros) are not items, and their lines belong to none.

use std::collections::HashMap;

use crate::items::ItemSpan;

/// Words that declare something named, or something named by its header.
const DECLARATIONS: &[&str] = &[
    "theorem",
    "lemma",
    "def",
    "instance",
    "structure",
    "class",
    "inductive",
    "coinductive",
    "abbrev",
    "example",
    "axiom",
    "opaque",
    "alias",
    "irreducible_def",
    "proof_wanted",
    "theorem_wanted",
    "def_wanted",
    "instance_wanted",
];

/// Words before a declaration's keyword, or another command's.
const MODIFIERS: &[&str] = &[
    "private",
    "protected",
    "public",
    "noncomputable",
    "nonrec",
    "partial",
    "unsafe",
    "meta",
    "scoped",
    "local",
];

/// Other commands, which declare nothing a diff is said to change: those
/// Lean and Mathlib have, and that start a line of Mathlib.
const COMMANDS: &[&str] = &[
    "module",
    "prelude",
    "import",
    "namespace",
    "section",
    "end",
    "mutual",
    "open",
    "export",
    "variable",
    "variable?",
    "universe",
    "include",
    "omit",
    "set_option",
    "unset_option",
    "attribute",
    "add_decl_doc",
    "deriving",
    "notation",
    "notation3",
    "infix",
    "infixl",
    "infixr",
    "prefix",
    "postfix",
    "syntax",
    "macro",
    "macro_rules",
    "elab",
    "elab_rules",
    "declare_syntax_cat",
    "binder_predicate",
    "initialize",
    "builtin_initialize",
    "run_cmd",
    "run_meta",
    "run_elab",
    "simproc",
    "simproc_decl",
    "dsimproc",
    "dsimproc_decl",
    "grind_pattern",
    "unif_hint",
    "seal",
    "unseal",
    "recall",
    "compile_inductive%",
    "compile_def%",
    "suppress_compilation",
    "unsuppress_compilation",
    "assert_not_exists",
    "assert_not_imported",
    "deprecated_module",
    "library_note",
    "register_option",
    "register_simp_attr",
    "register_label_attr",
    "register_grind_attr",
    "register_linter_set",
    "register_hint",
    "recommended_spelling",
    "initialize_simps_projections",
    "mk_iff_of_inductive_prop",
    "declare_aesop_rule_sets",
    "add_aesop_rules",
    "declare_config_elab",
    "to_dual_for",
    "to_dual_name_hint",
    "to_dual_insert_cast",
    "to_dual_insert_cast_fun",
    "insert_to_dual_translation",
    "insert_to_additive_translation",
];

/// The declarations of a Lean source file, each with its lines.
pub fn items(source: &str) -> Vec<ItemSpan> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let lexed = lex(source);
    let tokens = &lexed.tokens;
    let starts: Vec<usize> = (0..tokens.len())
        .filter(|&i| tokens[i].first && starts_command(tokens, i))
        .collect();

    let mut scopes: Vec<Scope> = Vec::new();
    let mut out = Vec::new();
    // Where the command a command ending with `in` prefixes starts.
    let mut prefix: Option<usize> = None;
    let mut at = 0;
    while at < starts.len() {
        let i = starts[at];
        // A command's doc comment, attributes and modifiers may each start
        // a line: they are one command with its keyword.
        let command = read(tokens, i);
        while at < starts.len() && starts[at] < command.next {
            at += 1;
        }
        let end = starts.get(at).copied().unwrap_or(tokens.len());
        let first_line = prefix.take().unwrap_or(tokens[i].line);
        match command.kind {
            Kind::Declaration(name) => {
                let next_line = tokens.get(end).map_or(usize::MAX, |t| t.line);
                let last = lexed.last_code_before(next_line);
                out.push(ItemSpan {
                    path: full_name(&scopes, &name),
                    start: first_line,
                    end: last,
                });
            }
            // Each part of a dotted name is a scope of its own, which `end`
            // closes with the part's name, or with the parts after it.
            Kind::Namespace(parts) => scopes.extend(parts.into_iter().map(Scope::Namespace)),
            Kind::Section(parts) => scopes.extend((0..parts.max(1)).map(|_| Scope::Section)),
            Kind::End(parts) => {
                let open = scopes.len();
                scopes.truncate(open.saturating_sub(parts.max(1)));
            }
            Kind::Other => {
                if tokens[end - 1].text == "in" {
                    prefix = Some(first_line);
                }
            }
        }
    }
    // Declarations of one name, as examples of one statement are, are told
    // apart by their order: the second is `name (2)`.
    let mut seen: HashMap<String, usize> = HashMap::new();
    for span in &mut out {
        let count = seen.entry(span.path.clone()).or_default();
        *count += 1;
        if *count > 1 {
            span.path = format!("{} ({count})", span.path);
        }
    }
    out
}

enum Scope {
    /// A part of a namespace's name.
    Namespace(String),
    /// A section, or a `mutual` block, which names nothing.
    Section,
}

/// `name` under the namespaces open in `scopes`.
fn full_name(scopes: &[Scope], name: &str) -> String {
    if let Some(root) = name.strip_prefix("_root_.") {
        return root.to_string();
    }
    let mut parts: Vec<&str> = Vec::new();
    for scope in scopes {
        if let Scope::Namespace(part) = scope {
            parts.push(part);
        }
    }
    parts.push(name);
    parts.join(".")
}

/// Whether the line `tokens[i]` starts begins a command.
fn starts_command(tokens: &[Token], i: usize) -> bool {
    let token = &tokens[i];
    match token.text {
        _ if token.doc => true,
        "@[" => true,
        "deriving" => tokens.get(i + 1).is_some_and(|t| t.text == "instance"),
        text if token.word && text.starts_with('#') => true,
        text if token.word => {
            DECLARATIONS.contains(&text) || MODIFIERS.contains(&text) || COMMANDS.contains(&text)
        }
        _ => false,
    }
}

struct Command {
    kind: Kind,
    /// A token after its keyword: a line that starts before it is the
    /// command's own.
    next: usize,
}

enum Kind {
    Declaration(String),
    Namespace(Vec<String>),
    /// A section or a `mutual` block, by how many parts its name has.
    Section(usize),
    /// The end of as many scopes as its name has parts, or of one.
    End(usize),
    Other,
}

/// The command starting at `tokens[i]`: its doc comment, attributes and
/// modifiers, then its keyword and what follows it.
fn read(tokens: &[Token], i: usize) -> Command {
    let mut j = i;
    if tokens[j].doc {
        j += 1;
    }
    loop {
        match tokens.get(j) {
            Some(t) if t.text == "@[" => j = past_brackets(tokens, j),
            Some(t) if t.word && MODIFIERS.contains(&t.text) => j += 1,
            _ => break,
        }
    }
    let Some(keyword) = tokens.get(j) else {
        return Command {
            kind: Kind::Other,
            next: j,
        };
    };
    let word = |k: usize| tokens.get(k).filter(|t| t.word).map(|t| t.text);
    // The parts of the name a scope's command gives, which Lean reads from
    // the next word unless it starts a line: one that does is the next
    // command's keyword, one part, as an unnamed scope counts one. Scopes
    // are joined again with dots, so a dot in guillemets may split one, as
    // long as `namespace` and `end` count it alike.
    let parts =
        || word(j + 1).map_or_else(Vec::new, |name| name.split('.').map(String::from).collect());
    match keyword.text {
        "namespace" => Command {
            kind: Kind::Namespace(parts()),
            next: j + 2,
        },
        "section" => Command {
            kind: Kind::Section(parts().len()),
            next: j + 1,
        },
        "mutual" => Command {
            kind: Kind::Section(1),
            next: j + 1,
        },
        "end" => Command {
            kind: Kind::End(parts().len()),
            next: j + 1,
        },
        "class" if matches!(word(j + 1), Some("inductive" | "abbrev")) => {
            declaration(tokens, j + 1)
        }
        text if DECLARATIONS.contains(&text) => declaration(tokens, j),
        _ => Command {
            kind: Kind::Other,
            next: j + 1,
        },
    }
}

/// The declaration whose keyword is `tokens[j]`, by its name, or by its
/// header if it has none.
fn declaration(tokens: &[Token], j: usize) -> Command {
    let example = tokens[j].text == "example";
    let mut k = j + 1;
    // An instance's priority comes before its name.
    if tokens.get(k).is_some_and(|t| t.text == "(")
        && tokens.get(k + 1).is_some_and(|t| t.text == "priority")
    {
        k = past_brackets(tokens, k);
    }
    match tokens.get(k) {
        // An example has none, though a binder after it may be a bare
        // name.
        Some(name) if name.word && !example => Command {
            kind: Kind::Declaration(name.text.trim_end_matches('.').to_string()),
            next: k,
        },
        _ => {
            // Its tokens, apart where the source parts them, so that a
            // comment in it is no part of its name; and as a string may hold
            // a line break, with its spaces collapsed.
            let header = &tokens[j..header_end(tokens, k)];
            let mut name = String::new();
            for (n, token) in header.iter().enumerate() {
                if n > 0 && token.at > header[n - 1].end {
                    name.push(' ');
                }
                name.push_str(token.text);
            }
            let words: Vec<&str> = name.split_whitespace().collect();
            Command {
                kind: Kind::Declaration(words.join(" ")),
                next: k,
            }
        }
    }
}

/// A word that ends a declaration's header.
fn is_stop(token: &Token) -> bool {
    token.text == ":=" || (token.word && matches!(token.text, "where" | "|"))
}

/// The token a declaration's header without a name ends before: `:=`,
/// `where` or `|` outside brackets, or if none follows, the next that
/// starts a line at its first column.
fn header_end(tokens: &[Token], from: usize) -> usize {
    let mut depth = 0usize;
    for (k, token) in tokens.iter().enumerate().skip(from) {
        if token.first {
            return k;
        }
        if token.open {
            depth += 1;
        } else if token.close {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && is_stop(token) {
            return k;
        }
    }
    tokens.len()
}

/// The token after the bracket that closes the one `tokens[i]` opens.
fn past_brackets(tokens: &[Token], i: usize) -> usize {
    let mut depth = 0usize;
    for (k, token) in tokens.iter().enumerate().skip(i) {
        if token.open {
            depth += 1;
        } else if token.close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return k + 1;
            }
        }
    }
    tokens.len()
}

/// A word, a bracket, `:=`, `,` or `:`, a string or a character, or a doc
/// comment, at its place in the source.
#[derive(Debug)]
struct Token<'a> {
    text: &'a str,
    /// Where it starts and ends, in bytes.
    at: usize,
    end: usize,
    /// Its line, from 1.
    line: usize,
    /// Whether it starts its line, at its first column.
    first: bool,
    word: bool,
    doc: bool,
    open: bool,
    close: bool,
}

struct Lexed<'a> {
    tokens: Vec<Token<'a>>,
    /// For each line, from 1, whether it holds code: a token or part of
    /// one, but a doc comment, which belongs to what follows it.
    code: Vec<bool>,
}

impl Lexed<'_> {
    /// The last line with code before `line`.
    fn last_code_before(&self, line: usize) -> usize {
        let below = line.min(self.code.len());
        (1..below).rev().find(|&l| self.code[l]).unwrap_or(0)
    }
}

const OPEN: &[char] = &['(', '[', '{', '\u{27e8}', '\u{2983}', '\u{2045}'];
const CLOSE: &[char] = &[')', ']', '}', '\u{27e9}', '\u{2984}', '\u{2046}'];

fn lex(source: &str) -> Lexed<'_> {
    let lines = source.split('\n').count();
    let mut code = vec![false; lines + 1];
    let mut tokens: Vec<Token> = Vec::new();
    let mut line = 1;
    // Where the line starts. A token that ends on a later line than it
    // starts doesn't move it: what follows on that line doesn't start it.
    let mut line_start = 0;
    let mut at = 0;
    // Marks the lines from `line` over `text` as code.
    let mark = |code: &mut Vec<bool>, line: usize, text: &str| {
        let lines = text.matches('\n').count();
        code[line..=line + lines].fill(true);
        lines
    };
    while at < source.len() {
        let rest = &source[at..];
        let c = rest.chars().next().unwrap();
        if c == '\n' {
            line += 1;
            at += 1;
            line_start = at;
            continue;
        }
        if c.is_whitespace() {
            at += c.len_utf8();
            continue;
        }
        if rest.starts_with("--") {
            at += rest.find('\n').unwrap_or(rest.len());
            continue;
        }
        let first = at == line_start;
        let token = |len: usize, word: bool, doc: bool| Token {
            text: &source[at..at + len],
            at,
            end: at + len,
            line,
            first,
            word,
            doc,
            open: false,
            close: false,
        };
        if rest.starts_with("/-") {
            let len = block_len(rest);
            let text = &rest[..len];
            if rest.starts_with("/--") {
                tokens.push(token(len, false, true));
            }
            line += text.matches('\n').count();
            at += len;
            continue;
        }
        let len = if c == '"' {
            // Right after `r` or `r#`, a raw string, as `r#"a "b" c"#`.
            let raw = (tokens.last())
                .filter(|t| t.word && t.end == at)
                .and_then(|t| t.text.strip_prefix('r'))
                .filter(|hashes| hashes.bytes().all(|b| b == b'#'));
            match raw {
                Some(hashes) => raw_string_len(rest, hashes.len()),
                None => string_len(rest),
            }
        } else if let Some(len) = char_len(rest) {
            len
        } else if rest.starts_with(":=") || rest.starts_with("@[") {
            2
        } else if OPEN.contains(&c) || CLOSE.contains(&c) || c == ',' || c == ':' {
            c.len_utf8()
        } else {
            word_len(rest)
        };
        let mut new = token(len, false, false);
        new.word = c != '"'
            && c != '\''
            && !OPEN.contains(&c)
            && !CLOSE.contains(&c)
            && !matches!(new.text, ":=" | "," | ":" | "@[");
        new.open = OPEN.contains(&c) || new.text == "@[";
        new.close = CLOSE.contains(&c);
        line += mark(&mut code, line, new.text);
        tokens.push(new);
        at += len;
    }
    Lexed { tokens, code }
}

/// The length of the block comment `text` starts with, which may nest, to
/// the end of `text` if it doesn't end.
fn block_len(text: &str) -> usize {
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
                    return at;
                }
            }
            _ => at += 1,
        }
    }
    text.len()
}

/// The length of the string `text` starts with, its quotes and escapes
/// included, to the end of `text` if it doesn't end.
fn string_len(text: &str) -> usize {
    let mut escaped = false;
    for (at, c) in text.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return at + 1,
            _ => {}
        }
    }
    text.len()
}

/// The length of the raw string `text` starts with after its `r` and
/// `hashes` of `#`: up to a quote and as many, with no escapes, or to the
/// end of `text` if it doesn't end.
fn raw_string_len(text: &str, hashes: usize) -> usize {
    let close = format!("\"{}", "#".repeat(hashes));
    text[1..]
        .find(&close)
        .map_or(text.len(), |at| 1 + at + close.len())
}

/// The length of the character literal `text` starts with, `'a'` or
/// `'\n'`, if it starts with one. A quote in a word, as in `foo'`, is the
/// word's: no token starts there.
fn char_len(text: &str) -> Option<usize> {
    let rest = text.strip_prefix('\'')?;
    let mut chars = rest.char_indices();
    let (_, c) = chars.next()?;
    if c == '\\' {
        // An escape, which may be of a quote, up to the closing quote a few
        // characters on.
        let close = 2 + rest
            .get(2..)?
            .char_indices()
            .take(12)
            .find(|&(_, c)| c == '\'')?
            .0;
        return Some(1 + close + 1);
    }
    let (at, next) = chars.next()?;
    (next == '\'').then_some(1 + at + 1)
}

/// The length of the word `text` starts with: up to whitespace, a
/// bracket, `:`, `,`, a string or a comment, outside guillemets.
fn word_len(text: &str) -> usize {
    let mut quoted = false;
    for (at, c) in text.char_indices() {
        match c {
            '\u{ab}' => quoted = true,
            '\u{bb}' => quoted = false,
            _ if quoted => {}
            _ if at == 0 => {}
            c if c.is_whitespace() => return at,
            c if OPEN.contains(&c) || CLOSE.contains(&c) => return at,
            ',' | ':' | '"' => return at,
            '-' if text[at..].starts_with("--") => return at,
            '/' if text[at..].starts_with("/-") => return at,
            _ => {}
        }
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(source: &str) -> Vec<(String, usize, usize)> {
        items(source)
            .into_iter()
            .map(|span| (span.path, span.start, span.end))
            .collect()
    }

    fn named(source: &str) -> Vec<String> {
        items(source).into_iter().map(|span| span.path).collect()
    }

    #[test]
    fn a_declaration_spans_its_doc_attributes_and_lines_up_to_the_next() {
        let source = "\
/-
Copyright (c) 2024. All rights reserved.
theorem in_a_comment : True := trivial
-/
module

public import Mathlib.Order.Basic

/-! # Groups

theorem in_a_module_doc : True := trivial
-/

namespace Nat

/-- A doc comment. -/
@[simp,
  to_additive (attr := norm_cast) bar]
protected theorem foo (n : Nat) :
    n = n := by
  rfl

-- A comment after it.

lemma bar : 1 = 1 := rfl
end Nat
";
        assert_eq!(
            spans(source),
            [
                ("Nat.foo".to_string(), 16, 21),
                ("Nat.bar".to_string(), 25, 25),
            ]
        );
        // A byte order mark is no part of the first word.
        assert_eq!(named("\u{feff}theorem a : True := trivial\n"), ["a"]);
    }

    #[test]
    fn namespaces_name_declarations_and_sections_dont() {
        let source = "\
namespace A.B
def x := 1
section Foo
variable (n : Nat)
noncomputable def y := 2
end Foo
end A.B
namespace D.E
end E
def d := 0
end D
section F.G
end F.G
section

def h := 0
end
namespace C
theorem _root_.z : True := trivial
@[expose] public section
/-- A section's name is a word. -/
structure S extends T where
  a : Nat
class inductive I
  | one
end
mutual
def even : Nat -> Bool
  | 0 => true
end
@[reducible] abbrev W.{u} := Nat
end C
namespace P.Q
def p := 0
end
  P.Q
def top := 0
";
        assert_eq!(
            named(source),
            [
                "A.B.x", "A.B.y", "D.d", "h", "z", "C.S", "C.I", "C.even", "C.W", "P.Q.p", "top"
            ]
        );
    }

    #[test]
    fn a_declaration_without_a_name_is_named_by_its_header() {
        let source = "\
namespace Foo
instance : Inhabited Foo := \u{27e8}x\u{27e9}
instance (priority := 100) [Monoid M]
    {n : Nat} : Bar M where
  bar := 1
instance (priority := low) named : Baz := {}
example : 1 + 1 = 2 := rfl
example n : n + 0 = n := rfl
example : f (n := 1) = 1 := rfl
example : True
alias \u{27e8}mp, mpr\u{27e9} := foo_iff
instance : Foo -- generalize
    Bar := sorry
instance : Foo /- why -/ Bar := sorry
example : 1 + 1 = 2 := by decide
example : \"a
  b\".length = 3 := rfl
end Foo
";
        assert_eq!(
            named(source),
            [
                "Foo.instance : Inhabited Foo",
                "Foo.instance (priority := 100) [Monoid M] {n : Nat} : Bar M",
                "Foo.named",
                "Foo.example : 1 + 1 = 2",
                "Foo.example n : n + 0 = n",
                "Foo.example : f (n := 1) = 1",
                // Unfinished, as a draft may be, it ends at the next command.
                "Foo.example : True",
                "Foo.alias \u{27e8}mp, mpr\u{27e9}",
                // Comments are no part of a header, and the same header
                // again is told apart by its order.
                "Foo.instance : Foo Bar",
                "Foo.instance : Foo Bar (2)",
                "Foo.example : 1 + 1 = 2 (2)",
                "Foo.example : \"a b\".length = 3",
            ]
        );
    }

    #[test]
    fn a_line_that_starts_with_no_command_goes_on_with_the_one_before() {
        let source = "\
inductive T
| a
| b
deriving Repr

def f : T -> Nat
| .a => 0
| .b => 1
termination_by 0
theorem g : True :=
by trivial
deriving instance Repr for T
";
        assert_eq!(
            spans(source),
            [
                ("T".to_string(), 1, 4),
                ("f".to_string(), 6, 9),
                ("g".to_string(), 10, 11),
            ]
        );
    }

    #[test]
    fn a_command_ending_with_in_is_the_first_line_of_the_next() {
        let source = "\
open Finset in
set_option maxHeartbeats 400000 in
theorem slow : True := trivial

open Finset
theorem fast : True := trivial
";
        assert_eq!(
            spans(source),
            [("slow".to_string(), 1, 3), ("fast".to_string(), 6, 6)]
        );
    }

    #[test]
    fn strings_characters_and_names_hold_what_would_end_them() {
        let source = "\
def s := \"-/ /- --
theorem not_one : True\"
def c := '\"'
def q := '\\''
def n := '\\n'
theorem mul_inv_cancel\u{2080} : True := trivial
def \u{ab}term (_):_\u{bb} := 0
theorem foo' (h : a = b) : b = a := h.symm
def m := s!\"x
theorem in_m : True\"
def e := \"\\\"
theorem in_e : True\"
def z := a/-
theorem in_z : True -/
/- outer /- inner -/
theorem nested : True -/
def k := a-- \"
def raw := r\"C:\\\"
def raw2 := r#\"a\"b\"#
def re := re!\"a\\\"b\"
theorem after : True := trivial
";
        assert_eq!(
            spans(source),
            [
                ("s".to_string(), 1, 2),
                ("c".to_string(), 3, 3),
                ("q".to_string(), 4, 4),
                ("n".to_string(), 5, 5),
                ("mul_inv_cancel\u{2080}".to_string(), 6, 6),
                ("\u{ab}term (_):_\u{bb}".to_string(), 7, 7),
                ("foo'".to_string(), 8, 8),
                ("m".to_string(), 9, 10),
                ("e".to_string(), 11, 12),
                ("z".to_string(), 13, 13),
                ("k".to_string(), 17, 17),
                ("raw".to_string(), 18, 18),
                ("raw2".to_string(), 19, 19),
                ("re".to_string(), 20, 20),
                ("after".to_string(), 21, 21),
            ]
        );
    }

    #[test]
    fn a_hash_command_or_other_command_ends_a_declaration() {
        let source = "\
theorem t : True := trivial
#check t
notation \"T\" => t
attribute [simp] t
variable {x : Nat}
lemma u : True := trivial
/-- doc for nothing named -/
add_decl_doc t
";
        assert_eq!(
            spans(source),
            [("t".to_string(), 1, 1), ("u".to_string(), 6, 6)]
        );
    }
}
