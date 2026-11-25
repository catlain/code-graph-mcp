//! HTTP request handling for the daemon transport (1.2 / 1.3).
//!
//! Routing: `POST /mcp?root=<dir>` (JSON-RPC), `GET /health` (read-only
//! registry snapshot), anything else 404; a non-POST on `/mcp` is 405 with
//! an `Allow: POST` header. Responses never carry an `Mcp-Session-Id`
//! header — there is no session state anywhere in this transport.
//!
//! The `POST /mcp` body is processed under the same transport-level
//! `catch_unwind` the stdio loop in `main.rs` wraps `handle_message` with:
//! a panic becomes JSON-RPC `-32603` (`id: null`, the id is lost by the
//! time the unwind reaches the transport) and the worker keeps serving.

use super::normalize::normalize_root;
use super::registry::Registry;
use super::DaemonLog;
use super::WORKER_THREADS;
use crate::mcp::protocol::{
    JSONRPC_INTERNAL_ERROR, JSONRPC_INVALID_PARAMS, JSONRPC_INVALID_REQUEST,
};
use serde_json::{json, Value};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tiny_http::{Header, Method, Response};

/// How long an idle worker parks in `recv_timeout` before re-checking the
/// shutdown flag. Short enough that a shutdown is noticed within a second,
/// long enough that an idle pool costs nothing.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Request-body cap, mirroring the stdio transport's message cap. A larger
/// body is rejected before any parsing (`JSONRPC_INVALID_REQUEST`), so a
/// single request cannot balloon the worker's memory.
const MAX_BODY_BYTES: usize = crate::utils::stdio::MAX_MESSAGE_SIZE;

/// One worker's receive loop. tiny_http supports concurrent receives from
/// several threads; each request is fully handled (response written) before
/// the next one is pulled.
///
/// Shutdown has two shapes: (a) the shared flag is raised — the worker sees
/// it at its next poll (`Ok(None)`) and exits; an in-flight request finishes
/// first, because the flag is only checked between requests; (b) the accept
/// thread died — tiny_http delivers its exit as an `Err`, the first worker
/// to get it raises the flag and unblocks every peer (see
/// [`on_recv_error`]), so the whole pool drains and the process can be
/// restarted by the task scheduler.
pub fn worker_loop(
    server: Arc<tiny_http::Server>,
    registry: Arc<Registry>,
    log: DaemonLog,
    shutdown: Arc<AtomicBool>,
) {
    loop {
        match server.recv_timeout(POLL_INTERVAL) {
            Ok(Some(request)) => handle_request(request, &registry, &log),
            // Poll timeout (or an unblock waked us): re-check the flag.
            Ok(None) => {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
            }
            Err(e) => {
                // The ONLY Err source: the accept thread died and pushed
                // its exit error (it never comes back). unblock-vs-timeout
                // is folded into `Ok(None)` by recv_timeout, so no error
                // message string matching here.
                on_recv_error(&log, &shutdown, &e, &mut || server.unblock());
                break;
            }
        }
    }
}

/// Accept-thread death handling, factored out of the loop for testability.
/// Appends the shutdown event to daemon.log (new event class, carries the
/// original error), raises the shared flag, and calls `unblock` once per
/// worker plus one spare — each call wakes exactly one parked receiver, and
/// the spare covers a worker that is between polls when the error lands.
pub(super) fn on_recv_error(
    log: &DaemonLog,
    shutdown: &AtomicBool,
    error: &std::io::Error,
    unblock: &mut dyn FnMut(),
) {
    log.write(&format!(
        "accept thread exited, daemon shutting down: {error}"
    ));
    shutdown.store(true, Ordering::SeqCst);
    for _ in 0..WORKER_THREADS + 1 {
        unblock();
    }
}

/// A `Request` owns its response channel, so it is passed BY VALUE through
/// the whole handling chain and consumed by exactly one `respond` — the
/// 405/404/no-op legs included.
fn handle_request(request: tiny_http::Request, registry: &Registry, log: &DaemonLog) {
    // Extract what routing needs before the request is consumed: Method is
    // Clone, and `query` borrows the local `url`, not the request.
    let method = request.method().clone();
    let url = request.url().to_string();
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (url.as_str(), None),
    };
    match method {
        Method::Get if path == "/health" => {
            let body = json!({
                "status": "ok",
                "projects": registry
                    .project_roots()
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
            })
            .to_string();
            respond(request, 200, Some(&body), Some("application/json"));
        }
        Method::Post if path == "/mcp" => handle_mcp(request, query, registry, log),
        // Anything except POST on /mcp — 405 must carry Allow per RFC 9110.
        _ if path == "/mcp" => {
            let mut resp = Response::from_string("POST /mcp").with_status_code(405);
            if let Ok(header) = Header::from_bytes("Allow", "POST") {
                resp = resp.with_header(header);
            }
            let _ = request.respond(resp);
        }
        _ => respond(request, 404, None, None),
    }
}

fn handle_mcp(
    mut request: tiny_http::Request,
    query: Option<&str>,
    registry: &Registry,
    log: &DaemonLog,
) {
    let body = match read_body(&mut request) {
        Ok(body) => body,
        Err(message) => {
            let resp = error_body(JSONRPC_INVALID_REQUEST, &message, Value::Null);
            respond(request, 200, Some(&resp), Some("application/json"));
            return;
        }
    };
    // The id is taken from the raw body before anything can fail, so error
    // replies echo it back; a body without a parseable id answers `null`.
    let id = extract_request_id(&body);

    // D16: the root is resolved and validated BEFORE any index work — a
    // missing or nonexistent root is a JSON-RPC error and must not create a
    // single byte of index state.
    let root = match normalize_root(query) {
        Ok(root) => root,
        Err(message) => {
            let resp = error_body(JSONRPC_INVALID_PARAMS, &message, id);
            respond(request, 200, Some(&resp), Some("application/json"));
            return;
        }
    };

    let server = match registry.get_or_create(&root) {
        Ok(server) => server,
        Err(e) => {
            let resp = error_body(
                JSONRPC_INTERNAL_ERROR,
                &format!("Failed to open index for root {root:?}: {e}"),
                id,
            );
            respond(request, 200, Some(&resp), Some("application/json"));
            return;
        }
    };

    // Transport-level panic firewall, same shape as main.rs's stdio loop:
    // startup tasks and the message handler run under one catch_unwind so a
    // single panic answers -32603 instead of tearing down the daemon. The
    // mutex is poisoned only by that same unwind, so recovering the guard is
    // the panic-clean choice (the stdio loop's lock_stdout precedent).
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let guard = server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.run_startup_tasks();
        guard.handle_message(&body)
    }));
    match outcome {
        // A response body exists → 200 application/json.
        Ok(Ok(Some(response))) => {
            respond(request, 200, Some(&response), Some("application/json"));
        }
        // A pure notification (no reply) → 202, empty body.
        Ok(Ok(None)) => {
            let _ = request.respond(Response::empty(202));
        }
        // Non-panic error from the handler (parse errors and such) — the
        // stdio loop answers these with an id:null internal error too.
        Ok(Err(e)) => {
            let resp = error_body(JSONRPC_INTERNAL_ERROR, &format!("Internal error: {e}"), id);
            respond(request, 200, Some(&resp), Some("application/json"));
        }
        Err(panic) => {
            let msg = panic_payload_message(&panic);
            log.write(&format!("panic defense triggered: {msg}"));
            let resp = error_body(
                JSONRPC_INTERNAL_ERROR,
                &format!("Internal error (panic): {msg}"),
                Value::Null,
            );
            respond(request, 200, Some(&resp), Some("application/json"));
        }
    }
}

/// Read the full request body, enforcing [`MAX_BODY_BYTES`].
fn read_body(request: &mut tiny_http::Request) -> Result<String, String> {
    if let Some(len) = request.body_length() {
        if len > MAX_BODY_BYTES {
            return Err(format!(
                "Message too large: {len} bytes (max {MAX_BODY_BYTES})"
            ));
        }
    }
    let mut bytes = Vec::new();
    request
        .as_reader()
        .take((MAX_BODY_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to read request body: {e}"))?;
    if bytes.len() > MAX_BODY_BYTES {
        return Err(format!(
            "Message too large: {} bytes (max {MAX_BODY_BYTES})",
            bytes.len()
        ));
    }
    String::from_utf8(bytes).map_err(|_| "Request body must be UTF-8".to_string())
}

/// Best-effort `id` extraction from a raw JSON-RPC body. Anything that is
/// not a parseable JSON object with an `id` member answers `Value::Null`.
fn extract_request_id(body: &str) -> Value {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("id").cloned())
        .unwrap_or(Value::Null)
}

/// JSON-RPC error envelope, `id` carried through verbatim. `code` is i32 to
/// match the crate's JSONRPC_* constants (src/domain.rs).
fn error_body(code: i32, message: &str, id: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
    .to_string()
}

/// Unwind payload → message, same downcast chain as the stdio loop.
fn panic_payload_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "handler panicked".to_string())
}

fn respond(
    request: tiny_http::Request,
    status: u16,
    body: Option<&str>,
    content_type: Option<&str>,
) {
    let response = match body {
        Some(body) => {
            let mut r = Response::from_string(body).with_status_code(status);
            if let Some(ct) = content_type {
                if let Ok(header) = Header::from_bytes("Content-Type", ct) {
                    r = r.with_header(header);
                }
            }
            r
        }
        // Empty-string body keeps the Response<Cursor<Vec<u8>>> type uniform
        // across both arms (Response::empty returns a different DataReader
        // generic); a zero-length body is what an empty response means.
        None => Response::from_string("").with_status_code(status),
    };
    let _ = request.respond(response);
}
