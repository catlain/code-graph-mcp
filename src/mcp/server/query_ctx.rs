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
use std::sync::{Arc, Mutex};

use anyhow::Result;
use rusqlite::Connection;

use super::stale_signal::StaleSignal;
use super::{CacheState, FuzzyResolution, McpServer, CODE_GRAPH_DIR};
use crate::embedding::model::EmbeddingModel;
use crate::mcp::metrics::SessionMetrics;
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
    /// Freshness signal — armed by the project actor (2.3), read by dispatch
    /// for the node-id cross-generation hint (2.4) and the `_index_stale`
    /// trio (4.2).
    pub(crate) stale: Arc<StaleSignal>,
    /// Shared embedding model cell — the SAME `Arc` the server holds. The
    /// query side only embeds query strings (vec search read path); model
    /// download + background index embedding stay on the server/actor write
    /// side, so handing this cell to the context does not widen the write
    /// boundary (A4 migration, design D3).
    pub(crate) embedding_model: Arc<Mutex<Option<EmbeddingModel>>>,
    /// Shared session metrics cell — the SAME `Arc` the server holds, so
    /// search metrics recorded from the query path keep landing in the same
    /// session summary the server flushes at shutdown (A4 migration).
    pub(crate) metrics: Arc<Mutex<SessionMetrics>>,
}

impl QueryCtx {
    /// The read-only connection. `query_only = ON` at the SQL layer means an
    /// accidental write in a query-side helper errors out instead of
    /// silently mutating the index.
    pub(crate) fn conn(&self) -> &Connection {
        self.db.conn()
    }

    /// Whether the vec0 extension is usable on the read replica. Same
    /// detection as the write-role handle; vec-aware query tools branch on
    /// this instead of reaching into the private `db` field.
    pub(crate) fn vec_enabled(&self) -> bool {
        self.db.vec_enabled()
    }

    /// The read-only index handle for the freshness classifier
    /// (`plan_stale_files`, A3): classification is pure reading, so it rides
    /// the same `query_only` connection the answer itself rides (D3), not
    /// the server's write-role main connection.
    pub(crate) fn read_db(&self) -> &Database {
        &self.db
    }
}

impl QueryCtx {
    /// Resolve a bare symbol spelling to its canonical indexed form (fuzzy
    /// match). Pure read (conn only) — moved here from McpServer in 2.2;
    /// find_references followed in 2.4, so the server-side wrapper is gone.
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
            // 3.4: the query layer constructs its scratch :memory: DB via the
            // reader family — there is nothing to wipe, but keeping the
            // constructor channel uniform blocks re-introducing the indexer
            // open from a read context.
            None => Database::open_nondestructive(Path::new(":memory:"))?,
        };
        Ok(QueryCtx {
            db,
            project_root: self.project_root.clone(),
            cache: Arc::clone(&self.cache),
            stale: Arc::clone(&self.stale),
            embedding_model: Arc::clone(&self.embedding_model),
            metrics: Arc::clone(&self.metrics),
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
        // 3.4: reader family — see query_ctx() above.
        Database::open_nondestructive(Path::new(":memory:"))
    }
}
