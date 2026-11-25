//! Management tools: `start_watch`, `stop_watch`, `get_index_status`, `rebuild_index`.
//! Hidden from `tools/list` (call by name via raw JSON-RPC or CLI subcommand).
//! Split into per-tool submodules when the file crossed the 300-line guard
//! (2.5): watcher lifecycle stays here, status in `status.rs`, rebuild in
//! `rebuild.rs`.

use super::super::*;

mod rebuild;
mod status;

impl McpServer {
    pub(in crate::mcp::server) fn tool_start_watch(&self) -> Result<serde_json::Value> {
        if !self.is_primary() {
            return Ok(json!({
                "status": "secondary",
                "message": "This instance is in secondary (read-only) mode. File watching is handled by the primary instance."
            }));
        }
        let project_root = self
            .project_root
            .as_ref()
            .ok_or_else(|| anyhow!("No project root configured"))?;

        let mut watcher_guard = lock_or_recover(&self.watcher, "watcher");
        if watcher_guard.is_some() {
            return Ok(json!({
                "status": "already_watching",
                "message": "File watcher is already running"
            }));
        }

        let (tx, rx) = mpsc::sync_channel(crate::indexer::watcher::WATCHER_CHANNEL_BOUND);
        let fw = FileWatcher::start(project_root, tx)?;
        *watcher_guard = Some(WatcherState {
            _watcher: fw,
            receiver: rx,
        });

        Ok(json!({
            "status": "watching",
            "message": "File watcher started. Changes will be detected and indexed on next tool call."
        }))
    }

    pub(in crate::mcp::server) fn tool_stop_watch(&self) -> Result<serde_json::Value> {
        if !self.is_primary() {
            return Ok(json!({
                "status": "secondary",
                "message": "This instance is in secondary (read-only) mode. File watching is handled by the primary instance."
            }));
        }
        let mut watcher_guard = lock_or_recover(&self.watcher, "watcher");
        if watcher_guard.is_none() {
            return Ok(json!({
                "status": "not_watching",
                "message": "File watcher was not running"
            }));
        }
        *watcher_guard = None; // Drops the FileWatcher, stopping it
        Ok(json!({
            "status": "stopped",
            "message": "File watcher stopped"
        }))
    }
}
