//! Idle demotion: bound how long a quiet primary can freeze the shared index.
//!
//! A primary whose host session stops sending requests is a *zombie*: it holds
//! the index lock, but nothing drives `ensure_indexed`, so watch events are
//! never drained and the `watcher_backstop` never fires — the shared index
//! silently freezes for everyone (a6fa case, 2026-11-05: 5h stale until a
//! manual kill). The checker spawned here bounds that window: after
//! `CODE_GRAPH_SERVE_IDLE_DEMOTE_SECS` (default 30min) without a request, the
//! primary demotes itself to secondary so whichever instance is actually
//! serving traffic promotes itself via the existing `try_promote_to_primary`
//! path — no new cross-process protocol, and the OS handle lock semantics
//! stay untouched (lock interpretation stays with the kernel, per the
//! 2026-08-16 audit that retired the PID-file scheme).
//!
//! Threading note: `McpServer` embeds a SQLite `Connection` (`!Sync`), so the
//! checker thread — like every other background thread in this codebase —
//! must not capture `&McpServer`. It captures shared handles only
//! (`Arc<AtomicBool>` / `Arc<Mutex<..>>`), mirroring `spawn_periodic_backfill`.

use super::{McpServer, WatcherState};
use crate::storage::db::Database;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Convenience wrapper matching the codebase's lock_or_recover idiom.
fn lock_or_recover<'a, T>(lock: &'a Mutex<T>, what: &str) -> MutexGuard<'a, T> {
    lock.lock().unwrap_or_else(|poisoned| {
        tracing::warn!("mutex {what} poisoned; recovered");
        poisoned.into_inner()
    })
}

/// Demote a primary to secondary using only shared handles (callable from any
/// thread). The mirror image of `try_promote_to_primary`'s promote steps:/// stop the watcher, close the promoted write DB, release the index lock,
/// flip the flag.
///
/// Safe at any time: request-driven write paths are guarded by
/// `may_write_index()`, which returns false the moment `is_primary` flips;
/// the periodic backfill thread watches the same flag and exits on its next
/// tick. Logging goes to tracing only — the host session may already be
/// gone, and `send_log` would write into a dead pipe.
pub(super) fn demote_primary(
    is_primary: &AtomicBool,
    watcher: &Mutex<Option<WatcherState>>,
    promoted_db: &Mutex<Option<Database>>,
    index_lock: &Mutex<Option<std::fs::File>>,
    threshold_secs: u64,
) {
    if !is_primary.load(Ordering::Acquire) {
        return;
    }
    *lock_or_recover(watcher, "watcher") = None;
    *lock_or_recover(promoted_db, "promoted_db") = None;
    *lock_or_recover(index_lock, "index_lock") = None;
    is_primary.store(false, Ordering::Release);
    tracing::info!(
        "[idle-demote] primary idle for {threshold_secs}s — demoted to \
         secondary; index lock released for any live instance to take over"
    );
}

impl McpServer {
    /// Idle-demotion threshold in seconds. Overridable via
    /// `CODE_GRAPH_SERVE_IDLE_DEMOTE_SECS` (0 disables the checker entirely).
    /// Default 1800s (30min): far above normal thinking gaps between requests,
    /// far below the multi-hour index freezes a zombie primary causes.
    pub(super) fn idle_demote_secs() -> u64 {
        std::env::var("CODE_GRAPH_SERVE_IDLE_DEMOTE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1800)
    }

    /// Spawn the idle-demotion checker (serve mode only — `run_serve` calls
    /// this once after construction). The thread lives for the whole process
    /// and re-arms after re-promotion: `is_primary` is re-checked every tick,
    /// so a re-promoted instance is watched again with zero extra wiring.
    pub fn spawn_idle_demotion_checker(&self) {
        let is_primary = Arc::clone(&self.is_primary);
        let watcher = Arc::clone(&self.watcher);
        let promoted_db = Arc::clone(&self.promoted_db);
        let index_lock = Arc::clone(&self._index_lock);
        let last_request_at = Arc::clone(&self.last_request_at);
        std::thread::Builder::new()
            .name("idle-demotion-checker".into())
            .spawn(move || {
                // 60s tick: bounds the freeze at threshold + interval while
                // staying trivially cheap.
                let check_interval = std::time::Duration::from_secs(60);
                loop {
                    std::thread::sleep(check_interval);
                    let threshold = Self::idle_demote_secs();
                    if threshold == 0 {
                        continue; // disabled via env
                    }
                    if !is_primary.load(Ordering::Acquire) {
                        continue; // re-armed automatically after re-promotion
                    }
                    let last = *lock_or_recover(&last_request_at, "last_request_at");
                    if last.elapsed() >= std::time::Duration::from_secs(threshold) {
                        demote_primary(
                            &is_primary,
                            &watcher,
                            &promoted_db,
                            &index_lock,
                            threshold,
                        );
                    }
                }
            })
            .expect("spawn idle-demotion-checker");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The four shared handles demotion touches, bundled so the fixture (and
    /// the checker closure above) stay readable instead of carrying a bare
    /// five-line tuple type.
    type Handles = (
        Arc<AtomicBool>,
        Arc<Mutex<Option<WatcherState>>>,
        Arc<Mutex<Option<Database>>>,
        Arc<Mutex<Option<std::fs::File>>>,
    );

    fn handles_as_primary() -> Handles {
        // promoted_db stays None here: a primary-from-start instance keeps its
        // read-write `db` connection; the demote path only clears handles it
        // actually holds, and None clearing is a no-op either way.
        (
            Arc::new(AtomicBool::new(true)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        )
    }

    #[test]
    fn demote_flips_flag_and_clears_handles() {
        let (flag, watcher, db, lock) = handles_as_primary();
        demote_primary(&flag, &watcher, &db, &lock, 1800);
        assert!(!flag.load(Ordering::Acquire));
        assert!(watcher.lock().unwrap().is_none());
        assert!(db.lock().unwrap().is_none());
        assert!(lock.lock().unwrap().is_none());
    }

    #[test]
    fn demote_is_noop_for_secondary() {
        let (flag, watcher, db, lock) = handles_as_primary();
        flag.store(false, Ordering::Release);
        demote_primary(&flag, &watcher, &db, &lock, 1800);
        assert!(!flag.load(Ordering::Acquire));
    }

    #[test]
    fn demote_is_idempotent() {
        let (flag, watcher, db, lock) = handles_as_primary();
        demote_primary(&flag, &watcher, &db, &lock, 1800);
        demote_primary(&flag, &watcher, &db, &lock, 1800);
        assert!(!flag.load(Ordering::Acquire));
    }
}
