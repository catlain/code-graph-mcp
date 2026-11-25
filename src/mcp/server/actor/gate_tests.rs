//! The actor's gate, from the write side: the per-command role re-check, D1
//! (a plan waits for the dispatch in flight), and the coalesce pass that makes
//! a plan queued twice cost one write.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::embedding::model::EmbeddingModel;

use super::fixture::{armed_handle, indexed_project, is_fresh, plan_one, put, Armed};
use super::*;

/// The loop re-reads the write role per command. `queue_plan` checks it when
/// it enqueues, but idle demotion flips the flag from another thread — "a
/// secondary never opens a write handle" has to hold for an actor its primary
/// spawned too.
#[test]
fn a_demoted_instance_leaves_the_plan_unapplied() {
    let (_tmp, root, db) = indexed_project();
    put(&root, "src/lib.rs", "// edited\npub fn alpha() {}\n");
    let embedding_model = Arc::new(Mutex::new(None::<EmbeddingModel>));
    let cache = Arc::new(CacheState::new());
    let stale = Arc::new(StaleSignal::new());
    let is_primary = Arc::new(AtomicBool::new(true));
    let actor = ActorHandle::spawn(
        Some(&root),
        Arc::clone(&is_primary),
        Arc::clone(&embedding_model),
        Arc::clone(&cache),
        Arc::clone(&stale),
    );
    is_primary.store(false, Ordering::Release);
    actor
        .enqueue(plan_one(&db, &root, "src/lib.rs"), 1)
        .expect("the handle is live");
    assert!(
        actor.wait_idle(Duration::from_secs(10)),
        "the command is answered — skipped, not applied"
    );
    assert!(
        !is_fresh(&db, &root, "src/lib.rs"),
        "a demoted instance writes nothing"
    );
    assert_eq!(stale.pending(), 0);
    assert!(
        stale.is_stale(),
        "and the file stays marked as not fresh for the next primary"
    );
}

/// D1 from the write side: a plan waits for the dispatch in flight, then
/// applies. The query never waits for the actor — only the other way round.
#[test]
fn a_plan_waits_for_the_dispatch_in_flight() {
    let (_tmp, root, db) = indexed_project();
    put(&root, "src/lib.rs", "// edited\npub fn alpha() {}\n");
    let Armed {
        handle: actor,
        stale,
        ..
    } = armed_handle(&root);
    let dispatch = actor.enter_query();
    actor
        .enqueue(plan_one(&db, &root, "src/lib.rs"), 1)
        .expect("an idle actor takes the plan");
    assert!(
        !actor.wait_idle(Duration::from_millis(300)),
        "the plan must not apply under a dispatch"
    );
    assert!(
        !is_fresh(&db, &root, "src/lib.rs"),
        "still the pre-edit rows while the dispatch reads"
    );
    assert_eq!(stale.pending(), 1, "and still counted as in flight");
    drop(dispatch);
    assert!(
        actor.wait_idle(Duration::from_secs(10)),
        "it applies once the dispatch ends"
    );
    assert!(is_fresh(&db, &root, "src/lib.rs"));
    assert_eq!(stale.pending(), 0);
}

/// Dispatches that arrive while the actor waits classify the same edit again
/// and queue it. The second plan is recognised as already applied and costs no
/// second re-index — observable through the node id, which a redundant
/// delete-and-re-insert would change.
#[test]
fn a_duplicate_plan_costs_no_second_write() {
    fn alpha_id_after(queue_twice: bool) -> i64 {
        let (_tmp, root, db) = indexed_project();
        put(&root, "src/lib.rs", "// edited\npub fn alpha() {}\n");
        let Armed {
            handle: actor,
            embedding_model: model,
            ..
        } = armed_handle(&root);
        // Hold the actor at its model lock so the second plan lands behind the
        // first instead of racing it.
        let park = model.lock().unwrap();
        let times = if queue_twice { 2 } else { 1 };
        for _ in 0..times {
            actor
                .enqueue(plan_one(&db, &root, "src/lib.rs"), 1)
                .expect("an idle actor takes the plan");
        }
        drop(park);
        assert!(actor.wait_idle(Duration::from_secs(10)), "the actor drains");
        db.conn()
            .query_row("SELECT id FROM nodes WHERE name = 'alpha'", [], |row| {
                row.get(0)
            })
            .unwrap()
    }
    assert_eq!(
        alpha_id_after(true),
        alpha_id_after(false),
        "the second plan must not re-index the file"
    );
}
