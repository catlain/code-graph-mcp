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

use crate::mcp::server::McpServer;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

// Default derives the same empty registries `new` builds (Mutex<HashMap> and
// HashMap are both Default); clippy's new_without_default asks for it.
#[derive(Default)]
pub struct Registry {
    servers: Mutex<HashMap<PathBuf, Arc<Mutex<McpServer>>>>,
    /// Per-root creation locks, allocated on demand and kept (one tiny
    /// `Mutex<()>` per root ever served — bounded by the number of roots).
    creating: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            servers: Mutex::new(HashMap::new()),
            creating: Mutex::new(HashMap::new()),
        }
    }

    /// The root's server, creating it on first miss.
    ///
    /// Poison recovery on every lock: the only writer that can poison these
    /// mutexes is a panic inside `from_project_root`, which does not corrupt
    /// the map (an entry is inserted only after successful construction).
    pub fn get_or_create(&self, root: &Path) -> anyhow::Result<Arc<Mutex<McpServer>>> {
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
        let server = Arc::new(Mutex::new(McpServer::from_project_root(root)?));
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
