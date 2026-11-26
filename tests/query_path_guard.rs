//! Query-tool sources must never reach for the server's write-role
//! connection (`self.db.conn()`).
//!
//! C1/ADR-047 moved the query tools onto `QueryCtx` (`open_readonly` +
//! `query_only=ON`). `reader_nondestructive` pins the CLI constructor; this
//! guard pins the MCP query path at the source level. The failure shape it
//! exists for is exactly the A4 gap: `tool_semantic_search`,
//! `tool_get_ast_node` and `tool_find_similar_code` stayed `impl McpServer`
//! and read through `self.db.conn()` — and no existing guard noticed
//! (`freshness_parity` scans freshness names, `reader_nondestructive` scans
//! the CLI tree), so the hole shipped silently.
//!
//! A line may carry a same-line `INDEXER-ONLY` annotation to mark a
//! legitimate non-query retention point (annotation shape follows the
//! `Database::open` audit in `tests/reader_nondestructive.rs`).

/// The eight query-tool source files (design.md D3). Splitting one of them
/// into a directory must not silently shrink this guard's reach: the scan
/// asserts the exact file list, so a rename/split fails loudly here and the
/// list gets updated in the same commit as the move.
const QUERY_TOOL_FILES: [&str; 8] = [
    "search.rs",
    "ast_node.rs",
    "ast_search.rs",
    "refs.rs",
    "callgraph.rs",
    "overview.rs",
    "project_map.rs",
    "advanced.rs",
];

#[test]
fn query_tool_sources_do_not_touch_the_server_connection() {
    let tools_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/mcp/server/tools");
    let mut offenders: Vec<String> = Vec::new();
    let mut scanned: Vec<&str> = Vec::new();
    for name in QUERY_TOOL_FILES {
        let path = tools_dir.join(name);
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        scanned.push(name);
        for (i, line) in src.lines().enumerate() {
            let t = line.trim_start();
            // Comment lines may name the pattern while explaining why it must
            // not appear; they are not a call site.
            if t.starts_with("//") {
                continue;
            }
            if !line.contains("self.db.conn()") {
                continue;
            }
            // Whitelist: a same-line INDEXER-ONLY annotation marks a
            // legitimate non-query retention point.
            if line.contains("INDEXER-ONLY") {
                continue;
            }
            offenders.push(format!("src/mcp/server/tools/{name}:{}", i + 1));
        }
    }
    assert_eq!(scanned.len(), 8, "guard must scan the full file list");
    assert!(
        offenders.is_empty(),
        "query-tool sources must read through QueryCtx (open_readonly + \
         query_only), never through `self.db.conn()` — the server's \
         write-role connection. Migrate the handler to `impl QueryCtx` and \
         use `self.conn()`; annotate a genuine non-query retention point \
         with a same-line INDEXER-ONLY comment. Offending sites: {offenders:?}"
    );
}
