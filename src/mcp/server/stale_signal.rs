//! Freshness signal shared between query contexts and the project actor
//! (daemon-query-actorization 2.3; split out of query_ctx.rs in 2.4 so the
//! context file is the context and the signal primitive stands alone).
//!
//! `stale` is the verdict the 2.4/4.2 disclosure reads — "an answer from
//! this snapshot may predate a change on disk": a refresh is queued or in
//! flight, or staleness was detected that no writer took. `pending` counts
//! the files handed to the actor and not yet applied, so a query that sees
//! it non-zero knows a write is under way without waiting for it (D1).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub(crate) struct StaleSignal {
    stale: AtomicBool,
    /// Files queued for the actor and not yet applied.
    pending: AtomicUsize,
}

impl StaleSignal {
    pub(crate) fn new() -> Self {
        Self {
            stale: AtomicBool::new(false),
            pending: AtomicUsize::new(0),
        }
    }

    /// Whether an answer from the current snapshot may predate a write. Read
    /// by the dispatch node-id hint (2.4) and, from 4.2 on, by the top-level
    /// `_index_stale` trio.
    pub(crate) fn is_stale(&self) -> bool {
        self.stale.load(Ordering::Acquire)
    }

    /// Files handed to the actor and not applied yet. `wait_idle` polls this.
    pub(crate) fn pending(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    /// The query side classified `n` files stale and queued them.
    pub(crate) fn queued(&self, n: usize) {
        self.pending.fetch_add(n, Ordering::AcqRel);
        self.stale.store(true, Ordering::Release);
    }

    /// The actor finished (applied, skipped or failed) `n` files. When nothing
    /// is left in flight the flag comes down — unless the caller follows with
    /// [`Self::mark_unqueued`], which is how a skipped or failed batch keeps
    /// the snapshot marked while it is not current.
    pub(crate) fn applied(&self, n: usize) {
        let left = self
            .pending
            .fetch_sub(n, Ordering::AcqRel)
            .saturating_sub(n);
        if left == 0 {
            self.stale.store(false, Ordering::Release);
        }
    }

    /// Staleness that no writer will act on — a read-only instance, a full
    /// queue, or an apply that was skipped or failed. Stays set until the next
    /// successful apply; the next query still classifies those files
    /// `Reindex`, so the queue self-heals on use.
    pub(crate) fn mark_unqueued(&self) {
        self.stale.store(true, Ordering::Release);
    }

    /// A full rebuild just committed: every pending plan referred to rows the
    /// wipe deleted, and the snapshot now reflects the disk, so nothing is
    /// in flight and nothing is stale. Used by the actor's `RebuildIndex` arm
    /// (2.5) — the one write that supersedes freshness bookkeeping instead of
    /// participating in it.
    pub(crate) fn rebuild_reset(&self) {
        self.pending.store(0, Ordering::Release);
        self.stale.store(false, Ordering::Release);
    }
}

impl Default for StaleSignal {
    fn default() -> Self {
        Self::new()
    }
}
