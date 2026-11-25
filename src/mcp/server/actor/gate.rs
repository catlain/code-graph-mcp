//! The query side of the actor's hand-off: how a dispatch announces itself as
//! in flight, how long the actor lets it finish, and which queued entries that
//! wait has made redundant.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::storage::db::Database;

/// One dispatch in progress. Created by `ActorHandle::enter_query`; counting
/// itself out again on drop is all it does.
pub(in crate::mcp::server) struct QueryGuard(pub(super) Arc<AtomicUsize>);

impl Drop for QueryGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// How long the actor lets in-flight queries finish before it writes. Past it
/// the batch goes ahead: a query that has run this long will not be made more
/// consistent by waiting, and the next queries' fresh answers matter more.
const QUERY_DRAIN_LIMIT: Duration = Duration::from_secs(10);

/// Block — on the actor's thread only — until no dispatch is in flight or
/// [`QUERY_DRAIN_LIMIT`] passes. D1 from the write side: a query that
/// classified these files is still reading the state it classified, and must
/// finish, or one call reads a node from before the refresh and its edges from
/// after it.
pub(super) fn wait_for_queries(in_flight: &AtomicUsize) {
    let start = Instant::now();
    while in_flight.load(Ordering::Acquire) > 0 && start.elapsed() < QUERY_DRAIN_LIMIT {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Entries the batch no longer needs: a re-index whose stored hash already
/// equals the planned one, or a row that is already gone. Both mean an earlier
/// plan for the same file was applied while this one waited (queries that
/// arrived during the wait classified the same files again); applying again
/// would re-index a current file for nothing. A lookup that fails keeps the
/// entry — the next classification decides, never this filter.
pub(super) fn coalesce(
    db: &Database,
    drop_rows: Vec<String>,
    reindex: Vec<(String, String)>,
) -> (Vec<String>, Vec<(String, String)>) {
    let conn = db.conn();
    let drop_rows: Vec<String> = drop_rows
        .into_iter()
        .filter(|p| {
            conn.query_row("SELECT 1 FROM files WHERE path = ?1", [p], |_| Ok(()))
                .is_ok()
        })
        .collect();
    let reindex: Vec<(String, String)> = reindex
        .into_iter()
        .filter(|(p, hash)| {
            conn.query_row(
                "SELECT blake3_hash FROM files WHERE path = ?1",
                [p],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .as_deref()
                != Some(hash.as_str())
        })
        .collect();
    (drop_rows, reindex)
}
