//! ProjectActor — the one write-side seam for query-time freshness
//! (daemon-query-actorization step 2.3).
//!
//! Before 2.3 the query thread performed a tool's refresh itself: it took the
//! write handle, re-indexed the stale files, invalidated the caches and (for
//! result-set tools) re-ran the tool — a read waiting on a write, behind
//! whichever other write held the database. design.md D1: the query path
//! never waits for a write. Writes run on this actor's thread, serially, and
//! the query answers from its snapshot with a disclosure.
//!
//! What crosses the channel is a classified plan, not a request to classify:
//! `plan_file_refresh` (a pure read — stored hash vs. bytes) runs on the
//! query thread and the resulting hashes travel with the plan, so the actor
//! re-hashes nothing. The actor adds only what the query side cannot do: the
//! write connection, `apply_resync_plan`'s in-flight guard, and the cache
//! invalidation that must follow a write.
//!
//! Queue policy: `try_send`. A full queue degrades to "stale, not queued",
//! which the caller discloses; the query thread never blocks on a write.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::embedding::model::EmbeddingModel;
use crate::indexer::resync::apply_resync_plan;
use crate::storage::db::Database;

use super::{lock_or_recover, CacheState, StaleSignal, CODE_GRAPH_DIR};

/// Work for the actor. One variant per write the query side can originate;
/// the others arrive with their callers (management tools in 2.5, incremental
/// and backfill later), not before — an unconstructed variant is dead code.
#[allow(dead_code)] // 2.3b: the freshness legs in freshness.rs become the callers
pub(super) enum ActorCommand {
    /// A classified refresh: rows of deleted files to drop, and `(path, hash)`
    /// pairs to re-index at the hash the query thread saw.
    ApplyFileRefreshes {
        drop_rows: Vec<String>,
        reindex: Vec<(String, String)>,
    },
}

/// Commands the queue holds before `enqueue` starts answering "not queued".
/// Each carries at most one tool call's plan (`RESYNC_BUDGET` files), so this
/// is headroom for a burst of calls, not a buffer for an index run.
const QUEUE_CAPACITY: usize = 64;

/// The query side's handle: enqueue (never blocking) and observe.
pub(super) struct ActorHandle {
    tx: Option<SyncSender<ActorCommand>>,
    thread: Option<JoinHandle<()>>,
    stale: Arc<StaleSignal>,
    /// When the actor last finished a command (unix ms); 0 until then. The
    /// daemon's hang probe (C2, D8) reads it at batch boundaries — a thread
    /// stuck mid-write stops advancing it.
    last_batch_finished_ms: Arc<AtomicU64>,
}

impl ActorHandle {
    /// An actor for the project at `project_root`. `None` (a server without a
    /// project) yields a detached handle: nothing to refresh, `enqueue`
    /// reports "not queued".
    pub(super) fn spawn(
        project_root: Option<&Path>,
        embedding_model: Arc<Mutex<Option<EmbeddingModel>>>,
        cache: Arc<CacheState>,
        stale: Arc<StaleSignal>,
    ) -> Self {
        let Some(root) = project_root.map(Path::to_path_buf) else {
            return Self::detached(stale);
        };
        let (tx, rx) = sync_channel(QUEUE_CAPACITY);
        let last_batch_finished_ms = Arc::new(AtomicU64::new(0));
        let thread = std::thread::Builder::new()
            .name("code-graph-actor".into())
            .spawn({
                let stale = Arc::clone(&stale);
                let last = Arc::clone(&last_batch_finished_ms);
                move || actor_loop(root, rx, embedding_model, cache, stale, last)
            })
            .expect("spawning the project actor thread");
        Self {
            tx: Some(tx),
            thread: Some(thread),
            stale,
            last_batch_finished_ms,
        }
    }

    /// No actor behind this handle: every enqueue is "not queued".
    pub(super) fn detached(stale: Arc<StaleSignal>) -> Self {
        Self {
            tx: None,
            thread: None,
            stale,
            last_batch_finished_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Hand a plan of `n` files to the actor. `Ok(())` once it is queued (the
    /// in-flight counter advances by `n`); `Err(())` when no actor will act on
    /// it — no project, queue full, actor gone — in which case the stale flag
    /// stays armed and the caller discloses the files as not refreshed.
    #[allow(dead_code)] // 2.3b: the freshness legs in freshness.rs become the callers
    pub(super) fn enqueue(&self, cmd: ActorCommand, n: usize) -> Result<(), ()> {
        let Some(tx) = self.tx.as_ref() else {
            self.stale.mark_unqueued();
            return Err(());
        };
        match tx.try_send(cmd) {
            Ok(()) => {
                self.stale.queued(n);
                Ok(())
            }
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.stale.mark_unqueued();
                Err(())
            }
        }
    }

    /// Block until nothing is in flight, or `timeout` passes. For tests and
    /// shutdown — a tool call must never wait here (D1).
    #[allow(dead_code)] // 2.3b: the freshness tests become the callers
    pub(super) fn wait_idle(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while self.stale.pending() > 0 {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        true
    }

    /// When the actor last finished a command (unix ms); 0 if it never has.
    #[allow(dead_code)] // 2.3b: `get_index_status` reporting is the first caller
    pub(super) fn last_batch_finished_ms(&self) -> u64 {
        self.last_batch_finished_ms.load(Ordering::Acquire)
    }
}

impl Drop for ActorHandle {
    fn drop(&mut self) {
        // Dropping the sender closes the channel: the loop drains what is
        // already queued, then exits. Join, so a TempDir under test is not
        // removed while the actor still holds its database open (Windows
        // refuses to delete an open file).
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn actor_loop(
    root: PathBuf,
    rx: Receiver<ActorCommand>,
    embedding_model: Arc<Mutex<Option<EmbeddingModel>>>,
    cache: Arc<CacheState>,
    stale: Arc<StaleSignal>,
    last_batch_finished_ms: Arc<AtomicU64>,
) {
    // Opened on first command, on this thread: a secondary never opens a
    // write handle at all, and `rusqlite::Connection` is not `Sync`.
    let mut write_db: Option<Database> = None;
    while let Ok(cmd) = rx.recv() {
        let ActorCommand::ApplyFileRefreshes { drop_rows, reindex } = cmd;
        let n = drop_rows.len() + reindex.len();
        if write_db.is_none() {
            match Database::open_with_vec(&root.join(CODE_GRAPH_DIR).join("index.db")) {
                Ok(db) => write_db = Some(db),
                Err(e) => {
                    tracing::warn!(
                        "[actor] cannot open the index for writing ({e}) — {n} file(s) stay stale"
                    );
                    stale.applied(n);
                    stale.mark_unqueued();
                    continue;
                }
            }
        }
        let db = write_db.as_ref().expect("opened above");
        // Lock order 6 → released before the level-5 cache mutexes below.
        let model = lock_or_recover(&embedding_model, "embedding_model");
        let applied = apply_resync_plan(db, &root, &drop_rows, &reindex, model.as_ref());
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
}

#[cfg(test)]
mod tests;
