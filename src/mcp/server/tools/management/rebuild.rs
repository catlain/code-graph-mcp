//! `rebuild_index` — the management write, on the actor since 2.5: the
//! heavy half (wipe + re-index in one transaction, cache/stale reset) runs on
//! the writer thread (`actor/rebuild.rs`); this file holds the dispatch side —
//! secondary gating, embedding drain, enqueue, reply wait, instance-side
//! bookkeeping. Split from `management.rs` in 2.5 when the file crossed the
//! 300-line guard.

use crate::mcp::server::actor::ActorCommand;
use crate::mcp::server::*;

impl McpServer {
    pub(in crate::mcp::server) fn tool_rebuild_index(
        &self,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        if !self.is_primary() {
            return Ok(json!({
                "status": "secondary",
                "message": "This instance is in secondary (read-only) mode. Rebuild must be done from the primary instance."
            }));
        }
        let confirm = arg_bool(args, "confirm", false)?;
        if !confirm {
            return Err(anyhow!("Must pass confirm: true to rebuild index"));
        }

        let project_root = self
            .project_root
            .as_ref()
            .ok_or_else(|| anyhow!("No project root configured"))?;

        // Wait for background embedding to finish before clearing data
        // to avoid race where embedding thread writes vectors for deleted nodes.
        // Returning Ok({status:"busy"}) rather than Err matches
        // `run_incremental_with_cache_restore`'s precedent and keeps the
        // usage-metrics error counter from inflating on legitimate retry signals.
        // 30s accommodates larger projects whose embedding pass exceeds 10s;
        // historical usage.jsonl showed rebuild_index max_ms=10009 across 5/9
        // calls — a deadline cliff, not a real failure mode.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while self.indexing.embedding_in_progress.load(Ordering::Acquire) {
            if std::time::Instant::now() > deadline {
                return Ok(json!({
                    "status": "busy",
                    "message": "Background embedding still in progress. Retry in a few seconds.",
                    "retry_after_ms": 2000,
                }));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        // 3.3: stdio notifications removed; info logs go to tracing.
        tracing::info!("Rebuilding index...");

        // 2.5: the heavy half (wipe + re-index in one transaction, cache and
        // stale reset) runs on the actor; this side waits for the reply and
        // keeps the instance bookkeeping — stats, the `indexed` flag, the
        // background-embedding restart — the half `wipe_and_rebuild` used to
        // do in-line (that path now only serves the FK-recovery arm). A
        // synchronous command on an async channel: the tool asked for a
        // rebuild and waits for exactly this result (D1 is about queries,
        // not admin calls).
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        if self
            .actor
            .enqueue_management(ActorCommand::RebuildIndex {
                project_root: project_root.clone(),
                reply: reply_tx,
            })
            .is_err()
        {
            return Ok(json!({
                "status": "busy",
                "message": "The write queue is full; retry shortly.",
                "retry_after_ms": 2000,
            }));
        }
        // A rebuild takes minutes on large projects (the wipe is O(files) and
        // the re-index is a full run); the deadline is a liveness floor, not a
        // budget — on timeout the actor keeps going and the next call's
        // freshness classification sees whatever state it reached.
        let result = reply_rx
            .recv_timeout(std::time::Duration::from_secs(600))
            .map_err(|_| anyhow!("rebuild did not report back within 600s"))?
            .map_err(|e| anyhow!("rebuild on the actor failed: {e}"))?;
        // Instance-side bookkeeping — the half that stays with the caller.
        *lock_or_recover(&self.last_index_stats, "last_index_stats") = result.stats.clone();
        *lock_or_recover(&self.indexed, "indexed") = true;
        self.spawn_background_embedding();

        Ok(json!({
            "status": "rebuilt",
            "files_indexed": result.files_indexed,
            "nodes_created": result.nodes_created,
            "edges_created": result.edges_created,
            // Parity with the CLI's index envelope (emit_index_json), which has
            // carried this since the counter existed. Emitted UNCONDITIONALLY,
            // unlike the get_index_status copy: the rebuild ran in-band right
            // here, so 0 genuinely means "this run hit no syntax errors" rather
            // than "nobody indexed anything yet", and omitting it would leave the
            // caller unable to tell a clean rebuild from a surface that cannot
            // report.
            "files_with_parse_errors": result.stats.files_with_parse_errors,
        }))
    }
}
