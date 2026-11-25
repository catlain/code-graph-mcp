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

use super::registry::Registry;
use super::DaemonLog;
use crate::mcp::protocol::{
    JSONRPC_INTERNAL_ERROR, JSONRPC_INVALID_PARAMS, JSONRPC_INVALID_REQUEST,
};
use serde_json::{json, Value};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use tiny_http::{Header, Method, Response};

/// Request-body cap, mirroring the stdio transport's message cap. A larger
/// body is rejected before any parsing (`JSONRPC_INVALID_REQUEST`), so a
/// single request cannot balloon the worker's memory.
const MAX_BODY_BYTES: usize = crate::utils::stdio::MAX_MESSAGE_SIZE;

/// One worker's receive loop. tiny_http supports concurrent `recv()` from
/// several threads; each request is fully handled (response written) before
/// the next one is pulled.
pub fn worker_loop(server: Arc<tiny_http::Server>, registry: Arc<Registry>, log: DaemonLog) {
    loop {
        let request = match server.recv() {
            Ok(request) => request,
            Err(e) => {
                tracing::error!("daemon: recv failed: {e}");
                continue;
            }
        };
        handle_request(request, &registry, &log);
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

/// Resolve + normalize the `?root=` query parameter (D16).
///
/// Order matters: missing/empty parameter and nonexistent directory are
/// rejected BEFORE canonicalization, so the error path touches no index
/// state. Successful roots are canonicalized and the Windows `\\?\` verbatim
/// prefix stripped (full normalization parity with the CLI is 1.4's scope).
pub fn normalize_root(query: Option<&str>) -> Result<PathBuf, String> {
    const MISSING: &str = "missing required query parameter `root`";
    let raw = query
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("root=")))
        .ok_or(MISSING)?;
    let decoded = percent_decode(raw)?;
    if decoded.trim().is_empty() {
        return Err("`root` must not be empty".to_string());
    }
    let path = PathBuf::from(&decoded);
    if !path.is_dir() {
        return Err(format!("`root` is not an existing directory: {decoded}"));
    }
    let canonical = std::fs::canonicalize(&path)
        .map_err(|e| format!("cannot canonicalize `root` {decoded}: {e}"))?;
    let text = canonical.to_string_lossy();
    Ok(PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text)))
}

/// Percent-decode one query value: `%XX` hex escapes and `+` as space
/// (application/x-www-form-urlencoded). Strict — a truncated or invalid
/// escape is an error, not silently-mangled bytes.
pub fn percent_decode(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = bytes
                    .get(i + 1..i + 3)
                    .ok_or("truncated % escape in `root`")?;
                let hi = (hex[0] as char)
                    .to_digit(16)
                    .ok_or("invalid % escape in `root`")?;
                let lo = (hex[1] as char)
                    .to_digit(16)
                    .ok_or("invalid % escape in `root`")?;
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "decoded `root` is not valid UTF-8".to_string())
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
