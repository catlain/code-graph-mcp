//! Read-side query context — daemon-query-actorization step 2.2.
//!
//! Pure-read tools take a `QueryCtx` instead of `&McpServer`: the query path
//! is structurally severed from write-capable server state (handlers cannot
//! reach the write connection, the watcher, or the indexing machinery even by
//! accident — the compile-time read boundary design.md calls for). The
//! context owns its read view of the index: an `open_readonly` connection
//! (`PRAGMA query_only = ON`, busy-timeout, no-mmap — the same envelope the
//! flock-denied secondary reader uses), rebuilt per request, which also
//! sidesteps the stale-inode hazard a long-lived handle would carry across
//! snapshot installs and index rebuilds.
//!
//! Field staging (design.md 1.2 freeze — minimum set + actor handle):
//! - `stale` + `cache` landed in 2.2; 2.3's project actor (`actor.rs`) arms
//!   `stale` from the write side.
//! - The `actor` handle joins in 2.5 when management tools move onto the
//!   command channel.
//!
//! No-project fallback: when no project root is set (or the index file has
//! not been created yet), the context opens an in-memory database — full
//! schema, zero rows — matching what the server itself serves in that mode,
//! so tools answer exactly as they did before the split.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::Result;
use rusqlite::Connection;

use super::{CacheState, FuzzyResolution, McpServer, CODE_GRAPH_DIR};
use crate::storage::db::Database;

/// Tools whose file-path ARGUMENT dispatch_tool classifies for freshness
/// before the handler runs: `(tool name, argument key)`. Together with the
/// `node_id`'s own file these are the input-side candidates: a changed one is
/// queued for the actor and the answer comes from the current snapshot (2.3b).
/// The parity guard in tests/freshness_parity.rs reads THIS table, so a
/// path-taking tool goes here — not into its handler body.
pub(super) const INPUT_REFRESH_TOOLS: &[(&str, &str)] = &[
    ("module_overview", "path"),
    ("find_dead_code", "path"),
    ("dependency_graph", "path"),
    ("get_call_graph", "file_path"),
    ("get_ast_node", "file_path"),
    ("find_references", "file_path"),
];

/// Freshness signal shared between query contexts and the project actor.
/// `stale` is the verdict the 2.4/4.2 disclosure reads — "an answer from this
/// snapshot may predate a change on disk": a refresh is queued or in flight,
/// or staleness was detected that no writer took. `pending` counts the files
/// handed to the actor and not yet applied, so a query that sees it non-zero
/// knows a write is under way without waiting for it (D1).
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

    /// Whether an answer from the current snapshot may predate a write.
    #[allow(dead_code)] // consulted from 2.4 (`_index_stale` disclosure)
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
}

impl Default for StaleSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// Everything a pure-read tool touches. Handlers live in
/// `impl QueryCtx` blocks in `tools/*.rs`; dispatch builds one via
/// [`McpServer::query_ctx`] per call site.
pub(crate) struct QueryCtx {
    db: Database,
    /// D5 path basis for argument normalization (`src\parser` →
    /// `src/parser`, `..` escape guard). Cloned per context — cheap
    /// relative to the queries it parameterizes.
    pub(crate) project_root: Option<PathBuf>,
    /// Shared result caches (60s TTL project_map, module overviews).
    /// Keyed per project once C3's multi-project daemon lands (task 3.2);
    /// single-project keys are correct today.
    pub(crate) cache: Arc<CacheState>,
    /// Freshness signal — armed by the project actor (2.3), read by the 2.4
    /// `_index_stale` disclosure.
    #[allow(dead_code)] // consulted from 2.4 (stale disclosure)
    pub(crate) stale: Arc<StaleSignal>,
}

impl QueryCtx {
    /// The read-only connection. `query_only = ON` at the SQL layer means an
    /// accidental write in a query-side helper errors out instead of
    /// silently mutating the index.
    pub(crate) fn conn(&self) -> &Connection {
        self.db.conn()
    }
}

impl QueryCtx {
    /// Resolve a bare symbol spelling to its canonical indexed form (fuzzy
    /// match). Pure read (conn only) — moved here from McpServer in 2.2;
    /// the server keeps a transitional wrapper for find_references until
    /// 2.4 brings it onto QueryCtx as well.
    pub(super) fn resolve_fuzzy_name(&self, name: &str) -> Result<FuzzyResolution> {
        Ok(match crate::resolve::resolve_fuzzy(self.db.conn(), name)? {
            crate::resolve::FuzzyResolution::Unique(n) => FuzzyResolution::Unique(n),
            crate::resolve::FuzzyResolution::Ambiguous(cands) => FuzzyResolution::Ambiguous(cands),
            crate::resolve::FuzzyResolution::NotFound => FuzzyResolution::NotFound,
        })
    }

    /// Check if a symbol name is ambiguous (≥2 non-test definitions). Fires on
    /// both cross-file collisions AND same-file multi-definitions (e.g. two
    /// `fn new()` in one module for different impl blocks) — the latter needs
    /// `node_id`/`start_line` to disambiguate because `file_path` alone doesn't
    /// uniquely identify the target. Delegates to `crate::resolve::detect_ambiguity`
    /// so the MCP and CLI surfaces share one verdict (audit 2026-06-03 #6).
    /// Returns the candidate definitions if ambiguous, None otherwise. Use
    /// `crate::resolve::{ambiguity_message, candidates_to_json}` to render them.
    /// (2.2) moved from McpServer — pure read (conn only).
    pub(super) fn disambiguate_symbol(
        &self,
        name: &str,
    ) -> Result<Option<Vec<crate::storage::queries::NameCandidate>>> {
        crate::resolve::detect_ambiguity(self.db.conn(), name)
    }
}

impl McpServer {
    /// Build a read-side context for a pure-read tool (2.2). Opened per
    /// call — SQLite open is microseconds against the queries that follow,
    /// and a fresh handle never pins a pre-snapshot inode.
    pub(crate) fn query_ctx(&self) -> anyhow::Result<QueryCtx> {
        let db = match self.project_root.as_deref() {
            Some(root) => open_readonly_or_memory(root)?,
            None => Database::open(Path::new(":memory:"))?,
        };
        Ok(QueryCtx {
            db,
            project_root: self.project_root.clone(),
            cache: Arc::clone(&self.cache),
            stale: Arc::clone(&self.stale),
        })
    }
}

fn open_readonly_or_memory(root: &Path) -> anyhow::Result<Database> {
    let db_path = root.join(CODE_GRAPH_DIR).join("index.db");
    if db_path.exists() {
        Database::open_readonly(&db_path)
    } else {
        // Not indexed yet (e.g. skip_indexing on a fresh server): an
        // in-memory database with the full schema serves the same empty
        // answers the pre-split server did from its bootstrapped file.
        Database::open(Path::new(":memory:"))
    }
}
