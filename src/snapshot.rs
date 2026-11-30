//! Brings the local snapshot up to date with the source.
//!
//! Each kind (pull requests, issues) keeps a watermark: the latest
//! `updatedAt` seen. A later run lists items in every state, newest update
//! first, and stops at the first one older than the watermark, so it fetches
//! only what changed, including items that closed or merged. The watermark is
//! the latest update actually seen, not the time of the run, so an item
//! updated mid-run is picked up next time rather than lost.
//!
//! A full sync lists every open item instead. It also re-fetches tracked
//! items that are no longer listed as open, to learn how they closed, and
//! drops the ones GitHub no longer has (deleted, transferred, or converted
//! to a discussion).
//!
//! Either way, issues that open changes close but that closed before the
//! snapshot tracked them are fetched too: the check for a change that
//! fixes a closed issue needs to know they are closed. Once stored, they
//! are tracked like the rest. One GitHub no longer has is asked for again
//! on the next run, as nothing records it.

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
    /// Tracked items the source no longer has, deleted from the snapshot.
    pub removed: usize,
    /// Items listed that are not open and were never tracked, so neither
    /// fetched nor stored.
    pub skipped: usize,
    /// Closed issues fetched because an open change closes them. They are
    /// not counted as added.
    pub closed_fixed: usize,
    /// Open items in the snapshot afterwards.
    pub open: u64,
    /// After a full sync: how many open items the source says there are.
    pub open_per_source: Option<u64>,
}

/// Syncs pull requests, then issues. Each kind is saved as soon as it is
/// fetched, so a failure in the second keeps the first.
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
    let known = store.states(repo, kind)?;
    let listing = github.list(kind, scope, |number| known.contains_key(&number))?;

    let mut synced = Synced {
        kind,
        since,
        fetched: listing.items.len(),
        added: 0,
        updated: 0,
        closed: 0,
        removed: 0,
        skipped: listing.skipped,
        closed_fixed: 0,
        open: 0,
        open_per_source: listing.total,
    };
    let watermark = if full {
        // Listing only open items misses updates to tracked items that had
        // already closed, so keep the old watermark: the next sync lists
        // those. Without one, nothing closed is tracked yet.
        previous.or(listing.newest)
    } else {
        listing.newest.max(previous)
    };
    let listed: HashSet<u64> = listing.items.iter().map(|item| item.number).collect();
    let mut keep = listing.items;
    for item in &keep {
        tally(&mut synced, &known, item);
    }

    let mut removed = Vec::new();
    if scope == Scope::Open {
        let mut gone: Vec<u64> = known
            .iter()
            .filter(|&(number, &state)| state == ItemState::Open && !listed.contains(number))
            .map(|(&number, _)| number)
            .collect();
        gone.sort_unstable();
        if !gone.is_empty() {
            let refreshed = github.refresh(&gone)?;
            synced.fetched += refreshed.items.len();
            for item in &refreshed.items {
                tally(&mut synced, &known, item);
            }
            keep.extend(refreshed.items);
            synced.removed = refreshed.missing.len();
            removed = refreshed.missing;
        }
    }

    if kind == ItemKind::Issue {
        let untracked: Vec<u64> = store
            .untracked_closes(repo)?
            .into_iter()
            .filter(|number| !listed.contains(number))
            .collect();
        if !untracked.is_empty() {
            let refreshed = github.refresh(&untracked)?;
            synced.fetched += refreshed.items.len();
            let issues = refreshed
                .items
                .into_iter()
                .filter(|item| item.kind == ItemKind::Issue);
            for item in issues {
                // Open by now, it is new like any other.
                if item.state == ItemState::Open {
                    tally(&mut synced, &known, &item);
                } else {
                    synced.closed_fixed += 1;
                }
                keep.push(item);
            }
        }
    }

    store.save_sync(repo, kind, &keep, &removed, watermark)?;
    synced.open = store.count(repo, kind, ItemState::Open)?;
    Ok(synced)
}

fn tally(synced: &mut Synced, known: &HashMap<u64, ItemState>, item: &Item) {
    match known.get(&item.number) {
        None => synced.added += 1,
        Some(ItemState::Open) if item.state != ItemState::Open => synced.closed += 1,
        Some(_) => synced.updated += 1,
    }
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

    /// Two open PRs (#1, #2) and one open issue (#10). The PRs close #2168,
    /// which is closed, so it is fetched by number.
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
            json!({ "repository": { "n2168": issue(2168, only(vec![])) } }),
        ]);
        let github = GitHub::new(&canned, "o", "n");
        let synced = sync(&github, store, REPO, false).unwrap();
        let asked = canned.asked.borrow();
        assert_eq!(asked.len(), 4);
        assert_eq!(asked[0].1["states"], json!(["OPEN"]));
        assert_eq!(asked[1].1["after"], "p1");
        assert!(asked[2].0.contains("issues(first: 50"));
        assert!(asked[3].0.contains("n2168: issueOrPullRequest"));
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
                removed: 0,
                skipped: 0,
                closed_fixed: 0,
                open: 2,
                open_per_source: Some(2),
            }
        );
        assert_eq!(
            (synced[1].added, synced[1].closed_fixed, synced[1].open),
            (1, 1, 1)
        );
        assert_eq!(state(&store, 2168), Some(ItemState::Closed));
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

        // #99 has more files than its first page; fetching them would ask
        // for a page this test doesn't have.
        let mut untracked = merged_pr(99, "2026-11-23T00:00:00Z");
        untracked["files"] = page(true, Some("f1"), vec![file("b.rs", "ADDED")]);
        let canned = Canned::new([
            // Newest first. #2 merged; #99 merged without ever being
            // tracked, so it is skipped unfetched; #3 predates the
            // watermark, so the listing stops there and never asks for page
            // "more".
            listing(
                "pullRequests",
                vec![
                    open_pr(1, "2026-11-25T00:00:00Z"),
                    merged_pr(2, "2026-11-24T00:00:00Z"),
                    untracked,
                    open_pr(3, "2026-11-18T00:00:00Z"),
                ],
                Some("more"),
                500,
            ),
            // An update exactly at the watermark still counts. #2168 is
            // tracked now, so it isn't fetched again.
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
                fetched: 2,
                added: 0,
                updated: 1,
                closed: 1,
                removed: 0,
                skipped: 1,
                closed_fixed: 0,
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
                vec![open_pr(2, "2026-11-23T00:00:00Z")],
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
        // A full run keeps the old watermark (11-20), though it saw 11-23:
        // a tracked item that closed earlier may have changed since.
        assert_eq!(
            store.watermark(REPO, ItemKind::Change).unwrap(),
            Some(at("2026-11-20T00:00:00Z"))
        );
    }

    #[test]
    fn a_full_run_drops_items_the_source_no_longer_has() {
        let mut store = Store::in_memory().unwrap();
        first_run(&mut store);

        let canned = Canned::new([
            listing(
                "pullRequests",
                vec![
                    open_pr(1, "2026-11-20T00:00:00Z"),
                    open_pr(2, "2026-11-19T00:00:00Z"),
                ],
                None,
                2,
            ),
            // Issue #10 was deleted: not listed, and not found by number.
            listing("issues", vec![], None, 0),
            json!({ "repository": { "n10": null } }),
        ]);
        let github = GitHub::new(&canned, "o", "n");
        let synced = sync(&github, &mut store, REPO, true).unwrap();

        assert_eq!((synced[0].updated, synced[0].removed), (2, 0));
        assert_eq!(
            (synced[1].fetched, synced[1].removed, synced[1].open),
            (0, 1, 0)
        );
        assert_eq!(synced[1].open_per_source, Some(0));
        assert_eq!(state(&store, 10), None);
        assert_eq!(state(&store, 1), Some(ItemState::Open));
    }
}
