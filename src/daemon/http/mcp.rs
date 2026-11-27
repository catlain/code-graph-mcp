//! The `POST /mcp` JSON-RPC request chain under the transport-level panic
//! firewall (design D1/D3): `read_body` → `extract_request_id` →
//! `normalize_root` → `get_or_create` → `run_startup_tasks` →
//! `handle_message`, with any panic inside answering `-32603` while the
//! worker keeps serving.

use super::wire::{error_body, extract_request_id, read_body, respond};
use crate::daemon::normalize::normalize_root;
use crate::daemon::registry::Registry;
use crate::daemon::DaemonLog;
use crate::mcp::protocol::{
    JSONRPC_INTERNAL_ERROR, JSONRPC_INVALID_PARAMS, JSONRPC_INVALID_REQUEST,
};
use crate::mcp::server::panic_guard::panic_message;
use serde_json::Value;
use tiny_http::{Request, Response};

pub(super) fn handle_mcp(
    mut request: Request,
    query: Option<&str>,
    registry: &Registry,
    log: &DaemonLog,
) {
    // What the (possibly unwound) request chain decided to answer. The
    // closure must not consume the request — an unwind would otherwise take
    // the connection with it and leave nothing to answer with — so it
    // returns a description and this frame materializes it once
    // `catch_unwind` has returned.
    enum Reply {
        /// 200 + JSON-RPC body (a reply or an error envelope).
        Json(String),
        /// Pure notification: 202 with an empty body.
        Accepted,
    }

    // Transport-level panic firewall covering the WHOLE request chain —
    // read_body → extract_request_id → normalize_root → get_or_create →
    // run_startup_tasks → handle_message — the same shape as main.rs's
    // stdio loop: any panic inside answers -32603 instead of tearing down
    // the worker (multi-root daemon: one bad root must not kill the loop
    // for every other root) or dropping the connection. The request is
    // only borrowed inside the closure (AssertUnwindSafe), so it survives
    // an unwind and still gets its answer; the mutex is poisoned only by
    // that same unwind, so recovering the guard is the panic-clean choice
    // (the stdio loop's lock_stdout precedent).
    let mut id = Value::Null;
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let body = match read_body(&mut request) {
            Ok(body) => body,
            Err(message) => {
                // The body is unread, so there is no id to echo: null.
                let resp = error_body(JSONRPC_INVALID_REQUEST, &message, Value::Null);
                return Reply::Json(resp);
            }
        };
        // The id is taken from the raw body before anything can fail, so
        // error replies echo it back; a body without a parseable id answers
        // `null`. The slot lives OUTSIDE the firewall: a panic in any later
        // segment still carries the id out and it is echoed below (D3).
        id = extract_request_id(&body);

        // D16: the root is resolved and validated BEFORE any index work — a
        // missing or nonexistent root is a JSON-RPC error and must not create
        // a single byte of index state.
        let root = match normalize_root(query) {
            Ok(root) => root,
            Err(message) => {
                return Reply::Json(error_body(JSONRPC_INVALID_PARAMS, &message, id.clone()));
            }
        };

        let server = match registry.get_or_create(&root) {
            Ok(server) => server,
            Err(e) => {
                return Reply::Json(error_body(
                    JSONRPC_INTERNAL_ERROR,
                    &format!("Failed to open index for root {root:?}: {e}"),
                    id.clone(),
                ));
            }
        };

        let guard = server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.run_startup_tasks();
        match guard.handle_message(&body) {
            Ok(Some(response)) => Reply::Json(response),
            Ok(None) => Reply::Accepted,
            Err(e) => Reply::Json(error_body(
                JSONRPC_INTERNAL_ERROR,
                &format!("Internal error: {e}"),
                id.clone(),
            )),
        }
    }));

    let reply = match outcome {
        Ok(reply) => reply,
        Err(panic) => {
            let msg = panic_message(panic.as_ref());
            tracing::error!("Panic handling request: {msg}");
            log.write(&format!("panic defense triggered: {msg}"));
            Reply::Json(error_body(
                JSONRPC_INTERNAL_ERROR,
                &format!("Internal error (panic): {msg}"),
                id.clone(),
            ))
        }
    };

    match reply {
        // A response body exists → 200 application/json.
        Reply::Json(resp) => respond(request, 200, Some(&resp), Some("application/json")),
        // A pure notification (no reply) → 202, empty body.
        Reply::Accepted => {
            let _ = request.respond(Response::empty(202));
        }
    }
}
