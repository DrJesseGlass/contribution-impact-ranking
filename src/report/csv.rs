//! The report as CSV: one row per change, in review order lane by lane,
//! for spreadsheets. Text past ASCII is spelled in ASCII where there is a
//! usual spelling (dashes, quotes, the ellipsis) and is `?` otherwise; the
//! JSON keeps it exactly.

use super::text::{
    describe_bumps, describe_check, describe_fixes, describe_reach, describe_reasons,
    describe_topics,
};
use super::{Report, numbered};
use crate::order::Lane;

const COLUMNS: &[&str] = &[
    "lane",
    "order",
    "number",
    "title",
    "url",
    "author",
    "draft",
    "updated_at",
    "types",
    "machines",
    "topics",
    "bumps",
    "reach",
    "tier",
    "lowered",
    "risk_reasons",
    "shared_source",
    "tests",
    "effective_lines",
    "own_commits",
    "review_hours",
    "votes",
    "own_votes",
    "inherited_votes",
    "fixes",
    "stacked_on",
    "base_of",
    "cluster",
    "duplicates",
    "overlaps",
    "conflicts",
    "conflicts_with_rev",
    "score",
    "checks",
    "check_evidence",
    "additions",
    "deletions",
];

pub fn csv(report: &Report) -> String {
    let mut out = String::new();
    record(&mut out, COLUMNS.iter().map(|c| c.to_string()));
    for lane in Lane::ALL {
        for number in report.lanes.get(&lane).into_iter().flatten() {
            let Some(change) = report.change(*number) else {
                continue;
            };
            let names: Vec<&str> = change.types.iter().map(|t| t.name.as_str()).collect();
            let duplicates: Vec<u64> = report.duplicates_of(*number).map(|(n, _)| n).collect();
            let bases = report
                .stack(*number)
                .map_or_else(String::new, |stack| numbered(&stack.bases));
            let flag = |on: bool| if on { "yes" } else { "no" }.to_string();
            let checks: Vec<&str> = change.checks.iter().map(|c| c.name()).collect();
            let evidence: Vec<String> = change
                .checks
                .iter()
                .map(|c| describe_check(report, *number, c))
                .collect();
            record(
                &mut out,
                [
                    lane.name().to_string(),
                    change.rank.to_string(),
                    change.number.to_string(),
                    change.title.clone(),
                    change.url.clone(),
                    change.author.clone().unwrap_or_default(),
                    flag(change.draft),
                    change.updated_at.to_string(),
                    names.join(", "),
                    change.machines.join(", "),
                    describe_topics(&change.topics),
                    describe_bumps(&change.bumps),
                    describe_reach(change),
                    change.risk.tier.name().to_string(),
                    flag(change.risk.lowered),
                    describe_reasons(&change.risk).join("; "),
                    format!("{}", change.risk.shared_source),
                    flag(change.risk.tests),
                    format!("{}", change.size.effective),
                    flag(change.own_commits),
                    format!("{:.2}", change.size.hours),
                    change.votes.total().to_string(),
                    change.votes.own.to_string(),
                    change.votes.inherited().to_string(),
                    describe_fixes(&change.votes, &report.repository).join("; "),
                    bases,
                    numbered(&change.base_of),
                    change
                        .cluster
                        .map_or_else(String::new, |c| (c + 1).to_string()),
                    numbered(&duplicates),
                    report.overlaps_of(*number).count().to_string(),
                    numbered(&change.conflicts),
                    flag(change.conflicts_with_rev),
                    format!("{}", change.score),
                    checks.join(", "),
                    // Evidence holds "; " itself.
                    evidence.join(" | "),
                    change.additions.to_string(),
                    change.deletions.to_string(),
                ],
            );
        }
    }
    out
}

/// One CSV record: a field with a comma, quote or line break is quoted,
/// its quotes doubled. Lines end in CRLF, as RFC 4180 has it. A field a
/// spreadsheet would read as a formula (a title starting with `=`, say)
/// starts with `'`, which spreadsheets take as "this is text".
fn record(out: &mut String, fields: impl IntoIterator<Item = String>) {
    for (i, field) in fields.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let mut field = ascii(&field);
        if field.starts_with(['=', '+', '-', '@', '\t', '\r']) {
            field.insert(0, '\'');
        }
        if field.contains([',', '"', '\n', '\r']) {
            out.push('"');
            out.push_str(&field.replace('"', "\"\""));
            out.push('"');
        } else {
            out.push_str(&field);
        }
    }
    out.push_str("\r\n");
}

/// `text` in ASCII: the usual spelling of common punctuation, nothing for
/// invisible characters, and `?` for the rest.
pub(super) fn ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            ' '..='~' | '\n' | '\r' | '\t' => out.push(c),
            '\u{2018}' | '\u{2019}' | '\u{2032}' => out.push('\''),
            '\u{201c}' | '\u{201d}' | '\u{2033}' => out.push('"'),
            '\u{2010}'..='\u{2015}' | '\u{2212}' => out.push('-'),
            '\u{2026}' => out.push_str("..."),
            '\u{00a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' => out.push(' '),
            '\u{00d7}' => out.push('x'),
            '\u{2192}' => out.push_str("->"),
            '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}' => {}
            _ => out.push('?'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_are_quoted_only_when_they_must_be() {
        let mut out = String::new();
        record(
            &mut out,
            ["plain", "a, b", "say \"hi\"", "two\nlines", ""].map(String::from),
        );
        assert_eq!(out, "plain,\"a, b\",\"say \"\"hi\"\"\",\"two\nlines\",\r\n");
    }

    #[test]
    fn a_field_a_spreadsheet_would_run_is_text() {
        let mut out = String::new();
        record(
            &mut out,
            [
                "=HYPERLINK(\"x\",\"y\")",
                "+1",
                "-fix",
                "@sum",
                "\tx",
                "a=b",
                "#3 +1",
            ]
            .map(String::from),
        );
        assert_eq!(
            out,
            "\"'=HYPERLINK(\"\"x\"\",\"\"y\"\")\",'+1,'-fix,'@sum,'\tx,a=b,#3 +1\r\n"
        );
    }

    #[test]
    fn a_line_break_stays_one_and_is_quoted() {
        let mut out = String::new();
        record(&mut out, ["first\r\nsecond".to_string()]);
        assert_eq!(out, "\"first\r\nsecond\"\r\n");
    }

    #[test]
    fn text_past_ascii_is_spelled_in_ascii() {
        assert_eq!(
            ascii(
                "\u{2060}fix(core): cache \u{2014} INT8 {-1, 0, +1}\u{2026} 2\u{00d7} \u{4f60}\u{2060}"
            ),
            "fix(core): cache - INT8 {-1, 0, +1}... 2x ?"
        );
    }
}
