//! 2.4 — the node-id cross-generation hint tests, split out of `tests.rs`
//! (which stays at its moved-verbatim baseline) so the hint surface has a
//! home without growing the ~6.7k-line upstream module again.

use super::tests::{close_other_freshness_paths, parse_tool_result, tool_call_json};
use super::*;
use crate::storage::queries;
use tempfile::TempDir;

/// 2.4 — the node-id cross-generation hint. A `node_id` minted by an
/// earlier snapshot may resolve to a different symbol (or none) once the
/// actor applies a queued refresh. When a symbol-addressing call carries a
/// node_id AND freshness put its file behind the queue, dispatch attaches
/// `_node_id_stale_hint`; once the actor applies, both the hint and the
/// freshness disclosure clear, and the taught re-resolution path
/// (symbol_name + file_path) answers the post-edit line numbers.
#[test]
fn symbol_addressing_tools_hint_node_id_cross_generation() {
    let project = TempDir::new().unwrap();
    let w = |name: &str, body: &str| std::fs::write(project.path().join(name), body).unwrap();
    w(
        "Cargo.toml",
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    );
    std::fs::create_dir_all(project.path().join("src")).unwrap();
    w("src/main.rs", "fn main() {}\n");
    w("src/a.rs", "pub fn alfa() -> i32 { 1 }\n");
    let mut server = McpServer::new_test_with_project(project.path());
    server.ensure_indexed().unwrap();
    let id = queries::get_nodes_by_name(server.db.conn(), "alfa")
        .unwrap()
        .into_iter()
        .map(|n| n.id)
        .next()
        .expect("alfa indexed");
    close_other_freshness_paths(&mut server);
    w("src/a.rs", "// edited\npub fn alfa() -> i32 { 1 }\n");

    // First post-edit call by node_id: stored snapshot + freshness + hint.
    let req = tool_call_json("get_ast_node", json!({ "node_id": id }));
    let first = parse_tool_result(&server.handle_message(&req).unwrap());
    assert!(
        first.get("_node_id_stale_hint").is_some(),
        "node_id-addressed call on a queued file must carry the cross-generation hint: {first}"
    );
    assert_eq!(
        first["freshness"]["reindex_queued"], 1,
        "and the freshness disclosure: {first}"
    );

    // Negative control: file_path-addressed call, same stale file —
    // freshness yes, node-id hint no.
    let req = tool_call_json(
        "ast_search",
        json!({ "query": "alfa", "file_path": "src/a.rs" }),
    );
    let by_path = parse_tool_result(&server.handle_message(&req).unwrap());
    assert!(
        by_path.get("_node_id_stale_hint").is_none(),
        "the hint is for held ids crossing a refresh, not for name/path calls: {by_path}"
    );

    // Actor applies → both disclosures clear. Re-resolve the way the hint
    // teaches (symbol_name + file_path): the old id may now be invalid —
    // that is exactly the cross-generation risk — so the post-edit state
    // is asserted through the taught path, not through the stale id.
    assert!(
        server.actor.wait_idle(std::time::Duration::from_secs(30)),
        "actor must apply the queued refresh"
    );
    let req = tool_call_json(
        "get_ast_node",
        json!({ "symbol_name": "alfa", "file_path": "src/a.rs" }),
    );
    let after = parse_tool_result(&server.handle_message(&req).unwrap());
    assert!(
        after.get("_node_id_stale_hint").is_none() && after.get("freshness").is_none(),
        "fresh file answers with no hint and no disclosure: {after}"
    );
    assert_eq!(
        after["start_line"], 2,
        "post-edit line numbers (one comment line added): {after}"
    );
}

/// 2.4 — find_references by node_id carries the same cross-generation hint
/// (it moved onto QueryCtx in 2.4; the hint comes from dispatch, so the
/// two paths stay in lockstep by construction — this test locks that).
#[test]
fn find_references_by_node_id_carries_the_cross_generation_hint() {
    let project = TempDir::new().unwrap();
    let w = |name: &str, body: &str| std::fs::write(project.path().join(name), body).unwrap();
    w(
        "Cargo.toml",
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
    );
    std::fs::create_dir_all(project.path().join("src")).unwrap();
    w("src/main.rs", "mod a;\nfn main() { a::alfa(); }\n");
    w("src/a.rs", "pub fn alfa() -> i32 { 1 }\n");
    let mut server = McpServer::new_test_with_project(project.path());
    server.ensure_indexed().unwrap();
    let id = queries::get_nodes_by_name(server.db.conn(), "alfa")
        .unwrap()
        .into_iter()
        .map(|n| n.id)
        .next()
        .expect("alfa indexed");
    close_other_freshness_paths(&mut server);
    w("src/a.rs", "// edited\npub fn alfa() -> i32 { 1 }\n");
    let req = tool_call_json("find_references", json!({ "node_id": id }));
    let first = parse_tool_result(&server.handle_message(&req).unwrap());
    assert!(
        first.get("_node_id_stale_hint").is_some(),
        "node_id-addressed find_references must hint too: {first}"
    );
}
