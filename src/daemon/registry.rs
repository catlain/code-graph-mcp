//! Root → McpServer registry for the daemon transport (1.2).
//!
//! One process serves many roots: `POST /mcp?root=<dir>` must map to exactly
//! one `McpServer` per normalized root, created lazily on first use.
//!
//! Concurrency shape: `McpServer::from_project_root` is long-running (opens
//! the DB, takes the index lock, spawns the actor thread), so it must never
//! run inside the registry's outer mutex. Creation is guarded by a PER-ROOT
//! lock plus a double-check: concurrent first requests for the same root
//! serialize on that root's lock, and whoever gets it second sees the winner
//! in the map — exactly one McpServer per root (D16). Different roots create
//! concurrently without contending on one another.

use crate::embedding::model::EmbeddingModel;
use crate::mcp::server::McpServer;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};

/// cfg(test) panic probe suffix (design D11): a root path ending in this
/// reserved suffix makes `get_or_create` panic AT ENTRY — the daemon
/// panic-firewall tests (src/daemon/tests_panic.rs) need a deterministic panic
/// in the pre-handling segment of the transport chain. A user path never
/// ends in this suffix; compiled into test builds only.
#[cfg(test)]
pub(super) const PANIC_PROBE_SUFFIX: &str = "__panic_probe__";

pub struct Registry {
    servers: Mutex<HashMap<PathBuf, Arc<Mutex<McpServer>>>>,
    /// Per-root creation locks, allocated on demand and kept (one tiny
    /// `Mutex<()>` per root ever served — bounded by the number of roots).
    creating: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    /// ONE shared embedding-model cell for every root (2.3 / D17): the
    /// daemon loads the model once per PROCESS and hands every root's
    /// `McpServer` the same `Arc`, instead of one private copy per root.
    /// A load failure degrades to `None` (FTS5-only) instead of killing
    /// the daemon — the same degraded mode a single-root server uses.
    embedding_model: Arc<Mutex<Option<EmbeddingModel>>>,
    /// cfg(test) worker-loop panic probe (design D11 ②): when armed, every
    /// `worker_loop` running THIS instance panics at loop entry, driving the
    /// thread-entry firewall / process-level tests (tests_worker_death.rs).
    /// Per-instance state on this config struct — never a global static — so
    /// parallel tests each own their registry and cannot cross-talk.
    #[cfg(test)]
    worker_panic_probe: AtomicBool,
}

impl Default for Registry {
    /// Delegates to [`Registry::new`] so the shared-model semantics (load
    /// once, degrade to `None`) stay in exactly one place.
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self {
            servers: Mutex::new(HashMap::new()),
            creating: Mutex::new(HashMap::new()),
            embedding_model: Arc::new(Mutex::new(EmbeddingModel::load().unwrap_or(None))),
            #[cfg(test)]
            worker_panic_probe: AtomicBool::new(false),
        }
    }

    /// Arm the per-instance worker-loop panic probe (D11 ②, test builds
    /// only). The cfg(test) entry `run_for_test` passes a registry factory
    /// that calls this, so a process-level test can fire the probe through
    /// the REAL `run` path without touching production code.
    #[cfg(test)]
    pub(super) fn arm_worker_panic_probe(&self) {
        self.worker_panic_probe.store(true, Ordering::SeqCst);
    }

    /// Probe readout at the `worker_loop` entry (D11 ②). Read-AND-CLEAR:
    /// exactly ONE worker wins the `swap` and panics; every peer reads
    /// `false` and proceeds, so the process-level test drives the D2 path
    /// it asserts — one death event, the remaining workers exiting through
    /// the shutdown flag at their next poll (a plain load would race all
    /// workers into the panic instead).
    #[cfg(test)]
    pub(super) fn take_worker_panic_probe(&self) -> bool {
        self.worker_panic_probe.swap(false, Ordering::SeqCst)
    }

    /// The root's server, creating it on first miss.
    ///
    /// Poison recovery on every lock: the only writer that can poison these
    /// mutexes is a panic inside `from_project_root`, which does not corrupt
    /// the map (an entry is inserted only after successful construction).
    pub fn get_or_create(&self, root: &Path) -> anyhow::Result<Arc<Mutex<McpServer>>> {
        // Panic probe (see PANIC_PROBE_SUFFIX): must fire BEFORE any index
        // state is touched so the firewall test exercises a panic in the
        // pre-handling segment deterministically (D11).
        #[cfg(test)]
        if root.to_string_lossy().ends_with(PANIC_PROBE_SUFFIX) {
            panic!("panic probe: get_or_create entry for {}", root.display());
        }
        if let Some(server) = self.lock_servers().get(root) {
            return Ok(Arc::clone(server));
        }
        let entry_lock = {
            let mut creating = self.lock_creating();
            Arc::clone(
                creating
                    .entry(root.to_path_buf())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let _guard = entry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Double-check: another thread may have finished creating this root
        // while this one waited on the per-root lock.
        if let Some(server) = self.lock_servers().get(root) {
            return Ok(Arc::clone(server));
        }
        let server = Arc::new(Mutex::new(McpServer::from_project_root_with_model(
            root,
            Arc::clone(&self.embedding_model),
        )?));
        self.lock_servers()
            .insert(root.to_path_buf(), Arc::clone(&server));
        Ok(server)
    }

    /// Snapshot of the loaded roots, sorted for stable `GET /health` output.
    ///
    /// Read-only by contract (1.3): takes only the registry mutex, never a
    /// `McpServer` lock — health must answer even while a root's server is
    /// mid-request or mid-indexing.
    pub fn project_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = self.lock_servers().keys().cloned().collect();
        roots.sort();
        roots
    }

    fn lock_servers(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Arc<Mutex<McpServer>>>> {
        self.servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_creating(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Arc<Mutex<()>>>> {
        self.creating
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod multiroot_tests {
    use super::*;
    use std::sync::Barrier;

    /// Temp fixture dir, best-effort cleanup: the actor thread holds the DB
    /// handle and may outlive the test on Windows, so removal is allowed to
    /// fail (a leftover %TEMP% shell directory is harmless).
    fn fixture_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cg-reg-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        dir
    }

    /// 2.1: concurrent first requests for the same root must create exactly
    /// one McpServer — every thread gets the same Arc (per-root lock plus
    /// double-check makes the second visitor a winner-reader, D16).
    #[test]
    fn concurrent_first_hits_create_exactly_one_server() {
        let root = fixture_dir("single");
        let registry = Arc::new(Registry::new());
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let registry = Arc::clone(&registry);
                let root = root.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    registry.get_or_create(&root).expect("get_or_create")
                })
            })
            .collect();
        let servers: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("worker thread"))
            .collect();
        let first = &servers[0];
        for (i, server) in servers.iter().enumerate().skip(1) {
            assert!(
                Arc::ptr_eq(first, server),
                "thread {i} must see the same server Arc as thread 0"
            );
        }
        drop(servers);
        drop(registry);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 2.3 (embed-model only per task sheet): two roots built by one
    /// registry must share ONE model Arc — no private copy per root.
    /// No real model is loaded here; `Arc::ptr_eq` alone is the
    /// "only one instance" evidence the task sheet asks for.
    #[cfg(feature = "embed-model")]
    #[test]
    fn two_roots_share_one_embedding_model_arc() {
        let root_a = fixture_dir("embed-a");
        let root_b = fixture_dir("embed-b");
        let registry = Registry::new();
        let server_a = registry.get_or_create(&root_a).expect("root a");
        let server_b = registry.get_or_create(&root_b).expect("root b");
        let model_a = Arc::clone(server_a.lock().unwrap().embedding_model());
        let model_b = Arc::clone(server_b.lock().unwrap().embedding_model());
        assert!(
            Arc::ptr_eq(&model_a, &model_b),
            "both roots must see the same embedding-model Arc (D17)"
        );
        drop(server_b);
        drop(server_a);
        drop(registry);
        let _ = std::fs::remove_dir_all(&root_a);
        let _ = std::fs::remove_dir_all(&root_b);
    }
}
