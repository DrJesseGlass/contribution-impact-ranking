//! What `together` prints: for each plan, the pull requests to merge in
//! order, those left out with why, and those that then need a rebase.

use super::text::describe_hours;
use super::{Report, ascii};
use crate::fork::{Breaks, Built, StepRun};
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

/// How a branch made from a plan was built (see [`crate::fork`]): how its
/// last commit did, each pull request left out once built with why, and
/// whether the revision fails a step itself, in ASCII.
pub fn built_text(built: &Built, report: &Report) -> String {
    let mut out = String::new();
    let place = |n: u64| {
        report.change(n).map_or_else(
            || format!("#{n}"),
            |c| format!("#{n} {} #{}", c.lane.name(), c.rank),
        )
    };
    let printed = |out: &mut String, step: &StepRun| {
        out.push_str(&format!("{}:\n", took(step)));
        for line in step.output.lines() {
            out.push_str(&format!("      | {line}\n"));
        }
    };
    if !built.left_out.is_empty() {
        out.push_str(&format!("Left out once built, {}:\n", built.left_out.len()));
        for broken in &built.left_out {
            match &broken.why {
                Breaks::Fails { step } => {
                    out.push_str(&format!(
                        "  {}: fails {}, twice, once merged after those before it, which pass \
                         it; ",
                        place(broken.number),
                        step.name
                    ));
                    printed(&mut out, step);
                }
                Breaks::Conflicts => out.push_str(&format!(
                    "  {}: its merge conflicts with those before it, without those above\n",
                    place(broken.number)
                )),
                Breaks::StackedOn { on } => out.push_str(&format!(
                    "  {}: stacked on #{on}, which fails\n",
                    place(broken.number)
                )),
            }
        }
    }
    match (&built.revision, built.run.failed()) {
        (Some(revision), Some(failed)) => {
            let step = revision.failed().unwrap_or(failed);
            let rev = format!("{} ({})", report.rev, report.short_commit());
            let fails = match step.name == failed.name {
                true => format!("so does {rev} itself"),
                false => format!("{rev} itself fails {}, a step before it", step.name),
            };
            out.push_str(&format!(
                "The branch fails {}, and {fails}, twice, so which merge fails the branch's \
                 step isn't known, and none is left out for it; ",
                failed.name
            ));
            printed(&mut out, step);
        }
        // Stopped before the merge that fails it was found.
        (None, Some(failed)) => {
            out.push_str(&format!("The branch fails {}; ", failed.name));
            printed(&mut out, failed);
        }
        // Stopped before it was run.
        (_, None) if built.run.steps.is_empty() => {}
        (_, None) => {
            let steps: Vec<String> = (built.run.steps.iter())
                .map(|step| format!("{} in {}", step.name, describe_seconds(step.seconds)))
                .collect();
            out.push_str(&format!("Built: it passes {}.\n", steps.join(", ")));
        }
    }
    if built.stopped {
        out.push_str(&format!("{}\n", stopped(built)));
    }
    ascii(&out)
}

/// What a build stopped at the time it was given hadn't done.
pub(super) fn stopped(built: &Built) -> &'static str {
    match built.run.steps.is_empty() {
        true => {
            "The build was stopped at the time it was given, before the branch as it stands passed or \
             failed its steps."
        }
        false => {
            "The build was stopped at the time it was given, before the merge that fails it was \
             found."
        }
    }
}

/// When it failed, and how much of what it printed is quoted: from the
/// line its `quote_from` matches, or its last.
pub(super) fn took(step: &StepRun) -> String {
    let lines = step.output.lines().count();
    format!(
        "after {}, {lines} line{} of what it printed",
        describe_seconds(step.seconds),
        if lines == 1 { "" } else { "s" }
    )
}

/// `seconds` as seconds under two minutes, else minutes to the nearest,
/// under two hours of them, else hours and minutes.
pub(super) fn describe_seconds(seconds: u64) -> String {
    let minutes = (seconds + 30) / 60;
    match (seconds, minutes) {
        (0..120, _) => format!("{seconds} s"),
        (_, 0..120) => format!("{minutes} min"),
        _ => format!("{} h {} min", minutes / 60, minutes % 60),
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_ascii_uppercase().to_string() + chars.as_str()
    })
}
