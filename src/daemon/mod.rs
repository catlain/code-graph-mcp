//! HTTP transport daemon (`code-graph-mcp daemon`).
//!
//! Design decisions landing here (openspec daemon-http-transport, D6/D16/D17):
//!
//! * Fixed listen address `127.0.0.1:7717`. `--port` exists so tests and
//!   humans can name a different port explicitly — that is NOT the forbidden
//!   silent port-fallback: a bind failure is fatal (stderr + non-zero exit),
//!   the daemon never picks another port on its own.
//! * One process serves many roots. `POST /mcp?root=<dir>` resolves the root
//!   per request and dispatches into the root's own `McpServer` (see
//!   [`registry`]). There is no per-client session state and no
//!   `Mcp-Session-Id` header anywhere in the responses.
//! * Request bodies run under the same transport-level `catch_unwind` the
//!   stdio loop in `main.rs` uses: a handler panic becomes a JSON-RPC
//!   `-32603` with the extracted request id echoed back (`null` only if no
//!   id was extracted), the process keeps serving.
//! * Exactly five events are appended to `%LOCALAPPDATA%\code-graph\daemon.log`
//!   (never rotated, one timestamped line each): successful start, bind
//!   failure, panic-defense trigger, accept-thread death (shutdown),
//!   worker-thread death (a panic escaped the worker's entry firewall, D2).
//!   The path is injectable so tests write to a temp dir instead of the
//!   real log.
//!
//! Dependency direction (tests/hardening.rs `FORBIDDEN_EDGES`): this module
//! may borrow `mcp::server` / `mcp::protocol` / `utils`, never `cli` — the
//! daemon is a transport surface, peer of the stdio serve loop in `main.rs`,
//! not a CLI borrower.
pub mod http;
pub mod log;
pub mod normalize;
pub mod registry;
pub mod runlog;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_concurrency;
#[cfg(test)]
mod tests_panic;
#[cfg(test)]
mod tests_shutdown;
#[cfg(test)]
mod tests_worker_death;

pub use log::DaemonLog;

use anyhow::Result;
use clap::Parser;
use crate::mcp::server::panic_guard::panic_message;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Default listen port (D6). Explicit `--port` overrides it; a busy port is
/// an error, never a re-roll.
pub const DEFAULT_PORT: u16 = 7717;

/// Worker threads, each running its own `recv_timeout` poll loop on the
/// shared server (tiny_http supports concurrent receives from multiple
/// threads).
pub const WORKER_THREADS: usize = 4;

/// CLI surface for `code-graph-mcp daemon`.
#[derive(Parser, Debug)]
#[command(
    name = "code-graph-mcp daemon",
    about = "Serve MCP tools over HTTP on 127.0.0.1 (fixed port, no session state)"
)]
pub struct DaemonArgs {
    /// Port on 127.0.0.1 to listen on. Explicit override of the default
    /// 7717 — the daemon never silently switches ports.
    #[arg(long, value_name = "PORT", default_value_t = DEFAULT_PORT)]
    pub port: u16,
}

/// Entry point wired from `main.rs`'s `Some("daemon")` dispatch arm.
///
/// Binds first, logs the outcome, then serves forever on
/// [`WORKER_THREADS`] workers. A bind failure is terminal: stderr message +
/// non-zero exit via `Err`, no port fallback.
pub fn run(args: DaemonArgs) -> Result<()> {
    serve(args, DaemonLog::default_path(), registry::Registry::new)
}

/// Shared body of `run` and the cfg(test) entry below. The registry arrives
/// as a FACTORY (not a ready instance) so the embedding-model load keeps its
/// original ordering: built only AFTER a successful bind, a bind failure
/// must not pay the model load. Test builds pass a factory that arms the
/// D11 ② panic probe; production passes `Registry::new` untouched.
fn serve(
    args: DaemonArgs,
    log: DaemonLog,
    make_registry: impl FnOnce() -> registry::Registry,
) -> Result<()> {
    let addr = format!("127.0.0.1:{}", args.port);

    let server = match bind_server(&addr) {
        Ok(server) => server,
        Err(e) => {
            log.write(&format!("bind failed on {addr}: {e}"));
            eprintln!("[code-graph] daemon: {e}");
            anyhow::bail!("{e}");
        }
    };
    let server = Arc::new(server);
    log.write(&format!("started listening on {addr}"));
    eprintln!("[code-graph] daemon listening on {addr}");

    let registry = Arc::new(make_registry());
    // Shared shutdown flag: raised by the accept-thread-death path in
    // `on_recv_error` (http.rs) or by a worker's entry firewall below (D2).
    // Workers poll it between requests, so an in-flight request always
    // finishes before its worker exits.
    let shutdown = Arc::new(AtomicBool::new(false));
    // Set alongside `shutdown` when the cause is a worker panic, so the
    // final exit message can name the real cause (accept-thread death vs
    // worker termination).
    let worker_died = Arc::new(AtomicBool::new(false));
    let workers: Vec<std::thread::JoinHandle<()>> = (0..WORKER_THREADS)
        .map(|i| {
            let server = Arc::clone(&server);
            let registry = Arc::clone(&registry);
            let log = log.clone();
            let shutdown = Arc::clone(&shutdown);
            let worker_died = Arc::clone(&worker_died);
            let name = format!("daemon-worker-{i}");
            std::thread::Builder::new()
                .name(name.clone())
                .spawn(move || {
                    // D2: thread-entry firewall — the real body lives in
                    // `worker_entry_firewall` below (shared with the
                    // regression tests). A panic escaping `worker_loop` is
                    // process-level failure: log it, raise the flags, and
                    // return; the remaining workers see the flag at their
                    // next poll and drain after any in-flight request.
                    worker_entry_firewall(&name, &log, &shutdown, &worker_died, || {
                        http::worker_loop(server, registry, log.clone(), shutdown.clone())
                    });
                })
                .map_err(|e| anyhow::anyhow!("daemon: failed to spawn worker {i}: {e}"))
        })
        .collect::<Result<Vec<_>>>()?;

    // Drain every worker. Each exits only after finishing any in-flight
    // request (flag checked between requests), so the joins below are also
    // the in-flight drain. A residual Err — a thread death that escaped the
    // entry firewall above (e.g. a panic inside the death-logging path
    // itself) — is logged and fatal too.
    for worker in workers {
        let name = worker.thread().name().unwrap_or("<unnamed>").to_string();
        if let Err(payload) = worker.join() {
            let summary = panic_message(payload.as_ref());
            log.log_worker_death(&name, &summary);
            let message = format!(
                "daemon: worker thread {name} died uncaught by its entry firewall; \
                 exiting nonzero so the task scheduler can restart us"
            );
            log.write(&message);
            anyhow::bail!("{message}");
        }
    }
    // The flag can be raised by either process-level cause: accept-thread
    // death (the process can never accept again) or a worker panic (D2).
    // Either way exit NONZERO and let the task scheduler's next repetition
    // pull us back up; the message names the cause.
    if shutdown.load(Ordering::SeqCst) {
        let message = if worker_died.load(Ordering::SeqCst) {
            "daemon: worker thread panicked; exiting nonzero so the task scheduler can restart us"
        } else {
            "daemon: accept thread exited; exiting nonzero so the task scheduler can restart us"
        };
        log.write(message);
        anyhow::bail!("{message}");
    }
    Ok(())
}

/// The D2 thread-entry firewall body, extracted verbatim from `run`'s
/// spawn closure so the regression tests (tests_worker_death.rs) call the
/// REAL firewall instead of a mirror copy. Wraps `worker` in
/// `catch_unwind`; a panic escaping it is process-level failure: one
/// "worker thread died" event (thread name + panic summary), then BOTH
/// flags raised in that order, then return — the caller joins the dead
/// worker and turns the raised flags into the nonzero exit. The happy
/// path performs no side effects at all.
fn worker_entry_firewall(
    thread_name: &str,
    log: &DaemonLog,
    shutdown: &AtomicBool,
    worker_died: &AtomicBool,
    worker: impl FnOnce(),
) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(worker));
    if let Err(payload) = outcome {
        let summary = panic_message(payload.as_ref());
        log.log_worker_death(thread_name, &summary);
        shutdown.store(true, Ordering::SeqCst);
        worker_died.store(true, Ordering::SeqCst);
    }
}

/// cfg(test) entry for the process-level worker-death test
/// (tests_worker_death.rs, D11 ②): the REAL `run` path with the daemon.log
/// injected into a temp dir and — when `arm_worker_probe` — this instance's
/// registry probe armed, so the probe panics fire through the genuine
/// serve/join/exit flow. No global static: the probe lives on the
/// instance's registry, so parallel tests cannot cross-talk.
#[cfg(test)]
pub(super) fn run_for_test(args: DaemonArgs, log: DaemonLog, arm_worker_probe: bool) -> Result<()> {
    serve(args, log, move || {
        let registry = registry::Registry::new();
        if arm_worker_probe {
            registry.arm_worker_panic_probe();
        }
        registry
    })
}

/// Bind the listen address. Failure is final (D6): the error carries the
/// address so the message cannot be confused with a silent re-roll.
fn bind_server(addr: &str) -> std::result::Result<tiny_http::Server, String> {
    tiny_http::Server::http(addr).map_err(|e| format!("cannot bind {addr}: {e}"))
}
