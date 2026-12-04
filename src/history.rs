//! The backlog's history: a CSV with a row of counts a day, open pull
//! requests and issues, each lane and each check. The daily workflow
//! commits it, which also keeps GitHub from turning off its schedule.

use anyhow::{Result, bail};

use crate::checks;
use crate::model::{Item, ItemKind, ItemState};
use crate::order::Lane;
use crate::report::Report;

/// One day's counts, column by column: the day the snapshot was brought
/// up to date (UTC), the commit changes were compared with, the open pull
/// requests and issues, each lane's pull requests, and the pull requests
/// breaking each check. A snapshot not known to be up to date has no day.
pub fn counts(report: &Report, items: &[Item]) -> Result<Vec<(String, String)>> {
    let Some(day) = report.synced_at else {
        bail!("the snapshot has not been brought up to date: run `snapshot` first");
    };
    let issues = items
        .iter()
        .filter(|item| item.kind == ItemKind::Issue && item.state == ItemState::Open)
        .count();
    let mut row = vec![
        ("date".to_string(), day.strftime("%Y-%m-%d").to_string()),
        ("commit".to_string(), report.commit.clone()),
        (
            "pull_requests".to_string(),
            report.changes.len().to_string(),
        ),
        ("issues".to_string(), issues.to_string()),
    ];
    for lane in Lane::ALL {
        let count = report.lanes.get(&lane).map_or(0, Vec::len);
        row.push((lane.name().to_string(), count.to_string()));
    }
    for name in checks::NAMES {
        let count = report
            .changes
            .iter()
            .filter(|change| change.checks.iter().any(|check| check.name() == name))
            .count();
        row.push((name.replace('-', "_"), count.to_string()));
    }
    Ok(row)
}

/// `2026-12-04: 493 pull requests, 550 issues; fast 106, ...`.
pub fn describe(row: &[(String, String)]) -> String {
    let value = |name: &str| {
        row.iter()
            .find(|(column, _)| column == name)
            .map_or("", |(_, value)| value.as_str())
    };
    let rest: Vec<String> = row
        .iter()
        .skip(4)
        .map(|(column, value)| format!("{} {value}", column.replace('_', "-")))
        .collect();
    format!(
        "{}: {} pull requests, {} issues; {}",
        value("date"),
        value("pull_requests"),
        value("issues"),
        rest.join(", ")
    )
}

/// `history`, a CSV as this writes it, with `row` in it: in place of the
/// row of its date, or else added, the rows in date order. A column the
/// history lacks is added, empty in the rows before; one `row` lacks is
/// kept, after `row`'s, and empty in it.
pub fn merge(history: &str, row: &[(String, String)]) -> Result<String> {
    let mut lines = history.lines().filter(|line| !line.trim().is_empty());
    let old_columns: Vec<&str> = lines
        .next()
        .map_or(Vec::new(), |line| line.split(',').collect());
    let mut rows: Vec<Vec<(&str, &str)>> = Vec::new();
    for (i, line) in lines.enumerate() {
        let values: Vec<&str> = line.split(',').collect();
        if values.len() != old_columns.len() {
            bail!(
                "row {} of the history has {} values for {} columns",
                i + 2,
                values.len(),
                old_columns.len()
            );
        }
        rows.push(old_columns.iter().copied().zip(values).collect());
    }
    if !old_columns.is_empty() && old_columns[0] != "date" {
        bail!(
            "the history's first column is {:?}, not date",
            old_columns[0]
        );
    }
    for (column, value) in row {
        if value.contains([',', '"', '\n', '\r']) {
            bail!("{column} {value:?} can't be a CSV value as the history writes them");
        }
    }

    let mut columns: Vec<&str> = row.iter().map(|(column, _)| column.as_str()).collect();
    for column in &old_columns {
        if !columns.contains(column) {
            columns.push(column);
        }
    }
    let date = |values: &[(&str, &str)]| {
        values
            .iter()
            .find(|(column, _)| *column == "date")
            .map_or("", |(_, value)| *value)
            .to_string()
    };
    let new: Vec<(&str, &str)> = row
        .iter()
        .map(|(column, value)| (column.as_str(), value.as_str()))
        .collect();
    let day = date(&new);
    rows.retain(|values| date(values) != day);
    rows.push(new);
    rows.sort_by_key(|values| date(values));

    let mut out = columns.join(",");
    out.push('\n');
    for values in &rows {
        let line: Vec<&str> = columns
            .iter()
            .map(|column| {
                values
                    .iter()
                    .find(|(name, _)| name == column)
                    .map_or("", |(_, value)| *value)
            })
            .collect();
        out.push_str(&line.join(","));
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(values: &[(&str, &str)]) -> Vec<(String, String)> {
        values
            .iter()
            .map(|(column, value)| (column.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn a_first_row_starts_the_history() {
        let day = row(&[("date", "2026-12-04"), ("pull_requests", "493")]);
        assert_eq!(
            merge("", &day).unwrap(),
            "date,pull_requests\n2026-12-04,493\n"
        );
    }

    #[test]
    fn a_day_has_one_row_and_the_days_are_in_order() {
        let history = "date,pull_requests\n2026-12-02,490\n2026-12-04,493\n";
        let again = row(&[("date", "2026-12-04"), ("pull_requests", "495")]);
        assert_eq!(
            merge(history, &again).unwrap(),
            "date,pull_requests\n2026-12-02,490\n2026-12-04,495\n"
        );
        let between = row(&[("date", "2026-12-03"), ("pull_requests", "491")]);
        assert_eq!(
            merge(history, &between).unwrap(),
            "date,pull_requests\n2026-12-02,490\n2026-12-03,491\n2026-12-04,493\n"
        );
    }

    #[test]
    fn a_new_column_is_empty_before_and_an_old_one_is_kept() {
        let history = "date,pull_requests,stale\n2026-12-03,490,7\n";
        let day = row(&[
            ("date", "2026-12-04"),
            ("pull_requests", "493"),
            ("new", "2"),
        ]);
        assert_eq!(
            merge(history, &day).unwrap(),
            "date,pull_requests,new,stale\n2026-12-03,490,,7\n2026-12-04,493,2,\n"
        );
    }

    #[test]
    fn a_history_it_cant_read_is_left_alone() {
        let day = row(&[("date", "2026-12-04"), ("pull_requests", "493")]);
        assert!(merge("date,pull_requests\n2026-12-03,490,1\n", &day).is_err());
        assert!(merge("pull_requests,date\n490,2026-12-03\n", &day).is_err());
        let comma = row(&[("date", "2026-12-04"), ("commit", "a,b")]);
        assert!(merge("", &comma).is_err());
    }

    #[test]
    fn the_counts_say_what_they_count() {
        let day = row(&[
            ("date", "2026-12-04"),
            ("commit", "27c71477232e"),
            ("pull_requests", "493"),
            ("issues", "550"),
            ("fast", "106"),
            ("too_large", "61"),
        ]);
        assert_eq!(
            describe(&day),
            "2026-12-04: 493 pull requests, 550 issues; fast 106, too-large 61"
        );
    }
}
