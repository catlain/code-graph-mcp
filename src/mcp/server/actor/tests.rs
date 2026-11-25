//! Unit tests for `server::actor` — the write side of query-time freshness:
//! what a queued plan does and what is observable while it waits, and the
//! handles that have no actor behind them. The gate tests are in
//! `gate_tests.rs`; fixtures in `fixture.rs` — split so each file stays under
//! the 300-line guard.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::indexer::pipeline::{plan_file_refresh, FileRefresh, RefreshScope};
use crate::mcp::server::lock_or_recover;

use super::fixture::{armed_handle, indexed_project, is_fresh, plan_one, put, Armed};
use super::*;

#[test]
fn a_queued_plan_is_applied_and_the_caches_follow() {
    let (_tmp, root, db) = indexed_project();
    // Move `alpha` down a line so the re-index has something to record.
    put(&root, "src/lib.rs", "// edited\npub fn alpha() {}\n");
    let Armed {
        handle: actor,
        cache,
        stale,
        ..
    } = armed_handle(&root);
    assert_eq!(actor.last_batch_finished_ms(), 0, "nothing has run yet");

    actor
        .enqueue(plan_one(&db, &root, "src/lib.rs"), 1)
        .expect("an idle actor takes the plan");
    assert!(actor.wait_idle(Duration::from_secs(10)), "the actor drains");

    assert_eq!(stale.pending(), 0);
    assert!(
        !stale.is_stale(),
        "nothing in flight and everything applied"
    );
    assert!(
        is_fresh(&db, &root, "src/lib.rs"),
        "the stored hash now matches the edited file"
    );
    assert!(
        lock_or_recover(&cache.cached_project_map, "cached_pmap").is_none(),
        "project_map cache invalidated by the write"
    );
    assert!(
        lock_or_recover(&cache.cached_module_overviews, "cached_movw").is_empty(),
        "module overview cache invalidated by the write"
    );
    assert!(
        actor.last_batch_finished_ms() > 0,
        "batch boundary stamped (D8 anchor)"
    );
}

#[test]
fn queued_work_marks_the_snapshot_stale_until_the_actor_applies_it() {
    let (_tmp, root, db) = indexed_project();
    put(&root, "src/lib.rs", "// edited\npub fn alpha() {}\n");
    let Armed {
        handle: actor,
        stale,
        embedding_model,
        ..
    } = armed_handle(&root);

    // Parks the actor in front of `apply_resync_plan` (it takes this lock
    // first), so the in-flight state is deterministic.
    let hold = lock_or_recover(&embedding_model, "embedding_model");
    actor
        .enqueue(plan_one(&db, &root, "src/lib.rs"), 1)
        .unwrap();
    assert_eq!(stale.pending(), 1, "one file in flight");
    assert!(
        stale.is_stale(),
        "a queued refresh already marks the snapshot"
    );
    assert!(
        !is_fresh(&db, &root, "src/lib.rs"),
        "and nothing has been written yet"
    );
    assert!(
        !actor.wait_idle(Duration::from_millis(100)),
        "held: nothing drains while the model is locked"
    );
    drop(hold);

    assert!(
        actor.wait_idle(Duration::from_secs(10)),
        "released: the actor applies"
    );
    assert_eq!(stale.pending(), 0);
    assert!(!stale.is_stale());
    assert!(is_fresh(&db, &root, "src/lib.rs"));
}

#[test]
fn a_deleted_file_is_dropped_from_the_index() {
    let (_tmp, root, db) = indexed_project();
    std::fs::remove_file(root.join("src/lib.rs")).unwrap();
    assert!(matches!(
        plan_file_refresh(&db, &root, "src/lib.rs", RefreshScope::IncludeNew).unwrap(),
        FileRefresh::DropStaleRow
    ));
    let Armed {
        handle: actor,
        stale,
        ..
    } = armed_handle(&root);
    actor
        .enqueue(
            ActorCommand::ApplyFileRefreshes {
                drop_rows: vec!["src/lib.rs".into()],
                reindex: Vec::new(),
            },
            1,
        )
        .unwrap();
    assert!(actor.wait_idle(Duration::from_secs(10)));
    assert!(
        is_fresh(&db, &root, "src/lib.rs"),
        "no row left to be stale"
    );
    assert!(!stale.is_stale());
}

#[test]
fn dropping_the_handle_joins_the_actor_after_what_was_queued() {
    let (_tmp, root, db) = indexed_project();
    put(&root, "src/lib.rs", "// edited\npub fn alpha() {}\n");
    let Armed {
        handle: actor,
        stale,
        ..
    } = armed_handle(&root);
    actor
        .enqueue(plan_one(&db, &root, "src/lib.rs"), 1)
        .unwrap();
    drop(actor);
    assert_eq!(
        stale.pending(),
        0,
        "the queued plan was applied before the thread exited"
    );
    assert!(is_fresh(&db, &root, "src/lib.rs"));
}

#[test]
fn without_a_project_nothing_is_queued_and_the_signal_stays_armed() {
    let stale = Arc::new(StaleSignal::new());
    let actor = ActorHandle::spawn(
        None,
        Arc::new(AtomicBool::new(true)),
        Arc::new(Mutex::new(None)),
        Arc::new(CacheState::new()),
        Arc::clone(&stale),
    );
    let queued = actor.enqueue(
        ActorCommand::ApplyFileRefreshes {
            drop_rows: Vec::new(),
            reindex: vec![("src/lib.rs".into(), "hash".into())],
        },
        1,
    );
    assert!(queued.is_err(), "no actor behind the handle");
    assert_eq!(stale.pending(), 0, "nothing was queued");
    assert!(
        stale.is_stale(),
        "but the caller was told the files are not fresh"
    );
    assert_eq!(actor.last_batch_finished_ms(), 0);
}

#[test]
fn a_dead_actor_reports_not_queued() {
    let stale = Arc::new(StaleSignal::new());
    let (tx, rx) = sync_channel(1);
    drop(rx);
    let actor = ActorHandle {
        tx: Some(tx),
        thread: None,
        stale: Arc::clone(&stale),
        last_batch_finished_ms: Arc::new(AtomicU64::new(0)),
        queries_in_flight: Arc::new(AtomicUsize::new(0)),
    };
    let queued = actor.enqueue(
        ActorCommand::ApplyFileRefreshes {
            drop_rows: Vec::new(),
            reindex: Vec::new(),
        },
        1,
    );
    assert!(queued.is_err(), "the receiving end is gone");
    assert!(stale.is_stale());
    assert_eq!(
        stale.pending(),
        0,
        "a rejected plan is never counted as in flight"
    );
}
