//! `fixes` edges: the issues a change fixes, from the source's closing
//! references and from what the change's title, body and commit headlines
//! say.
//!
//! GitHub links an issue only when a closing keyword comes right before
//! its number ("fixes #12"). Contributors also write "This fixes issue
//! `<url>`", "Closes the kernel part of #3515", "Toward #3708", a heading
//! "Related issues fixed with this PR" over a list of links, or the number
//! in the title. A keyword within the sentence before a reference counts,
//! unless a negation near them says otherwise ("A fix for #3534 would not
//! address it", but not "Fixes #12 where weights don't load"). Lines of
//! one paragraph are read as one, since bodies are often wrapped. On
//! Candle's open pull requests the text alone finds all 101 of
//! GitHub's closing references, and 28 more edges to open issues, one of
//! them wrong: a body that describes another pull request "addressing issue
//! #3011". "Related issue: #N" is left out: as often as not the issue is
//! context rather than the request the change implements.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::model::{Item, ItemRef};

/// An issue a change fixes, and how that was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix {
    pub issue: ItemRef,
    pub how: How,
}

/// Strongest first: an issue found several ways keeps the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum How {
    /// The source links the issue as closed by the change.
    Closes,
    /// The title names it.
    Title,
    /// A fixing keyword before it in the body.
    Body,
    /// A fixing keyword before it in a commit headline.
    Commit,
}

/// How far after a keyword a reference may be, in bytes: "Closes the
/// long-context divergence portion of #3515" is 40.
const WINDOW: usize = 60;

static KEYWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:fix(?:e[sd])?|close[sd]?|resolve[sd]?|solve[sd]?|address(?:e[sd]|ing)?|towards?|part of|implement(?:s|ed|ing)?|requested)\b",
    )
    .unwrap()
});

/// Where a sentence ends: a stop, a semicolon, or a dash between words.
static BREAK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.?!;](?:\s|$)|\s-+\s|\x{2014}").unwrap());

static NEGATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:not|never|no longer)\b|n't\b").unwrap());

/// A Markdown heading.
static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#{1,6}\s").unwrap());

/// A Markdown list item.
static ITEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(?:[-*+]|\d+[.)])\s").unwrap());

/// A line that starts a block of its own rather than continuing a
/// paragraph: a heading, a list item, a fence, a table row or a quote.
static BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:#{1,6}\s|[-*+]\s|\d+[.)]\s|```|~~~|\||>)").unwrap());

/// Keywords that also mean something else ("close to", "an address"), so
/// they count only right before a reference.
const BARE: &[&str] = &["close", "address"];

/// How many words before a keyword, and after a reference, a negation
/// reaches: "This doesn't fix #8", "A fix for #8 would not address it",
/// but not "Fixes #8 where weights don't load".
const NEGATION_BEFORE: usize = 3;
const NEGATION_AFTER: usize = 2;

/// What may surround references on a line that only lists them:
/// punctuation, "issue" and "and" ("#11, #12 and #13").
static LIST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:[\s*+\-.,:;()\[\]]|issues?\b|and\b)*$").unwrap());

/// A line's list mark and task box, if any, before a declared stack's
/// phrase: the box's mark is captured, a space when unticked.
static DECLARING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:(?:[-*+]|\d+[.)])\s+)?(?:\[(?P<tick>[ xX])\]\s*)?").unwrap()
});

/// What may come between the references a declared stack lists: "#11,
/// #12 and #13".
static BETWEEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?i:[\s,]*(?:and\s+)?)").unwrap());

/// An HTML comment, which Markdown doesn't show.
static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());

/// Finds references to one repository's issues and pull requests.
pub struct Finder {
    repo: String,
    reference: Regex,
}

impl Finder {
    /// For `owner/name`.
    pub fn new(repo: &str) -> Self {
        // GitHub's owner and repository names ignore case.
        let quoted = regex::escape(repo);
        let reference = Regex::new(&format!(
            r"(?:https?://github\.com/(?i:{quoted})/(?:issues|pull)/|(?P<full>\b(?i:{quoted}))?#)(?P<number>\d+)\b"
        ))
        .unwrap();
        Self {
            repo: repo.to_string(),
            reference,
        }
    }

    /// The issues `item` fixes. References in its text count only when
    /// `is_issue` says the number is an issue of this repository; closing
    /// references from the source always count.
    pub fn fixes(&self, item: &Item, is_issue: impl Fn(u64) -> bool) -> Vec<Fix> {
        self.found(item, is_issue, true)
    }

    /// Like [`Finder::fixes`], but only what `item` claims to fix: an
    /// issue its title names counts only after a fixing keyword, as in its
    /// body. "Follow-up to #12" names #12 without claiming to fix it.
    pub fn claims(&self, item: &Item, is_issue: impl Fn(u64) -> bool) -> Vec<Fix> {
        self.found(item, is_issue, false)
    }

    /// The issues `item` fixes, any issue its title names counting with
    /// `bare_titles`.
    fn found(&self, item: &Item, is_issue: impl Fn(u64) -> bool, bare_titles: bool) -> Vec<Fix> {
        let mut found: BTreeMap<ItemRef, How> = BTreeMap::new();
        let mut add = |issue: ItemRef, how: How| {
            let kept = found.entry(issue).or_insert(how);
            *kept = (*kept).min(how);
        };
        if let Some(change) = &item.change {
            for issue in &change.closes {
                add(issue.clone(), How::Closes);
            }
        }
        let own = |number: u64| ItemRef {
            repo: self.repo.clone(),
            number,
        };
        let mut texts = vec![(How::Title, item.title.as_str())];
        texts.push((How::Body, &item.body));
        if let Some(change) = &item.change {
            texts.extend(
                change
                    .commits
                    .iter()
                    .map(|c| (How::Commit, c.headline.as_str())),
            );
        }
        for (how, text) in texts {
            let numbers = match how {
                How::Title if bare_titles => self.references(text).map(|(_, _, n)| n).collect(),
                _ => self.fixed_in(text, how == How::Body),
            };
            for number in numbers {
                if number != item.number && is_issue(number) {
                    add(own(number), how);
                }
            }
        }
        found
            .into_iter()
            .map(|(issue, how)| Fix { issue, how })
            .collect()
    }

    /// The changes `text` declares itself built on: on each line that
    /// starts with one of `phrases` (after a list mark and an unticked task
    /// box, if any, and ignoring case), the references right after it, as
    /// `- [ ] depends on: #12, #13 [text]`, in order. A ticked box means
    /// the change it names is merged; text in an HTML comment isn't shown.
    pub fn declared(&self, text: &str, phrases: &[String]) -> Vec<u64> {
        let text = COMMENT.replace_all(text, "");
        let mut numbers = Vec::new();
        for line in text.lines() {
            let lead = DECLARING.captures(line).expect("matches any line");
            if lead.name("tick").is_some_and(|tick| tick.as_str() != " ") {
                continue;
            }
            let rest = &line[lead.get(0).map_or(0, |m| m.end())..];
            let Some(after) = phrases.iter().find_map(|phrase| after_phrase(rest, phrase)) else {
                continue;
            };
            let mut at = line.len() - after.len();
            at += after.len() - after.trim_start_matches([' ', '\t', ':']).len();
            while let Some((start, end, number)) =
                self.references(line).find(|&(start, _, _)| start >= at)
            {
                if start != at {
                    break;
                }
                numbers.push(number);
                at = end + BETWEEN.find(&line[end..]).map_or(0, |m| m.end());
            }
        }
        numbers
    }

    /// References in `text`, as (start, end, number).
    fn references<'a>(&'a self, text: &'a str) -> impl Iterator<Item = (usize, usize, u64)> + 'a {
        self.reference.captures_iter(text).filter_map(move |c| {
            let all = c.get(0)?;
            // `#12` inside a word or path is something else.
            let inside = text[..all.start()]
                .chars()
                .next_back()
                .is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '/');
            if inside && c.name("full").is_none() && all.as_str().starts_with('#') {
                return None;
            }
            let number = c.name("number")?.as_str().parse().ok()?;
            Some((all.start(), all.end(), number))
        })
    }

    /// The numbers `text` says are fixed: after a keyword in the same
    /// sentence, or, with `sections`, listed under a heading or label that
    /// has a keyword.
    fn fixed_in(&self, text: &str, sections: bool) -> Vec<u64> {
        let mut numbers = Vec::new();
        let mut section_fixes = false;
        for line in paragraphs(text) {
            let line = line.as_str();
            let trimmed = line.trim();
            let refs: Vec<(usize, usize, u64)> = self.references(line).collect();
            // The references a line starts with, before any words: all of
            // a list of them, or the subject of a list item. `at` ends after
            // the last of them, where the rest of the line starts.
            let mut at = ITEM.find(line).map_or(0, |m| m.end());
            let leading = refs
                .iter()
                .take_while(|&&(start, end, _)| {
                    let before = LIST.is_match(&line[at..start]);
                    if before {
                        at = end;
                    }
                    before
                })
                .count();
            let listed = leading > 0 && (ITEM.is_match(line) || LIST.is_match(&line[at..]));
            if sections && listed {
                if section_fixes {
                    numbers.extend(refs[..leading].iter().map(|&(_, _, n)| n));
                }
            } else {
                let label = trimmed.trim_end_matches(['*', '_']).ends_with(':');
                section_fixes = (HEADING.is_match(trimmed) || label) && says_fixed(trimmed);
            }
            for &(start, end, number) in &refs {
                if fixed_by_keyword(line, start, end) {
                    numbers.push(number);
                }
            }
        }
        numbers
    }
}

/// What follows `phrase` at the start of `text`, ignoring case. A word
/// that goes on past it ("depends onto #12") has no reference right after.
fn after_phrase<'a>(text: &'a str, phrase: &str) -> Option<&'a str> {
    let head = text.get(..phrase.len())?;
    head.eq_ignore_ascii_case(phrase)
        .then(|| &text[phrase.len()..])
}

/// The lines of `text` with blank lines dropped and each paragraph's
/// wrapped lines joined: a line continues the one before unless it starts
/// a block, or follows a heading. Headings and list items stay lines.
fn paragraphs(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut open = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            open = false;
            continue;
        }
        match lines.last_mut() {
            Some(last) if open && !BLOCK.is_match(line) => {
                last.push(' ');
                last.push_str(line.trim());
            }
            _ => lines.push(line.to_string()),
        }
        open = !HEADING.is_match(line.trim_start());
    }
    lines
}

/// Whether a keyword comes before the reference at `start..end` within
/// its sentence, and no negation near them says otherwise.
fn fixed_by_keyword(line: &str, start: usize, end: usize) -> bool {
    KEYWORD.find_iter(&line[..start]).any(|keyword| {
        let gap = &line[keyword.end()..start];
        if gap.len() > WINDOW || BREAK.is_match(gap) {
            return false;
        }
        let bare = BARE.contains(&keyword.as_str().to_lowercase().as_str());
        if bare && !gap.chars().all(|c| c.is_whitespace() || ":[(".contains(c)) {
            return false;
        }
        let from = BREAK
            .find_iter(&line[..keyword.start()])
            .last()
            .map_or(0, |b| b.end());
        let to = BREAK.find_at(line, end).map_or(line.len(), |b| b.start());
        let before: Vec<&str> = line[from..keyword.start()].split_whitespace().collect();
        let before = before[before.len().saturating_sub(NEGATION_BEFORE)..].join(" ");
        let after: Vec<&str> = line[end..to]
            .split_whitespace()
            .take(NEGATION_AFTER)
            .collect();
        ![before.as_str(), gap, &after.join(" ")]
            .iter()
            .any(|text| NEGATION.is_match(text))
    })
}

/// Whether a heading or label says what follows is fixed.
fn says_fixed(line: &str) -> bool {
    KEYWORD.is_match(line) && !NEGATION.is_match(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Change, Commit, ItemKind, ItemState};

    fn item(title: &str, body: &str, headlines: &[&str], closes: &[u64]) -> Item {
        let at = "2026-01-01T00:00:00Z".parse().unwrap();
        Item {
            repo: "o/n".into(),
            number: 100,
            kind: ItemKind::Change,
            url: "https://github.com/o/n/pull/100".into(),
            title: title.into(),
            body: body.into(),
            author: None,
            state: ItemState::Open,
            state_reason: None,
            created_at: at,
            updated_at: at,
            closed_at: None,
            labels: Vec::new(),
            thumbs_up: 0,
            comment_count: 0,
            change: Some(Change {
                draft: false,
                merged_at: None,
                base_ref: "main".into(),
                base_sha: String::new(),
                head_ref: "pr".into(),
                head_sha: String::new(),
                head_repo: None,
                additions: 0,
                deletions: 0,
                file_count: 0,
                commit_count: 0,
                files: Vec::new(),
                commits: headlines
                    .iter()
                    .map(|headline| Commit {
                        sha: String::new(),
                        headline: headline.to_string(),
                        author: None,
                        authored_at: at,
                    })
                    .collect(),
                closes: closes
                    .iter()
                    .map(|&number| ItemRef {
                        repo: "o/n".into(),
                        number,
                    })
                    .collect(),
            }),
        }
    }

    /// Every number below 90 is an issue.
    fn fixed(item: &Item) -> Vec<(u64, How)> {
        Finder::new("o/n")
            .fixes(item, |n| n < 90)
            .into_iter()
            .map(|fix| (fix.issue.number, fix.how))
            .collect()
    }

    fn in_body(body: &str) -> Vec<u64> {
        fixed(&item("t", body, &[], &[]))
            .into_iter()
            .map(|(n, _)| n)
            .collect()
    }

    #[test]
    fn a_claim_needs_a_keyword_in_the_title_too() {
        let claimed = |item: &Item| -> Vec<(u64, How)> {
            Finder::new("o/n")
                .claims(item, |n| n < 90)
                .into_iter()
                .map(|fix| (fix.issue.number, fix.how))
                .collect()
        };
        let follow_up = item("Follow-up to #12: handle the empty case", "", &[], &[]);
        assert_eq!(fixed(&follow_up), [(12, How::Title)]);
        assert!(claimed(&follow_up).is_empty());
        let fix = item("Fix the causal mask (#12)", "", &[], &[]);
        assert_eq!(claimed(&fix), [(12, How::Title)]);
        // A claim in the body still counts when the title only names it.
        let named = item("Follow-up to #12", "Fixes #12.", &[], &[]);
        assert_eq!(claimed(&named), [(12, How::Body)]);
    }

    #[test]
    fn a_keyword_before_a_reference_in_its_sentence_fixes_it() {
        assert_eq!(
            in_body(
                "Fixes #1. This fixes issue https://github.com/o/n/issues/2 and adds f16.\n\
                 Closes the kernel-vendoring portion of #3.\n\
                 Fix for o/n#4, and toward #5 and #6."
            ),
            [1, 2, 3, 4, 5, 6]
        );
    }

    #[test]
    fn a_reference_in_another_sentence_or_far_away_is_not_fixed() {
        assert!(in_body("Fixes a crash in the loader. See #7 for details.").is_empty());
        assert!(in_body("Fixes a crash; #7 is another one.").is_empty());
        let far = format!("Fixes the {} in #7", "x".repeat(WINDOW));
        assert!(in_body(&far).is_empty());
    }

    #[test]
    fn a_negation_near_the_keyword_or_reference_fixes_nothing() {
        assert!(in_body("A fix for #8 would not address it.").is_empty());
        assert!(in_body("This doesn't fix #8.").is_empty());
        // The next sentence is not negated.
        assert_eq!(in_body("Not a duplicate. Fixes #8."), [8]);
        // Words describing the bug may negate.
        assert_eq!(
            in_body(
                "This fixes issue https://github.com/o/n/issues/12 where f16 weights don't load.\n\n\
                 Fixes #5 so the loader no longer crashes.\n\n\
                 Not ideal, but this fixes #3."
            ),
            [3, 5, 12]
        );
    }

    #[test]
    fn close_and_address_count_only_right_before_a_reference() {
        assert!(in_body("This is close to the approach in #9, but fused.").is_empty());
        assert!(in_body("It moves the address of #9 elsewhere.").is_empty());
        assert_eq!(in_body("Close #9. Address: [#10](x)."), [9, 10]);
    }

    #[test]
    fn a_sentence_wrapped_across_lines_is_one() {
        let body = "This PR fixes the out-of-bounds read that was reported\n\
                    in #34 when the batch is empty.\n\
                    \n\
                    ## Notes\n\
                    See #35.";
        assert_eq!(in_body(body), [34]);
    }

    #[test]
    fn a_heading_that_fixes_covers_the_list_under_it() {
        let body = "## Related issues fixed with this PR\n\n\
                    * https://github.com/o/n/issues/11\n\
                    * #12\n\
                    \n\
                    The rest mentions #13.\n\
                    - #14\n\
                    ## Related Issues\n\
                    - #15\n\
                    **Part of:**\n\
                    issue #16\n\
                    \n\
                    ## Fixes\n\
                    - #17 Model fails to load in f16, unlike #18\n\
                    - #19 Wrong dtype";
        assert_eq!(in_body(body), [11, 12, 16, 17, 19]);
        // A sentence that starts with a reference is no list, whatever
        // follows it, and ends the section.
        for line in [
            "#21 is also related",
            "#21 is also related to #22",
            "#21 and #22 are also related",
        ] {
            let body = format!("## Fixes\n\n{line}\n\n- #23");
            assert_eq!(in_body(&body), [0u64; 0], "{line}");
        }
        // References joined by "and" are a list.
        let body = "## Fixes\n\n#24, #25 and #26\n\n- #27";
        assert_eq!(in_body(body), [24, 25, 26, 27]);
    }

    #[test]
    fn the_title_names_what_it_fixes_and_commits_need_a_keyword() {
        let found = fixed(&item(
            "Fix RmsNorm backward (issue #21)",
            "",
            &["Fix #22", "Mention #23"],
            &[24],
        ));
        assert_eq!(
            found,
            [(21, How::Title), (22, How::Commit), (24, How::Closes)]
        );
    }

    #[test]
    fn only_issues_count_and_the_strongest_way_is_kept() {
        // #95 is a pull request; #31 is closed by the source and named in
        // the body too.
        let found = fixed(&item("t", "Fixes #95 and #31.", &[], &[31]));
        assert_eq!(found, [(31, How::Closes)]);
    }

    #[test]
    fn a_line_that_starts_with_a_phrase_declares_what_it_is_built_on() {
        let finder = Finder::new("o/n");
        let phrases = ["depends on".to_string(), "Stacked on".to_string()];
        let declared = |text: &str| finder.declared(text, &phrases);
        assert_eq!(
            declared(
                "Adds a lemma.\n\n---\n\n- [ ] depends on: #12\n- [ ] Depends on #13, #14 and \
                 https://github.com/o/n/pull/15 [the API]\n* [x] depends on: #16\n\
                 stacked on o/n#17\n1. [ ] depends on: #18 (after #19)"
            ),
            [12, 13, 14, 15, 17, 18]
        );
        // Prose, a commented line, another repository, a template's
        // placeholder and a longer word aren't declarations.
        assert!(
            declared(
                "This depends on #20.\n<!-- - [ ] depends on: #21 -->\n<!--\n- [ ] depends on: \
                 #22\n-->\n- [ ] depends on: other/repo#23\n- [ ] depends on: #abc [optional \
                 extra text]\n- [ ] depends onto #24\n- [ ] depends on: see #25"
            )
            .is_empty()
        );
        assert!(finder.declared("- [ ] depends on: #26", &[]).is_empty());
    }

    #[test]
    fn a_number_inside_a_word_or_path_is_no_reference() {
        assert!(in_body("Fixes abc#41, x/#42, #43abc and other/repo#44.").is_empty());
        assert!(in_body("Fixes https://github.com/o/n2/issues/45.").is_empty());
        // Names ignore case.
        assert_eq!(
            in_body("Fixes https://github.com/O/N/issues/46 and O/n#47."),
            [46, 47]
        );
    }
}
