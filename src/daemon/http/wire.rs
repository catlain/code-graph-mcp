//! Wire-level helpers for the daemon HTTP transport: body reading, id
//! extraction, JSON-RPC envelopes, response assembly and panic payload
//! decoding. Factored out of `http.rs` (file grew past the 300-line guard
//! threshold); the `/mcp`/`/health` routing and the panic firewall stay in
//! `http.rs`.

use serde_json::{json, Value};
use std::io::Read;
use tiny_http::{Header, Request, Response};

/// Request-body cap, mirroring the stdio transport's message cap. A larger
/// body is rejected before any parsing (`JSONRPC_INVALID_REQUEST`), so a
/// single request cannot balloon the worker's memory.
const MAX_BODY_BYTES: usize = crate::utils::stdio::MAX_MESSAGE_SIZE;

/// Read the full request body, enforcing [`MAX_BODY_BYTES`].
pub(super) fn read_body(request: &mut Request) -> Result<String, String> {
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
pub(super) fn extract_request_id(body: &str) -> Value {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("id").cloned())
        .unwrap_or(Value::Null)
}

/// JSON-RPC error envelope, `id` carried through verbatim. `code` is i32 to
/// match the crate's JSONRPC_* constants (src/domain.rs).
pub(super) fn error_body(code: i32, message: &str, id: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
    .to_string()
}

/// Unwind payload → message, same downcast chain as the stdio loop. The
/// parameter is `&Box` on purpose: a `&Box<dyn Any + Send>` coerced to
/// `&(dyn Any + Send)` LOSES the downcast ability on this toolchain
/// (vtable mismatch — empirically verified; both downcasts return None
/// through that coercion, while the Box-bound call path succeeds).
// `pub(in crate::daemon)`: also re-exported by `super` (http.rs) for the
// worker thread-entry firewall in `mod.rs` (D2).
pub(in crate::daemon) fn panic_payload_message(
    panic: &Box<dyn std::any::Any + Send>,
) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "handler panicked".to_string())
}

pub(super) fn respond(
    request: Request,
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
