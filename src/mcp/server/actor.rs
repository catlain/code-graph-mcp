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
//! Queue policy: `try_send`. A full queue degrades to "stale, not queued",
//! which the caller discloses; the query thread never blocks on a write.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::embedding::model::EmbeddingModel;

use super::{CacheState, McpServer, StaleSignal};

mod command;
pub(super) use command::ActorCommand;
use command::QUEUE_CAPACITY;
mod gate;
pub(super) use gate::QueryGuard;
mod rebuild;
mod writer;
use writer::{actor_loop, ActorDeps};

/// The query side's handle: enqueue (never blocking) and observe.
pub(super) struct ActorHandle {
    tx: Option<SyncSender<ActorCommand>>,
    thread: Option<JoinHandle<()>>,
    stale: Arc<StaleSignal>,
    /// When the actor last finished a command (unix ms); 0 until then. The
    /// daemon's hang probe (C2, D8) reads it at batch boundaries — a thread
    /// stuck mid-write stops advancing it.
    last_batch_finished_ms: Arc<AtomicU64>,
    /// Dispatches in flight. The actor lets them finish before it writes, so
    /// a query reads the state it classified (D1: the write waits for the
    /// query, never the other way round).
    queries_in_flight: Arc<AtomicUsize>,
}

impl ActorHandle {
    /// An actor for the project at `project_root`, holding the server's write
    /// role flag so the loop can see a demotion. `None` (a server without a
    /// project) yields a detached handle: nothing to refresh, `enqueue`
    /// reports "not queued".
    pub(super) fn spawn(
        project_root: Option<&Path>,
        is_primary: Arc<AtomicBool>,
        embedding_model: Arc<Mutex<Option<EmbeddingModel>>>,
        cache: Arc<CacheState>,
        stale: Arc<StaleSignal>,
    ) -> Self {
        let Some(root) = project_root.map(Path::to_path_buf) else {
            return Self::detached(stale);
        };
        let (tx, rx) = sync_channel(QUEUE_CAPACITY);
        // 3.5: the snapshot install is the actor's first-build step (see
        // `install_snapshot_on_first_build` in mod.rs) — pre-thread, so that
        // no descriptor can pin the pre-rename inode.
        McpServer::install_snapshot_on_first_build(project_root, is_primary.as_ref());
        let last_batch_finished_ms = Arc::new(AtomicU64::new(0));
        let queries_in_flight = Arc::new(AtomicUsize::new(0));
        let thread = std::thread::Builder::new()
            .name("code-graph-actor".into())
            .spawn({
                let stale = Arc::clone(&stale);
                let last = Arc::clone(&last_batch_finished_ms);
                let queries = Arc::clone(&queries_in_flight);
                move || {
                    actor_loop(ActorDeps {
                        root,
                        rx,
                        embedding_model,
                        cache,
                        is_primary,
                        stale,
                        last_batch_finished_ms: last,
                        queries_in_flight: queries,
                    })
                }
            })
            .expect("spawning the project actor thread");
        Self {
            tx: Some(tx),
            thread: Some(thread),
            stale,
            last_batch_finished_ms,
            queries_in_flight,
        }
    }

    /// No actor behind this handle: every enqueue is "not queued".
    pub(super) fn detached(stale: Arc<StaleSignal>) -> Self {
        Self {
            tx: None,
            thread: None,
            stale,
            last_batch_finished_ms: Arc::new(AtomicU64::new(0)),
            queries_in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Hand a plan of `n` files to the actor. `Ok(())` once it is queued (the
    /// in-flight counter advances by `n`); `Err(())` when no actor will act on
    /// it — no project, queue full, actor gone — in which case the stale flag
    /// stays armed and the caller discloses the files as not refreshed.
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

    /// Hand a MANAGEMENT command to the actor. Same never-blocking queue,
    /// but no freshness bookkeeping: a rebuild is not a staleness event, so
    /// it must not arm the signal [`Self::enqueue`] maintains, and its
    /// outcome reaches the caller through the command's own reply channel.
    pub(super) fn enqueue_management(&self, cmd: ActorCommand) -> Result<(), ()> {
        let Some(tx) = self.tx.as_ref() else {
            return Err(());
        };
        tx.try_send(cmd).map_err(|_| ())
    }

    /// Block until nothing is in flight, or `timeout` passes.
    ///
    /// Test observation only, hence compiled only for tests: a tool call must
    /// never wait here (D1), and shutdown does not need it — `Drop` closes the
    /// channel and joins the thread after the loop has drained it.
    #[cfg(test)]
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
    pub(super) fn last_batch_finished_ms(&self) -> u64 {
        self.last_batch_finished_ms.load(Ordering::Acquire)
    }

    /// Files handed to the actor and not yet applied, skipped or dropped.
    pub(super) fn pending(&self) -> usize {
        self.stale.pending()
    }

    /// Count one dispatch as in flight until the guard drops. Never blocks.
    pub(super) fn enter_query(&self) -> QueryGuard {
        self.queries_in_flight.fetch_add(1, Ordering::AcqRel);
        QueryGuard(Arc::clone(&self.queries_in_flight))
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

#[cfg(test)]
mod fixture;
#[cfg(test)]
mod gate_tests;
#[cfg(test)]
mod rebuild_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod writer_tests;
