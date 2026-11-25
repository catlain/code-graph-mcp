//! Unit tests for `server::freshness` — the read-side half of query-time
//! freshness: what counts as an input, and what the disclosure says.

use serde_json::json;

use super::*;

/// One indexed file, one symbol: the smallest project a by-id call can name.
fn one_symbol_project() -> (tempfile::TempDir, McpServer, i64) {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("a.rs"), "fn alpha() {}\n").unwrap();
    let server = McpServer::new_test_with_project(project.path());
    server.ensure_indexed().unwrap();
    let id: i64 = server
        .db
        .conn()
        .query_row("SELECT id FROM nodes WHERE name = 'alpha'", [], |row| {
            row.get(0)
        })
        .unwrap();
    (project, server, id)
}

/// A `node_id` names its file only through the node: that file is an input
/// candidate for the tools that slice source at the index's line numbers.
#[test]
fn input_candidates_name_the_nodes_file_for_a_by_id_call() {
    let (_project, server, id) = one_symbol_project();
    assert_eq!(
        node_file(&server, id),
        Some("a.rs".to_string()),
        "node_file"
    );
    let got = input_candidates(&server, "get_ast_node", &json!({ "node_id": id }));
    assert_eq!(got, ["a.rs"]);
}

/// …and for `find_references`, whose answer stands on the target's file as
/// much as on the files the references live in.
#[test]
fn input_candidates_name_the_target_file_for_find_references_by_id() {
    let (_project, server, id) = one_symbol_project();
    let got = input_candidates(&server, "find_references", &json!({ "node_id": id }));
    assert_eq!(got, ["a.rs"]);
}
