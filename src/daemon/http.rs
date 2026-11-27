//! HTTP request handling for the daemon transport (1.2 / 1.3).
//!
//! Routing: `POST /mcp?root=<dir>` (JSON-RPC), `GET /health` (read-only
//! registry snapshot), anything else 404; a non-POST on `/mcp` is 405 with
//! an `Allow: POST` header. Responses never carry an `Mcp-Session-Id`
//! header — there is no session state anywhere in this transport.
//!
//! The whole `POST /mcp` request chain runs under one transport-level
//! `catch_unwind` (the same shape the stdio loop in `main.rs` wraps
//! `handle_message` with): a panic becomes JSON-RPC `-32603` with the
//! extracted request id echoed back (null only if no id was extracted)
//! and the worker keeps serving. Wire-level helpers (body reading, id
//! extraction, envelopes, response assembly) live in [`wire`](self::wire).

use super::registry::Registry;
use super::DaemonLog;
use super::WORKER_THREADS;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tiny_http::{Header, Method, Response};

mod mcp;
mod wire;

use self::mcp::handle_mcp;
// Re-exported for the thread-entry firewall in `mod.rs` (D2): `wire` is a
// private submodule, but the parent needs the panic payload decoder.
pub(super) use self::wire::panic_payload_message;
use self::wire::respond;

/// How long an idle worker parks in `recv_timeout` before re-checking the
/// shutdown flag. Short enough that a shutdown is noticed within a second,
/// long enough that an idle pool costs nothing.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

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
    // D11 ② (cfg(test)): per-instance panic probe. `take_worker_panic_probe`
    // is read-and-clear, so when THIS instance's registry has the probe
    // armed, EXACTLY ONE worker panics at loop entry and its peers proceed —
    // the thread-entry firewall / process-level tests (tests_worker_death.rs)
    // drive a REAL panic through the loop skeleton and then assert the D2
    // drain: the surviving workers exit at their next poll on the shutdown
    // flag. Instance state only — no global static, so parallel tests cannot
    // cross-talk; not compiled outside test builds.
    #[cfg(test)]
    if registry.take_worker_panic_probe() {
        panic!("panic probe: worker_loop entry (worker panic probe armed)");
    }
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
