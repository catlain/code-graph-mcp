//! Dispatch-layer panic firewall and the tools/call reply shape
//! (daemon-query-actorization 3.1).
//!
//! Both halves of what `handle_tools_call` used to inline live here so
//! `mod.rs` keeps shrinking as the actor split proceeds:
//!
//! * the per-request `catch_unwind` that turns a panic inside `handle_tool`
//!   into a JSON-RPC `-32603` carrying the caller's id, and
//! * the Ok/Err reply construction (including the read-only secondary hint).
//!
//! Why the firewall sits at the dispatch layer: `dispatch_tool`/`handle_tool`
//! is the real request-processing entry now that the transport is being split
//! away (C2's HTTP handler reuses this line, not a copy of main.rs's stdio
//! loop). The serve loop's transport-level `catch_unwind` stays as the outer
//! belt for the paths this firewall does not sit under — JSON parsing,
//! `initialize`, `resources/*`, `prompts/*` — and answers with `id: null`
//! because the id is lost by the time the unwind reaches it; this inner one
//! can echo the id. Panics are always bugs (defense-in-depth, no
//! currently-reachable panic on the request path); `AssertUnwindSafe` mirrors
//! the transport guard — the read-side state wrapped here is
//! lazily-reopened caches and atomics, all panic-clean, and the cargo-level
//! guarantee that `panic = "unwind"` holds is pinned by
//! tests/hardening.rs `release_profile_must_unwind_for_catch_unwind_defense`.

use crate::mcp::protocol::{JsonRpcResponse, JSONRPC_INTERNAL_ERROR};
use anyhow::Result;
use serde_json::{json, Value};
use std::any::Any;
use std::panic::AssertUnwindSafe;

/// Extract the human-readable message from a caught panic payload — same
/// downcast chain the transport-level guard in src/main.rs uses, so every
/// firewall reports panics in one shape (D5: single source, `pub(crate)`
/// so the daemon HTTP transport reaches it too).
pub(crate) fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "handler panicked".to_string())
}

/// Run one tool invocation behind the dispatch-layer panic firewall and turn
/// its outcome into the tools/call reply:
///
/// * `Ok(value)` → normal content reply,
/// * `Err(e)` → `isError: true` content reply (tool-level failure; a
///   read-only secondary instance appends its indexing-lag hint), and
/// * panic → JSON-RPC `-32603` internal error echoing the caller's id —
///   protocol-level failure, matching what the stdio serve loop's belt does,
///   but with the id preserved.
pub(super) fn answer_tool_call<F>(
    id: Option<Value>,
    tool_name: &str,
    is_primary: bool,
    run: F,
) -> JsonRpcResponse
where
    F: FnOnce() -> Result<Value>,
{
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(run));
    match outcome {
        Ok(Ok(result)) => {
            let text = serde_json::to_string(&result)
                .unwrap_or_else(|e| format!("{{\"error\": \"serialization failed: {}\"}}", e));
            JsonRpcResponse::success(
                id,
                json!({
                    "content": [{
                        "type": "text",
                        "text": text
                    }]
                }),
            )
        }
        Ok(Err(e)) => {
            tracing::warn!("[tool-error] {}: {}", tool_name, e);
            let err_str = e.to_string();
            let mut text = format!("Error: {}", err_str);
            // Secondary (read-only) instances never reindex, so a "not found"
            // can mean the symbol exists on disk but the primary hasn't indexed
            // it yet — otherwise indistinguishable from a typo. Disambiguate it.
            if !is_primary && err_str.contains("not found in") {
                text.push_str(
                    " Note: this code-graph instance is in read-only secondary mode \
                     (another instance holds the index lock) and does not reindex on \
                     its own — if you recently edited files, the symbol may not be \
                     indexed here yet; the primary instance will pick it up shortly.",
                );
            }
            JsonRpcResponse::success(
                id,
                json!({
                    "content": [{
                        "type": "text",
                        "text": text
                    }],
                    "isError": true
                }),
            )
        }
        Err(panic) => {
            let msg = panic_message(panic.as_ref());
            tracing::error!("[tool-panic] {}: {}", tool_name, msg);
            JsonRpcResponse::error(
                id,
                JSONRPC_INTERNAL_ERROR,
                format!("Internal error (panic in tool {}): {}", tool_name, msg),
            )
        }
    }
}
