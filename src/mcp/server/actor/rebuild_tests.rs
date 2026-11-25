//! 2.5 — the rebuild command's writer-thread tests, split from
//! `tests.rs` (freshness-plan tests) so each file covers one write path.

use super::super::actor::ActorCommand;
use super::super::lock_or_recover;
use super::fixture::{armed_handle, indexed_project, put, Armed};
use std::time::Duration;

/// 2.5 — a rebuild command runs on the writer thread: wipe + re-index in one
/// transaction, the result travels back through the reply channel, and the
/// actor-owned bookkeeping resets — both caches invalidate and the stale
/// signal clears (a rebuild supersedes every pending plan; their rows are
/// gone, so `pending` must go to zero with it).
#[test]
fn a_rebuild_runs_on_the_writer_and_resets_the_bookkeeping() {
    let (_tmp, root, _db) = indexed_project();
    put(&root, "src/lib.rs", "// edited\npub fn alpha() {}\n");
    let Armed {
        handle,
        cache,
        stale,
        embedding_model: _,
    } = armed_handle(&root);
    // Dirty the signal the way a busy queue would, then hold a query guard
    // so the rebuild is observably async: `rebuild_on_actor` drains
    // in-flight queries first, so it cannot even start while this lives.
    stale.queued(2);
    let _dispatch = handle.enter_query();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    handle
        .enqueue_management(ActorCommand::RebuildIndex {
            project_root: root.clone(),
            reply: tx,
        })
        .expect("queue accepts a management command");
    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "the rebuild cannot finish while a dispatch is in flight"
    );
    drop(_dispatch);
    let result = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the rebuild reports back")
        .expect("the rebuild succeeds");
    assert!(
        result.files_indexed >= 2,
        "both files re-indexed, got {}",
        result.files_indexed
    );
    handle.wait_idle(Duration::from_secs(10));
    assert!(!stale.is_stale(), "rebuild resets the stale signal");
    assert_eq!(stale.pending(), 0, "and every pending plan with it");
    assert!(
        lock_or_recover(&cache.cached_project_map, "pmap").is_none(),
        "the project-map cache invalidates"
    );
    assert!(
        lock_or_recover(&cache.cached_module_overviews, "movw").is_empty(),
        "and the per-file overview cache"
    );
}
