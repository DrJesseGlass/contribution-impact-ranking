//! What `together` prints: for each plan, the pull requests to merge in
//! order, those left out with why, and those that then need a rebase.

use super::text::describe_hours;
use super::{Report, ascii};
use crate::together::Plan;

/// `together` as text: a block per plan, a line per pull request.
pub fn together_text(plans: &[Plan], report: &Report) -> String {
    let mut out = String::new();
    for (i, plan) in plans.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        describe_plan(&mut out, plan, report);
    }
    // Titles and paths from the source, spelled in ASCII.
    ascii(&out)
}

/// The message of the commit that merges `number` into a branch made from
/// a plan: its number and title, in ASCII. Nothing in it moves with the
/// backlog, as a place or a score does, so the same set makes the same
/// branch. Nor does it name an issue or pull request as GitHub links one,
/// by a link or `#` and its number: pushed to a fork, a commit that does
/// shows on that issue's timeline, again each time the branch is made
/// anew.
pub fn merge_message(report: &Report, number: u64) -> String {
    match report.change(number) {
        Some(change) => format!(
            "Merge pull request {number}: {}\n",
            unlinked(&ascii(&change.title))
        ),
        None => format!("Merge pull request {number}\n"),
    }
}

/// `text` without what GitHub takes for a link to an issue or pull
/// request: `#` before a number, as in `#12` or `owner/name#12`, is
/// `number `, `GH-12` is `GH 12`, and a link loses its `http://` or
/// `https://`.
fn unlinked(text: &str) -> String {
    let text = text.replace("https://", "").replace("http://", "");
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let digit = chars.peek().is_some_and(char::is_ascii_digit);
        match c {
            '#' if digit => out.push_str("number "),
            '-' if digit && out.ends_with("GH") => out.push(' '),
            _ => out.push(c),
        }
    }
    out
}

fn describe_plan(out: &mut String, plan: &Plan, report: &Report) {
    let mut line = |indent: usize, text: &str| {
        out.push_str(&" ".repeat(indent));
        out.push_str(text);
        out.push('\n');
    };
    let of = |numbers: &[u64]| {
        let (score, hours) = numbers
            .iter()
            .filter_map(|&n| report.change(n))
            .fold((0.0, 0.0), |(s, h), c| (s + c.score, h + c.size.hours));
        format!("score {score:.2}, {} of review", describe_hours(hours))
    };
    let considered = match plan.scope.as_str() {
        "chosen" => format!("the {} chosen", plan.considered.len()),
        scope => format!("{scope}, its first {}", plan.considered.len()),
    };
    if plan.merge.is_empty() {
        line(0, &format!("{}: none to merge", capitalized(&considered)));
    } else {
        line(
            0,
            &format!(
                "{}: merge {}, in this order ({})",
                capitalized(&considered),
                plan.merge.len(),
                of(&plan.merge)
            ),
        );
    }
    let place = |n: u64| {
        report.change(n).map_or_else(
            || format!("#{n}"),
            |c| format!("#{n} {} #{}", c.lane.name(), c.rank),
        )
    };
    for (i, &n) in plan.merge.iter().enumerate() {
        let Some(change) = report.change(n) else {
            continue;
        };
        line(
            2,
            &format!(
                "{:>2}. {}, score {:.2}: {}",
                i + 1,
                place(n),
                change.score,
                change.title
            ),
        );
    }
    let link = |n: u64| format!("#{n}");
    let file = |f: &str| f.to_string();
    if !plan.left_out.is_empty() {
        line(2, &format!("Left out, {}:", plan.left_out.len()));
        for left in &plan.left_out {
            line(
                4,
                &format!(
                    "{}: {}",
                    place(left.number),
                    left.why.describe(&link, &file)
                ),
            );
        }
    }
    if !plan.rebase.is_empty() {
        line(2, &format!("Then needing a rebase, {}:", plan.rebase.len()));
        for rebase in &plan.rebase {
            let with: Vec<String> = rebase
                .with
                .iter()
                .map(|w| {
                    format!(
                        "#{} in {}",
                        w.number,
                        crate::together::some(&w.files, &file)
                    )
                })
                .collect();
            line(
                4,
                &format!(
                    "{}: conflicts with {}",
                    place(rebase.number),
                    with.join("; ")
                ),
            );
        }
    }
    line(
        2,
        &match plan.merged {
            true => format!(
                "Merged with git onto {} ({}), one at a time in this order.",
                report.rev,
                report.short_commit()
            ),
            false => "Not merged with git: chosen from the conflicts of each pair.".to_string(),
        },
    );
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_ascii_uppercase().to_string() + chars.as_str()
    })
}
