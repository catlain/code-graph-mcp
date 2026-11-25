//! 4.3: the D1 isolation benchmark — queries never wait for writes.
//!
//! Scenario: an incremental backlog is pending in the actor channel (every
//! indexed file edited, the writer applying them) while a stream of
//! queries lands mid-backlog. Contract: each query answers from the
//! current snapshot on the read-only connection — P95 stays under 500ms
//! even while the writer is mid-batch. The 500ms figure is the change's
//! "blocked-by-writes" detection threshold, not a performance ceiling: a
//! normal answer is single-digit milliseconds, so crossing the threshold
//! means the read path started waiting on the writer.
//!
//! The belt is closed (`close_other_freshness_paths`) — this is the
//! production shape of an event that has not been delivered yet (FRS-2's
//! contract): the edits exist on disk, nothing has digested them, and the
//! freshness legs are the only thing reacting. The backlog keeps refilling
//! while the benchmark runs: `ast_search` is a RESULT_REFRESH_TOOLS member,
//! so every answer's result set re-queues the files it just read — the
//! writer is continuously busy, which is exactly the "increment backlog"
//! regime D1 must survive.

use super::tests::{ast_search_first_line, close_other_freshness_paths};
use super::*;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn write_module(src: &std::path::Path, i: usize, edited: bool) {
    let mut body = String::new();
    if edited {
        body.push_str("// edited mid-run\n");
    }
    for s in 0..20 {
        body.push_str(&format!("fn f_{s:02}() {{}}\n"));
    }
    std::fs::write(src.join(format!("m_{i:03}.rs")), body).unwrap();
}

/// 4.3: P95 under 500ms mid-backlog (the D1 contract: the read path never
/// waits for the writer).
#[test]
fn test_query_p95_stays_under_500ms_while_the_backlog_applies() {
    let project = TempDir::new().unwrap();
    let src = project.path().join("src");
    std::fs::create_dir(&src).unwrap();
    for i in 0..120 {
        write_module(&src, i, false);
    }
    let mut server = McpServer::new_test_with_project(project.path());
    server.ensure_indexed().unwrap();
    close_other_freshness_paths(&mut server);

    // A first answer that is fresh (and consumes any startup drift).
    let (payload, _) = ast_search_first_line(&server, "f_00");
    assert_eq!(payload["_index_stale"], json!(false), "{payload}");

    // Edit every indexed file: the whole project is now a pending backlog.
    for i in 0..120 {
        write_module(&src, i, true);
    }
    // This call queues the result-leg plan and answers from the OLD
    // snapshot — the writer starts applying mid-answer.
    let (backlog, _) = ast_search_first_line(&server, "f_00");
    let queued = backlog["freshness"]["reindex_queued"].as_u64().unwrap_or(0);
    assert!(
        queued > 0 || backlog["_index_stale"] == json!(true),
        "the backlog must be queued before timing starts: {backlog}"
    );

    // Mid-backlog stream: 40 answers while the writer is busy. Each
    // answer's own result scan re-queues work, so the writer stays busy.
    let mut latencies: Vec<Duration> = Vec::new();
    for _ in 0..40 {
        let t0 = Instant::now();
        let (payload, _) = ast_search_first_line(&server, "f_00");
        let dt = t0.elapsed();
        assert!(payload.get("results").is_some(), "a real answer: {payload}");
        latencies.push(dt);
    }
    latencies.sort();
    let p95 = latencies[latencies.len() * 95 / 100];
    assert!(
        p95 < Duration::from_millis(500),
        "P95 {}ms crossed the blocked-by-writes threshold; latencies(ms): {:?}",
        p95.as_millis(),
        latencies.iter().map(|d| d.as_millis()).collect::<Vec<_>>()
    );

    // Drain: wait for the writer to finish so the test leaves no pending
    // state behind (and proves the backlog was real).
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let (payload, _) = ast_search_first_line(&server, "f_00");
        if payload["_index_stale"] == json!(false) || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
