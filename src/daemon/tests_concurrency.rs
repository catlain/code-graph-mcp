//! Concurrency / reachability tests for the daemon transport (1.4).
//!
//! The "slow query in flight" is simulated without touching production
//! code: the test thread takes the root's `Arc<Mutex<McpServer>>` and HOLDS
//! that lock — the very lock a worker must take to serve that root — so
//! requests for that root stall while a second root and `GET /health` must
//! keep answering. Causality is asserted by release timing (the stalled
//! request may not complete before the lock is released); the 1-second
//! bounds from the task sheet are kept as loose upper bounds only.
//!
//! Tests listen on `127.0.0.1:0` (ephemeral port, never 7717) and use
//! throwaway temp fixture roots.

use super::registry::Registry;
use super::{DaemonLog, WORKER_THREADS};
use serde_json::Value;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Longest wait for a response that MUST come (release has happened).
const READ_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a stalled request is probed for premature completion.
const STALL_PROBE: Duration = Duration::from_millis(250);

struct TestDaemon {
    addr: String,
    registry: Arc<Registry>,
    log_dir: PathBuf,
    shutdown: Arc<AtomicBool>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl TestDaemon {
    /// Orderly teardown: raise the flag, join every worker (in-flight
    /// requests finish first), drop the server — the port is released by
    /// the time this returns. Replaces the old leak-and-forget cleanup that
    /// relied on process exit to reap threads and sockets.
    fn stop(self) {
        self.shutdown.store(true, Ordering::SeqCst);
        for worker in self.workers {
            let _ = worker.join();
        }
        // self.server drops here: last Arc reference frees the listener.
    }
}

/// Temp fixture dir, best-effort cleanup: callers stop() the daemon before
/// removing it, so nothing outlives the test.
fn fixture_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cg-conc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    dir
}

/// Ephemeral-port daemon: bind `127.0.0.1:0`, hand the listener to
/// tiny_http, run the real `worker_loop` on [`WORKER_THREADS`] threads.
fn spawn_daemon(tag: &str) -> TestDaemon {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr").to_string();
    let server = tiny_http::Server::from_listener(listener, None).expect("tiny_http server");
    let log_dir = std::env::temp_dir().join(format!("cg-conc-log-{tag}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&log_dir);
    let log = DaemonLog::at(log_dir.join("daemon.log"));
    let registry = Arc::new(Registry::new());
    let server = Arc::new(server);
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::with_capacity(WORKER_THREADS);
    for i in 0..WORKER_THREADS {
        let server = Arc::clone(&server);
        let registry = Arc::clone(&registry);
        let log = log.clone();
        let shutdown = Arc::clone(&shutdown);
        workers.push(
            std::thread::Builder::new()
                .name(format!("test-daemon-worker-{i}"))
                .spawn(move || super::http::worker_loop(server, registry, log, shutdown))
                .expect("spawn test worker"),
        );
    }
    TestDaemon {
        addr,
        registry,
        log_dir,
        shutdown,
        workers,
    }
}

/// Percent-encode a path for safe use as the `root=` query value.
fn encode_query_value(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Open a `POST /mcp?root=...` request with `tools/list` and `id`.
///
/// Returns the stream immediately after the request bytes are flushed, so
/// the test controls WHEN the response is read.
fn open_post(addr: &str, root: &Path, id: i64) -> TcpStream {
    let mut stream = TcpStream::connect(addr).expect("connect");
    let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/list"}}"#);
    let encoded = encode_query_value(&root.to_string_lossy());
    let request = format!(
        "POST /mcp?root={encoded} HTTP/1.1\r\nHost: {addr}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(request.as_bytes()).expect("write request");
    stream.flush().expect("flush request");
    stream
}

/// Open a `GET /health` request; stream returned before reading.
fn open_health(addr: &str) -> TcpStream {
    let mut stream = TcpStream::connect(addr).expect("connect");
    let request = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).expect("write request");
    stream.flush().expect("flush request");
    stream
}

/// Read the whole response (Connection: close makes EOF the terminator).
fn read_to_eof(stream: &mut TcpStream) -> String {
    stream
        .set_read_timeout(Some(READ_TIMEOUT))
        .expect("set read timeout");
    let mut buffer = Vec::new();
    stream.read_to_end(&mut buffer).expect("read response");
    String::from_utf8(buffer).expect("utf8 response")
}

/// Split an HTTP response into (status, JSON body).
fn http_parts(raw: &str) -> (u16, Value) {
    let (head, body) = raw.split_once("\r\n\r\n").expect("HTTP head/body split");
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|token| token.parse().ok())
        .expect("HTTP status line");
    let body = serde_json::from_str(body).expect("JSON-RPC body");
    (status, body)
}

/// The stalled request must NOT have completed while the root lock is held:
/// a read must time out, not return bytes or EOF.
fn assert_incomplete(stream: &mut TcpStream, label: &str) {
    stream
        .set_read_timeout(Some(STALL_PROBE))
        .expect("set probe timeout");
    let mut probe = [0u8; 1];
    match stream.read(&mut probe) {
        Ok(0) => panic!("{label}: connection closed before the lock was released"),
        Ok(_) => panic!("{label}: answered while the root lock was still held"),
        Err(e) => assert!(
            matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "{label}: unexpected probe error: {e}"
        ),
    }
}

/// While one root's lock is held, two requests for THAT SAME root must both
/// stall until release, then come back serialized with their own ids (no
/// crosstalk).
#[test]
fn same_root_requests_wait_for_the_lock_and_keep_their_own_ids() {
    let daemon = spawn_daemon("same");
    let root = fixture_dir("same-root");
    // Warm the root OUTSIDE the request path, so the only thing the workers
    // can stall on is the server mutex (no lazy-creation noise in the mix).
    let holder = daemon.registry.get_or_create(&root).expect("warm root");

    let guard = holder.lock().expect("hold root lock");
    let mut first = open_post(&daemon.addr, &root, 1);
    let mut second = open_post(&daemon.addr, &root, 2);
    assert_incomplete(&mut first, "request id=1");
    assert_incomplete(&mut second, "request id=2");
    drop(guard);

    let (status1, body1) = http_parts(&read_to_eof(&mut first));
    let (status2, body2) = http_parts(&read_to_eof(&mut second));
    assert_eq!(status1, 200);
    assert_eq!(status2, 200);
    assert_eq!(
        body1["id"], 1,
        "response 1 must echo its own request id, not id 2"
    );
    assert_eq!(
        body2["id"], 2,
        "response 2 must echo its own request id, not id 1"
    );
    assert!(
        body1.get("error").is_none(),
        "tools/list id=1 errored: {body1}"
    );
    assert!(
        body2.get("error").is_none(),
        "tools/list id=2 errored: {body2}"
    );

    drop(holder);
    let log_dir = daemon.log_dir.clone();
    daemon.stop();
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&log_dir);
}

/// While root A's lock is held, a request for root B must be answered
/// BEFORE A is released (causality by release timing; the 1-second bound
/// from the task sheet is asserted as a loose upper bound).
#[test]
fn other_root_answers_within_1s_while_slow_root_holds_its_lock() {
    let daemon = spawn_daemon("cross");
    let root_a = fixture_dir("cross-a");
    let root_b = fixture_dir("cross-b");
    let holder_a = daemon.registry.get_or_create(&root_a).expect("warm a");
    // Warm B too, so its request path during the stall is lock + tools/list.
    let holder_b = daemon.registry.get_or_create(&root_b).expect("warm b");
    drop(holder_b);

    let guard = holder_a.lock().expect("hold root A lock");
    let mut slow = open_post(&daemon.addr, &root_a, 11);
    let started = Instant::now();
    let mut fast = open_post(&daemon.addr, &root_b, 22);
    // B is answered while A is STILL stalled on the held lock.
    let (fast_status, fast_body) = http_parts(&read_to_eof(&mut fast));
    let fast_elapsed = started.elapsed();
    assert_incomplete(&mut slow, "slow root A request");
    drop(guard);

    let (slow_status, slow_body) = http_parts(&read_to_eof(&mut slow));
    assert_eq!(slow_status, 200);
    assert_eq!(slow_body["id"], 11, "A must answer with its own id");
    assert_eq!(fast_status, 200);
    assert_eq!(fast_body["id"], 22, "B must answer with its own id");
    assert!(
        fast_elapsed < Duration::from_secs(1),
        "root B answered in {fast_elapsed:?}; task sheet bound is 1s"
    );

    drop(holder_a);
    let log_dir = daemon.log_dir.clone();
    daemon.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
    let _ = std::fs::remove_dir_all(&log_dir);
}

/// `GET /health` must answer 200 (with status ok) while a root's lock is
/// held — health never takes an `McpServer` lock (1.3 contract).
#[test]
fn health_answers_within_1s_while_slow_root_holds_its_lock() {
    let daemon = spawn_daemon("health");
    let root_a = fixture_dir("health-a");
    let holder_a = daemon.registry.get_or_create(&root_a).expect("warm a");

    let guard = holder_a.lock().expect("hold root A lock");
    let mut health = open_health(&daemon.addr);
    let started = Instant::now();
    let (status, body) = http_parts(&read_to_eof(&mut health));
    let elapsed = started.elapsed();
    assert_eq!(status, 200, "health must answer 200 while a root stalls");
    assert_eq!(body["status"], "ok", "health body must report ok: {body}");
    assert!(
        elapsed < Duration::from_secs(1),
        "health answered in {elapsed:?}; task sheet bound is 1s"
    );
    drop(guard);

    drop(holder_a);
    let log_dir = daemon.log_dir.clone();
    daemon.stop();
    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&log_dir);
}
