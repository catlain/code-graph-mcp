//! `get_index_status` — pure observation (the management tool with no write
//! half): index stats, liveness anchors, and the 2.3b `file_refresh` report.
//! Split from `management.rs` in 2.5 when the file crossed the 300-line guard.

use crate::mcp::server::*;

impl McpServer {
    pub(in crate::mcp::server) fn tool_get_index_status(&self) -> Result<serde_json::Value> {
        let mut status = serde_json::to_value(queries::get_index_status(
            self.db.conn(),
            self.is_watching(),
        )?)?;

        // Add embedding status fields
        let model_available = lock_or_recover(&self.embedding_model, "embedding_model").is_some();
        let (vectors_done, vectors_total) = if self.db.vec_enabled() {
            queries::count_nodes_with_vectors(self.db.conn()).unwrap_or((0, 0))
        } else {
            (0, 0)
        };

        let embedding_status = if !model_available {
            "unavailable"
        } else if self.indexing.embedding_in_progress.load(Ordering::Acquire) {
            "in_progress"
        } else if vectors_done >= vectors_total && vectors_total > 0 {
            "complete"
        } else if vectors_done > 0 {
            "partial"
        } else {
            "pending"
        };

        if let Some(obj) = status.as_object_mut() {
            obj.insert("embedding_status".into(), json!(embedding_status));
            obj.insert(
                "embedding_progress".into(),
                json!(format!("{}/{}", vectors_done, vectors_total)),
            );
            obj.insert("model_available".into(), json!(model_available));
            // coverage_pct: integer for status-at-a-glance; avoid rounding to 0 when
            // real progress exists (embedding_status == "in_progress" with small fraction)
            // so callers don't mistake "making progress" for "stuck at zero".
            let coverage_pct = if vectors_total > 0 {
                let ratio = vectors_done as f64 / vectors_total as f64;
                let rounded = (ratio * 100.0).round() as i64;
                if rounded == 0 && vectors_done > 0 {
                    1
                } else {
                    rounded
                }
            } else {
                0
            };
            obj.insert("embedding_coverage_pct".into(), json!(coverage_pct));
            obj.insert(
                "search_mode".into(),
                json!(if model_available && vectors_done > 0 {
                    "hybrid"
                } else {
                    "fts_only"
                }),
            );

            // The project actor (2.3): `in_flight` counts the files handed
            // to it and not yet applied, skipped or dropped; `last_batch_finished_ms`
            // is the batch boundary the hang probe reads (D8) — busy with a
            // command and hung differ exactly by whether it keeps advancing.
            obj.insert(
                "file_refresh".into(),
                json!({
                    "in_flight": self.actor.pending(),
                    "last_batch_finished_ms": self.actor.last_batch_finished_ms(),
                }),
            );

            // Add indexing observability stats (skipped files, truncations)
            let stats = lock_or_recover(&self.last_index_stats, "last_index_stats").clone();
            let skipped_total = stats.files_skipped_size
                + stats.files_skipped_parse
                + stats.files_skipped_read
                + stats.files_skipped_hash;
            if skipped_total > 0 {
                obj.insert(
                    "skipped_files".into(),
                    json!({
                        "total": skipped_total,
                        "too_large": stats.files_skipped_size,
                        "parse_error": stats.files_skipped_parse,
                        "read_error": stats.files_skipped_read,
                        "hash_error": stats.files_skipped_hash,
                    }),
                );
            }
            if stats.files_skipped_language > 0 {
                obj.insert(
                    "files_skipped_unsupported_language".into(),
                    json!(stats.files_skipped_language),
                );
            }
            // The counterpart to `skipped_files.parse_error` above, and the more
            // dangerous of the two: a file that failed to parse outright is
            // skipped and visibly absent, but a file that parsed WITH syntax
            // errors had its symbols salvaged by tree-sitter error recovery and
            // sits in the index looking exactly like a clean one. The CLI has
            // disclosed this count since the counter existed (index_ops.rs: the
            // stderr summary and `--json` both carry it); the MCP surface had no
            // way to say it, so an agent could not tell that a thin result set
            // came from a broken file rather than from the code really being
            // thin. Empty stays silent, like every counter around it.
            //
            // Read from the INDEX, not from `last_index_stats`. That counter is
            // per-process: a server that started against an already-fresh index
            // did no work and holds zeros it never earned, so this surface could
            // disclose the damage only to the one process that happened to cause
            // it. The index now carries the offending paths itself
            // (`META_KEY_PARSE_ERROR_FILES`) — the same answer the run would have
            // given, and it survives the run.
            let parse_error_files = self.db.parse_error_files().unwrap_or_default();
            if !parse_error_files.is_empty() {
                obj.insert(
                    "files_with_parse_errors".into(),
                    json!(parse_error_files.len()),
                );
                obj.insert(
                    "parse_error_files".into(),
                    json!(parse_error_files
                        .iter()
                        .take(crate::domain::PARSE_ERROR_FILES_SHOWN)
                        .collect::<Vec<_>>()),
                );
            }
            obj.insert(
                "instance_mode".into(),
                json!(if self.is_primary() {
                    "primary"
                } else {
                    "secondary"
                }),
            );

            // Health and age fields (consistent with CLI health-check)
            let expected_schema = crate::storage::schema::SCHEMA_VERSION;
            let schema_ok = obj
                .get("schema_version")
                .and_then(|v| v.as_i64())
                .map(|v| v == expected_schema as i64)
                .unwrap_or(false);
            let has_data = obj
                .get("nodes_count")
                .and_then(|v| v.as_i64())
                .map(|v| v > 0)
                .unwrap_or(false);
            obj.insert("healthy".into(), json!(schema_ok && has_data));
            if let Some(ts) = obj.get("last_indexed_at").and_then(|v| v.as_i64()) {
                let elapsed = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64 - ts)
                    .unwrap_or(0);
                let age = if elapsed < 60 {
                    format!("{}s ago", elapsed)
                } else if elapsed < 3600 {
                    format!("{}m ago", elapsed / 60)
                } else if elapsed < 86400 {
                    format!("{}h ago", elapsed / 3600)
                } else {
                    format!("{}d ago", elapsed / 86400)
                };
                obj.insert("index_age".into(), json!(age));
            }
        }

        Ok(status)
    }
}
