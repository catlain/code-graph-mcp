//! Unit tests for `indexer::resync`. Kept in their own file so `resync.rs`
//! stays under the 500-line guard (daemon-query-actorization 2.3 moved them
//! out unchanged; the fork's precedent is `src/snapshot/tests.rs`).

use super::*;
use crate::indexer::pipeline::run_full_index;
use crate::storage::db::Database;
use tempfile::TempDir;

struct Fixture {
    _tmp: TempDir,
    root: std::path::PathBuf,
    db: Database,
}

/// `n` indexed Rust files, each with one function.
fn indexed_project(n: usize) -> Fixture {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::create_dir_all(root.join("src")).unwrap();
    for i in 0..n {
        std::fs::write(
            root.join(format!("src/f{i}.rs")),
            format!("pub fn f{i}() -> i32 {{ {i} }}\n"),
        )
        .unwrap();
    }
    std::fs::create_dir_all(root.join(".code-graph")).unwrap();
    let db = Database::open(&root.join(".code-graph/graph.db")).unwrap();
    run_full_index(&db, &root, None, None).unwrap();
    Fixture {
        _tmp: tmp,
        root,
        db,
    }
}

fn touch(root: &std::path::Path, i: usize) {
    std::fs::write(
        root.join(format!("src/f{i}.rs")),
        format!("// edited\npub fn f{i}() -> i32 {{ {i} }}\n"),
    )
    .unwrap();
}

fn paths(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("src/f{i}.rs")).collect()
}

#[test]
fn an_untouched_result_set_is_a_no_op() {
    let f = indexed_project(3);
    let out = resync_stale_files(
        &f.db,
        &f.root,
        &paths(3),
        RESYNC_BUDGET,
        RefreshScope::IndexedOnly,
    );
    assert_eq!(out.refreshed, 0);
    assert!(!out.any_changed());
    assert!(!out.is_partial());
    assert!(out.stale_paths.is_empty());
}

/// E2E 2026-10-16 round 4: a query's refresh beside another index run (a
/// CLI build, the MCP server's run) contended with it, failed fast, and left
/// its run token: 5 of 5 django builds beside a query loop finished rc=0
/// and then read "the last index run did not finish". While a run holds the
/// run lock the refresh writes nothing and reports the files stale.
#[cfg(unix)]
#[test]
fn a_refresh_writes_nothing_while_another_index_run_is_in_flight() {
    use std::os::unix::io::AsRawFd;
    let f = indexed_project(2);
    touch(&f.root, 1);
    let run = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(f.root.join(".code-graph/index-run.lock"))
        .unwrap();
    // SAFETY: `run` is an open File owned by this scope.
    assert_eq!(
        unsafe { libc::flock(run.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) },
        0
    );
    let out = resync_stale_files(
        &f.db,
        &f.root,
        &paths(2),
        RESYNC_BUDGET,
        RefreshScope::IndexedOnly,
    );
    assert_eq!(out.refreshed, 0, "nothing is written beside a live run");
    assert_eq!(out.failed, 1);
    assert!(out.stale_paths.contains("src/f1.rs"));

    // Control: the run gone, the same refresh goes through.
    drop(run);
    let out = resync_stale_files(
        &f.db,
        &f.root,
        &paths(2),
        RESYNC_BUDGET,
        RefreshScope::IndexedOnly,
    );
    assert_eq!(out.refreshed, 1);
}

#[test]
fn dirty_files_are_refreshed_and_move_their_line_numbers() {
    let f = indexed_project(3);
    touch(&f.root, 1);
    let out = resync_stale_files(
        &f.db,
        &f.root,
        &paths(3),
        RESYNC_BUDGET,
        RefreshScope::IndexedOnly,
    );
    assert_eq!(out.refreshed, 1, "only the edited file is dirty");
    assert!(out.any_changed());
    assert!(!out.is_partial());
    // The edit prepended a line — the index must agree, which is the whole
    // point of the resync.
    let line: i64 =
        f.db.conn()
            .query_row(
                "SELECT n.start_line FROM nodes n JOIN files fl ON fl.id = n.file_id
             WHERE fl.path = 'src/f1.rs' AND n.name = 'f1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
    assert_eq!(line, 2, "re-indexed start_line must reflect the edit");
}

#[test]
fn the_budget_bounds_the_reindex_and_names_what_stayed_stale() {
    let f = indexed_project(5);
    for i in 0..5 {
        touch(&f.root, i);
    }
    let out = resync_stale_files(&f.db, &f.root, &paths(5), 2, RefreshScope::IndexedOnly);
    assert_eq!(out.refreshed, 2, "budget caps the re-index at 2");
    assert_eq!(out.skipped_over_budget, 3);
    assert!(out.is_partial());
    assert_eq!(
        out.stale_paths.len(),
        3,
        "every skipped file must be named so callers can mark it [stale]: {:?}",
        out.stale_paths
    );
    // Sorted candidates, so the survivors are deterministic — a budget that
    // picked a different subset run to run would make `grep`'s [stale]
    // annotations flicker.
    assert!(out.stale_paths.contains("src/f2.rs"));
    assert!(out.stale_paths.contains("src/f4.rs"));
}

#[test]
fn a_path_that_was_never_indexed_is_left_alone() {
    let f = indexed_project(1);
    std::fs::write(f.root.join("src/new.rs"), "pub fn brand_new() {}\n").unwrap();
    let out = resync_stale_files(
        &f.db,
        &f.root,
        &["src/new.rs".to_string(), "<external>".to_string()],
        RESYNC_BUDGET,
        RefreshScope::IndexedOnly,
    );
    assert_eq!(out.refreshed, 0, "a read command must not widen the index");
    assert!(!out.is_partial());
    let indexed: i64 =
        f.db.conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE path = 'src/new.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
    assert_eq!(indexed, 0);
}

/// Two Python files where `b` imports and calls a symbol defined in `a`, so
/// deleting `a` leaves real inbound edges to rescue.
fn indexed_pair() -> Fixture {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(root.join("a.py"), "def target():\n    return 1\n").unwrap();
    std::fs::write(
        root.join("b.py"),
        "from a import target\n\n\ndef caller():\n    return target()\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join(".code-graph")).unwrap();
    let db = Database::open(&root.join(".code-graph/graph.db")).unwrap();
    run_full_index(&db, &root, None, None).unwrap();
    Fixture {
        _tmp: tmp,
        root,
        db,
    }
}

fn edge_rows(db: &Database) -> Vec<String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare(
            "SELECT sf.path, s.name, e.relation, tf.path, t.name
               FROM edges e
               JOIN nodes s ON s.id = e.source_id
               JOIN nodes t ON t.id = e.target_id
               JOIN files sf ON sf.id = s.file_id
               JOIN files tf ON tf.id = t.file_id
              ORDER BY 1, 2, 3, 4, 5",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok(format!(
                "{}|{}|{}|{}|{}",
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?
            ))
        })
        .unwrap();
    rows.map(|r| r.unwrap()).collect()
}

fn pending_rows(db: &Database) -> Vec<String> {
    let conn = db.conn();
    let mut stmt = conn
        .prepare(
            "SELECT n.name, p.target_name FROM pending_unresolved_calls p
               JOIN nodes n ON n.id = p.source_id ORDER BY 1, 2",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok(format!(
                "{}->{}",
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?
            ))
        })
        .unwrap();
    rows.map(|r| r.unwrap()).collect()
}

/// The query-time drop leg deleted rows with a bare `delete_files_by_paths`
/// and handed `index_files` an EMPTY `delete_paths`, skipping Phase 0's
/// `buffer_then_delete_files` — the v59 mechanism written for exactly this
/// hole. So a read command that happened to mention a deleted file destroyed
/// every inbound edge from files that had not changed, with no recovery
/// channel: the incremental path left `caller->target` buffered in
/// `pending_unresolved_calls`, the query path left nothing (audit 2026-08-29
/// PIPE-01).
///
/// Differential rather than absolute: the report's own acceptance criterion
/// is that the two paths reach the SAME terminal state, and pinning literal
/// edge rows here would re-assert extraction behaviour this test is not about.
#[test]
fn a_query_time_delete_reaches_the_same_state_as_the_incremental_delete() {
    use crate::indexer::pipeline::run_incremental_index;

    // Control: the delete path that already buffers.
    let control = indexed_pair();
    std::fs::remove_file(control.root.join("a.py")).unwrap();
    run_incremental_index(&control.db, &control.root, None, None).unwrap();
    let want_edges = edge_rows(&control.db);
    let want_pending = pending_rows(&control.db);

    // The control has to have rescued something, or "the two agree" is a
    // statement about two empty sets.
    assert!(
        !want_pending.is_empty(),
        "control must buffer the inbound call, else this test proves nothing"
    );

    // Subject: the same deletion reached through a read command's resync.
    let subject = indexed_pair();
    std::fs::remove_file(subject.root.join("a.py")).unwrap();
    let out = resync_stale_files(
        &subject.db,
        &subject.root,
        &["a.py".to_string()],
        RESYNC_BUDGET,
        RefreshScope::IndexedOnly,
    );
    assert_eq!(out.refreshed, 1, "the deleted file must be handled");

    assert_eq!(
        pending_rows(&subject.db),
        want_pending,
        "query-time delete must buffer the same inbound calls as the incremental one"
    );
    assert_eq!(
        edge_rows(&subject.db),
        want_edges,
        "query-time delete must leave the same edge set as the incremental one"
    );
}

#[test]
fn a_deleted_file_loses_its_stale_rows() {
    let f = indexed_project(2);
    std::fs::remove_file(f.root.join("src/f0.rs")).unwrap();
    let out = resync_stale_files(
        &f.db,
        &f.root,
        &paths(2),
        RESYNC_BUDGET,
        RefreshScope::IndexedOnly,
    );
    assert_eq!(out.refreshed, 1);
    let rows: i64 =
        f.db.conn()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE path = 'src/f0.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
    assert_eq!(rows, 0, "phantom nodes must not survive the file");
}

#[test]
fn the_grep_knob_still_wins_over_the_shared_one() {
    // Both names have to keep working: `CODE_GRAPH_GREP_SYNC_BUDGET` shipped
    // first and someone may have it set.
    let prior_grep = std::env::var("CODE_GRAPH_GREP_SYNC_BUDGET").ok();
    let prior_shared = std::env::var("CODE_GRAPH_RESYNC_BUDGET").ok();
    std::env::set_var("CODE_GRAPH_RESYNC_BUDGET", "3");
    assert_eq!(resync_budget(), 3);
    assert_eq!(resync_budget_named("CODE_GRAPH_GREP_SYNC_BUDGET"), 3);
    std::env::set_var("CODE_GRAPH_GREP_SYNC_BUDGET", "1");
    assert_eq!(resync_budget_named("CODE_GRAPH_GREP_SYNC_BUDGET"), 1);
    match prior_grep {
        Some(v) => std::env::set_var("CODE_GRAPH_GREP_SYNC_BUDGET", v),
        None => std::env::remove_var("CODE_GRAPH_GREP_SYNC_BUDGET"),
    }
    match prior_shared {
        Some(v) => std::env::set_var("CODE_GRAPH_RESYNC_BUDGET", v),
        None => std::env::remove_var("CODE_GRAPH_RESYNC_BUDGET"),
    }
}
