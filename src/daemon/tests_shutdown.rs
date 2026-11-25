//! Shutdown-path tests for the accept-thread-death fix (batch C addendum).
//!
//! Two legs:
//! (a) raising the shared flag drains all `WORKER_THREADS` workers within
//!     2 s (each is parked in `recv_timeout`, so the flag is seen within one
//!     poll), they join cleanly, and the port is released afterwards (a
//!     fresh `TcpListener::bind` on the same address succeeds);
//! (b) the recv-`Err` branch (`on_recv_error`, factored out for exactly
//!     this test) raises the flag and calls `unblock` at least once per
//!     worker, and appends the new event class to daemon.log.

use super::registry::Registry;
use super::WORKER_THREADS;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn temp_log_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cg-shutdown-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn spawn_pool(
    tag: &str,
) -> (
    Arc<tiny_http::Server>,
    Arc<AtomicBool>,
    Vec<std::thread::JoinHandle<()>>,
    PathBuf,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let server = tiny_http::Server::from_listener(listener, None).expect("tiny_http server");
    let server = Arc::new(server);
    let log_dir = temp_log_dir(tag);
    let log = super::DaemonLog::at(log_dir.join("daemon.log"));
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::with_capacity(WORKER_THREADS);
    for i in 0..WORKER_THREADS {
        let server = Arc::clone(&server);
        let log = log.clone();
        let shutdown = Arc::clone(&shutdown);
        workers.push(
            std::thread::Builder::new()
                .name(format!("shutdown-test-worker-{i}"))
                .spawn(move || {
                    super::http::worker_loop(server, Arc::new(Registry::new()), log, shutdown)
                })
                .expect("spawn worker"),
        );
    }
    (server, shutdown, workers, log_dir)
}

/// (a) Flag raised → every worker exits within 2 s, joins, port rebinds.
#[test]
fn shutdown_flag_drains_all_workers_within_2s_and_releases_the_port() {
    let (server, shutdown, workers, log_dir) = spawn_pool("flag");

    // Workers may still be entering their first recv_timeout; give the pool
    // one poll cycle to settle, then raise the flag.
    std::thread::sleep(Duration::from_millis(50));
    shutdown.store(true, Ordering::SeqCst);

    // Join with a watchdog: each worker must be gone within 2 s. A plain
    // join could hang forever on a regression, so completion is observed
    // through a channel with a hard timeout.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    for worker in workers {
        let tx = done_tx.clone();
        std::thread::spawn(move || {
            let _ = worker.join();
            let _ = tx.send(());
        });
    }
    drop(done_tx);
    let started = Instant::now();
    for _ in 0..WORKER_THREADS {
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("every worker must exit within 2 s of the flag");
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed <= Duration::from_secs(2),
        "all workers joined in {elapsed:?}; bound is 2 s"
    );

    // Last Arc<Server> drops here; worker threads hold no references
    // anymore, so nothing keeps the listener alive past this test.
    drop(server);
    let _ = std::fs::remove_dir_all(&log_dir);
}

/// The port-release leg lives in its own test: it needs the REAL bound
/// address, so the pool is spawned on an explicit port instead of :0.
#[test]
fn released_port_is_rebindable_after_shutdown() {
    // Pick an ephemeral port the OS is not using: bind, read, drop, reuse.
    let probe = TcpListener::bind("127.0.0.1:0").expect("probe bind");
    let addr = probe.local_addr().expect("probe addr");
    drop(probe);

    let listener = TcpListener::bind(addr).expect("re-bind probed port");
    let server =
        Arc::new(tiny_http::Server::from_listener(listener, None).expect("tiny_http server"));
    let log_dir = temp_log_dir("rebind");
    let log = super::DaemonLog::at(log_dir.join("daemon.log"));
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::with_capacity(WORKER_THREADS);
    for i in 0..WORKER_THREADS {
        let server = Arc::clone(&server);
        let log = log.clone();
        let shutdown = Arc::clone(&shutdown);
        workers.push(
            std::thread::Builder::new()
                .name(format!("rebind-test-worker-{i}"))
                .spawn(move || {
                    super::http::worker_loop(server, Arc::new(Registry::new()), log, shutdown)
                })
                .expect("spawn worker"),
        );
    }

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    for worker in workers {
        let tx = done_tx.clone();
        std::thread::spawn(move || {
            let _ = worker.join();
            let _ = tx.send(());
        });
    }
    drop(done_tx);
    shutdown.store(true, Ordering::SeqCst);
    for _ in 0..WORKER_THREADS {
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("every worker must exit within 2 s");
    }

    // All worker threads hold no reference anymore; dropping the test's Arc
    // frees the tiny_http listener, and a fresh bind on the SAME port must
    // succeed — that is "the listening port is released".
    // The OS frees the socket asynchronously: tiny_http's accept thread
    // exits on its next poll after the Server drop, so the rebind may lose
    // a short race. Retry with a deadline instead of asserting instantly.
    drop(server);
    let deadline = Instant::now() + Duration::from_secs(2);
    let rebound = loop {
        match TcpListener::bind(addr) {
            Ok(listener) => break listener,
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("same-port rebind after shutdown: {e}"),
        }
    };
    drop(rebound);
    let _ = std::fs::remove_dir_all(&log_dir);
}

/// (b) recv-Err branch: flag raised, unblock called ≥ once per worker,
/// event appended to daemon.log with the original error text.
#[test]
fn recv_error_raises_flag_unblocks_all_workers_and_logs_the_event() {
    let log_dir = temp_log_dir("err");
    let log = super::DaemonLog::at(log_dir.join("daemon.log"));
    let shutdown = AtomicBool::new(false);
    let mut count = 0usize;
    {
        let mut unblock = || count += 1;
        super::http::on_recv_error(
            &log,
            &shutdown,
            &std::io::Error::other("accept thread died"),
            &mut unblock,
        );
    }
    assert!(
        shutdown.load(Ordering::SeqCst),
        "recv-Err branch must raise the shared shutdown flag"
    );
    assert!(
        count >= WORKER_THREADS,
        "unblock called {count} times; must cover all {WORKER_THREADS} workers (+1 spare)"
    );
    let content = std::fs::read_to_string(log_dir.join("daemon.log")).expect("log written");
    assert!(
        content.contains("accept thread exited, daemon shutting down"),
        "the new event class must appear verbatim: {content}"
    );
    assert!(
        content.contains("accept thread died"),
        "the original error text must be carried into the log: {content}"
    );
    let _ = std::fs::remove_dir_all(&log_dir);
}
