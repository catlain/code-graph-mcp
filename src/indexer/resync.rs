//! Query-time freshness resync — the single implementation shared by every
//! read surface (the CLI's `refresh_files_if_stale`, `grep`'s AST annotations,
//! and the MCP server's result-set refresh).
//!
//! Before this module the same predicate — `SELECT blake3_hash` for the path,
//! `hash_file` the bytes, re-index on mismatch, decrement a budget — was
//! transcribed line-for-line in three places (audit 2026-08-22 P1-3). Three
//! copies of one rule is this repository's most-hit bug class: a fix lands in
//! one copy and the other two keep the defect.
//!
//! The copies also re-indexed one file at a time, and each of those calls
//! re-hashed the file the caller had just hashed and then paid a whole-graph
//! `get_all_node_names_with_ids` plus the global edge post-passes inside
//! `index_files`. A budget of 8 therefore cost up to eight whole-graph sweeps
//! for one query. Here the dirty set is classified once and handed to
//! [`apply_file_refreshes`] as ONE batch, which is what the indexer's
//! file-list interface was always for.

use std::collections::HashSet;
use std::path::Path;

use crate::embedding::model::EmbeddingModel;
use crate::indexer::pipeline::{
    apply_file_refreshes, plan_file_refresh, FileRefresh, RefreshScope,
};
use crate::storage::db::Database;

/// Files re-indexed for one query. Bounds interactive latency: a common name
/// spanning many edited files must not turn a read command into an index run.
pub const RESYNC_BUDGET: usize = 8;

/// Short busy_timeout for a query-time refresh, so a concurrent writer
/// (watcher, background embedding, another index run) cannot stall a read
/// command for the connection's default 5s.
pub const RESYNC_BUSY_TIMEOUT_MS: u32 = 250;

/// The resync budget, honouring `CODE_GRAPH_RESYNC_BUDGET` — one knob for
/// every surface.
pub fn resync_budget() -> usize {
    resync_budget_named("CODE_GRAPH_RESYNC_BUDGET")
}

/// As [`resync_budget`], but reads `name` first and falls back to the shared
/// knob. Exists for `grep`, which shipped `CODE_GRAPH_GREP_SYNC_BUDGET` before
/// the surfaces were unified: dropping that name outright would silently stop
/// honouring an override someone may already have set.
pub fn resync_budget_named(name: &str) -> usize {
    if let Some(v) = std::env::var(name).ok().and_then(|v| v.parse().ok()) {
        return v;
    }
    std::env::var("CODE_GRAPH_RESYNC_BUDGET")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(RESYNC_BUDGET)
}

/// Result of one resync sweep.
#[derive(Default, Debug, Clone)]
pub struct ResyncOutcome {
    /// Dirty files whose index rows were refreshed within budget.
    pub refreshed: usize,
    /// Dirty files left stale because the budget was exhausted.
    pub skipped_over_budget: usize,
    /// Dirty files that could not be refreshed (unreadable file, write
    /// contention) — their rows are kept as they were, never worse than before.
    pub failed: usize,
    /// The paths behind `skipped_over_budget` + `failed`, for callers that
    /// annotate per file (`grep` marks these `[stale]`).
    pub stale_paths: HashSet<String>,
}

impl ResyncOutcome {
    /// At least one displayed file was refreshed → a caller that already ran
    /// its query must re-run it, because those line numbers moved.
    pub fn any_changed(&self) -> bool {
        self.refreshed > 0
    }

    /// Some displayed file stayed stale, so its printed line numbers may
    /// predate the last edit.
    pub fn is_partial(&self) -> bool {
        self.skipped_over_budget > 0 || self.failed > 0
    }
}

/// Re-index the files in `paths` whose on-disk bytes no longer match the index,
/// at most `budget` of them, in one batch.
///
/// `paths` must be the POST-limit result set (what the command will actually
/// print), not the whole index. Entries that were never indexed are skipped on
/// purpose: indexing a brand-new path from a read command would pull
/// gitignored supplement files into the index, diverging from
/// `scan_directory`'s scope. Non-file entries (a `project_map` module path, the
/// `<external>` sentinel) fall out of the same checks as harmless no-ops.
///
/// `scope` decides what "never indexed" means here. A RESULT SET is
/// [`RefreshScope::IndexedOnly`] for the reason above. Paths the USER named —
/// `affected`'s changed-file list, `deps`' file argument — are
/// [`RefreshScope::IncludeNew`]: the caller is asserting these files matter, the
/// same assertion an MCP tool's explicit `file_path` argument makes, and
/// refusing to index them turns a brand-new file into a silent empty answer.
///
/// Failure is always "keep the stale row and report it" — a read command must
/// never become an error because of a refresh it only attempted as a courtesy.
pub fn resync_stale_files(
    db: &Database,
    root: &Path,
    paths: &[String],
    budget: usize,
    scope: RefreshScope,
) -> ResyncOutcome {
    let mut outcome = ResyncOutcome::default();

    let mut files: Vec<&str> = paths.iter().map(String::as_str).collect();
    files.sort_unstable();
    files.dedup();
    if files.is_empty() {
        return outcome;
    }

    // Pass 1 — classify. This is the only place the bytes are hashed; the hash
    // travels with the plan into the indexer.
    let mut drop_rows: Vec<String> = Vec::new();
    let mut reindex: Vec<(String, String)> = Vec::new();
    for f in files {
        match plan_file_refresh(db, root, f, scope) {
            Ok(FileRefresh::Fresh) => {}
            Ok(FileRefresh::DropStaleRow) => drop_rows.push(f.to_string()),
            Ok(FileRefresh::Reindex(hash)) => reindex.push((f.to_string(), hash)),
            // Indexed but unreadable now (EACCES / EIO — a file that is merely
            // GONE is planned as DropStaleRow, not an error). Nothing can be
            // refreshed, so say it is stale rather than imply it is current.
            Err(_) => {
                outcome.failed += 1;
                outcome.stale_paths.insert(f.to_string());
            }
        }
    }
    if drop_rows.is_empty() && reindex.is_empty() {
        return outcome;
    }

    // Pass 2 — spend the budget. It bounds re-indexing, the expensive half;
    // dropping the rows of deleted files is a single statement and would leave
    // phantom nodes in the answer if it were deferred.
    if reindex.len() > budget {
        for (f, _) in reindex.drain(budget..) {
            outcome.skipped_over_budget += 1;
            outcome.stale_paths.insert(f);
        }
    }

    // Pass 3 — one batched write for everything that survived, on whatever
    // connection applies it (the CLI's own, or the MCP actor's).
    let changed = drop_rows.len() + reindex.len();
    match apply_resync_plan(db, root, &drop_rows, &reindex, None) {
        Ok(true) => outcome.refreshed += changed,
        // Beside another index run (the write fails fast and a failed refresh
        // leaves its run token — E2E 2026-10-16 round 4) or on a failed batch:
        // a batch fails as a unit (one savepoint), which is also the honest
        // report — every file in it is still stale, rows kept as they were.
        Ok(false) | Err(_) => {
            outcome.failed += changed;
            outcome.stale_paths.extend(drop_rows);
            outcome
                .stale_paths
                .extend(reindex.into_iter().map(|(f, _)| f));
        }
    }
    outcome
}

/// Pass 3 of [`resync_stale_files`] on its own: apply one classified plan.
/// `Ok(true)` — applied, every file in the plan is current now. `Ok(false)` —
/// nothing written because another index run is in flight. `Err` — the batch
/// failed as a unit, so every file is still stale.
///
/// Split out for the MCP server's project actor (daemon-query-actorization
/// 2.3): the query thread classifies (passes 1 + 2, pure reads) and this half
/// runs on the actor's write connection. One rule for the CLI's synchronous
/// path and the server's asynchronous one — see the module header on what a
/// second copy of a rule costs here.
pub(crate) fn apply_resync_plan(
    db: &Database,
    root: &Path,
    drop_rows: &[String],
    reindex: &[(String, String)],
    model: Option<&EmbeddingModel>,
) -> anyhow::Result<bool> {
    if crate::indexer::pipeline::index_run_in_flight(db) {
        return Ok(false);
    }
    apply_file_refreshes(db, root, drop_rows, reindex, model).map(|()| true)
}

#[cfg(test)]
mod tests;
