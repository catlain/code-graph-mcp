//! What crosses the actor's channel (2.5: split out of `actor.rs` when the
//! `RebuildIndex` variant landed, so the handle file is the handle and the
//! protocol stands alone).
//!
//! The discipline (design, 2.3): a command is a classified plan or a
//! management action — never a request to classify. `plan_file_refresh`
//! runs on the query thread and the hashes travel with the plan, so the
//! writer re-hashes nothing. One variant per write some caller originates;
//! variants arrive with their callers, not before — an unconstructed
//! variant is dead code.

use std::path::PathBuf;
use std::sync::mpsc::SyncSender;

use crate::indexer::pipeline::IndexResult;

pub(in crate::mcp::server) enum ActorCommand {
    /// A classified refresh: rows of deleted files to drop, and `(path, hash)`
    /// pairs to re-index at the hash the query thread saw.
    ApplyFileRefreshes {
        drop_rows: Vec<String>,
        reindex: Vec<(String, String)>,
    },
    /// A management rebuild (2.5) — the one write the admin tools originate.
    /// The actor runs the heavy half (wipe + re-index in one transaction,
    /// cache invalidation, stale reset) and reports through `reply`; the
    /// caller keeps the instance-side bookkeeping (stats, `indexed` flag,
    /// background embedding), which is why the enqueue is a synchronous
    /// command on an async channel: the tool asked for a rebuild and waits
    /// for exactly this result, unlike a query (D1 is about queries).
    RebuildIndex {
        project_root: PathBuf,
        reply: SyncSender<Result<IndexResult, String>>,
    },
    /// Test-only firewall probe (D2, ADR-047 followup): the actor panics the
    /// way its real write paths can — bare, or with a write transaction open
    /// (`mid_transaction`: the exact prefix of `rebuild_on_actor` up to the
    /// missing commit). Compiled only for tests; the reply carries the
    /// firewall's Err so a test can await the catch deterministically.
    #[cfg(test)]
    PanicProbe {
        mid_transaction: bool,
        reply: SyncSender<Result<IndexResult, String>>,
    },
}

/// Commands the queue holds before `enqueue` starts answering "not queued".
/// Each carries at most one tool call's plan (`RESYNC_BUDGET` files), so this
/// is headroom for a burst of calls, not a buffer for an index run.
pub(super) const QUEUE_CAPACITY: usize = 64;
