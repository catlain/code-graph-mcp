//! Regression tests for the worker-thread death path (D2) — batch S2b 2.4.
//!
//! The thread-entry firewall (`worker_entry_firewall` in mod.rs, the
//! body extracted from `run`'s spawn closure) wraps the whole
//! `worker_loop` in `catch_unwind`; a panic escaping the loop is
//! process-level failure: a "worker thread died" event in daemon.log, the
//! shutdown/worker_died flags raised, all workers drained, `run` returning
//! `Err` (non-zero exit downstream, main.rs passes it through).
//!
//! Panic injection follows D11 ②: the per-instance cfg(test) probe on
//! `Registry` (`arm_worker_panic_probe`), read at the `worker_loop` entry —
//! no global static, so parallel tests never cross-talk. Each test gets its
//! own temp dir for daemon.log.

use super::registry::Registry;
use super::{DaemonArgs, DaemonLog, WORKER_THREADS};
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Independent temp dir per test (each test owns its daemon.log).
fn temp_log_dir(tag: &str) -> std::path::PathBuf {
    let dir =
        std::env::temp_dir().join(format!("cg-daemon-worker-death-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp log dir");
    dir
}

/// The five lifecycle event classes (D2 contract / log.rs header) plus the
/// "daemon: " exit-notice diagnostic prefix. Every daemon.log line the
/// daemon writes must be a five-class event or an exit notice — anything
/// else is a sixth event class and fails.
const EVENT_CLASS_MARKERS: [&str; 5] = [
    "started listening on ",
    "bind failed on ",
    "panic defense triggered: ",
    "accept thread exited, daemon shutting down: ",
    "worker thread died: ",
];
const EXIT_NOTICE_PREFIX: &str = "daemon: ";

/// Classify one daemon.log line: `Some(class marker)` for a lifecycle
/// event, `None` for the "daemon: " exit-notice diagnostic. A line matching
/// no known marker and lacking the diagnostic prefix is a sixth class.
fn classify_event(line: &str) -> Option<String> {
    let event = &line[21..]; // strip "YYYY-MM-DDTHH:MM:SSZ " timestamp prefix
    let hits: Vec<&str> = EVENT_CLASS_MARKERS
        .iter()
        .copied()
        .filter(|m| event.starts_with(m))
        .collect();
    if event.starts_with(EXIT_NOTICE_PREFIX) {
        assert!(
            hits.is_empty(),
            "an exit notice must never double as an event class: {line}"
        );
        return None;
    }
    assert_eq!(hits.len(), 1, "line must match exactly one event class: {line}");
    Some(hits[0].to_string())
}

fn read_log_lines(path: &std::path::Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("daemon.log must be readable at {path:?}: {e}"))
        .lines()
        .map(str::to_string)
        .collect()
}

/// Unit leg of 2.4: calls the REAL firewall (`worker_entry_firewall`,
/// extracted from `run`'s spawn closure) — no mirror copy. Scenario (a): a
/// panicking worker body (the REAL `worker_loop` with the D11 probe armed)
/// — the function returns with the panic swallowed, logs exactly one
/// "worker thread died" line carrying the thread name and the panic
/// payload, and raises BOTH flags. Scenario (b): a non-panicking worker
/// body — the log gains no line at all (zero side effects) and both flags
/// stay false.
#[test]
fn worker_entry_firewall_real_call_logs_death_and_raises_flags_only_on_panic() {
    // ---- (a) panicking worker body: REAL worker_loop + probe ----
    let log_dir = temp_log_dir("unit-panic");
    let log_path = log_dir.join("daemon.log");
    let log = DaemonLog::at(log_path.clone());

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let server = Arc::new(tiny_http::Server::from_listener(listener, None).expect("tiny server"));
    let registry = Arc::new(Registry::new());
    registry.arm_worker_panic_probe();
    let shutdown = Arc::new(AtomicBool::new(false));
    let worker_died = Arc::new(AtomicBool::new(false));

    // Same-thread call: if the firewall let the panic escape, this test
    // thread dies and the test goes red — the natural "panic must not
    // leak" assertion. The worker body is the real `worker_loop`, so the
    // panic comes from the real D11 probe at its entry.
    super::worker_entry_firewall("death-probe-worker", &log, &shutdown, &worker_died, || {
        super::http::worker_loop(server, registry, log.clone(), shutdown.clone())
    });

    assert!(
        shutdown.load(Ordering::SeqCst),
        "the firewall must raise the shutdown flag on a worker panic"
    );
    assert!(
        worker_died.load(Ordering::SeqCst),
        "the firewall must raise the worker_died flag on a worker panic"
    );

    let lines = read_log_lines(&log_path);
    assert_eq!(lines.len(), 1, "exactly the death event must be logged: {lines:?}");
    let line = &lines[0];
    assert!(
        line.contains("worker thread died: death-probe-worker: "),
        "the death event must carry the thread name: {line}"
    );
    assert!(
        line.contains("panic probe"),
        "the death event must carry the panic summary: {line}"
    );
    assert_eq!(
        classify_event(line),
        Some("worker thread died: ".to_string())
    );
    let _ = fs::remove_dir_all(&log_dir);

    // ---- (b) clean worker body: no log line, no flags ----
    let log_dir = temp_log_dir("unit-clean");
    let log_path = log_dir.join("daemon.log");
    let log = DaemonLog::at(log_path.clone());
    let shutdown = Arc::new(AtomicBool::new(false));
    let worker_died = Arc::new(AtomicBool::new(false));

    super::worker_entry_firewall("clean-worker", &log, &shutdown, &worker_died, || {
        // The real worker_loop would park in recv_timeout — the clean body
        // just returns, which is exactly the scenario under test (the
        // firewall's happy path).
    });

    assert!(
        !shutdown.load(Ordering::SeqCst),
        "the happy path must not raise the shutdown flag"
    );
    assert!(
        !worker_died.load(Ordering::SeqCst),
        "the happy path must not raise the worker_died flag"
    );
    // Zero side effects: DaemonLog creates the file on first write, so the
    // happy path must not even have created it — hence no death line.
    assert!(
        !log_path.exists(),
        "the happy path must not write anything to daemon.log"
    );

    let _ = fs::remove_dir_all(&log_dir);
}

/// Process leg of 2.4: the REAL `run` path (port 0, probe armed) — EXACTLY
/// ONE worker panics at loop entry (read-and-clear probe), the firewall
/// raises shutdown, the remaining workers drain at their next poll, every
/// join completes, and `run` returns `Err` (non-zero exit downstream).
/// daemon.log carries exactly three lines: the start event, ONE worker-death
/// event (thread name + panic payload), and the exit-notice diagnostic.
#[test]
fn run_returns_err_drains_remaining_workers_and_logs_death_on_probe() {
    let log_dir = temp_log_dir("proc");
    let log_path = log_dir.join("daemon.log");
    let args = DaemonArgs { port: 0 };

    // `run_for_test` blocks until every worker has drained; run it on a
    // side thread with a receive deadline so a broken firewall (flag not
    // raised, workers never drain) turns into a red assertion instead of a
    // hung test.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(super::run_for_test(args, DaemonLog::at(log_path), true));
    });
    let started = Instant::now();
    let result = rx
        .recv_timeout(Duration::from_secs(30))
        .expect(
            "run_for_test must return within 30 s of the probe panic \
             (remaining workers drain at their next ~1 s poll)",
        );
    let elapsed = started.elapsed();

    // Non-zero exit semantics: the cause-split message must name a worker
    // panic (main.rs passes the Err straight to a non-zero exit code).
    let err = match result {
        Ok(()) => panic!("worker panic must make run() fail, not return Ok"),
        Err(e) => e,
    };
    let message = format!("{err:#}");
    assert!(
        message.contains("worker thread panicked; exiting nonzero"),
        "the exit message must name the worker-panic cause: {message}"
    );

    // daemon.log: EXACTLY start + ONE death event + exit notice. The
    // probe is read-and-clear (registry `swap(false)`), so one worker wins
    // the swap and panics while its peers proceed into the loop; each death
    // logs exactly one event line (D2: no death is silent). The exit notice
    // is written in `serve` only AFTER the join loop has returned every
    // worker — so this line plus `run_for_test` having returned Err is the
    // end-to-end "remaining workers exited via the shutdown flag at their
    // poll point" evidence (a worker still parked in recv_timeout would
    // hold its join open and run() could not return). classify_event
    // further rejects any sixth event class.
    let lines = read_log_lines(&log_dir.join("daemon.log"));
    assert_eq!(
        lines.len(),
        3,
        "expected exactly start + 1 death + exit notice, got: {lines:?}"
    );
    let mut event_classes: Vec<String> = Vec::new();
    let mut exit_notices = 0;
    for line in &lines {
        match classify_event(line) {
            Some(class) => event_classes.push(class),
            None => exit_notices += 1,
        }
    }
    assert_eq!(exit_notices, 1, "exactly one exit notice expected: {lines:?}");
    event_classes.sort();
    event_classes.dedup();
    assert_eq!(
        event_classes,
        vec![
            "started listening on ".to_string(),
            "worker thread died: ".to_string(),
        ],
        "the observed event classes must be exactly start + worker death: {lines:?}"
    );
    let deaths: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("worker thread died: "))
        .collect();
    assert_eq!(
        deaths.len(),
        1,
        "EXACTLY ONE worker must die (read-and-clear probe): {lines:?}"
    );
    let death_line = deaths[0];
    assert!(
        death_line.contains("daemon-worker-") && death_line.contains("panic probe"),
        "the death event must carry the real worker thread name and panic summary: {death_line}"
    );
    let last = lines.last().expect("non-empty log");
    assert!(
        // [21..]: strip the 20-char RFC3339 timestamp prefix + space.
        last[21..].starts_with(EXIT_NOTICE_PREFIX),
        "the last line must be the exit-notice diagnostic: {last}"
    );
    eprintln!(
        "[worker-death proc test] run_for_test returned Err after {elapsed:?} \
         ({WORKER_THREADS} workers spawned: 1 panicked at the probe, the rest \
         drained via the shutdown flag and every join returned)"
    );

    let _ = fs::remove_dir_all(&log_dir);
}
