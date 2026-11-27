//! The writer half of the ProjectActor: the thread that owns the write
//! connection and applies the classified plans. Split from `actor.rs`
//! (handle side) when the file crossed the 300-line guard — the handle and
//! the loop were already two concerns.
//!
//! See `actor.rs` for the design (D1, queue policy, coalescing).

use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

use crate::embedding::model::EmbeddingModel;
#[cfg(test)]
use crate::indexer::pipeline::IndexResult;
use crate::indexer::resync::apply_resync_plan;
use crate::storage::db::Database;

use super::super::panic_guard::panic_message;
use super::super::{lock_or_recover, CacheState, StaleSignal, CODE_GRAPH_DIR};
use super::gate::{coalesce, wait_for_queries};
use super::rebuild::rebuild_on_actor;
use super::ActorCommand;

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Everything the writer thread owns, handed over once at spawn. One struct
/// beats eight positional arguments (clippy's 8/7 limit) and an `#[allow]`.
pub(super) struct ActorDeps {
    pub(super) root: PathBuf,
    pub(super) rx: Receiver<ActorCommand>,
    pub(super) embedding_model: Arc<Mutex<Option<EmbeddingModel>>>,
    pub(super) cache: Arc<CacheState>,
    pub(super) is_primary: Arc<AtomicBool>,
    pub(super) stale: Arc<StaleSignal>,
    pub(super) last_batch_finished_ms: Arc<AtomicU64>,
    pub(super) queries_in_flight: Arc<AtomicUsize>,
}

pub(super) fn actor_loop(deps: ActorDeps) {
    let ActorDeps {
        root,
        rx,
        embedding_model,
        cache,
        is_primary,
        stale,
        last_batch_finished_ms,
        queries_in_flight,
    } = deps;
    // Opened on first command, on this thread: a secondary never opens a
    // write handle at all, and `rusqlite::Connection` is not `Sync`.
    let mut write_db: Option<Database> = None;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            ActorCommand::ApplyFileRefreshes { drop_rows, reindex } => {
                // D2 (ADR-047 followup): the firewall. A panic must not kill
                // the writer thread — a dead actor leaves the channel
                // Disconnected and every later enqueue fails silently until
                // the process restarts. Catch, disclose, keep serving. Same
                // downcast chain as the dispatch firewall (panic_guard.rs).
                let n = drop_rows.len() + reindex.len();
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    apply_one(
                        &mut write_db,
                        &root,
                        &embedding_model,
                        &cache,
                        &is_primary,
                        &stale,
                        &last_batch_finished_ms,
                        &queries_in_flight,
                        drop_rows,
                        reindex,
                    );
                }));
                if let Err(panic) = outcome {
                    tracing::error!(
                        "[actor-panic] apply_file_refreshes: {}",
                        panic_message(panic.as_ref())
                    );
                    // The batch never applied: clear the pending count the
                    // enqueue advanced and keep the snapshot disclosed stale
                    // until the next successful write.
                    stale.applied(n);
                    stale.mark_unqueued();
                }
            }
            ActorCommand::RebuildIndex {
                project_root,
                reply,
            } => {
                // Synchronous by contract (a management tool asked for a
                // rebuild), so the outcome — including a demotion, a panic
                // or an error — always crosses `reply`; a dropped reply
                // would leave the tool waiting on its recv timeout.
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    rebuild_on_actor(
                        &mut write_db,
                        &root,
                        &project_root,
                        &cache,
                        &stale,
                        &queries_in_flight,
                        is_primary.load(Ordering::Acquire),
                    )
                }));
                let outcome = finish_command_outcome(
                    outcome,
                    &stale,
                    "rebuild_index",
                    "while rebuilding",
                );
                let _ = reply.send(outcome);
                // Same batch-boundary marker as a refresh batch (D8): a
                // rebuild that hangs stops advancing it.
                last_batch_finished_ms.store(unix_ms(), Ordering::Release);
            }
            #[cfg(test)]
            ActorCommand::PanicProbe {
                mid_transaction,
                reply,
            } => {
                // D2 firewall probe (test-only): panics the way the two real
                // write paths can — bare, or inside an open write transaction
                // (the exact prefix of `rebuild_on_actor` up to the missing
                // commit). The firewall must catch both, reply Err, arm the
                // stale disclosure and keep the loop serving.
                let outcome = catch_unwind(AssertUnwindSafe(|| -> anyhow::Result<IndexResult> {
                    if mid_transaction {
                        // The exact prefix of `rebuild_on_actor` (D2): lazy-
                        // open the write connection (3.4), open the write
                        // transaction, delete every file row, and panic
                        // before the commit. `get_or_insert_with` keeps the
                        // closure capture a plain borrow of `write_db`.
                        let db = write_db.get_or_insert_with(|| {
                            Database::open_with_vec(&root.join(CODE_GRAPH_DIR).join("index.db"))
                                .expect("PanicProbe opens the test index")
                        });
                        let probe_tx = db.conn().unchecked_transaction()?;
                        probe_tx.execute("DELETE FROM files", [])?;
                        panic!("PanicProbe: deliberate panic with the write transaction open");
                    }
                    panic!("PanicProbe: deliberate panic in the actor loop");
                }));
                let outcome = finish_command_outcome(
                    outcome,
                    &stale,
                    "panic_probe",
                    "while handling a command",
                );
                let _ = reply.send(outcome);
                last_batch_finished_ms.store(unix_ms(), Ordering::Release);
            }
        }
    }
}

/// Shared tail of the two command outcome matches (D6): normalize a
/// `catch_unwind` outcome into the reply type — `Ok(inner)` maps the inner
/// error to its `Display` chain; `Err(panic)` logs the actor panic, arms
/// the stale disclosure and becomes the Err reply. The uncommitted
/// transaction rolled back on unwind (rusqlite), but the snapshot is
/// unverified — disclose it stale until the next successful write; the
/// next query classifies those files Reindex again. `reply.send` and the
/// batch-boundary `last_batch_finished_ms` store stay at the call sites
/// (they differ per branch).
fn finish_command_outcome<T>(
    outcome: Result<anyhow::Result<T>, Box<dyn Any + Send>>,
    stale: &StaleSignal,
    log_label: &str,
    panic_reply: &str,
) -> Result<T, String> {
    match outcome {
        Ok(inner) => inner.map_err(|e| format!("{e:#}")),
        Err(panic) => {
            let msg = panic_message(panic.as_ref());
            tracing::error!("[actor-panic] {log_label}: {msg}");
            stale.mark_unqueued();
            Err(format!("the index actor panicked {panic_reply}: {msg}"))
        }
    }
}

/// One `ApplyFileRefreshes` command: the 2.3 loop body, extracted when
/// `RebuildIndex` (2.5) made the loop a match.
#[allow(clippy::too_many_arguments)]
fn apply_one(
    write_db: &mut Option<Database>,
    root: &Path,
    embedding_model: &Mutex<Option<EmbeddingModel>>,
    cache: &CacheState,
    is_primary: &AtomicBool,
    stale: &StaleSignal,
    last_batch_finished_ms: &AtomicU64,
    queries_in_flight: &AtomicUsize,
    drop_rows: Vec<String>,
    reindex: Vec<(String, String)>,
) {
    // Re-read per command: `queue_plan` checks the role when it enqueues,
    // but idle demotion (idle.rs) flips the flag from another thread, and
    // a plan that was queued by a primary must not be written by the
    // secondary it became. The files stay marked, so whichever instance
    // is primary next classifies them again.
    let n = drop_rows.len() + reindex.len();
    if !is_primary.load(Ordering::Acquire) {
        tracing::debug!("[actor] no longer primary — {n} file(s) left for the next primary");
        stale.applied(n);
        stale.mark_unqueued();
        return;
    }
    if write_db.is_none() {
        // 3.4: legal writer path — the actor lazily opens its write handle
        // on the first queued mutation; writers rebuild in the same breath.
        match Database::open_with_vec(&root.join(CODE_GRAPH_DIR).join("index.db")) {
            Ok(db) => *write_db = Some(db),
            Err(e) => {
                tracing::warn!(
                    "[actor] cannot open the index for writing ({e}) — {n} file(s) stay stale"
                );
                stale.applied(n);
                stale.mark_unqueued();
                return;
            }
        }
    }
    let db = write_db.as_ref().expect("opened above");
    // D1 from the write side: a query that classified these files is still
    // reading the state it classified. Let it finish, or one call reads a
    // node from before the refresh and its edges from after it.
    wait_for_queries(queries_in_flight);
    // Queries that arrived while waiting classified the same files again
    // and queued them. What is already current costs nothing to skip.
    let (drop_rows, reindex) = coalesce(db, drop_rows, reindex);
    if drop_rows.is_empty() && reindex.is_empty() {
        stale.applied(n);
        last_batch_finished_ms.store(unix_ms(), Ordering::Release);
        return;
    }
    // Lock order 6 → released before the level-5 cache mutexes below.
    let model = lock_or_recover(embedding_model, "embedding_model");
    let applied = apply_resync_plan(db, root, &drop_rows, &reindex, model.as_ref());
    drop(model);
    match applied {
        Ok(true) => {
            // The invalidation the synchronous refresh performed, now on
            // the write side of the split: both caches key on paths whose
            // line numbers just moved.
            *lock_or_recover(&cache.cached_project_map, "cached_pmap") = None;
            lock_or_recover(&cache.cached_module_overviews, "cached_movw").clear();
            stale.applied(n);
            tracing::debug!("[actor] refreshed {n} file(s)");
        }
        Ok(false) => {
            // Another index run holds the run token. Nothing to retry: the
            // next query classifies the same files `Reindex` again.
            tracing::debug!(
                "[actor] refresh of {n} file(s) skipped — another index run is in flight"
            );
            stale.applied(n);
            stale.mark_unqueued();
        }
        Err(e) => {
            tracing::warn!("[actor] refresh of {n} file(s) failed: {e:#}");
            stale.applied(n);
            stale.mark_unqueued();
        }
    }
    // Batch boundary (D8): the probe reads this to tell "busy with a
    // command" from "hung". A plain store suffices — the value never
    // flows backwards within one run.
    last_batch_finished_ms.store(unix_ms(), Ordering::Release);
}
