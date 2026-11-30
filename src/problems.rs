//! Problems (M1 step 10): open issues that report one problem, so that a
//! pull request that closes three reports of it solves one problem, and one
//! that closes three different issues solves three.
//!
//! Issues are one problem when they share a fix and their titles share a
//! word that is rare among the open issues' titles: "Vulkan support" and
//! "Vulkan accelerator backend" share `vulkan`, which three titles of 547
//! hold. A common word ("cuda", "support") only says two issues are in the
//! same area, and a fix can close issues that are not one problem. Among
//! few titles counts can't tell a common word from a rare one, so the
//! words any issue's title might use ("the", "fails", "error") never are.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

/// A word is rare when at most one title in this many holds it...
const RARE_ONE_IN: usize = 100;
/// ...or at most this many, among few titles.
const RARE_AT_LEAST: usize = 3;

/// Words any issue's title might use, whatever it is about: never rare.
const COMMON: &[&str] = &[
    "a", "add", "an", "and", "are", "as", "at", "be", "bug", "but", "by", "can", "cannot", "crash",
    "crashes", "doesn", "does", "don", "error", "errors", "fail", "failed", "fails", "failure",
    "feature", "fix", "for", "from", "how", "if", "in", "into", "is", "issue", "it", "its", "new",
    "no", "not", "of", "on", "or", "panic", "panics", "request", "support", "t", "the", "to",
    "use", "using", "when", "with", "without", "work", "working", "works", "wrong",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    /// Its issues, by number.
    pub issues: Vec<u64>,
    /// The rare words that made them one, shared by the titles of two of
    /// them that share a fix. Empty for a problem of one issue.
    pub words: Vec<String>,
}

/// The words of a title: its runs of letters and digits, lowercase, not
/// only digits. `_` parts an identifier, so `arg_sort_last_dim` holds
/// `sort`.
pub fn words(title: &str) -> BTreeSet<String> {
    title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty() && !word.bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_ascii_lowercase)
        .collect()
}

/// `issues` (number, title, the changes that fix it) as problems, in the
/// order of their first issues. `titles` are every open issue's, which say
/// what words are rare.
pub fn group<'a>(
    issues: &[(u64, &str, Vec<u64>)],
    titles: impl IntoIterator<Item = &'a str>,
) -> Vec<Problem> {
    let mut held: BTreeMap<String, usize> = BTreeMap::new();
    let mut count = 0;
    for title in titles {
        count += 1;
        for word in words(title) {
            *held.entry(word).or_default() += 1;
        }
    }
    let rare = RARE_AT_LEAST.max(count / RARE_ONE_IN);
    let rare_words: Vec<BTreeSet<String>> = issues
        .iter()
        .map(|(_, title, _)| {
            words(title)
                .into_iter()
                .filter(|word| !COMMON.contains(&word.as_str()))
                .filter(|word| held.get(word).is_none_or(|&n| n <= rare))
                .collect()
        })
        .collect();

    // Join issues that share a fix and a rare word.
    let mut root: Vec<usize> = (0..issues.len()).collect();
    fn find(root: &mut [usize], i: usize) -> usize {
        let mut at = i;
        while root[at] != at {
            root[at] = root[root[at]];
            at = root[at];
        }
        at
    }
    let mut why: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    for i in 0..issues.len() {
        for j in i + 1..issues.len() {
            if !issues[i].2.iter().any(|fix| issues[j].2.contains(fix)) {
                continue;
            }
            let shared: BTreeSet<String> = rare_words[i]
                .intersection(&rare_words[j])
                .cloned()
                .collect();
            if shared.is_empty() {
                continue;
            }
            let (a, b) = (find(&mut root, i), find(&mut root, j));
            let mut words = why.remove(&a).unwrap_or_default();
            words.extend(why.remove(&b).unwrap_or_default());
            words.extend(shared);
            root[b] = a;
            why.insert(a, words);
        }
    }

    let mut problems: Vec<Problem> = Vec::new();
    let mut at: BTreeMap<usize, usize> = BTreeMap::new();
    for (i, (number, _, _)) in issues.iter().enumerate() {
        let r = find(&mut root, i);
        let p = *at.entry(r).or_insert_with(|| {
            problems.push(Problem {
                issues: Vec::new(),
                words: why.get(&r).into_iter().flatten().cloned().collect(),
            });
            problems.len() - 1
        });
        problems[p].issues.push(*number);
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Titles of other open issues, so that `cuda` and `support` are
    /// common and the rest rare.
    fn others() -> Vec<String> {
        (0..400)
            .map(|i| match i % 4 {
                0 => format!("cuda issue on {i}"),
                1 => format!("support for thing {i}"),
                2 => format!("slice {i} misbehaves"),
                _ => format!("other {i}"),
            })
            .collect()
    }

    fn grouped(issues: &[(u64, &str, Vec<u64>)]) -> Vec<Problem> {
        let others = others();
        let titles = issues
            .iter()
            .map(|(_, title, _)| *title)
            .chain(others.iter().map(String::as_str));
        group(issues, titles)
    }

    #[test]
    fn issues_sharing_a_fix_and_a_rare_word_are_one_problem() {
        let issues = [
            (1810, "Vulkan support", vec![4110]),
            (3272, "Added support for Vulkan, any interest?", vec![4110]),
            (
                3985,
                "Vulkan accelerator backend (Device::Vulkan)",
                vec![4110],
            ),
            (2181, "`sort_last_dim` fails on cuda", vec![3955]),
            (2361, "arg_sort_last_dim on CUDA does not work", vec![3955]),
        ];
        let problems = grouped(&issues);
        assert_eq!(
            problems,
            [
                Problem {
                    issues: vec![1810, 3272, 3985],
                    words: vec!["vulkan".into()],
                },
                Problem {
                    issues: vec![2181, 2361],
                    words: vec!["dim".into(), "last".into(), "sort".into()],
                },
            ]
        );
    }

    #[test]
    fn a_fix_of_different_problems_solves_each() {
        let issues = [
            // One fix, two problems: only common words are shared.
            (3095, "Support step parameter in slice_assign", vec![3615]),
            (3534, "from_slice returns Ok on a bad shape", vec![3615]),
            // A rare word, but no fix in common.
            (3884, "maxpool drops the kernel name", vec![3895, 3920]),
            (3886, "maxpool kernels are unreachable", vec![3911]),
            // Alone.
            (9, "Vulkan support", vec![1]),
        ];
        let problems = grouped(&issues);
        let numbers: Vec<&[u64]> = problems.iter().map(|p| p.issues.as_slice()).collect();
        assert_eq!(numbers, [&[3095][..], &[3534], &[3884], &[3886], &[9]]);
        assert!(problems.iter().all(|p| p.words.is_empty()));
    }

    #[test]
    fn few_titles_still_have_rare_words() {
        // Three titles hold `vulkan`, of only three: still rare.
        let issues = [
            (1, "Vulkan support", vec![7]),
            (2, "Vulkan backend", vec![7]),
            (3, "Vulkan again", vec![7]),
        ];
        let titles = issues.iter().map(|(_, title, _)| *title);
        assert_eq!(group(&issues, titles).len(), 1);
        // Among few titles, words any title might use are still common:
        // one fix of two different failures solves two problems.
        let issues = [
            (1, "Slice fails on the empty tensor", vec![7]),
            (2, "Matmul fails on f16", vec![7]),
        ];
        let others: Vec<String> = (0..18).map(|i| format!("thing {i}")).collect();
        let titles = issues
            .iter()
            .map(|(_, title, _)| *title)
            .chain(others.iter().map(String::as_str));
        assert_eq!(group(&issues, titles).len(), 2);
        assert_eq!(
            words("arg_sort_last_dim, 2 of F16"),
            ["arg", "dim", "f16", "last", "of", "sort"]
                .map(String::from)
                .into()
        );
    }
}
