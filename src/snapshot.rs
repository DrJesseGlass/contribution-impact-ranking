//! Brings the local snapshot up to date with the source.
//!
//! Each kind (pull requests, issues) keeps a watermark: the latest
//! `updatedAt` seen. A later run lists items in every state, newest update
//! first, and stops at the first one older than the watermark, so it fetches
//! only what changed, including items that closed or merged. The watermark is
//! the latest update actually seen, not the time of the run, so an item
//! updated mid-run is picked up next time rather than lost.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use jiff::Timestamp;

use crate::github::{GitHub, Scope, Transport};
use crate::model::{Item, ItemKind, ItemState};
use crate::store::Store;

/// What one sync of one kind did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Synced {
    pub kind: ItemKind,
    /// Where an incremental sync started; `None` for a full one.
    pub since: Option<Timestamp>,
    /// Items fetched from the source.
    pub fetched: usize,
    pub added: usize,
    pub updated: usize,
    /// Tracked items that are no longer open.
    pub closed: usize,
    /// Items that are not open and were never tracked, so not stored.
    pub skipped: usize,
    /// Open items in the snapshot afterwards.
    pub open: u64,
    /// After a full sync: how many open items the source says there are.
    pub open_per_source: Option<u64>,
}

/// Syncs pull requests, then issues. Each kind is saved as soon as it is
/// fetched, so a failure in the second keeps the first.
///
/// A full sync lists every open item instead of what changed, and re-fetches
/// tracked items that are no longer listed as open, to learn how they closed.
pub fn sync<T: Transport>(
    github: &GitHub<T>,
    store: &mut Store,
    repo: &str,
    full: bool,
) -> Result<Vec<Synced>> {
    [ItemKind::Change, ItemKind::Issue]
        .into_iter()
        .map(|kind| sync_kind(github, store, repo, kind, full))
        .collect()
}

fn sync_kind<T: Transport>(
    github: &GitHub<T>,
    store: &mut Store,
    repo: &str,
    kind: ItemKind,
    full: bool,
) -> Result<Synced> {
    let previous = store.watermark(repo, kind)?;
    let since = if full { None } else { previous };
    let scope = since.map_or(Scope::Open, Scope::UpdatedSince);
    let listing = github.list(kind, scope)?;
    let known = store.states(repo, kind)?;

    let mut synced = Synced {
        kind,
        since,
        fetched: listing.items.len(),
        added: 0,
        updated: 0,
        closed: 0,
        skipped: 0,
        open: 0,
        open_per_source: listing.total,
    };
    // Never move backwards: a full sync of open items can end below the old
    // watermark, which still holds.
    let watermark = listing
        .items
        .iter()
        .map(|item| item.updated_at)
        .max()
        .max(previous);
    let listed: HashSet<u64> = listing.items.iter().map(|item| item.number).collect();
    let mut keep = Vec::new();
    for item in listing.items {
        tally(&mut synced, &known, item, &mut keep);
    }

    if scope == Scope::Open {
        let mut gone: Vec<u64> = known
            .iter()
            .filter(|&(number, &state)| state == ItemState::Open && !listed.contains(number))
            .map(|(&number, _)| number)
            .collect();
        gone.sort_unstable();
        if !gone.is_empty() {
            let refreshed = github.items(&gone)?;
            synced.fetched += refreshed.len();
            for item in refreshed {
                tally(&mut synced, &known, item, &mut keep);
            }
        }
    }

    store.save_sync(repo, kind, &keep, watermark)?;
    synced.open = store.count(repo, kind, ItemState::Open)?;
    Ok(synced)
}

/// Counts `item` and keeps it, unless it is closed and was never tracked.
fn tally(synced: &mut Synced, known: &HashMap<u64, ItemState>, item: Item, keep: &mut Vec<Item>) {
    let open = item.state == ItemState::Open;
    match known.get(&item.number) {
        None if !open => {
            synced.skipped += 1;
            return;
        }
        None => synced.added += 1,
        Some(ItemState::Open) if !open => synced.closed += 1,
        Some(_) => synced.updated += 1,
    }
    keep.push(item);
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::github::testing::*;

    const REPO: &str = "o/n";

    fn listing(connection: &str, nodes: Vec<Value>, next: Option<&str>, total: u64) -> Value {
        json!({ "repository": { connection: {
            "totalCount": total,
            "pageInfo": { "hasNextPage": next.is_some(), "endCursor": next },
            "nodes": nodes,
        }}})
    }

    fn merged_pr(number: u64, updated_at: &str) -> Value {
        let mut pr = open_pr(number, updated_at);
        pr["state"] = json!("MERGED");
        pr["mergedAt"] = json!(updated_at);
        pr["closedAt"] = json!(updated_at);
        pr
    }

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn state(store: &Store, number: u64) -> Option<ItemState> {
        store
            .items(REPO)
            .unwrap()
            .into_iter()
            .find(|item| item.number == number)
            .map(|item| item.state)
    }

    /// Two open PRs (#1, #2) and one open issue (#10).
    fn first_run(store: &mut Store) -> Vec<Synced> {
        let canned = Canned::new([
            listing(
                "pullRequests",
                vec![open_pr(1, "2026-11-20T00:00:00Z")],
                Some("p1"),
                2,
            ),
            listing(
                "pullRequests",
                vec![open_pr(2, "2026-11-19T00:00:00Z")],
                None,
                2,
            ),
            listing(
                "issues",
                vec![open_issue(10, "2026-11-21T00:00:00Z")],
                None,
                1,
            ),
        ]);
        let github = GitHub::new(&canned, "o", "n");
        let synced = sync(&github, store, REPO, false).unwrap();
        let asked = canned.asked.borrow();
        assert_eq!(asked.len(), 3);
        assert_eq!(asked[0].1["states"], json!(["OPEN"]));
        assert_eq!(asked[1].1["after"], "p1");
        assert!(asked[2].0.contains("issues(first: 50"));
        synced
    }

    #[test]
    fn first_run_lists_every_open_item() {
        let mut store = Store::in_memory().unwrap();
        let synced = first_run(&mut store);

        assert_eq!(
            synced[0],
            Synced {
                kind: ItemKind::Change,
                since: None,
                fetched: 2,
                added: 2,
                updated: 0,
                closed: 0,
                skipped: 0,
                open: 2,
                open_per_source: Some(2),
            }
        );
        assert_eq!((synced[1].added, synced[1].open), (1, 1));
        assert_eq!(
            store.watermark(REPO, ItemKind::Change).unwrap(),
            Some(at("2026-11-20T00:00:00Z"))
        );
        assert_eq!(
            store.watermark(REPO, ItemKind::Issue).unwrap(),
            Some(at("2026-11-21T00:00:00Z"))
        );
    }

    #[test]
    fn later_runs_fetch_only_what_changed() {
        let mut store = Store::in_memory().unwrap();
        first_run(&mut store);

        let canned = Canned::new([
            // Newest first. #2 merged; #99 closed without ever being
            // tracked; #3 predates the watermark, so the listing stops there
            // and never asks for page "more".
            listing(
                "pullRequests",
                vec![
                    open_pr(1, "2026-11-25T00:00:00Z"),
                    merged_pr(2, "2026-11-24T00:00:00Z"),
                    merged_pr(99, "2026-11-23T00:00:00Z"),
                    open_pr(3, "2026-11-18T00:00:00Z"),
                ],
                Some("more"),
                500,
            ),
            // An update exactly at the watermark still counts.
            listing(
                "issues",
                vec![
                    open_issue(10, "2026-11-21T00:00:00Z"),
                    open_issue(11, "2026-11-02T00:00:00Z"),
                ],
                Some("more"),
                500,
            ),
        ]);
        let github = GitHub::new(&canned, "o", "n");
        let synced = sync(&github, &mut store, REPO, false).unwrap();

        assert_eq!(
            synced[0],
            Synced {
                kind: ItemKind::Change,
                since: Some(at("2026-11-20T00:00:00Z")),
                fetched: 3,
                added: 0,
                updated: 1,
                closed: 1,
                skipped: 1,
                open: 1,
                open_per_source: None,
            }
        );
        assert_eq!((synced[1].fetched, synced[1].updated), (1, 1));
        let asked = canned.asked.borrow();
        assert_eq!(asked.len(), 2, "no page after the watermark is fetched");
        assert_eq!(asked[0].1["states"], Value::Null);

        assert_eq!(state(&store, 2), Some(ItemState::Merged));
        assert_eq!(state(&store, 99), None);
        assert_eq!(state(&store, 3), None);
        assert_eq!(
            store.watermark(REPO, ItemKind::Change).unwrap(),
            Some(at("2026-11-25T00:00:00Z"))
        );
        assert_eq!(
            store.watermark(REPO, ItemKind::Issue).unwrap(),
            Some(at("2026-11-21T00:00:00Z"))
        );
    }

    #[test]
    fn a_full_run_rechecks_tracked_items_that_left_the_open_list() {
        let mut store = Store::in_memory().unwrap();
        first_run(&mut store);

        let canned = Canned::new([
            listing(
                "pullRequests",
                vec![open_pr(2, "2026-11-19T00:00:00Z")],
                None,
                1,
            ),
            // #1 is no longer open, so it is fetched by number.
            json!({ "repository": { "n1": merged_pr(1, "2026-11-22T00:00:00Z") } }),
            listing(
                "issues",
                vec![open_issue(10, "2026-11-21T00:00:00Z")],
                None,
                1,
            ),
        ]);
        let github = GitHub::new(&canned, "o", "n");
        let synced = sync(&github, &mut store, REPO, true).unwrap();

        assert_eq!(
            (
                synced[0].fetched,
                synced[0].closed,
                synced[0].updated,
                synced[0].open
            ),
            (2, 1, 1, 1)
        );
        assert_eq!(synced[0].open_per_source, Some(1));
        assert_eq!(state(&store, 1), Some(ItemState::Merged));
        let asked = canned.asked.borrow();
        assert_eq!(asked[0].1["states"], json!(["OPEN"]));
        assert!(asked[1].0.contains("n1: issueOrPullRequest"));
        // The open list ended at 11-19, below the old watermark; it stays.
        assert_eq!(
            store.watermark(REPO, ItemKind::Change).unwrap(),
            Some(at("2026-11-20T00:00:00Z"))
        );
    }
}
