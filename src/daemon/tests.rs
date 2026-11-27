//! Unit tests for the daemon transport's 1.1/1.2 acceptance legs.
//!
//! Scope note: these are the two REQUIRED single tests of this batch —
//! root-missing rejection (1.2) and the busy-port failure path (1.1). The
//! full concurrency / reachability matrix is 1.4 (next batch). Every test
//! here avoids port 7717 and the real daemon.log: ports come from the OS
//! (`127.0.0.1:0`), logs from temp paths, roots from temp fixtures.

use super::bind_server;
use super::normalize::{normalize_root, percent_decode};
use std::fs;

#[test]
fn missing_root_param_replies_invalid_params_without_creating_anything() {
    // No query at all.
    let err = normalize_root(None).unwrap_err();
    assert!(
        err.contains("missing required query parameter `root`"),
        "no-query must name the missing parameter: {err}"
    );
    // A query string that carries no `root` key.
    let err = normalize_root(Some("foo=bar&baz=1")).unwrap_err();
    assert!(
        err.contains("missing required query parameter `root`"),
        "{err}"
    );
    // Empty and whitespace-only values.
    assert!(normalize_root(Some("root=")).is_err());
    assert!(normalize_root(Some("root=%20")).is_err());

    // A nonexistent root is rejected BEFORE any index state is created: the
    // target directory must still not exist after the rejection.
    let target = std::env::temp_dir().join("cg-daemon-missing-root-do-not-create");
    let _ = fs::remove_dir_all(&target);
    let raw = target.to_string_lossy().replace('\\', "/");
    let err = normalize_root(Some(&format!("root={raw}"))).unwrap_err();
    assert!(
        err.contains("not an existing directory"),
        "nonexistent root must say so: {err}"
    );
    assert!(
        !target.exists(),
        "error path must not create the root directory (no index may start)"
    );
}

#[test]
fn bind_failure_is_terminal_and_never_switches_ports() {
    // Occupy a random port the OS handed us; the daemon's bind on that same
    // address must FAIL, not fall back to another port.
    let blocker = std::net::TcpListener::bind("127.0.0.1:0").expect("bind blocker");
    let port = blocker.local_addr().expect("local_addr").port();
    let addr = format!("127.0.0.1:{port}");

    // expect_err cannot be used here: tiny_http::Server implements no Debug,
    // so the failure path is matched out by hand.
    let err = match bind_server(&addr) {
        Ok(_) => panic!("bind on an occupied port must fail"),
        Err(e) => e,
    };
    assert!(
        err.contains(&addr),
        "error must name the address it could not bind: {err}"
    );
    assert!(
        err.contains("cannot bind"),
        "error must state the bind failure plainly: {err}"
    );
    // The blocker still holds the port — the failed attempt did not steal it.
    drop(blocker);
}

#[test]
fn percent_decode_strictly_decodes_escapes_and_plus() {
    assert_eq!(percent_decode("C%3A%5Ctmp%5Ca%20b").unwrap(), r"C:\tmp\a b");
    assert_eq!(percent_decode("a+b").unwrap(), "a b");
    assert_eq!(percent_decode("plain/path").unwrap(), "plain/path");
    // Invalid escapes are errors, not mangled bytes.
    assert!(percent_decode("%G1").is_err());
    assert!(percent_decode("%2").is_err());
    // Decoded bytes must be valid UTF-8.
    assert!(percent_decode("%FF").is_err());
}

#[test]
fn daemon_log_appends_timestamped_lines_without_clobbering() {
    let dir = std::env::temp_dir().join(format!("cg-daemon-log-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let path = dir.join("daemon.log");
    let log = super::DaemonLog::at(path.clone());

    log.write("started listening on 127.0.0.1:1");
    log.write("panic defense triggered: test");
    log.write("bind failed on 127.0.0.1:2: no");

    let content = fs::read_to_string(&path).expect("log file must exist after writes");
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 3, "append mode must keep all three lines");
    for line in &lines {
        // The timestamp is a PREFIX: `YYYY-MM-DDTHH:MM:SSZ <event>` — 20
        // chars ending in 'Z', all numeric or date separators before it.
        assert!(
            line.len() >= 21,
            "each line must carry a timestamp prefix + event: {line}"
        );
        let ts = &line[..20];
        assert!(
            ts.ends_with('Z')
                && ts[4..5].eq("-")
                && ts[7..8].eq("-")
                && ts[10..11].eq("T")
                && ts[13..14].eq(":")
                && ts[16..17].eq(":")
                && ts[..19]
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '-' || c == 'T' || c == ':'),
            "each line must start with an RFC3339 UTC timestamp: {line}"
        );
    }
    assert!(lines[0].contains("started listening"));
    assert!(lines[1].contains("panic defense triggered"));
    assert!(lines[2].contains("bind failed"));
    let _ = fs::remove_dir_all(&dir);
}

/// The five-event vocabulary (D2 contract, mod.rs/log.rs headers) locked as
/// a SET: each class has exactly one marker line; every line written must
/// match exactly one marker, and the five samples must cover exactly the
/// five classes — no sixth class, no ambiguous markers, none missing.
#[test]
fn daemon_log_event_classes_are_exactly_five() {
    // Markers exactly as the production write sites emit them (mod.rs start
    // / bind-failure, http/mcp.rs panic-defense, http.rs on_recv_error
    // accept-death, log_worker_death worker-death).
    const FIVE_CLASSES: [&str; 5] = [
        "started listening on ",
        "bind failed on ",
        "panic defense triggered: ",
        "accept thread exited, daemon shutting down: ",
        "worker thread died: ",
    ];

    let dir = std::env::temp_dir().join(format!("cg-daemon-evt-classes-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let path = dir.join("daemon.log");
    let log = super::DaemonLog::at(path.clone());

    // One line per class, through the same call shapes the production sites
    // use.
    log.write("started listening on 127.0.0.1:7717");
    log.write("bind failed on 127.0.0.1:7718: cannot bind");
    log.write("panic defense triggered: probe panic");
    log.write("accept thread exited, daemon shutting down: recv error");
    log.log_worker_death("daemon-worker-0", "probe panic");

    let content = fs::read_to_string(&path).expect("log file must exist after writes");
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 5, "five events, five lines: {lines:?}");

    let mut seen: Vec<&str> = Vec::new();
    for line in &lines {
        let event = &line[21..]; // strip the 20-char RFC3339 prefix + space
        let hits: Vec<&str> =
            FIVE_CLASSES.iter().copied().filter(|m| event.starts_with(m)).collect();
        assert_eq!(
            hits.len(),
            1,
            "each line must match EXACTLY ONE event class marker (a miss is a \
             sixth class, a double hit is an ambiguous vocabulary): {line}"
        );
        seen.push(hits[0]);
    }
    seen.sort_unstable();
    seen.dedup();
    let mut expected = FIVE_CLASSES;
    expected.sort_unstable();
    assert_eq!(
        seen, expected,
        "the event class set must be exactly the five classes, none missing"
    );
    let _ = fs::remove_dir_all(&dir);
}
