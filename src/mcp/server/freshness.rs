//! Query-time freshness, queued (daemon-query-actorization 2.3b).
//!
//! Two legs classify files against the index and hand what they find to the
//! project actor ([`super::actor`]); neither waits for the re-index:
//!
//! * the input leg — the files a call names up front: the path argument of the
//!   [`INPUT_REFRESH_TOOLS`] rows, plus the file of the node a `node_id` names
//!   for the snippet tools (CON-10's asynchronous form);
//! * the result-set leg — the files in the result of a [`RESULT_REFRESH_TOOLS`]
//!   call, to the scan cap and the per-call budget.
//!
//! Classification is pure reading — [`plan_stale_files`], the same passes the
//! CLI's synchronous resync runs — and the answer is always the current index
//! snapshot. It says so: a `freshness` object (see [`disclosure`]) rides on the
//! result whenever something was queued or left stale, and the next call reads
//! the refreshed index.
//!
//! What is gone, deliberately (design S3): the synchronous re-index inside the
//! call, the re-run of the result set on top of it, and the node_id renumbering
//! disclosure that only existed to describe that re-run.

mod disclosure;

use std::collections::HashSet;

use rusqlite::OptionalExtension;
use serde_json::Value;

use crate::indexer::pipeline::RefreshScope;
use crate::indexer::resync::{plan_stale_files, ResyncPlan};

use super::actor::ActorCommand;
use super::query_ctx::{QueryCtx, INPUT_REFRESH_TOOLS};
use super::tools::normalize_path_arg;
use super::McpServer;
pub(super) use disclosure::FreshnessDisclosure;
use disclosure::Kept;

/// Tools whose result set is queued for re-indexing when the answer points at
/// files that changed since they were indexed. Every tool that can answer with
/// line numbers or stored snippets.
pub(super) const RESULT_REFRESH_TOOLS: &[&str] = &[
    "semantic_code_search",
    "ast_search",
    "project_map",
    "find_similar_code",
    "trace_http_chain",
    "find_http_route",
    "get_call_graph",
    "find_references",
    // These two DO take a `path`, and the dispatch gate queues that path with
    // `queue_input_freshness` — but the path they are called with is a
    // directory (or nothing), and a directory is classified fresh, so the
    // input leg is a no-op for them: nothing is queued, and the answer would
    // carry pre-edit line numbers with no disclosure. The result-set leg is
    // their only coverage (audit 2026-08-29 CON-02).
    "module_overview",
    "find_dead_code",
    // Same shape: takes a `path`, answers with line numbers for OTHER files
    // too (dependents, dependencies) that only the result set names.
    "dependency_graph",
];

/// Tools that slice a node's source out of the live file at the index's line
/// numbers. Addressed by `node_id` they name their input file only through the
/// node, so that file is an input candidate too.
pub(super) const NODE_FILE_TOOLS: &[&str] = &["get_ast_node", "read_snippet", "find_references"];

/// The symbol-addressing tools that answer by `node_id` — an id minted by an
/// earlier snapshot. When the files behind such a call go stale (this round's
/// classification, or the actor's still-unapplied queue), dispatch attaches
/// `_node_id_stale_hint` so the caller knows the id may cross a re-index
/// generation instead of silently trusting a pre-edit id (2.4, R4/S3: a hint,
/// not a dual-phase refresh protocol).
pub(super) const SYMBOL_ADDRESSING_TOOLS: &[&str] =
    &["get_ast_node", "find_references", "get_call_graph"];

#[cfg(test)]
mod tests;

/// Result files compared with the disk per call. Beyond it they are reported
/// as `unchecked`, never as fresh: counting untouched files as "changed on
/// disk" reported 8 changed files for 40 untouched ones (B7, 2026-09-29).
pub(super) const RESULT_REFRESH_SCAN_CAP: usize = 32;

/// The files a call names up front, normalized the way the handlers normalize
/// their arguments (see [`normalize_path_arg`]).
pub(super) fn input_candidates(server: &McpServer, tool: &str, args: &Value) -> Vec<String> {
    let Some(args) = args.as_object() else {
        return Vec::new();
    };
    let mut out: Vec<String> = INPUT_REFRESH_TOOLS
        .iter()
        .filter(|(t, _)| *t == tool)
        .filter_map(|(_, key)| args.get(*key)?.as_str())
        .map(|raw| normalize_path_arg(raw, server.project_root.as_deref()))
        .collect();
    if NODE_FILE_TOOLS.contains(&tool) {
        if let Some(file) = args
            .get("node_id")
            .and_then(Value::as_i64)
            .and_then(|id| node_file(server, id))
        {
            out.push(file);
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The file of the node `id` names, in the current snapshot.
fn node_file(server: &McpServer, id: i64) -> Option<String> {
    server
        .db
        .conn()
        .query_row(
            "SELECT f.path FROM nodes n JOIN files f ON f.id = n.file_id WHERE n.id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
}

/// Collect every file-ish path string in a tool result.
///
/// Keys mirror what the handlers emit: `file_path` (search / ast_search /
/// similar / trace), `file` (project_map hotspots + entrypoints) and `path`
/// (project_map modules — a directory, filtered out downstream by the
/// "must already be an indexed file" rule).
pub(super) fn collect_result_paths(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if matches!(k.as_str(), "file_path" | "file" | "path") {
                    if let Some(s) = v.as_str() {
                        if !s.is_empty() && !s.starts_with('<') {
                            out.push(s.to_string());
                        }
                    }
                }
                collect_result_paths(v, out);
            }
        }
        Value::Array(items) => {
            for v in items {
                collect_result_paths(v, out);
            }
        }
        _ => {}
    }
}

impl McpServer {
    /// The input leg. The caller named these files, so there is no budget:
    /// whatever is stale is queued, or reported as kept. Files the plan finds
    /// stale land in `stale_inputs` — the snippet tools answer from the stored
    /// snapshot for those, never by slicing pre-edit offsets out of post-edit
    /// bytes (CON-10). Classification reads through the dispatch's `QueryCtx`
    /// (A3): the same `query_only` connection the answer itself rides.
    pub(super) fn queue_input_freshness(
        &self,
        q: &QueryCtx,
        candidates: &[String],
        handled: &mut HashSet<String>,
        stale_inputs: &mut HashSet<String>,
    ) -> FreshnessDisclosure {
        let Some(root) = self.project_root.as_deref() else {
            return FreshnessDisclosure::default();
        };
        let named: Vec<String> = candidates
            .iter()
            .filter(|c| !c.is_empty() && !handled.contains(*c))
            .cloned()
            .collect();
        if named.is_empty() {
            return FreshnessDisclosure::default();
        }
        // IncludeNew: a file the caller names that is not indexed yet is
        // queued for the next call instead of waiting for the periodic scan.
        let plan = plan_stale_files(
            q.read_db(),
            root,
            &named,
            usize::MAX,
            RefreshScope::IncludeNew,
        );
        stale_inputs.extend(plan.stale_paths().map(str::to_string));
        self.queue_plan(plan, handled)
    }

    /// The result-set leg: the result's files, to the scan cap and the budget.
    /// Classification reads through the dispatch's `QueryCtx` (A3).
    pub(super) fn queue_result_freshness(
        &self,
        q: &QueryCtx,
        paths: &[String],
        handled: &mut HashSet<String>,
    ) -> FreshnessDisclosure {
        let Some(root) = self.project_root.as_deref() else {
            return FreshnessDisclosure::default();
        };
        let mut paths: Vec<String> = paths.to_vec();
        paths.sort();
        paths.dedup();
        paths.retain(|p| !handled.contains(p));
        let disclosure = FreshnessDisclosure {
            unchecked: paths.len().saturating_sub(RESULT_REFRESH_SCAN_CAP),
            ..FreshnessDisclosure::default()
        };
        paths.truncate(RESULT_REFRESH_SCAN_CAP);
        if paths.is_empty() {
            return disclosure;
        }
        let plan = plan_stale_files(
            q.read_db(),
            root,
            &paths,
            self.result_refresh_budget,
            RefreshScope::IndexedOnly,
        );
        let mut leg = self.queue_plan(plan, handled);
        leg.unchecked = disclosure.unchecked;
        leg
    }

    /// Hand a plan to the actor, or say why not. Whatever is stale is marked
    /// `handled` so the other leg does not plan it twice.
    fn queue_plan(&self, plan: ResyncPlan, handled: &mut HashSet<String>) -> FreshnessDisclosure {
        let mut disclosure = FreshnessDisclosure::default();
        for path in plan.stale_paths() {
            handled.insert(path.to_string());
        }
        for (why, n) in [
            (Kept::Budget, plan.skipped_over_budget.len()),
            (Kept::Unreadable, plan.failed.len()),
        ] {
            if n > 0 {
                disclosure.kept.insert(why, n);
            }
        }
        let n = plan.len();
        if n == 0 {
            return disclosure;
        }
        if let Some(why) = self.why_not_writable() {
            // Nothing will apply this: arm the signal the same way a refused
            // enqueue does, so the staleness is visible until a real apply.
            self.stale.mark_unqueued();
            if why == Kept::NewerIndex {
                disclosure.newer = self
                    .db
                    .newer_index_version()
                    .map(|newer| (newer, crate::domain::INDEX_VERSION));
            }
            *disclosure.kept.entry(why).or_default() += n;
            return disclosure;
        }
        match self.actor.enqueue(
            ActorCommand::ApplyFileRefreshes {
                drop_rows: plan.drop_rows,
                reindex: plan.reindex,
            },
            n,
        ) {
            Ok(()) => disclosure.reindex_queued += n,
            // `enqueue` armed the stale signal itself.
            Err(_) => *disclosure.kept.entry(Kept::NotQueued).or_default() += n,
        }
        disclosure
    }

    /// Why this server cannot queue, when it cannot.
    fn why_not_writable(&self) -> Option<Kept> {
        if !self.is_primary() {
            Some(Kept::ReadOnly)
        } else if self.db.newer_index_version().is_some() {
            Some(Kept::NewerIndex)
        } else {
            None
        }
    }
}
