//! D2 (ADR-047 followup) — the actor's per-command panic firewall: a panic
//! must not kill the writer thread. Split from `tests.rs` (freshness plans)
//! and `rebuild_tests.rs` (the rebuild path) so each file stays under the
//! 300-line guard.

use std::time::Duration;

use super::fixture::{armed_handle, indexed_project, is_fresh, plan_one, put, Armed};
use super::*;

/// One panicked command must not kill the writer thread: the firewall catches
/// it, the reply channel carries the Err (instead of the caller burning its
/// recv timeout), the snapshot is disclosed stale — a later answer reports
/// `_index_stale: true` — and the loop keeps serving follow-up commands.
#[test]
fn a_panic_reply_discloses_and_the_channel_stays_alive() {
    let (_tmp, root, db) = indexed_project();
    let Armed { handle, stale, .. } = armed_handle(&root);

    let (tx, rx) = sync_channel(1);
    handle
        .enqueue_management(ActorCommand::PanicProbe {
            mid_transaction: false,
            reply: tx,
        })
        .expect("queue accepts the probe");
    let reply = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the firewall answers instead of the thread dying");
    assert!(reply.is_err(), "a panicked command reports Err");
    let Err(err) = reply else {
        unreachable!("asserted Err above")
    };
    assert!(
        err.contains("PanicProbe"),
        "the error names the panic, got: {err}"
    );
    assert!(
        stale.is_stale(),
        "the snapshot is disclosed stale — the next answer reports _index_stale: true"
    );

    // The channel is alive: a follow-up command is processed normally.
    put(&root, "src/lib.rs", "// edited again\npub fn alpha() {}\n");
    handle
        .enqueue(plan_one(&db, &root, "src/lib.rs"), 1)
        .expect("the channel is alive after the panic");
    assert!(
        handle.wait_idle(Duration::from_secs(10)),
        "the follow-up plan applies"
    );
    assert!(
        is_fresh(&db, &root, "src/lib.rs"),
        "the follow-up command was processed normally"
    );
}

/// A panic while a write transaction is open must leave no half-written
/// state. The probe runs the exact prefix of `rebuild_on_actor` — open
/// `unchecked_transaction`, DELETE every file row — and panics before the
/// commit. rusqlite rolls the transaction back on unwind, so the row count
/// and the schema version survive untouched, the write lock is released, and
/// the actor's reused connection serves a real rebuild right after.
#[test]
fn a_panic_inside_the_write_transaction_leaves_no_half_written_state() {
    let (_tmp, root, db) = indexed_project();
    let count = |sql: &str| -> i64 {
        db.conn()
            .query_row(sql, [], |r| r.get(0))
            .expect("scalar probe query")
    };
    let files_before = count("SELECT COUNT(*) FROM files");
    let version_before = count("PRAGMA user_version");
    assert!(files_before > 0, "the fixture indexed something");

    let Armed { handle, stale, .. } = armed_handle(&root);
    let (tx, rx) = sync_channel(1);
    handle
        .enqueue_management(ActorCommand::PanicProbe {
            mid_transaction: true,
            reply: tx,
        })
        .expect("queue accepts the probe");
    let reply = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the firewall answers");
    assert!(reply.is_err(), "the mid-transaction panic reports Err");
    let Err(err) = reply else {
        unreachable!("asserted Err above")
    };
    assert!(
        err.contains("write transaction open"),
        "the error names the mid-transaction panic, got: {err}"
    );
    assert!(
        stale.is_stale(),
        "the snapshot is disclosed stale after the mid-transaction panic"
    );

    // No half-written rows, no schema drift: the probe's uncommitted DELETE
    // rolled back on unwind.
    assert_eq!(
        count("SELECT COUNT(*) FROM files"),
        files_before,
        "the uncommitted DELETE rolled back"
    );
    assert_eq!(
        count("PRAGMA user_version"),
        version_before,
        "the schema version is untouched"
    );

    // The write lock came back: another connection can take it immediately
    // (BEGIN IMMEDIATE grabs the writer lock up front; a leaked transaction
    // holds it — execute_batch needs only &self).
    let lock_probe = db.conn().execute_batch("BEGIN IMMEDIATE; COMMIT;");
    assert!(
        lock_probe.is_ok(),
        "no leaked write lock after the rollback: {lock_probe:?}"
    );

    // And the actor's reused connection serves a real rebuild right after.
    let (tx, rx) = sync_channel(1);
    handle
        .enqueue_management(ActorCommand::RebuildIndex {
            project_root: root.clone(),
            reply: tx,
        })
        .expect("the channel is alive after the panic");
    let result = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the rebuild reports back")
        .expect("the rebuild succeeds on the recovered connection");
    assert!(
        result.files_indexed >= 2,
        "the project re-indexes whole, got {}",
        result.files_indexed
    );
    handle.wait_idle(Duration::from_secs(10));
    assert!(
        !stale.is_stale(),
        "the successful rebuild disarms the stale disclosure"
    );
}
