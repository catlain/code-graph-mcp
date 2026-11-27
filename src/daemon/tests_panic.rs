//! Panic-firewall acceptance tests (D1/D3/D11): the whole `POST /mcp`
//! chain runs under one transport-level `catch_unwind`. These legs start a
//! REAL daemon on an ephemeral port (same shape as
//! tests_concurrency::spawn_daemon — helpers are per-module) and drive a
//! deterministic panic through the cfg(test) `get_or_create` entry probe
//! (`PANIC_PROBE_SUFFIX`).

use super::http::worker_loop;
use super::registry::{Registry, PANIC_PROBE_SUFFIX};
use super::{DaemonLog, WORKER_THREADS};
use serde_json::Value;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

struct ProbeDaemon {
    addr: String,
    log_path: PathBuf,
    shutdown: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl ProbeDaemon {
    /// Orderly teardown: raise the flag, join every worker; the last Arc
    /// reference to the listener drops with the joined workers.
    fn stop(self) {
        self.shutdown.store(true, Ordering::SeqCst);
        for worker in self.workers {
            let _ = worker.join();
        }
    }
}

/// Ephemeral-port daemon running the REAL `worker_loop`, daemon.log
/// injected into a temp dir (never the real log).
fn spawn_probe_daemon(tag: &str) -> ProbeDaemon {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr").to_string();
    let server =
        Arc::new(tiny_http::Server::from_listener(listener, None).expect("tiny_http server"));
    let log_dir = std::env::temp_dir().join(format!("cg-fw-log-{tag}-{}", std::process::id()));
    let _ = fs::create_dir_all(&log_dir);
    let log = DaemonLog::at(log_dir.join("daemon.log"));
    let registry = Arc::new(Registry::new());
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::with_capacity(WORKER_THREADS);
    for i in 0..WORKER_THREADS {
        let server = Arc::clone(&server);
        let registry = Arc::clone(&registry);
        let log = log.clone();
        let shutdown = Arc::clone(&shutdown);
        workers.push(
            std::thread::Builder::new()
                .name(format!("fw-daemon-worker-{i}"))
                .spawn(move || worker_loop(server, registry, log, shutdown))
                .expect("spawn test worker"),
        );
    }
    ProbeDaemon {
        addr,
        log_path: log_dir.join("daemon.log"),
        shutdown,
        workers,
    }
}

/// Fixture root: a REAL directory (normalize_root requires existence). With
/// `probe = true` the dir name ends in the reserved suffix so
/// `get_or_create` panics at entry (D11); otherwise a healthy root.
fn probe_root(tag: &str, probe: bool) -> PathBuf {
    let name = if probe {
        format!("cg-fw-{tag}-{}-{PANIC_PROBE_SUFFIX}", std::process::id())
    } else {
        format!("cg-fw-{tag}-{}", std::process::id())
    };
    let dir = std::env::temp_dir().join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create fixture dir");
    dir
}

/// POST a raw JSON body to `/mcp?root=...` and read the full response
/// (Connection: close gives a clean EOF). Returns (status, body).
fn post_mcp(addr: &str, root: &Path, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    let raw_root = root.to_string_lossy().replace('\\', "/");
    let request = format!(
        "POST /mcp?root={raw_root} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(request.as_bytes()).expect("write request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");
    let status: u16 = raw
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("HTTP status line");
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or_default().to_string();
    (status, body)
}

/// D1/D3/D11 acceptance leg (single flow, three assertions): a panic in
/// the PRE-HANDLING segment (`get_or_create` entry probe) (1) is answered
/// with a JSON-RPC `-32603` envelope — the connection is answered, not
/// dropped; (2) echoes the request `id` back (D3; previously hardcoded
/// `null`), and a body without an id still answers with `null`; (3) leaves
/// the worker loop ALIVE — a different healthy root answers normally
/// afterwards. The defense trigger must land in daemon.log.
#[test]
fn panic_firewall_answers_32603_echoes_id_and_worker_survives() {
    let daemon = spawn_probe_daemon("firewall");
    let bad = probe_root("firewall-bad", true);
    let ok = probe_root("firewall-ok", false);

    // (1)+(2) probe root, explicit id: -32603 + echoed id.
    let (status, body) = post_mcp(
        &daemon.addr,
        &bad,
        r#"{"jsonrpc":"2.0","id":42,"method":"tools/list"}"#,
    );
    assert_eq!(status, 200, "panic answers as a JSON-RPC envelope");
    let reply: Value = serde_json::from_str(&body).expect("valid JSON body");
    assert_eq!(reply["error"]["code"], -32603, "panic must answer -32603: {reply}");
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("Internal error (panic)") && message.contains("panic probe"),
        "message must carry the defense text and the payload cause: {message}"
    );
    assert_eq!(reply["id"], 42, "panic reply must echo the request id (D3): {reply}");

    // (2b) notification body (no id): envelope still answers, id stays null.
    let (status, body) = post_mcp(
        &daemon.addr,
        &bad,
        r#"{"jsonrpc":"2.0","method":"tools/list"}"#,
    );
    assert_eq!(status, 200);
    let reply: Value = serde_json::from_str(&body).expect("valid JSON body");
    assert_eq!(reply["error"]["code"], -32603);
    assert!(reply["id"].is_null(), "missing id must stay null (D3): {reply}");

    // daemon.log carries the defense-trigger event with the payload text.
    let log = fs::read_to_string(&daemon.log_path).expect("daemon.log exists");
    assert!(
        log.contains("panic defense triggered") && log.contains("panic probe"),
        "defense trigger must be logged with its payload: {log}"
    );

    // (3) survival: a healthy root answers normally on the same loop.
    let (status, body) = post_mcp(
        &daemon.addr,
        &ok,
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#,
    );
    assert_eq!(status, 200, "worker loop must keep serving after a panic");
    let reply: Value = serde_json::from_str(&body).expect("valid JSON body");
    assert!(reply.get("error").is_none(), "healthy root must not error: {reply}");
    assert_eq!(reply["id"], 7);
    assert!(reply["result"].is_object(), "tools/list must answer a result: {reply}");

    daemon.stop();
    let _ = fs::remove_dir_all(&bad);
    let _ = fs::remove_dir_all(&ok);
}
