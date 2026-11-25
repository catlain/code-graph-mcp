//! The `server` test module, moved out of `mod.rs` verbatim
//! (daemon-query-actorization 2.3b follow-up): `mod.rs` is a ~9.5k-line file
//! and this block is ~6.7k lines of it. Byte-for-byte verbatim — indentation
//! and all — so the move is verifiable against the deleted block; `super` is
//! still `crate::mcp::server`.

    use super::*;
    use crate::storage::queries::{upsert_file, FileRecord};
    use tempfile::TempDir;

    pub(super) fn tool_call_json(tool_name: &str, args: serde_json::Value) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": args
            }
        })
        .to_string()
    }

    pub(super) fn parse_tool_result(response: &Option<String>) -> serde_json::Value {
        let resp = response.as_ref().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn test_backfill_outcome_no_model_never_advances_floor() {
        // The bug this guards: on a fresh install the model is still downloading at the
        // first periodic tick. The drain embeds nothing (NoModel) — but if that advanced
        // the floor, every node would strand at 0% vec until restart. NoModel must leave
        // BOTH floor and retries untouched so the next tick re-attempts once the model
        // lands. `remeasured` is irrelevant here and must be ignored.
        assert_eq!(
            super::backfill::apply_backfill_outcome(
                0,
                0,
                super::backfill::BackfillOutcome::NoModel,
                500
            ),
            (0, 0)
        );
        assert_eq!(
            super::backfill::apply_backfill_outcome(
                7,
                2,
                super::backfill::BackfillOutcome::NoModel,
                500
            ),
            (7, 2)
        );
    }

    #[test]
    fn test_backfill_outcome_drained_resets() {
        // A full drain means the embeddable set emptied. Floor → 0 so any later count is
        // treated as fresh work, and the stall-retry budget resets. `remeasured` is
        // ignored (a race-added node should be picked up next tick, not skipped).
        assert_eq!(
            super::backfill::apply_backfill_outcome(
                0,
                0,
                super::backfill::BackfillOutcome::Drained,
                0
            ),
            (0, 0)
        );
        assert_eq!(
            super::backfill::apply_backfill_outcome(
                42,
                2,
                super::backfill::BackfillOutcome::Drained,
                3
            ),
            (0, 0)
        );
    }

    #[test]
    fn test_backfill_outcome_stalled_no_progress_retries_then_pins() {
        // A zero-progress stall is ambiguous (transient vs un-embeddable). Below the retry
        // budget the floor stays low (so the next tick re-attempts and a transient failure
        // self-heals) while the retry counter climbs.
        let stalled = super::backfill::BackfillOutcome::Stalled { progressed: false };
        let (f1, r1) = super::backfill::apply_backfill_outcome(0, 0, stalled, 9);
        assert_eq!(
            (f1, r1),
            (0, 1),
            "first stall: floor stays low, retry counted"
        );
        let (f2, r2) = super::backfill::apply_backfill_outcome(f1, r1, stalled, 9);
        assert_eq!((f2, r2), (0, 2), "second stall: still retrying");
        // Budget spent (MAX = 3): pin the floor to the residue and reset retries so a
        // FUTURE rise above this floor still re-triggers a drain.
        let (f3, r3) = super::backfill::apply_backfill_outcome(f2, r2, stalled, 9);
        assert_eq!(
            (f3, r3),
            (9, 0),
            "budget spent: pin floor to residue, reset retries"
        );
    }

    #[test]
    fn test_backfill_outcome_stalled_with_progress_pins_immediately() {
        // A stall AFTER embedding some nodes proves the model works, so the remainder is
        // genuine residue — pin the floor at once (no retry budget consumed) instead of
        // churning a proven-working model on un-embeddable content.
        let progressed = super::backfill::BackfillOutcome::Stalled { progressed: true };
        assert_eq!(
            super::backfill::apply_backfill_outcome(0, 0, progressed, 5),
            (5, 0)
        );
        // Even with retries already accrued, a progressed stall pins and resets them.
        assert_eq!(
            super::backfill::apply_backfill_outcome(0, 2, progressed, 5),
            (5, 0)
        );
    }

    #[test]
    fn test_is_fk_constraint_error_matches_full_chain() {
        // A bare FK error matches.
        let bare = anyhow::anyhow!("FOREIGN KEY constraint failed");
        assert!(is_fk_constraint_error(&bare));
        // A .context()-WRAPPED FK error: the outer message hides the cause, so a
        // to_string() substring check would MISS it — this is exactly why the predicate
        // matches the full chain ({:#}). Locks the W3 fix against a future .context() regression.
        let wrapped = bare.context("while running incremental index");
        assert!(
            !wrapped
                .to_string()
                .contains("FOREIGN KEY constraint failed"),
            "precondition: the outer message hides the cause from to_string()"
        );
        assert!(
            is_fk_constraint_error(&wrapped),
            "full-chain match must still detect the wrapped FK cause"
        );
        // A non-FK error must not match (no spurious truncate+rebuild).
        assert!(!is_fk_constraint_error(&anyhow::anyhow!("disk full")));
    }

    #[test]
    fn test_handle_initialize() {
        let server = McpServer::new_test();
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"claude-code","version":"1.0"}}}"#;
        let resp = server.handle_message(req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert!(parsed["result"]["capabilities"]["tools"].is_object());
        assert_eq!(parsed["result"]["protocolVersion"], "2024-11-05");
    }

    #[test]
    fn test_handle_tools_list() {
        let server = McpServer::new_test();
        let req = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let resp = server.handle_message(req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let tools = parsed["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), crate::mcp::tools::TOOL_COUNT);
    }

    #[test]
    fn test_handle_unknown_method() {
        let server = McpServer::new_test();
        let req = r#"{"jsonrpc":"2.0","id":3,"method":"unknown/method","params":{}}"#;
        let resp = server.handle_message(req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert!(parsed["error"].is_object());
        assert_eq!(parsed["error"]["code"], -32601);
    }

    #[test]
    fn test_dispatch_layer_panic_becomes_internal_error() {
        // 3.1 (daemon-query-actorization): a panic inside the dispatch layer
        // must surface as a JSON-RPC -32603 carrying the caller's id — not as
        // an isError tool result (that's the Err arm's contract), and not by
        // tearing the session down (that's what only the transport belt in
        // src/main.rs could answer, with id:null). `test_panic` is a
        // #[cfg(test)]-only route arm listed in TEST_ONLY_TOOLS, so this
        // exercises the real firewall through handle_message without
        // relying on any reachable production panic path.
        let server = McpServer::new_test();
        let req = r#"{"jsonrpc":"2.0","id":77,"method":"tools/call","params":{"name":"test_panic","arguments":{}}}"#;
        let resp = server.handle_message(req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(parsed["id"], 77, "firewall must echo the caller's id");
        assert_eq!(parsed["error"]["code"], -32603);
        assert!(
            parsed["error"]["message"]
                .as_str()
                .unwrap()
                .contains("test_panic"),
            "message should name the panicking tool: {parsed}"
        );
        assert!(parsed.get("result").is_none() || parsed["result"].is_null());
        // The firewall is per-request: the same session must keep serving
        // ordinary calls afterwards (no poisoned state, no dead actor).
        let follow = tool_call_json("get_index_status", json!({}));
        let follow_resp = server.handle_message(&follow).unwrap().unwrap();
        let follow_parsed: serde_json::Value = serde_json::from_str(&follow_resp).unwrap();
        assert!(
            follow_parsed["result"].is_object(),
            "session must survive the caught panic: {follow_parsed}"
        );
    }

    #[test]
    fn test_get_index_status_tool() {
        let server = McpServer::new_test();
        {
            upsert_file(
                server.db().conn(),
                &FileRecord {
                    path: "a.rs".into(),
                    blake3_hash: "h".into(),
                    last_modified: 1,
                    language: Some("rust".into()),
                },
            )
            .unwrap();
        }

        let req = tool_call_json("get_index_status", json!({}));
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["files_count"], 1);
        assert_eq!(
            result["schema_version"],
            crate::storage::schema::SCHEMA_VERSION
        );
    }

    /// Extract the results array from a `semantic_code_search` response. Every
    /// path — hybrid, FTS5-only degradation, empty, compressed — returns the same
    /// `{results, …}` envelope (the bare-array happy path was removed so the
    /// response can carry `ignored_arguments` / `freshness`; see
    /// `finalize_search_results`).
    fn search_results(v: &serde_json::Value) -> Vec<serde_json::Value> {
        v.get("results")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn test_semantic_search_tool() {
        let project_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(project_dir.path().join("src")).unwrap();
        std::fs::write(
            project_dir.path().join("src/auth.ts"),
            r#"
function validateToken(token: string): boolean {
    return jwt.verify(token);
}

function handleLogin(req: Request) {
    if (validateToken(req.token)) {
        return createSession(req.userId);
    }
}
"#,
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        let req = tool_call_json(
            "semantic_code_search",
            json!({"query": "validateToken", "top_k": 3}),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        // No embedding model in unit tests → FTS5-only object path; assert the
        // degradation signal is surfaced, then read results shape-agnostically.
        assert_eq!(
            result["vector_available"],
            serde_json::json!(false),
            "no-model test env must report vector_available=false, got: {}",
            result
        );
        let results = search_results(&result);
        assert!(!results.is_empty(), "search should return results");
        let names: Vec<&str> = results.iter().filter_map(|r| r["name"].as_str()).collect();
        assert!(names.contains(&"validateToken"), "got names: {:?}", names);
    }

    #[test]
    fn test_get_call_graph_tool() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("auth.ts"),
            r#"
function validateToken(token: string): boolean {
    return jwt.verify(token);
}

function handleLogin(req: Request) {
    if (validateToken(req.token)) {
        return createSession(req.userId);
    }
}
"#,
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        // Trigger indexing
        let _ = server
            .handle_message(&tool_call_json("get_index_status", json!({})))
            .unwrap();
        server.ensure_indexed().unwrap();

        let req = tool_call_json(
            "get_call_graph",
            json!({
                "function_name": "handleLogin",
                "direction": "callees",
                "depth": 2
            }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["function"], "handleLogin");
    }

    #[test]
    fn test_get_ast_node_tool() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("utils.ts"),
            "function helper() { return 42; }\n",
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let req = tool_call_json(
            "get_ast_node",
            json!({
                "file_path": "utils.ts",
                "symbol_name": "helper"
            }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["name"], "helper");
        assert_eq!(result["type"], "function");
    }

    #[test]
    fn test_get_call_graph_counts_hidden_tests_per_direction() {
        // `test_callers_filtered` counted BOTH directions with no direction
        // condition, so a hidden test CALLEE was reported under a field that
        // says callers. An agent reading `test_callers_filtered: 1` concludes a
        // test caller exists. The CLI half of this pair was split per direction
        // in 0.136.0; this is the same field on the surface the release notes
        // point at as the reference (pre-ship review 2026-09-06 finding 1).
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("app.ts"),
            "function realWork() { return 1; }\nfunction test_helper() { return 2; }\n\
             function entry() {\n    realWork();\n    test_helper();\n}\n",
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let req = tool_call_json("get_call_graph", json!({ "function_name": "entry" }));
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);

        assert!(
            result["test_callers_filtered"].is_null(),
            "`entry` has no test CALLERS — a callee must not be counted under that \
             name; got: {result}"
        );
        assert_eq!(
            result["test_callees_filtered"].as_u64(),
            Some(1),
            "the hidden test callee must be disclosed under its own name; got: {result}"
        );
    }

    #[test]
    fn test_get_ast_node_impact_reports_value_references() {
        // The CLI's `impact` has carried a comment since v0.79 saying its
        // `value_references` count "mirrors the MCP impact tool … CLI/MCP
        // parity". It stopped being true when the standalone `impact_analysis`
        // tool was folded into `get_ast_node include_impact` — the fold dropped
        // the field, and the CLI test that migrated over still asserts parity
        // with a surface that no longer had it (audit 2026-09-05 SURF-09).
        //
        // The signal is callback / fn-pointer / type-position coupling the call
        // graph misses, which is exactly what an agent asking "what breaks if I
        // rename this" needs and cannot get from caller counts.
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("app.rs"),
            "pub fn caller() { register(handler); }\nfn register<F>(_f: F) {}\nfn handler() {}\n",
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let req = tool_call_json(
            "get_ast_node",
            json!({ "symbol_name": "handler", "include_impact": true }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);

        let impact = &result["impact"];
        assert!(
            impact["value_references"].as_u64().unwrap_or(0) >= 1,
            "a fn passed as a callback must surface value_references; got: {result}"
        );
        // The referencer references but never CALLS it, so the separation the
        // CLI keeps must hold here too: a callback referencer is not a caller.
        assert_eq!(
            impact["direct_callers"].as_u64(),
            Some(0),
            "a value reference must not inflate the caller count; got: {result}"
        );
    }

    /// `file_path` + `symbol_name` cannot split two defs of the same name in one
    /// file, so it must say so instead of answering about the first one.
    ///
    /// The silent `find` (audit 2026-09-05 SURF-02) returned whichever overload
    /// sorted earliest and looked like a definitive answer — while
    /// `find_references` on the identical input already returned candidates and
    /// CLI `show --file` already printed both.
    #[test]
    fn test_get_ast_node_file_symbol_discloses_same_file_overloads() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("overloads.rs"),
            "struct A;\nstruct B;\nimpl A {\n    pub fn new() -> A { A }\n}\n\
             impl B {\n    pub fn new() -> B { B }\n}\n",
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let req = tool_call_json(
            "get_ast_node",
            json!({ "file_path": "overloads.rs", "symbol_name": "new" }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);

        assert_eq!(result["symbol"], "new", "got: {result}");
        let err = result["error"].as_str().unwrap_or_default();
        assert!(
            err.contains("Ambiguous symbol 'new'") && err.contains("node_id"),
            "the shared ambiguity envelope, naming the selector that works; got: {result}"
        );
        let suggestions = result["suggestions"].as_array().expect("suggestions array");
        assert_eq!(
            suggestions.len(),
            2,
            "both overloads offered; got: {result}"
        );
        for s in suggestions {
            assert!(
                s["node_id"].as_i64().is_some_and(|id| id > 0),
                "each candidate carries the node_id that splits it; got: {result}"
            );
            assert_eq!(s["file_path"], "overloads.rs");
        }
        assert!(
            result["code_content"].is_null() && result["node_id"].is_null(),
            "must not also answer as if one overload had been chosen; got: {result}"
        );
    }

    /// C4 (2026-09-28 usage evaluation): `get_call_graph` with `file_path` skipped
    /// the ambiguity gate and merged two same-file `new`s into one graph, while
    /// `find_references` and `get_ast_node` refused the identical input.
    #[test]
    fn test_get_call_graph_file_path_discloses_same_file_overloads() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("overloads.rs"),
            "struct A;\nstruct B;\nimpl A {\n    pub fn new() -> A { A }\n}\n\
             impl B {\n    pub fn new() -> B { B }\n}\n\
             pub fn make() { let _ = A::new(); let _ = B::new(); }\n",
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let req = tool_call_json(
            "get_call_graph",
            json!({ "file_path": "overloads.rs", "symbol_name": "new" }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        let err = result["error"].as_str().unwrap_or_default();
        assert!(
            err.contains("Ambiguous symbol 'new'") && err.contains("same file"),
            "got: {result}"
        );
        assert_eq!(
            result["suggestions"].as_array().map(Vec::len),
            Some(2),
            "got: {result}"
        );
    }

    /// D#229: an empty answer lists the calls of the name the graph did not
    /// resolve, nearest the definition asked about. `L::remove` (pkg/a.rs)
    /// and `M::remove` (util/d.rs) both have calls on receivers of unknown
    /// type; asked about `M::remove`, `util/` comes first.
    #[test]
    fn test_empty_answers_list_unresolved_calls_nearest_the_definition() {
        let project_dir = TempDir::new().unwrap();
        let w = |p: &str, src: &str| {
            let path = project_dir.path().join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, src).unwrap();
        };
        w(
            "pkg/a.rs",
            "pub struct L;\nimpl L {\n    pub fn remove(&self) -> u8 {\n        1\n    }\n}\n",
        );
        w(
            "util/d.rs",
            "pub struct M;\nimpl M {\n    pub fn remove(&self) -> u8 {\n        2\n    }\n}\n",
        );
        w("pkg/b.rs", "pub fn pb(v: &V) -> u8 {\n    v.remove()\n}\n");
        w("util/u.rs", "pub fn uu(v: &V) -> u8 {\n    v.remove()\n}\n");
        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();
        for (tool, args) in [
            (
                "find_references",
                json!({"symbol_name": "remove", "file_path": "util/d.rs"}),
            ),
            (
                "get_call_graph",
                json!({"symbol_name": "remove", "file_path": "util/d.rs", "direction": "callers"}),
            ),
            (
                "get_ast_node",
                json!({"symbol_name": "remove", "file_path": "util/d.rs", "include_impact": true}),
            ),
        ] {
            let result =
                parse_tool_result(&server.handle_message(&tool_call_json(tool, args)).unwrap());
            let b = if tool == "get_ast_node" {
                &result["impact"]["boundaries"]
            } else {
                &result["boundaries"]
            };
            assert_eq!(b["unresolved_calls"]["total"], 2, "{tool}: {result}");
            assert_eq!(
                b["unresolved_calls"]["sites"],
                json!([
                    {"file_path": "util/u.rs", "line": 2},
                    {"file_path": "pkg/b.rs", "line": 2},
                ]),
                "{tool}: {result}"
            );
        }
    }

    /// D#253: a `file_path` that holds no definition of the symbol is a miss,
    /// not a filter that legitimately matches nothing. Each miss below answered
    /// `callers: []` beside an empty `boundaries` block while `d_a` has two
    /// callers; `find_references` and `get_ast_node` refused the same input.
    #[test]
    fn test_get_call_graph_file_path_without_the_symbol_is_a_miss() {
        let project_dir = TempDir::new().unwrap();
        let src = project_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("a.rs"),
            "pub fn d_a() -> i32 { 1 }\npub fn caller_one() -> i32 { d_a() + 1 }\n",
        )
        .unwrap();
        std::fs::write(
            src.join("b.rs"),
            "use crate::a::d_a;\npub fn caller_two() -> i32 { d_a() * 2 }\n",
        )
        .unwrap();
        std::fs::write(src.join("c.rs"), "pub fn lonely() -> i32 { 7 }\n").unwrap();
        std::fs::write(src.join("lib.rs"), "pub mod a;\npub mod b;\npub mod c;\n").unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();
        let call = |args: serde_json::Value| -> (bool, String) {
            let resp = server
                .handle_message(&tool_call_json("get_call_graph", args))
                .unwrap()
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
            (
                parsed["result"]["isError"].as_bool().unwrap_or(false),
                parsed["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            )
        };

        // Control: the defining file answers both callers.
        let (is_error, text) = call(json!({
            "symbol_name": "d_a", "file_path": "src/a.rs", "direction": "callers"
        }));
        assert!(
            !is_error && text.contains("caller_one") && text.contains("caller_two"),
            "got: {text}"
        );

        // An indexed file that does not define it: one exact definition
        // elsewhere (the fuzzy step resolved it back to the same name and
        // re-ran the same filter).
        let (is_error, text) = call(json!({
            "symbol_name": "d_a", "file_path": "src/b.rs", "direction": "callers"
        }));
        assert!(
            is_error,
            "a file without the symbol must be refused, got: {text}"
        );
        assert!(
            text.contains("Symbol 'd_a' not found in file 'src/b.rs'")
                && text.contains("Defined in: src/a.rs"),
            "got: {text}"
        );

        // A file the index does not hold at all.
        let (is_error, text) = call(json!({
            "symbol_name": "d_a", "file_path": "nope/a.rs", "direction": "callers"
        }));
        assert!(is_error, "an unindexed file must be refused, got: {text}");
        assert!(
            text.contains("File 'nope/a.rs' not found in index")
                && text.contains("'d_a' is defined in: src/a.rs"),
            "got: {text}"
        );

        // A fuzzy name that resolves to a definition in another file: the
        // answer says which name it looked for (review F2).
        let (is_error, text) = call(json!({
            "symbol_name": "caller_tw", "file_path": "src/c.rs", "direction": "callers"
        }));
        assert!(is_error, "got: {text}");
        assert!(
            text.contains("No exact match for 'caller_tw'; it resolves to 'caller_two'.")
                && text.contains("Symbol 'caller_two' not found in file 'src/c.rs'")
                && text.contains("Defined in: src/b.rs"),
            "got: {text}"
        );

        // Controls: a fuzzy name resolving inside the named file still
        // answers, and a definition with no callers is still an answer.
        let (is_error, text) = call(json!({
            "symbol_name": "caller_tw", "file_path": "src/b.rs", "direction": "callees"
        }));
        assert!(!is_error && text.contains("\"d_a\""), "got: {text}");
        let (is_error, text) = call(json!({
            "symbol_name": "lonely", "file_path": "src/c.rs", "direction": "callers"
        }));
        assert!(!is_error && text.contains("\"callers\":[]"), "got: {text}");
    }

    /// D#237: `get_call_graph` and `get_ast_node include_impact` folded callers
    /// on (name, file, depth), so `Waiter.new` and `Recv.new` — two symbols —
    /// answered as one. Only the cfg twins of one function fold now, and rows a
    /// name and a file cannot tell apart carry `qualified_name`.
    #[test]
    fn test_same_named_callers_in_one_file_are_counted_apart() {
        let project_dir = TempDir::new().unwrap();
        let src = project_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("lib.rs"),
            "pub mod a;\npub mod b;\npub fn target() -> i32 { 1 }\n",
        )
        .unwrap();
        std::fs::write(
            src.join("a.rs"),
            "use crate::target;\npub struct Waiter;\npub struct Recv;\n\
             impl Waiter {\n    pub fn new() -> Self { target(); Waiter }\n}\n\
             impl Recv {\n    pub fn new() -> Self { target(); Recv }\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("b.rs"),
            "use crate::target;\n#[cfg(unix)]\npub fn twin() -> i32 { target() }\n\
             #[cfg(not(unix))]\npub fn twin() -> i32 { target() }\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let resp = server
            .handle_message(&tool_call_json(
                "get_call_graph",
                json!({"symbol_name": "target", "direction": "callers"}),
            ))
            .unwrap();
        let result = parse_tool_result(&resp);
        let rows = result["callers"]
            .as_array()
            .unwrap_or_else(|| panic!("{result}"));
        let mut shown: Vec<&str> = rows
            .iter()
            .map(|r| {
                r["qualified_name"]
                    .as_str()
                    .unwrap_or_else(|| r["name"].as_str().unwrap())
            })
            .collect();
        shown.sort_unstable();
        assert_eq!(shown, ["Recv.new", "Waiter.new", "twin"], "{result}");

        let resp = server
            .handle_message(&tool_call_json(
                "get_ast_node",
                json!({"symbol_name": "target", "include_impact": true}),
            ))
            .unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["impact"]["direct_callers"], 3, "{result}");
    }

    /// D#274: `find_references` named every `file_path` miss "Symbol 'x' not
    /// found in file 'y'", for a path the index does not hold too, and never
    /// listed the files that define `x`; `get_call_graph` (D#253) does both.
    #[test]
    fn test_find_references_file_path_miss_is_worded_like_get_call_graph() {
        let project_dir = TempDir::new().unwrap();
        let src = project_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("a.rs"),
            "pub fn d_a() -> i32 { 1 }\npub fn caller_one() -> i32 { d_a() + 1 }\n",
        )
        .unwrap();
        std::fs::write(src.join("c.rs"), "pub fn lonely() -> i32 { 7 }\n").unwrap();
        std::fs::write(src.join("lib.rs"), "pub mod a;\npub mod c;\n").unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();
        for tool in ["find_references", "get_call_graph"] {
            let call = |args: serde_json::Value| -> (bool, String) {
                let resp = server
                    .handle_message(&tool_call_json(tool, args))
                    .unwrap()
                    .unwrap();
                let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
                (
                    parsed["result"]["isError"].as_bool().unwrap_or(false),
                    parsed["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .to_string(),
                )
            };
            let (is_error, text) = call(json!({"symbol_name": "d_a", "file_path": "src/c.rs"}));
            assert!(is_error, "{tool}: {text}");
            assert!(
                text.contains("Symbol 'd_a' not found in file 'src/c.rs'")
                    && text.contains("Defined in: src/a.rs"),
                "{tool}: {text}"
            );
            let (is_error, text) = call(json!({"symbol_name": "d_a", "file_path": "nope/a.rs"}));
            assert!(is_error, "{tool}: {text}");
            assert!(
                text.contains("File 'nope/a.rs' not found in index")
                    && text.contains("'d_a' is defined in: src/a.rs"),
                "{tool}: {text}"
            );
        }
    }

    /// C5: the dead-code summary says a non-Rust candidate list is experimental.
    #[test]
    fn test_find_dead_code_marks_non_rust_candidates_experimental() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("lib.py"),
            "def unused_helper(x):\n    y = x + 1\n    return y\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();
        let req = tool_call_json("find_dead_code", json!({ "min_lines": 1 }));
        let result = parse_tool_result(&server.handle_message(&req).unwrap());
        let summary = result["summary"].as_str().unwrap_or_default();
        assert!(summary.contains("experimental"), "got: {result}");
    }

    #[test]
    fn test_read_snippet_tool() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("main.ts"),
            "// header\nfunction foo() {\n  return 1;\n}\n// footer\n",
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        // Find the node ID first
        let nodes = queries::get_nodes_by_name(server.db().conn(), "foo").unwrap();
        assert!(!nodes.is_empty());
        let node_id = nodes[0].id;

        let req = tool_call_json("read_snippet", json!({"node_id": node_id}));
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["name"], "foo");
        assert!(result["code_content"]
            .as_str()
            .unwrap()
            .contains("return 1"));
    }

    /// An argument the tool never declared used to vanish without a trace. The
    /// caller is an LLM that cannot see the difference between "filtered by
    /// language" and "language ignored, here is the whole repo" — QA ISSUE-015
    /// reached `ast_search {"language": "banana"}` and got unfiltered results it
    /// then reported as language-scoped. The call still succeeds (JSON-RPC
    /// consumers are conventionally lenient about extra members); it now says
    /// what it dropped.
    #[test]
    fn test_undeclared_tool_argument_is_reported_not_swallowed() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(project_dir.path().join("a.ts"), "function alpha() {}").unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        let req = tool_call_json(
            "ast_search",
            json!({"query": "alpha", "language": "banana"}),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(
            result["ignored_arguments"],
            json!(["language"]),
            "an undeclared argument must be named back to the caller, got: {result}"
        );

        // Control: the identical call WITHOUT the stray argument must carry no
        // such key, or the field would be noise every tool call pays for.
        let req_ok = tool_call_json("ast_search", json!({"query": "alpha"}));
        let result_ok = parse_tool_result(&server.handle_message(&req_ok).unwrap());
        assert!(
            result_ok.get("ignored_arguments").is_none(),
            "a clean call must not carry the key at all, got: {result_ok}"
        );

        // Second control: a DECLARED argument must never be reported, however
        // little the handler ends up using it. `limit` is in ast_search's schema.
        let req_declared = tool_call_json("ast_search", json!({"query": "alpha", "limit": 5}));
        let result_declared = parse_tool_result(&server.handle_message(&req_declared).unwrap());
        assert!(
            result_declared.get("ignored_arguments").is_none(),
            "declared arguments must not be flagged, got: {result_declared}"
        );

        // The alias arm: `read_snippet` is a pure rename of `get_ast_node` and
        // has no registry entry of its own, so it must be checked against
        // get_ast_node's schema — not skipped, and not flagged wholesale.
        let node_id = queries::get_nodes_by_name(server.db().conn(), "alpha").unwrap()[0].id;
        let req_alias = tool_call_json("read_snippet", json!({"node_id": node_id, "bogus": 1}));
        let result_alias = parse_tool_result(&server.handle_message(&req_alias).unwrap());
        assert_eq!(
            result_alias["ignored_arguments"],
            json!(["bogus"]),
            "the alias must resolve to get_ast_node's schema: {result_alias}"
        );
        let req_alias_ok = tool_call_json("read_snippet", json!({"node_id": node_id}));
        let result_alias_ok = parse_tool_result(&server.handle_message(&req_alias_ok).unwrap());
        assert!(
            result_alias_ok.get("ignored_arguments").is_none(),
            "`node_id` IS declared on get_ast_node: {result_alias_ok}"
        );
    }

    /// `semantic_code_search` is the most-called tool and was the one whose
    /// response could not carry the disclosure: its confident-hybrid path
    /// returned a bare JSON array, and `note_ignored_arguments` / the dispatch
    /// gate's `freshness` disclosure both attach through `as_object_mut()` (audit
    /// 2026-08-16 P1-10). This drives the real dispatch and asserts the envelope
    /// AND the disclosure.
    ///
    /// Scope note, so the coverage is not overstated: with no embedding model
    /// loaded (every unit-test run, both feature sets) the tool takes the
    /// FTS-only arm, which was already an object — this test would NOT have gone
    /// red before the fix. The arm that WAS an array is unreachable without a
    /// loaded model, so it is pinned one layer down, where it is observable:
    /// `search::tests::every_response_shape_is_an_object_that_can_carry_disclosures`.
    #[test]
    fn test_semantic_search_response_is_an_envelope_that_carries_disclosures() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("a.ts"),
            "export function alphaHandler() { return 1; }\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        let req = tool_call_json(
            "semantic_code_search",
            json!({"query": "alphaHandler", "langauge": "typescript"}),
        );
        let result = parse_tool_result(&server.handle_message(&req).unwrap());
        assert!(
            result.is_object(),
            "the response must be an object on every path, got: {result}"
        );
        assert!(
            result["results"].is_array(),
            "the result list must live under `results`, got: {result}"
        );
        assert_eq!(
            result["ignored_arguments"],
            json!(["langauge"]),
            "a misspelled argument must be named back, got: {result}"
        );

        // Control: the same query without the typo carries no such key.
        let req_ok = tool_call_json("semantic_code_search", json!({"query": "alphaHandler"}));
        let result_ok = parse_tool_result(&server.handle_message(&req_ok).unwrap());
        assert!(
            result_ok.get("ignored_arguments").is_none(),
            "a clean call must not carry the key, got: {result_ok}"
        );
    }

    /// The disclosure claims "the tool did nothing with this", and the published
    /// schema is not by itself a sound source for that claim: two arguments are
    /// honored without being declared. Reporting them as ignored would invert the
    /// feature — the caller would be told the argument that actually selected its
    /// answer had been dropped. Found by the pre-tag review of this batch.
    #[test]
    fn test_honored_but_undeclared_arguments_are_not_reported_as_ignored() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("a.ts"),
            "function alpha() { return beta(); }\nfunction beta() { return 1; }\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        // `function_name` is get_call_graph's live legacy alias for symbol_name
        // (callgraph.rs) — it SELECTS the symbol being graphed.
        let req = tool_call_json("get_call_graph", json!({"function_name": "alpha"}));
        let result = parse_tool_result(&server.handle_message(&req).unwrap());
        assert!(
            result.get("ignored_arguments").is_none(),
            "function_name chose the symbol; calling it ignored is a lie: {result}"
        );

        // `skip_indexing` is read by every tool through should_skip_indexing.
        let req2 = tool_call_json(
            "ast_search",
            json!({"query": "alpha", "skip_indexing": true}),
        );
        let result2 = parse_tool_result(&server.handle_message(&req2).unwrap());
        assert!(
            result2.get("ignored_arguments").is_none(),
            "skip_indexing is honored on every tool: {result2}"
        );

        // Control: the exemption is per-argument, not a blanket amnesty — an
        // undeclared argument on the SAME calls is still reported.
        let req3 = tool_call_json(
            "get_call_graph",
            json!({"function_name": "alpha", "language": "banana"}),
        );
        let result3 = parse_tool_result(&server.handle_message(&req3).unwrap());
        assert_eq!(
            result3["ignored_arguments"],
            json!(["language"]),
            "got: {result3}"
        );

        // Control: the per-tool exemption does not leak to other tools.
        let req4 = tool_call_json(
            "ast_search",
            json!({"query": "alpha", "function_name": "alpha"}),
        );
        let result4 = parse_tool_result(&server.handle_message(&req4).unwrap());
        assert_eq!(
            result4["ignored_arguments"],
            json!(["function_name"]),
            "ast_search does not honor function_name: {result4}"
        );
    }

    #[test]
    fn test_rebuild_index_requires_confirm() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(project_dir.path().join("a.ts"), "function a() {}").unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        let req = tool_call_json("rebuild_index", json!({"confirm": false}));
        let resp = server.handle_message(&req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert!(
            parsed["result"]["isError"].as_bool().unwrap_or(false)
                || parsed["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Error")
        );
    }

    #[test]
    fn test_rebuild_index_tool() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(project_dir.path().join("a.ts"), "function a() {}").unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        let req = tool_call_json("rebuild_index", json!({"confirm": true}));
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["status"], "rebuilt");
        assert!(result["files_indexed"].as_i64().unwrap() >= 1);
        // Parity with the CLI's `--json` index envelope (emit_index_json), which
        // has always carried this counter. Unlike get_index_status — whose stats
        // may be left over from no run at all — the rebuild just happened here,
        // so a 0 is EARNED and must be stated rather than omitted: silence would
        // be indistinguishable from "this surface cannot tell you".
        assert_eq!(
            result["files_with_parse_errors"], 0,
            "a clean rebuild must report the count, not omit it: {result:?}"
        );
    }

    #[test]
    fn test_rebuild_index_counts_files_with_parse_errors() {
        // Non-vacuous half of the guard above: a file whose syntax is broken but
        // still salvageable lands IN the index via tree-sitter error recovery,
        // and the count is the only signal that its symbols may be partial.
        let project_dir = TempDir::new().unwrap();
        std::fs::write(project_dir.path().join("ok.ts"), "function a() {}").unwrap();
        std::fs::write(
            project_dir.path().join("broken.ts"),
            "function b( { const x = ;\nfunction c() {}\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        let req = tool_call_json("rebuild_index", json!({"confirm": true}));
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["status"], "rebuilt");
        assert!(
            result["files_with_parse_errors"].as_i64().unwrap() >= 1,
            "a syntactically broken file must be counted: {result:?}"
        );
    }

    #[test]
    fn test_start_stop_watch() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(project_dir.path().join("a.ts"), "function a() {}").unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        // Start watching
        let req = tool_call_json("start_watch", json!({}));
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["status"], "watching");
        assert!(server.is_watching());

        // Starting again should say already watching
        let req = tool_call_json("start_watch", json!({}));
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["status"], "already_watching");

        // Status should reflect watching
        let req = tool_call_json("get_index_status", json!({}));
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["is_watching"], true);

        // Stop watching
        let req = tool_call_json("stop_watch", json!({}));
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["status"], "stopped");
        assert!(!server.is_watching());

        // Stopping again should say not watching
        let req = tool_call_json("stop_watch", json!({}));
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["status"], "not_watching");
    }

    #[test]
    fn test_watcher_detects_changes_and_reindexes() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(project_dir.path().join("a.ts"), "function original() {}").unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        // Initial index
        server.ensure_indexed().unwrap();

        // Verify original is indexed
        let nodes = queries::get_nodes_by_name(server.db().conn(), "original").unwrap();
        assert_eq!(nodes.len(), 1);

        // Start watching
        let req = tool_call_json("start_watch", json!({}));
        let _ = server.handle_message(&req).unwrap();

        // Modify file
        std::fs::write(project_dir.path().join("a.ts"), "function changed() {}").unwrap();

        // Poll up to 8s for the watcher-triggered reindex to complete. FSEvents
        // on macOS (and a cold CI runner in general) coalesces change events
        // with 1–2s latency, so a fixed 300ms sleep flaked roughly every other
        // macOS CI run. Bounded polling is correct-on-slow-host, cheap-on-fast.
        let mut nodes = Vec::new();
        for _ in 0..40 {
            server.ensure_indexed().unwrap();
            nodes = queries::get_nodes_by_name(server.db().conn(), "changed").unwrap();
            if !nodes.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        assert_eq!(
            nodes.len(),
            1,
            "changed function should be indexed after watcher-triggered reindex"
        );

        // Stop watching
        let req = tool_call_json("stop_watch", json!({}));
        let _ = server.handle_message(&req).unwrap();
    }

    #[test]
    fn test_secondary_not_found_includes_stale_hint() {
        // A read-only secondary instance never reindexes, so a "not found" may mean
        // the symbol is on disk but the primary hasn't indexed it yet. The error
        // message must disambiguate that from a plain typo; the primary must not.
        let project_dir = TempDir::new().unwrap();
        std::fs::write(project_dir.path().join("a.ts"), "function realFn() {}").unwrap();

        // Populate the shared on-disk index as a primary.
        let primary = McpServer::new_test_with_project(project_dir.path());
        primary.ensure_indexed().unwrap();

        let req = tool_call_json(
            "get_call_graph",
            json!({"symbol_name": "zzz_absent_symbol", "direction": "callees"}),
        );

        // Secondary: same DB file, is_primary flipped off → hint appended.
        // No project_root-less server here, so keep promotion from firing and
        // flipping the role back: this test is about the hint, not the role.
        let mut secondary = McpServer::new_test_with_project(project_dir.path());
        secondary.is_primary.store(false, Ordering::SeqCst);
        secondary.timing.promotion_retry = std::time::Duration::from_secs(3600);
        *lock_or_recover(&secondary.last_promotion_attempt, "last_promotion_attempt") =
            std::time::Instant::now();
        let resp = secondary.handle_message(&req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(parsed["result"]["isError"], serde_json::json!(true));
        assert!(
            text.contains("not found"),
            "should still report not found: {text}"
        );
        assert!(
            text.contains("secondary mode"),
            "secondary not-found must carry the stale-index hint: {text}"
        );

        // Primary: identical query must NOT carry the secondary hint.
        let resp2 = primary.handle_message(&req).unwrap().unwrap();
        let parsed2: serde_json::Value = serde_json::from_str(&resp2).unwrap();
        let text2 = parsed2["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text2.contains("not found"),
            "primary should report not found: {text2}"
        );
        assert!(
            !text2.contains("secondary mode"),
            "primary must not add the secondary hint: {text2}"
        );
    }

    #[test]
    fn test_from_project_root_creates_db() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(project_dir.path().join(".gitignore"), "node_modules/\n").unwrap();

        let _server = McpServer::from_project_root(project_dir.path()).unwrap();

        assert!(project_dir.path().join(".code-graph/index.db").exists());
        // Not a git repo: the ignore rule has nowhere to go, and the tracked
        // .gitignore is never touched (decision D3).
        let gitignore = std::fs::read_to_string(project_dir.path().join(".gitignore")).unwrap();
        assert_eq!(gitignore, "node_modules/\n");
    }

    #[test]
    fn test_malformed_json_returns_error() {
        let server = McpServer::new_test();
        let result = server.handle_message("not valid json");
        let resp = result.expect("should be Ok").expect("should be Some");
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert!(parsed["error"].is_object());
        assert_eq!(parsed["error"]["code"], -32700);
        assert!(parsed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Parse error"));
    }

    #[test]
    fn test_missing_method_is_invalid_request_not_parse_error() {
        // Valid JSON, but not a conforming Request (no `method`). Per JSON-RPC
        // 2.0 this is -32600 Invalid Request, not -32700 Parse error, and the id
        // must be echoed so the client can correlate the failure to its call.
        let server = McpServer::new_test();
        let resp = server
            .handle_message(r#"{"jsonrpc":"2.0","id":4}"#)
            .unwrap()
            .expect("a request with an id must receive a reply");
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(parsed["error"]["code"], -32600);
        assert_eq!(parsed["id"], 4);
    }

    #[test]
    fn test_missing_jsonrpc_is_invalid_request_with_id() {
        let server = McpServer::new_test();
        let resp = server
            .handle_message(r#"{"id":"call-9","method":"tools/list"}"#)
            .unwrap()
            .expect("a request with an id must receive a reply");
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(parsed["error"]["code"], -32600);
        assert_eq!(parsed["id"], "call-9"); // string id echoed verbatim
    }

    #[test]
    fn test_batch_request_rejected_cleanly() {
        // Batch (array) requests are unsupported; a client sending one is waiting,
        // so it must get an Invalid Request reply, not silence or a serde leak.
        let server = McpServer::new_test();
        let batch = r#"[{"jsonrpc":"2.0","id":1,"method":"tools/list"}]"#;
        let resp = server.handle_message(batch).unwrap().expect("must reply");
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(parsed["error"]["code"], -32600);
        assert!(parsed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("batch"));
    }

    #[test]
    fn test_malformed_notification_returns_none() {
        // No `id` member → a (malformed) Notification. Even though it fails to
        // deserialize (no `method`), the server must not reply — nobody is
        // listening for a response to a notification.
        let server = McpServer::new_test();
        let resp = server.handle_message(r#"{"jsonrpc":"2.0"}"#).unwrap();
        assert!(
            resp.is_none(),
            "malformed notifications must never receive a response"
        );
    }

    #[test]
    fn test_notification_with_invalid_version_returns_none() {
        let server = McpServer::new_test();
        // Notification (no id) with wrong JSON-RPC version — must still return None per spec
        let req = r#"{"jsonrpc":"1.0","method":"notifications/initialized"}"#;
        let resp = server.handle_message(req).unwrap();
        assert!(
            resp.is_none(),
            "malformed notifications must never receive a response"
        );
    }

    #[test]
    fn test_wrong_jsonrpc_version() {
        let server = McpServer::new_test();
        let req = r#"{"jsonrpc":"1.0","id":1,"method":"initialize","params":{}}"#;
        let resp = server.handle_message(req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert!(parsed["error"].is_object());
        assert_eq!(parsed["error"]["code"], -32600);
    }

    #[test]
    fn test_notification_returns_none() {
        let server = McpServer::new_test();
        // JSON-RPC notification: no "id" field
        let req = r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#;
        let resp = server.handle_message(req).unwrap();
        assert!(resp.is_none(), "notifications should return None");
    }

    #[test]
    fn test_ping_returns_empty_object() {
        let server = McpServer::new_test();
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}"#;
        let resp = server.handle_message(req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert!(parsed["result"].is_object());
    }

    #[test]
    fn test_tools_call_missing_params() {
        let server = McpServer::new_test();
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call"}"#;
        let resp = server.handle_message(req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert!(parsed["error"].is_object());
        assert_eq!(parsed["error"]["code"], -32602);
    }

    #[test]
    fn test_tools_call_missing_name() {
        let server = McpServer::new_test();
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"arguments":{}}}"#;
        let resp = server.handle_message(req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert!(parsed["error"].is_object());
        assert_eq!(parsed["error"]["code"], -32602);
    }

    #[test]
    fn test_unknown_tool_returns_error() {
        let server = McpServer::new_test();
        let req = tool_call_json("nonexistent_tool", json!({}));
        let resp = server.handle_message(&req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("Error"),
            "unknown tool should return error in content"
        );
        assert!(parsed["result"]["isError"].as_bool().unwrap_or(false));
    }

    #[test]
    fn test_semantic_search_language_filter() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("app.ts"),
            "function handler() { return 1; }",
        )
        .unwrap();
        std::fs::write(
            project_dir.path().join("app.py"),
            "def handler():\n    return 1\n",
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());

        // Search with language filter for typescript
        let req = tool_call_json(
            "semantic_code_search",
            json!({
                "query": "handler",
                "language": "typescript"
            }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        let results = search_results(&result);
        for r in &results {
            assert!(
                r["file_path"].as_str().unwrap().ends_with(".ts"),
                "language filter should only return typescript files, got: {}",
                r["file_path"]
            );
        }
    }

    /// CON-15 (audit 2026-08-29): every numeric MCP argument used to read as
    /// `as_u64().unwrap_or(default)`, which cannot distinguish "absent" from "sent
    /// as a string". `{"limit": "50"}` — a plausible spelling when a model fills a
    /// JSON schema — returned the DEFAULT 20 results and said nothing.
    ///
    /// A parity table rather than one test per site, because the site list IS the
    /// unguarded axis: the string-enum half of this same defect was fixed at every
    /// entry while the numeric half was fixed at none, and a single-site test would
    /// have gone green for either state of the other thirteen. Rows are (tool, arg).
    /// Each row is asserted in both directions — the wrong type is refused, and the
    /// right type does not trip the same check — so a row cannot pass by being
    /// unreachable.
    #[test]
    fn numeric_arguments_are_refused_rather_than_silently_defaulted() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("app.ts"),
            "function handler() { return helper(); }\nfunction helper() { return 1; }\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        // (tool, companion args needed to reach the read, numeric arg under test)
        let rows: &[(&str, serde_json::Value, &str)] = &[
            ("semantic_code_search", json!({"query": "handler"}), "top_k"),
            ("semantic_code_search", json!({"query": "handler"}), "limit"),
            ("ast_search", json!({"query": "handler"}), "limit"),
            (
                "get_call_graph",
                json!({"function_name": "handler"}),
                "depth",
            ),
            (
                "get_ast_node",
                json!({"symbol_name": "handler"}),
                "similar_top_k",
            ),
            (
                "get_ast_node",
                json!({"symbol_name": "handler"}),
                "context_lines",
            ),
            ("get_ast_node", json!({}), "node_id"),
            ("find_references", json!({}), "node_id"),
            ("module_overview", json!({"path": "."}), "deps_depth"),
            ("module_overview", json!({"path": "."}), "dead_min_lines"),
            (
                "project_map",
                json!({"include_centrality": true}),
                "centrality_limit",
            ),
            (
                "find_http_route",
                json!({"route_path": "/x", "downstream": true}),
                "depth",
            ),
            ("dependency_graph", json!({"file_path": "app.ts"}), "depth"),
            // node_id here was the one site CON-15 missed on the first pass, and
            // the parity table missed it too — the table had rows for the other
            // two node_id sites, which is exactly how a table over an axis stops
            // covering the axis. Its failure mode was the worst of the three: a
            // string node_id fell through to the symbol_name arm and came back
            // with "re-query with node_id", so a caller that obeyed the advice
            // re-sent the same spelling and got the same answer. (pre-tag review)
            ("find_similar_code", json!({}), "node_id"),
            (
                "find_similar_code",
                json!({"symbol_name": "handler"}),
                "top_k",
            ),
            (
                "find_similar_code",
                json!({"symbol_name": "handler"}),
                "max_distance",
            ),
            ("find_dead_code", json!({}), "min_lines"),
        ];

        let call = |tool: &str, args: serde_json::Value| -> (bool, String) {
            let resp = server
                .handle_message(&tool_call_json(tool, args))
                .unwrap()
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
            let text = parsed["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            (parsed["result"]["isError"].as_bool().unwrap_or(false), text)
        };

        for (tool, base, arg) in rows {
            let mut hostile = base.clone();
            hostile[*arg] = json!("3"); // the exact shape observed: a numeric string
            let (is_error, text) = call(tool, hostile);
            assert!(
                is_error && text.contains(*arg) && text.contains("must be a"),
                "{tool}.{arg}: a string where a number belongs must be refused by name; got isError={is_error} text={text}"
            );

            // Negative control for this same row: the well-typed call must not trip
            // the type check. It may still fail for unrelated reasons (no embeddings,
            // nothing indexed) — what must not appear is THIS complaint.
            let mut typed = base.clone();
            typed[*arg] = if *arg == "max_distance" {
                json!(0.5)
            } else {
                json!(3)
            };
            let (_, text) = call(tool, typed);
            assert!(
                !text.contains(&format!("{arg} must be a")),
                "{tool}.{arg}: a correctly-typed value was refused; got {text}"
            );
        }
    }

    /// The BOOLEAN half of CON-15, which the first pass left open at all 21 flag
    /// sites (audit 2026-09-02 P2-2). `args["compact"].as_bool().unwrap_or(false)`
    /// cannot tell "not sent" from "sent as the wrong type", and because the key
    /// IS declared on the schema, `note_ignored_arguments` reports nothing
    /// either: `{"compact": "true"}` returned the full uncompacted envelope and
    /// `{"include_tests": 1}` dropped every test, both silently.
    ///
    /// One row per (tool, flag) — the whole point of the table is that the axis is
    /// the flag list, and a table that only enumerates the sites already known to
    /// pass stops covering the axis (pre-tag review v0.129.0). Enumerating it is
    /// what found the 22nd: `skip_indexing` is declared on no schema at all, so
    /// the flag-by-flag walk over the tool definitions never reached it, while
    /// every tool reads it through one shared helper.
    #[test]
    fn boolean_arguments_are_refused_rather_than_silently_defaulted() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("app.ts"),
            "function handler() { return helper(); }\nfunction helper() { return 1; }\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        // (tool, companion args needed to reach the read, flag, well-typed control)
        let rows: &[(&str, serde_json::Value, &str, bool)] = &[
            (
                "semantic_code_search",
                json!({"query": "handler"}),
                "compact",
                true,
            ),
            (
                "get_call_graph",
                json!({"function_name": "handler"}),
                "compact",
                true,
            ),
            (
                "get_call_graph",
                json!({"function_name": "handler"}),
                "include_tests",
                true,
            ),
            (
                "get_ast_node",
                json!({"symbol_name": "handler"}),
                "include_references",
                true,
            ),
            (
                "get_ast_node",
                json!({"symbol_name": "handler"}),
                "include_tests",
                true,
            ),
            (
                "get_ast_node",
                json!({"symbol_name": "handler"}),
                "include_impact",
                true,
            ),
            (
                "get_ast_node",
                json!({"symbol_name": "handler"}),
                "include_similar",
                true,
            ),
            (
                "get_ast_node",
                json!({"symbol_name": "handler"}),
                "compact",
                true,
            ),
            (
                "find_references",
                json!({"symbol_name": "handler"}),
                "compact",
                true,
            ),
            (
                "find_references",
                json!({"symbol_name": "handler"}),
                "include_tests",
                true,
            ),
            ("module_overview", json!({"path": "."}), "compact", true),
            (
                "module_overview",
                json!({"path": "."}),
                "include_deps",
                true,
            ),
            (
                "module_overview",
                json!({"path": "."}),
                "include_dead",
                true,
            ),
            ("project_map", json!({}), "compact", true),
            ("project_map", json!({}), "include_centrality", true),
            (
                "dependency_graph",
                json!({"file_path": "app.ts"}),
                "compact",
                true,
            ),
            ("find_dead_code", json!({}), "include_tests", true),
            ("find_dead_code", json!({}), "compact", true),
            (
                "find_http_route",
                json!({"route_path": "/x"}),
                "include_middleware",
                true,
            ),
            (
                "find_http_route",
                json!({"route_path": "/x"}),
                "include_tests",
                true,
            ),
            // The destructive one: `{"confirm": "true"}` used to read as false, so
            // the caller got the confirmation prompt back and could not tell its
            // spelling had been discarded. Its control is `false` on purpose —
            // `true` would run a real rebuild for no added coverage.
            ("rebuild_index", json!({}), "confirm", false),
            // `skip_indexing`: the 22nd flag, and the one a pass over the tool
            // SCHEMAS cannot find — it is declared on none of them
            // (`HONORED_UNDECLARED_ARGS` carries it as `("*", "skip_indexing")`)
            // while every tool below reads it through the one shared
            // `should_skip_indexing`. Reading `"true"` as `false` sent the server
            // off to index exactly when the caller had asked it not to.
            //
            // One row per tool rather than one for the helper: the axis this
            // table exists to cover is (tool, flag), and a shared reader is
            // precisely the shape that lets a single caller-side omission go
            // unnoticed. Two of these tools — `find_similar_code` and
            // `ast_search` — appear nowhere above, so this is also the first row
            // the table has ever had for them.
            (
                "semantic_code_search",
                json!({"query": "handler"}),
                "skip_indexing",
                true,
            ),
            (
                "get_call_graph",
                json!({"function_name": "handler"}),
                "skip_indexing",
                true,
            ),
            (
                "get_ast_node",
                json!({"symbol_name": "handler"}),
                "skip_indexing",
                true,
            ),
            (
                "find_references",
                json!({"symbol_name": "handler"}),
                "skip_indexing",
                true,
            ),
            (
                "find_similar_code",
                json!({"symbol_name": "handler"}),
                "skip_indexing",
                true,
            ),
            (
                "ast_search",
                json!({"query": "handler"}),
                "skip_indexing",
                true,
            ),
            (
                "module_overview",
                json!({"path": "."}),
                "skip_indexing",
                true,
            ),
            ("project_map", json!({}), "skip_indexing", true),
            (
                "dependency_graph",
                json!({"file_path": "app.ts"}),
                "skip_indexing",
                true,
            ),
            ("find_dead_code", json!({}), "skip_indexing", true),
            (
                "find_http_route",
                json!({"route_path": "/x"}),
                "skip_indexing",
                true,
            ),
        ];

        let call = |tool: &str, args: serde_json::Value| -> (bool, String) {
            let resp = server
                .handle_message(&tool_call_json(tool, args))
                .unwrap()
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
            let text = parsed["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            (parsed["result"]["isError"].as_bool().unwrap_or(false), text)
        };

        for (tool, base, arg, control) in rows {
            // Both spellings a model actually produces for a JSON-schema boolean.
            for hostile_value in [json!("true"), json!(1)] {
                let mut hostile = base.clone();
                hostile[*arg] = hostile_value.clone();
                let (is_error, text) = call(tool, hostile);
                assert!(
                    is_error && text.contains(*arg) && text.contains("must be a boolean"),
                    "{tool}.{arg}: {hostile_value} where a boolean belongs must be refused by name; \
                     got isError={is_error} text={text}"
                );
                // The rejection must also be BUCKETED as caller misuse. Asserting
                // only the text is how the first cut shipped with every one of
                // these landing in `other` — `ErrKind::classify` had the numeric
                // phrases and not this one, so the bucket whose whole job is "the
                // model is calling this tool wrong" missed the misuse the error
                // had just made visible (pre-tag review P2-1). A table that pins
                // only the property already passing is not covering the axis.
                assert_eq!(
                    crate::mcp::metrics::ErrKind::classify(&text).as_str(),
                    "bad_param",
                    "{tool}.{arg}: a boolean type rejection must classify as bad_param, not \
                     land in the catch-all bucket; text={text}"
                );
            }

            // Negative control on the same row: a well-typed flag must not trip the
            // check. The call may still fail for unrelated reasons (nothing indexed,
            // no embeddings) — what must not appear is THIS complaint.
            let mut typed = base.clone();
            typed[*arg] = json!(*control);
            let (_, text) = call(tool, typed);
            assert!(
                !text.contains(&format!("{arg} must be a boolean")),
                "{tool}.{arg}: a correctly-typed value was refused; got {text}"
            );
        }
    }

    /// A caller must not be able to pick its own telemetry bucket.
    ///
    /// The wrong-typed value is echoed back in the error text, and
    /// `ErrKind::classify` buckets errors by substring match — so before pre-tag
    /// review, `{"depth": "Ambiguous symbol"}` was recorded in usage.jsonl as
    /// `ambiguous` rather than `bad_param`, degrading the very metric CON-15
    /// sharpens. Newly reachable, too: before this batch a wrong-typed numeric
    /// produced no error at all. `describe_arg` now echoes only the first
    /// whitespace-delimited token, and every phrase `classify` matches on is
    /// multi-word, so none can be spelled from the value position.
    #[test]
    fn a_caller_cannot_spell_its_way_into_another_error_bucket() {
        use crate::mcp::metrics::ErrKind;
        let server = McpServer::new_test();

        // One row per classify phrase reachable from a value. `bad_param` is the
        // only correct answer for all of them.
        for hostile in [
            "Ambiguous symbol",
            "not found in index",
            "must be one of",
            "mutually exclusive",
            "Indexing in progress",
            "FOREIGN KEY constraint failed",
        ] {
            let resp = server
                .handle_message(&tool_call_json(
                    "get_call_graph",
                    json!({"function_name": "f", "depth": hostile}),
                ))
                .unwrap()
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
            let text = parsed["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default();
            assert_eq!(
                ErrKind::classify(text).as_str(),
                "bad_param",
                "a depth of {hostile:?} steered its own bucket; error text was: {text}"
            );
        }

        // Negative control: the useful echo still survives. A one-token value is
        // reproduced in full, so the message a model reads still names what it
        // actually sent.
        let resp = server
            .handle_message(&tool_call_json(
                "get_call_graph",
                json!({"function_name": "f", "depth": "50"}),
            ))
            .unwrap()
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(
            text.contains("\"50\""),
            "the echoed value is the point of the message; got: {text}"
        );
    }

    /// The other half of CON-15's numeric downgrade: `as_u64()` returns `None` for
    /// `-3` exactly as it does for `"3"`, so a negative count fell through to the
    /// default. `module_overview` fed its value on to `find_dead_code`, which
    /// applied the same fallback a second time.
    ///
    /// Widened to the whole COUNT-LIKE axis. The two rows this started with were
    /// the only two reading through `arg_u64`; every other count read through
    /// `arg_i64`, which accepts `-3` happily and hands it to `.clamp(lo, hi)`,
    /// so `depth: -5` silently became `1` and `context_lines: -7` became `0`.
    /// A parity table that enumerates only the sites already passing is the
    /// failure this repo has filed before — the rows below were RED when added.
    #[test]
    fn counts_refuse_negatives_and_fractions_rather_than_defaulting() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("app.ts"),
            "function handler() { return helper(); }\nfunction helper() { return 1; }\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        // Every argument that names a COUNT or a DEPTH — the values for which a
        // negative has no meaning. `node_id` is excluded (an id, not a count) and
        // so is `max_distance` (an f64 similarity threshold).
        let rows: &[(&str, serde_json::Value, &str)] = &[
            ("find_dead_code", json!({}), "min_lines"),
            (
                "module_overview",
                json!({"path": ".", "include_dead": true}),
                "dead_min_lines",
            ),
            ("semantic_code_search", json!({"query": "handler"}), "top_k"),
            ("semantic_code_search", json!({"query": "handler"}), "limit"),
            ("ast_search", json!({"query": "handler"}), "limit"),
            (
                "project_map",
                json!({"include_centrality": true}),
                "centrality_limit",
            ),
            (
                "get_call_graph",
                json!({"function_name": "handler"}),
                "depth",
            ),
            (
                "get_ast_node",
                json!({"symbol_name": "handler"}),
                "context_lines",
            ),
            (
                "get_ast_node",
                json!({"symbol_name": "handler", "include_similar": true}),
                "similar_top_k",
            ),
            ("module_overview", json!({"path": "."}), "deps_depth"),
            ("dependency_graph", json!({"file_path": "app.ts"}), "depth"),
            (
                "find_similar_code",
                json!({"symbol_name": "handler"}),
                "top_k",
            ),
            (
                "find_http_route",
                json!({"route_path": "/x", "downstream": true}),
                "depth",
            ),
        ];

        let call = |tool: &str, args: serde_json::Value| -> (bool, String) {
            let resp = server
                .handle_message(&tool_call_json(tool, args))
                .unwrap()
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
            let text = parsed["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            (parsed["result"]["isError"].as_bool().unwrap_or(false), text)
        };

        for (tool, base, arg) in rows {
            let mut hostile = base.clone();
            hostile[*arg] = json!(-3);
            let (is_error, text) = call(tool, hostile);
            assert!(
                is_error && text.contains(*arg) && text.contains("non-negative"),
                "{tool}.{arg}: a negative count must be refused by name; got isError={is_error} text={text}"
            );

            // Same row, fraction axis. `as_u64()` returns None for 3.5, so every
            // one of these already refused it — what did NOT match was the
            // published `"type": "number"`, which invited exactly this call. The
            // axis is asserted here so the schema's new `integer` and the
            // handler's behaviour are pinned to each other rather than agreeing
            // by coincidence.
            let mut fractional = base.clone();
            fractional[*arg] = json!(3.5);
            let (is_error, text) = call(tool, fractional);
            assert!(
                is_error && text.contains(*arg) && text.contains("integer"),
                "{tool}.{arg}: a fractional count must be refused by name; got isError={is_error} text={text}"
            );

            // Negative control on the same row: a well-formed value must not trip
            // either complaint. It may still fail for unrelated reasons.
            let mut typed = base.clone();
            typed[*arg] = json!(3);
            let (_, text) = call(tool, typed);
            assert!(
                !text.contains(&format!("{arg} must be a non-negative")),
                "{tool}.{arg}: a valid count was refused; got {text}"
            );
        }
    }

    /// Every row of `COUNT_RANGES` must disclose when it actually clamps.
    ///
    /// Driven BY the production table rather than by a hand-written copy of it:
    /// a row added to `COUNT_RANGES` with no fixture here fails loudly instead of
    /// quietly not being covered, which is how a table-driven guard stops
    /// covering its axis.
    #[cfg(unix)]
    #[test]
    fn clamped_arguments_are_disclosed_for_every_clamped_count() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("app.ts"),
            "function handler() { return helper(); }\nfunction helper() { return 1; }\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        // Companion arguments that get each row's call as far as the handler.
        let fixture = |tool: &str, key: &str| -> Option<serde_json::Value> {
            Some(match (tool, key) {
                ("get_call_graph", "depth") => json!({"function_name": "handler"}),
                ("find_http_route", "depth") => json!({"route_path": "/x", "downstream": true}),
                ("dependency_graph", "depth") => json!({"file_path": "app.ts"}),
                ("module_overview", "deps_depth") => {
                    json!({"path": "app.ts", "include_deps": true})
                }
                ("find_similar_code", "top_k") => json!({"symbol_name": "handler"}),
                ("get_ast_node", "similar_top_k") => {
                    json!({"symbol_name": "handler", "include_similar": true})
                }
                ("get_ast_node", "context_lines") => json!({"symbol_name": "handler"}),
                ("ast_search", "limit") => json!({"query": "handler"}),
                ("project_map", "centrality_limit") => json!({"include_centrality": true}),
                ("semantic_code_search", "top_k") => json!({"query": "handler"}),
                ("semantic_code_search", "limit") => json!({"query": "handler"}),
                ("project_map", "max_tokens") => json!({}),
                ("module_overview", "max_tokens") => json!({"path": "app.ts"}),
                ("get_call_graph", "max_tokens") => json!({"symbol_name": "handler"}),
                ("get_ast_node", "max_tokens") => json!({"symbol_name": "handler"}),
                _ => return None,
            })
        };

        let call = |tool: &str, args: serde_json::Value| -> (bool, serde_json::Value) {
            let resp = server
                .handle_message(&tool_call_json(tool, args))
                .unwrap()
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
            let text = parsed["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let body = serde_json::from_str(&text).unwrap_or(json!({"_raw": text}));
            (parsed["result"]["isError"].as_bool().unwrap_or(false), body)
        };

        // Two rows need a built embedding model to reach their handler at all.
        // They are skipped only when the response says exactly that, and the skip
        // set is asserted below — so a row that becomes unreachable for any OTHER
        // reason fails instead of quietly dropping out of the table.
        // Exactly one row cannot reach its handler without a built model.
        // `get_ast_node.similar_top_k` was in here too and should not have been:
        // `attach_similar` sets `similar_unavailable` rather than erroring, so it
        // runs on both legs. Carrying it made the floor one weaker than reality —
        // a regression that started skipping it would not have tripped anything.
        const EMBEDDING_DEPENDENT: &[(&str, &str)] = &[("find_similar_code", "top_k")];

        let mut checked = 0usize;
        let mut skipped: Vec<(&str, &str)> = Vec::new();
        for (tool, key, _lo, hi) in crate::mcp::server::helpers::COUNT_RANGES {
            let base = fixture(tool, key).unwrap_or_else(|| {
                panic!("COUNT_RANGES row {tool}.{key} has no fixture here — add one")
            });

            let mut over = base.clone();
            over[*key] = json!(hi + 1);
            let (is_error, body) = call(tool, over);
            if is_error
                && body["_raw"]
                    .as_str()
                    .is_some_and(|t| t.contains("Embedding not available"))
            {
                skipped.push((tool, key));
                continue;
            }
            assert!(
                !is_error,
                "{tool}.{key}: the fixture must reach the handler; got {body}"
            );
            let notes = body["clamped_arguments"].as_array().unwrap_or_else(|| {
                panic!(
                    "{tool}.{key}: sending {} must be disclosed; got {body}",
                    hi + 1
                )
            });
            let note = notes
                .iter()
                .find(|n| n["argument"] == json!(key))
                .unwrap_or_else(|| panic!("{tool}.{key}: not named in {notes:?}"));
            assert_eq!(note["requested"], json!(hi + 1), "{tool}.{key}");
            assert_eq!(
                note["applied"],
                json!(hi),
                "{tool}.{key}: the disclosed value must be the one enforced"
            );

            // Negative control: a value inside the range discloses nothing, so the
            // assertion above is about clamping and not about a field that is
            // always present.
            let mut inside = base.clone();
            inside[*key] = json!(hi);
            let (_, body) = call(tool, inside);
            assert!(
                body.get("clamped_arguments").is_none(),
                "{tool}.{key}: an in-range value must not be reported as clamped; got {body}"
            );
            checked += 1;
        }
        for row in &skipped {
            assert!(
                EMBEDDING_DEPENDENT.contains(row),
                "{row:?} skipped for a reason other than a missing embedding model"
            );
        }
        assert_eq!(
            checked + skipped.len(),
            crate::mcp::server::helpers::COUNT_RANGES.len(),
            "every COUNT_RANGES row must be exercised or explicitly skipped"
        );
        // Vacuity floor: without it, a change that made every row skip would leave
        // this test green while checking nothing.
        assert!(
            checked >= crate::mcp::server::helpers::COUNT_RANGES.len() - EMBEDDING_DEPENDENT.len(),
            "too few rows actually checked: {checked} (skipped {skipped:?})"
        );
    }

    /// `READ_GATES` pinned in BOTH directions.
    ///
    /// Absent gate → no clamp reported (the value reached nothing that could
    /// clamp it, so saying it was clamped would be false). Gate true → reported.
    /// Without the second half this test would also pass if the disclosure had
    /// simply stopped working for these three arguments.
    #[test]
    fn a_clamp_is_not_reported_for_an_argument_the_gate_left_unread() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("app.ts"),
            "function handler() { return helper(); }\nfunction helper() { return 1; }\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        let base_for = |tool: &str| -> serde_json::Value {
            match tool {
                "get_ast_node" => json!({"symbol_name": "handler"}),
                "module_overview" => json!({"path": "app.ts"}),
                "project_map" => json!({}),
                other => panic!("READ_GATES row for {other} has no fixture here — add one"),
            }
        };
        let reports = |args: serde_json::Value, tool: &str, arg: &str| -> bool {
            let resp = server
                .handle_message(&tool_call_json(tool, args))
                .unwrap()
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
            let text = parsed["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default();
            let body: serde_json::Value = serde_json::from_str(text).unwrap_or(json!({}));
            body["clamped_arguments"]
                .as_array()
                .is_some_and(|a| a.iter().any(|n| n["argument"] == json!(arg)))
        };

        let mut checked = 0usize;
        for (tool, arg, gate) in READ_GATES {
            let (_, hi) = crate::mcp::server::helpers::count_range(tool, arg)
                .unwrap_or_else(|| panic!("{tool}.{arg} is gated but has no COUNT_RANGES row"));

            let mut ungated = base_for(tool);
            ungated[*arg] = json!(hi + 1);
            assert!(
                !reports(ungated, tool, arg),
                "{tool}.{arg}: gate `{gate}` absent, so the value was never read — \
                 reporting it as clamped is a false statement"
            );

            let mut gated = base_for(tool);
            gated[*arg] = json!(hi + 1);
            gated[*gate] = json!(true);
            assert!(
                reports(gated, tool, arg),
                "{tool}.{arg}: with gate `{gate}` on, an out-of-range value MUST be disclosed"
            );
            checked += 1;
        }
        assert_eq!(
            checked,
            READ_GATES.len(),
            "every READ_GATES row must be exercised"
        );
        assert!(checked >= 3, "vacuity floor: got {checked}");
    }

    /// The disclosure must match BEHAVIOUR, not just the table.
    ///
    /// `clamped_arguments_are_disclosed_for_every_clamped_count` compares the note
    /// against `COUNT_RANGES` and nothing else, so it cannot tell "the table is
    /// right" from "the table says a bound the pipeline does not honour". That is
    /// how `get_call_graph.depth` came to advertise `applied: 20` while
    /// `graph::query::CALL_GRAPH_MAX_DEPTH` capped the traversal at 10 — the same
    /// response object carried `"applied": 20` and `"effective_max_depth": 10`.
    /// A disclosure naming a value the code did not use is worse than none.
    #[test]
    fn a_disclosed_depth_is_the_depth_the_traversal_actually_used() {
        let project_dir = TempDir::new().unwrap();
        // A chain deeper than any candidate ceiling, so the depth reached is set
        // by the code and not by running out of graph.
        let mut src = String::new();
        for i in 0..30 {
            src.push_str(&format!("function f{i}() {{ return f{}(); }}\n", i + 1));
        }
        src.push_str("function f30() { return 1; }\n");
        std::fs::write(project_dir.path().join("chain.ts"), src).unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        let resp = server
            .handle_message(&tool_call_json(
                "get_call_graph",
                json!({"function_name": "f0", "direction": "callees", "depth": 30}),
            ))
            .unwrap()
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        let body: serde_json::Value = serde_json::from_str(text).unwrap_or(json!({}));

        let applied = body["clamped_arguments"]
            .as_array()
            .and_then(|a| a.iter().find(|n| n["argument"] == json!("depth")))
            .and_then(|n| n["applied"].as_i64())
            .unwrap_or_else(|| panic!("depth:30 must be disclosed as clamped; got {body}"));

        let deepest = body["callees"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|n| n["depth"].as_i64())
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);

        assert!(
            deepest > 0,
            "fixture must produce a call chain to measure; got {body}"
        );
        assert_eq!(
            deepest, applied,
            "the disclosed `applied` depth ({applied}) must be the depth the traversal \
             actually reached ({deepest}); response also carried effective_max_depth={}",
            body["effective_max_depth"]
        );
    }

    /// `semantic_code_search.limit` is an alias read only when `top_k` is absent.
    /// Reporting a clamp on an alias the handler never read would be a false
    /// statement in the disclosure itself.
    #[test]
    fn an_unread_alias_is_not_reported_as_clamped() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(project_dir.path().join("app.ts"), "function handler() {}\n").unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        let resp = server
            .handle_message(&tool_call_json(
                "semantic_code_search",
                json!({"query": "handler", "top_k": 9999, "limit": 9999}),
            ))
            .unwrap()
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        let body: serde_json::Value = serde_json::from_str(text).unwrap_or(json!({}));
        let names: Vec<String> = body["clamped_arguments"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|n| n["argument"].as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            !names.iter().any(|n| n == "limit"),
            "limit was not read (top_k won) and must not be reported clamped; got {names:?}"
        );
        // The positive half. Without it this is a constructively-satisfiable
        // negative control: a server that discloses NOTHING also has no "limit"
        // in the list, so suppressing the whole feature left this test green.
        assert!(
            names.iter().any(|n| n == "top_k"),
            "top_k WAS read and is out of range, so it must be reported; got {names:?}"
        );
    }

    #[test]
    fn test_semantic_search_unknown_language_rejected() {
        // Parity with CLI `search` and the node_type guard: an unknown language
        // must return an error the caller can act on, not silently empty results.
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("app.ts"),
            "function handler() { return 1; }",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        let req = tool_call_json(
            "semantic_code_search",
            json!({
                "query": "handler",
                "language": "pyton"
            }),
        );
        let resp = server.handle_message(&req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            parsed["result"]["isError"].as_bool().unwrap_or(false),
            "unknown language must be an error result; got: {text}"
        );
        assert!(
            text.contains("Unknown language filter") && text.contains("pyton"),
            "error text must name the bad language and valid set; got: {text}"
        );
    }

    #[test]
    fn test_semantic_search_language_case_insensitive() {
        // Guards the load-bearing canonicalization: the MCP downstream language
        // filter is case-SENSITIVE (`nwf.language != Some(lang)`), so a mixed-case
        // language works ONLY because canonical_language normalizes the input.
        // Without it (validate then pass raw), "TypeScript" would silently return
        // no results while "typescript" works — all other tests still green.
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("app.ts"),
            "function handler() { return 1; }",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());
        let ask = |lang: &str| {
            let req = tool_call_json(
                "semantic_code_search",
                json!({ "query": "handler", "language": lang }),
            );
            let resp = server.handle_message(&req).unwrap();
            search_results(&parse_tool_result(&resp)).len()
        };
        let lower = ask("typescript");
        assert!(
            lower > 0,
            "sanity: lowercase 'typescript' must return the .ts match"
        );
        assert_eq!(
            ask("TypeScript"),
            lower,
            "mixed-case must match lowercase (canonicalized)"
        );
        assert_eq!(
            ask("TYPESCRIPT"),
            lower,
            "upper-case must match lowercase (canonicalized)"
        );
    }

    #[test]
    fn test_semantic_search_node_type_filter() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("mix.ts"),
            r#"
class UserService {
    getUser() { return null; }
}
function standalone() { return 1; }
"#,
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        let req = tool_call_json(
            "semantic_code_search",
            json!({
                "query": "user",
                "node_type": "class"
            }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        let results = search_results(&result);
        for r in &results {
            assert_eq!(
                r["type"].as_str().unwrap(),
                "class",
                "node_type filter should only return classes"
            );
        }
    }

    #[test]
    fn test_semantic_search_sandbox_compression() {
        let project_dir = TempDir::new().unwrap();
        // Create many functions with large code to exceed 2000 token threshold.
        //
        // The names carry an ALPHABETIC suffix, not a numeric one. The fixture
        // used `func0`..`func19` and queried "func", which returns ZERO results:
        // `split_identifier` splits on case boundaries but not on the
        // letter↔digit boundary, so `func0` is one token and "func" matches
        // nothing. Measured against the real binary — `handleRequest` is findable
        // as "handle", `func0` is not findable as "func". So this test, named for
        // compression, was running the compressor over an empty result set
        // (2026-08-16 audit §四). `funcAlpha` splits into `func` + `alpha`, which
        // is what makes the query match all 20 and the payload large enough to
        // cross the threshold.
        const SUFFIXES: [&str; 20] = [
            "Alpha", "Beta", "Gamma", "Delta", "Epsilon", "Zeta", "Eta", "Theta", "Iota", "Kappa",
            "Lambda", "Mu", "Nu", "Xi", "Omicron", "Pi", "Rho", "Sigma", "Tau", "Upsilon",
        ];
        let mut code = String::new();
        for suffix in SUFFIXES {
            code.push_str(&format!(
                "function func{}() {{\n{}\n}}\n",
                suffix,
                format!("  // {}\n", "x".repeat(500)).repeat(3)
            ));
        }
        std::fs::write(project_dir.path().join("big.ts"), &code).unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        let req = tool_call_json(
            "semantic_code_search",
            json!({
                "query": "func",
                "top_k": 20
            }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);

        // Precondition, asserted rather than assumed: without results there is
        // nothing to compress, and every assertion below is vacuous. This is
        // exactly how the test passed while measuring nothing.
        let hits = result["results"].as_array().map(|a| a.len()).unwrap_or(0);
        assert!(
            hits > 0,
            "the fixture must actually be searchable — 0 results means this test \
             compresses an empty payload: {result}"
        );

        // And the payload must be big enough to REACH the compressor, or the
        // compressed arm below is dormant.
        let mode = result["mode"].as_str().unwrap_or("");
        assert!(
            mode.starts_with("compressed_"),
            "20 functions x ~1.5KB must cross COMPRESSION_TOKEN_THRESHOLD; got mode {mode:?} \
             with {hits} result(s). If this fires, the fixture stopped exercising compression."
        );
        assert!(!result["results"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_find_http_route_with_downstream() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("server.ts"),
            r#"
function validateToken(token: string) { return true; }

function handleLogin(req: Request) {
    validateToken(req.token);
    return createSession(req.userId);
}

app.post('/api/login', handleLogin);
"#,
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let req = tool_call_json(
            "find_http_route",
            json!({
                "route_path": "/api/login",
                "include_middleware": true
            }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert_eq!(result["route"], "/api/login");
        // handlers array should exist
        assert!(result["handlers"].is_array());
    }

    #[test]
    fn test_semantic_search_clamps_top_k() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("small.ts"),
            "function hello() { return 1; }\n",
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        // Request absurdly large top_k — should not error, just return clamped results
        let req = tool_call_json(
            "semantic_code_search",
            json!({
                "query": "hello",
                "top_k": 999999
            }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        // Should succeed (`{results, …}` envelope, or a compressed mode) — not crash/OOM.
        assert!(
            result.get("results").is_some() || result["mode"].as_str() == Some("compressed"),
            "search with huge top_k should return valid results, got: {}",
            result
        );
    }

    #[test]
    fn test_trace_http_chain() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("server.ts"),
            r#"
function validateToken(token: string) { return true; }
function queryDatabase(userId: string) { return null; }

function handleLogin(req: Request) {
    validateToken(req.token);
    return queryDatabase(req.userId);
}

app.post('/api/login', handleLogin);
"#,
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let req = tool_call_json(
            "trace_http_chain",
            json!({
                "route_path": "/api/login",
                "depth": 3
            }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);

        assert_eq!(result["route"], "/api/login");
        let handlers = result["handlers"].as_array().unwrap();
        assert!(!handlers.is_empty(), "should find at least one handler");

        // First handler should have a call_chain with recursive callees
        let handler = &handlers[0];
        assert!(handler["handler_name"].as_str().is_some());
        assert!(
            handler["call_chain"].is_array(),
            "handler should have call_chain array"
        );
    }

    #[test]
    fn test_read_snippet_handles_missing_node() {
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("a.ts"),
            "function exists() { return 1; }\n",
        )
        .unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        // Request a non-existent node_id — should return error gracefully, not panic
        let req = tool_call_json("read_snippet", json!({"node_id": 999999}));
        let resp = server.handle_message(&req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("Error") || text.contains("not found"),
            "missing node should return error message, got: {}",
            text
        );
    }

    /// Drive the REAL `read_snippet` tool at a node whose indexed path escapes
    /// the project root, and prove the escapee's bytes never reach the response.
    ///
    /// The previous version of this test re-implemented `root.join(p)
    /// .canonicalize().starts_with(root)` inline and never called the tool, so it
    /// asserted a property of `std::path` — deleting the guard in
    /// `read_source_context` left it green (audit 2026-08-16 P1-19). False
    /// coverage on a security guard is worse than none: it stops anyone from
    /// writing the real thing.
    ///
    /// Mutation-verified: commenting out the `starts_with(&root_canonical)`
    /// early-return in `McpServer::read_source_context` turns this test RED
    /// (the secret file's contents come back in `code_content`).
    ///
    /// The traversal path is injected straight into the index because that is
    /// the only way to reach the guard: `read_source_context` is fed the path
    /// STORED for the node, never a caller argument, so a hostile/stale index
    /// row (or a symlinked tree) is the realistic vector — and a caller-supplied
    /// `../..` path fails the `get_nodes_by_file_path` lookup long before it.
    #[test]
    fn test_read_snippet_blocks_path_traversal() {
        let base = TempDir::new().unwrap();
        let project_dir = base.path().join("proj");
        std::fs::create_dir_all(&project_dir).unwrap();
        let outside_dir = base.path().join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(
            outside_dir.join("secret.ts"),
            "const SECRET_TOKEN = 'do-not-leak-this';\n",
        )
        .unwrap();
        // Context line above the symbol: it exists ONLY on disk (not in the
        // stored code_content), so the positive control below can prove
        // read_source_context really ran rather than passing vacuously.
        std::fs::write(
            project_dir.join("safe.ts"),
            "// CONTEXT_MARKER_ABOVE\nexport function ok(): number { return 1; }\n",
        )
        .unwrap();

        let server = McpServer::new_test_with_project(&project_dir);
        server.ensure_indexed().unwrap();

        // Positive control FIRST: a legitimate in-root node reads from disk with
        // its context lines. If this ever stops holding, the negative assertion
        // below proves nothing.
        let safe_id = queries::get_nodes_by_name(server.db().conn(), "ok").unwrap()[0].id;
        let req = tool_call_json(
            "read_snippet",
            json!({"node_id": safe_id, "context_lines": 3}),
        );
        let safe_result = parse_tool_result(&server.handle_message(&req).unwrap());
        assert!(
            safe_result["code_content"]
                .as_str()
                .unwrap_or_default()
                .contains("CONTEXT_MARKER_ABOVE"),
            "in-root read must serve on-disk context (else the guard test is vacuous): {safe_result}"
        );

        // Now an indexed node whose path escapes the root.
        let file_id = upsert_file(
            server.db().conn(),
            &FileRecord {
                path: "../outside/secret.ts".into(),
                blake3_hash: "deadbeef".into(),
                last_modified: 1,
                language: Some("typescript".into()),
            },
        )
        .unwrap();
        let escaped_id = queries::insert_node(
            server.db().conn(),
            &queries::NodeRecord {
                file_id,
                node_type: "const".into(),
                name: "SECRET_TOKEN".into(),
                qualified_name: None,
                start_line: 1,
                end_line: 1,
                code_content: "<<stored placeholder>>".into(),
                signature: None,
                doc_comment: None,
                context_string: None,
                name_tokens: None,
                return_type: None,
                param_types: None,
                is_test: false,
            },
        )
        .unwrap();

        let req = tool_call_json(
            "read_snippet",
            json!({"node_id": escaped_id, "context_lines": 3, "skip_indexing": true}),
        );
        let result = parse_tool_result(&server.handle_message(&req).unwrap());
        let body = serde_json::to_string(&result).unwrap();
        assert!(
            !body.contains("do-not-leak-this"),
            "a node indexed OUTSIDE the project root must never have its file read: {body}"
        );
        // The guard makes read_source_context return None, and the handler falls
        // back to the stored content — the call still answers, it just answers
        // from the index.
        assert_eq!(
            result["code_content"], "<<stored placeholder>>",
            "blocked read must fall back to stored code_content: {result}"
        );
    }

    #[test]
    fn test_call_graph_compression() {
        let project_dir = TempDir::new().unwrap();
        // Create a deep call chain with large function bodies
        let mut code = String::new();
        for i in 0..30 {
            code.push_str(&format!(
                "function chain{}() {{\n{}\n  chain{}();\n}}\n",
                i,
                format!("  // {}\n", "x".repeat(400)).repeat(3),
                i + 1,
            ));
        }
        code.push_str("function chain30() { return 1; }\n");
        std::fs::write(project_dir.path().join("deep.ts"), &code).unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let req = tool_call_json(
            "get_call_graph",
            json!({
                "function_name": "chain0",
                "direction": "callees",
                "depth": 20
            }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);

        // Measured 2026-08-16 (audit §四): this fixture does NOT reach the
        // compressed arm — `mode` comes back absent, so the `else` branch is what
        // runs and what this test actually covers. The compressed branch is kept
        // (it is correct if the payload ever grows) but is dormant, and saying so
        // beats leaving a reader to assume coverage from the branch's existence.
        // Live compression coverage lives in
        // `test_semantic_search_sandbox_compression`, whose fixture is asserted
        // to cross the threshold.
        if result["mode"].as_str().is_some() {
            assert!(result["mode"].as_str().unwrap().starts_with("compressed_"));
            assert!(result["results"].is_array());
        } else {
            assert!(result["function"].as_str().is_some());
        }
    }

    /// Regression: when a dense call graph triggers BOTH the rollup branch
    /// (est_tokens > COMPRESSION_TOKEN_THRESHOLD) AND saturates the row limit
    /// (CALL_GRAPH_ROW_LIMIT), `attach_truncation_flags` must still fire on
    /// the rollup payload — without this the agent sees `mode="rollup_call_graph"`
    /// without any signal that more callers may exist beyond the 200-row cap.
    #[test]
    fn test_call_graph_rollup_with_truncation() {
        let project_dir = TempDir::new().unwrap();
        // 250 distinct callers of `hub` in one file → CTE produces 251 rows
        // (hub at depth 0 + 250 depth-1 callers), saturating the LIMIT 200 cap.
        // 200-row JSON serialization clears the 2000-token rollup threshold.
        let mut code = String::from("function hub() {}\n");
        for i in 0..250 {
            code.push_str(&format!("function caller_{}() {{ hub(); }}\n", i));
        }
        std::fs::write(project_dir.path().join("dense.ts"), &code).unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let req = tool_call_json(
            "get_call_graph",
            json!({
                "function_name": "hub",
                "direction": "callers",
                "depth": 1
            }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);

        // Rollup branch fired (dense fanout collapsed to file-level summary).
        assert_eq!(
            result["mode"], "rollup_call_graph",
            "250 callers in one file must trip rollup, got mode={:?}",
            result["mode"]
        );

        // Truncation provenance survives the rollup: row limit hit, warning present.
        assert_eq!(
            result["limit_hit"],
            json!(true),
            "200-row cap hit on 250-caller fixture must surface limit_hit=true"
        );
        assert!(
            result["truncation_warning"]
                .as_str()
                .map(|s| s.contains("row limit"))
                .unwrap_or(false),
            "truncation_warning must mention row limit; got {:?}",
            result["truncation_warning"],
        );
    }

    /// Regression: the rollup branch dropped the test-filtered disclosure.
    /// `get_call_graph` hides test callers/callees by default and says how many
    /// under `test_callers_filtered` / `test_callees_filtered` — but only on the
    /// flat path. Above `COMPRESSION_TOKEN_THRESHOLD` the rollup payload is built
    /// from scratch with just `rollups` + `total_count`, so on exactly the dense
    /// graphs where one hidden test caller is hardest to notice, the agent is told
    /// nothing was hidden at all. Pre-existing, not a 0.136.0 regression — the
    /// pre-ship review filed it against this surface.
    #[test]
    fn test_call_graph_rollup_discloses_filtered_tests() {
        let project_dir = TempDir::new().unwrap();
        // 100 prod callers clears the 2000-token rollup threshold while the whole
        // graph (104 rows: hub + 100 prod + 3 test) stays under CALL_GRAPH_ROW_LIMIT
        // (200). Saturating that cap instead would make WHICH callers come back
        // arbitrary, and the three test callers could land outside it — the
        // assertion below would then be measuring the cap, not the disclosure.
        let mut code = String::from("function hub() {}\n");
        for i in 0..100 {
            code.push_str(&format!("function caller_{i}() {{ hub(); }}\n"));
        }
        for i in 0..3 {
            code.push_str(&format!("function test_caller_{i}() {{ hub(); }}\n"));
        }
        std::fs::write(project_dir.path().join("dense.ts"), &code).unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let req = tool_call_json(
            "get_call_graph",
            json!({ "function_name": "hub", "direction": "callers", "depth": 1 }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);

        assert_eq!(
            result["mode"], "rollup_call_graph",
            "fixture must trip the rollup branch, got mode={:?}",
            result["mode"]
        );
        assert_eq!(
            result["test_callers_filtered"].as_u64(),
            Some(3),
            "the rollup payload must carry the same hidden-test disclosure the flat \
             path carries; got {result}"
        );
    }

    #[test]
    fn test_ast_node_compression() {
        let project_dir = TempDir::new().unwrap();
        // Create a function with very large body
        let big_body = format!("  // {}\n", "x".repeat(500)).repeat(30);
        let code = format!("function bigFunc() {{\n{}}}\n", big_body);
        std::fs::write(project_dir.path().join("big.ts"), &code).unwrap();

        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let req = tool_call_json(
            "get_ast_node",
            json!({
                "file_path": "big.ts",
                "symbol_name": "bigFunc"
            }),
        );
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);

        // Measured 2026-08-16 (audit §四): the compressed arm is dormant here, and
        // structurally so — `truncate_code_content` caps stored `code_content` at
        // `max_code_content_len()` (4 KiB), so ONE node's payload cannot reach the
        // 2000-token threshold no matter how large the source function is. The
        // `else` branch is what this test covers. Left in place rather than
        // deleted: the branch is the correct handling if a future response shape
        // carries more per node. Live compression coverage is
        // `test_semantic_search_sandbox_compression`.
        if result["mode"].as_str().is_some() {
            assert_eq!(result["mode"], "compressed_node");
            assert!(result["node_id"].is_number());
            assert!(result["summary"].is_string());
        } else {
            assert_eq!(result["name"], "bigFunc");
        }
    }

    #[test]
    fn test_find_similar_code_no_embeddings() {
        let server = McpServer::new_test(); // no embedding model, vec not enabled
        let msg = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"find_similar_code","arguments":{"node_id":1}}}"#;
        let response = server.handle_message(msg).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&response).unwrap();
        // Should return a result (not error) with an informative message about embedding requirement
        assert!(parsed["result"].is_object());
    }

    #[test]
    fn test_resources_list() {
        let server = McpServer::new_test();
        let msg = r#"{"jsonrpc":"2.0","id":1,"method":"resources/list","params":{}}"#;
        let response = server.handle_message(msg).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&response).unwrap();
        let resources = parsed["result"]["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0]["uri"], "code-graph://project-summary");
    }

    #[test]
    fn test_prompts_list() {
        let server = McpServer::new_test();
        let msg = r#"{"jsonrpc":"2.0","id":1,"method":"prompts/list","params":{}}"#;
        let response = server.handle_message(msg).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&response).unwrap();
        let prompts = parsed["result"]["prompts"].as_array().unwrap();
        assert_eq!(prompts.len(), 3);
    }

    #[test]
    fn test_get_index_status_has_embedding_fields() {
        let server = McpServer::new_test();
        let req = tool_call_json("get_index_status", json!({}));
        let resp = server.handle_message(&req).unwrap();
        let result = parse_tool_result(&resp);
        assert!(
            result["embedding_status"].is_string(),
            "should have embedding_status: {:?}",
            result
        );
        assert!(
            result["embedding_progress"].is_string(),
            "should have embedding_progress: {:?}",
            result
        );
        assert!(
            result["model_available"].is_boolean(),
            "should have model_available: {:?}",
            result
        );
    }

    #[test]
    fn test_get_index_status_discloses_files_with_parse_errors() {
        // A file that fails to parse OUTRIGHT is skipped and already disclosed
        // under `skipped_files.parse_error`. This counter is the other one: the
        // file parsed WITH syntax errors, tree-sitter error recovery salvaged
        // what it could, and the partial symbols went into the index. Those
        // files look indistinguishable from clean ones at query time, so the
        // count is the only way a caller learns its results may be incomplete.
        // The CLI has disclosed it since the counter existed (index_ops.rs, both
        // the stderr summary and `--json`); the MCP surface never did.
        let server = McpServer::new_test();

        // Zero must stay SILENT, matching the `skipped_files` idiom right above
        // it. Emitting `0` would assert "no parse errors" on an index that may
        // simply never have been asked.
        let resp = server
            .handle_message(&tool_call_json("get_index_status", json!({})))
            .unwrap();
        let clean = parse_tool_result(&resp);
        assert!(
            clean.get("files_with_parse_errors").is_none(),
            "a run with no parse errors must not claim a count: {clean:?}"
        );

        // The disclosure has to survive the process that caused it. This used to
        // read `last_index_stats`, which is per-process, so it was asserted by
        // POKING that field — a shape that passes whether or not the index can
        // answer the question for anyone else. Two servers over one project:
        // the first does the indexing, the second is every later session.
        let project_dir = TempDir::new().unwrap();
        std::fs::write(
            project_dir.path().join("broken.ts"),
            "function b( { const x = ;\nfunction c() {}\n",
        )
        .unwrap();
        let indexer = McpServer::new_test_with_project(project_dir.path());
        indexer
            .handle_message(&tool_call_json("rebuild_index", json!({"confirm": true})))
            .unwrap();

        let later_session = McpServer::new_test_with_project(project_dir.path());
        assert_eq!(
            later_session
                .last_index_stats
                .lock()
                .unwrap()
                .files_with_parse_errors,
            0,
            "precondition: this server did no indexing, so the old per-process \
             counter holds nothing — the answer below can only come from the index"
        );
        let resp = later_session
            .handle_message(&tool_call_json("get_index_status", json!({})))
            .unwrap();
        let degraded = parse_tool_result(&resp);
        assert_eq!(
            degraded["files_with_parse_errors"], 1,
            "salvaged-but-incomplete files must be disclosed: {degraded:?}"
        );
        assert_eq!(
            degraded["parse_error_files"],
            json!(["broken.ts"]),
            "and named, or the caller cannot tell WHICH results are thin: {degraded:?}"
        );
    }

    #[test]
    fn test_handle_tool_centralized_compression() {
        // Verify that estimate_json_tokens works as expected for compression threshold checks
        let small = json!({"name": "hello", "type": "function"});
        let small_tokens = crate::sandbox::compressor::estimate_json_tokens(&small);
        assert!(
            small_tokens < COMPRESSION_TOKEN_THRESHOLD,
            "small JSON should be under threshold: {} tokens",
            small_tokens
        );

        // Build a large JSON value that exceeds the compression threshold
        // COMPRESSION_TOKEN_THRESHOLD = 2000, and estimate is len/3
        // So we need > 6000 chars of JSON
        let large_content: String = "x".repeat(8000);
        let large = json!({"code_content": large_content, "name": "big_function"});
        let large_tokens = crate::sandbox::compressor::estimate_json_tokens(&large);
        assert!(
            large_tokens > COMPRESSION_TOKEN_THRESHOLD,
            "large JSON should exceed threshold: {} tokens vs {} threshold",
            large_tokens,
            COMPRESSION_TOKEN_THRESHOLD
        );

        // Verify the centralized compression produces a truncated result
        let compressed = centralized_compress(large.clone());
        assert_ne!(
            compressed, large,
            "compressed result should differ from original"
        );
        assert!(
            compressed.get("_truncated").is_some(),
            "centralized compression should add _truncated marker"
        );
        let compressed_tokens = crate::sandbox::compressor::estimate_json_tokens(&compressed);
        assert!(
            compressed_tokens <= COMPRESSION_TOKEN_THRESHOLD * 2,
            "compressed result should be much smaller: {} tokens",
            compressed_tokens
        );
    }

    /// W2 end-to-end: a watcher-triggered incremental skipped because embedding holds the
    /// write path must ARM `pending_incremental` (the caller already consumed the watcher
    /// event), and a later run must honor + clear it — indexing the otherwise-stranded change.
    #[test]
    fn test_incremental_skip_during_embedding_arms_then_clears_pending() {
        use std::fs;
        let project = TempDir::new().unwrap();
        fs::write(project.path().join("a.rs"), "fn alpha() {}\n").unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap(); // initial full index → indexed=true
        assert!(!server.indexing.pending_incremental.load(Ordering::SeqCst));

        // A real on-disk change for the incremental to pick up.
        fs::write(project.path().join("beta.rs"), "fn beta_fn() {}\n").unwrap();

        // Embedding holds the write path → the incremental SKIPS (after its 2s wait) and
        // must arm pending so the consumed change isn't lost.
        server
            .indexing
            .embedding_in_progress
            .store(true, Ordering::SeqCst);
        server
            .run_incremental_with_cache_restore(project.path(), None)
            .unwrap();
        assert!(
            server.indexing.pending_incremental.load(Ordering::SeqCst),
            "a skipped incremental must arm pending_incremental"
        );
        assert!(
            crate::storage::queries::get_node_ids_by_name(server.db.conn(), "beta_fn")
                .unwrap()
                .is_empty(),
            "the skipped incremental must NOT have indexed beta yet"
        );

        // Release embedding; the owed incremental runs, clears the flag, and indexes beta.
        server
            .indexing
            .embedding_in_progress
            .store(false, Ordering::SeqCst);
        server
            .run_incremental_with_cache_restore(project.path(), None)
            .unwrap();
        assert!(
            !server.indexing.pending_incremental.load(Ordering::SeqCst),
            "a completed incremental must clear pending_incremental"
        );
        assert!(
            !crate::storage::queries::get_node_ids_by_name(server.db.conn(), "beta_fn")
                .unwrap()
                .is_empty(),
            "the previously-stranded beta.rs must be indexed once the owed incremental runs"
        );
    }

    /// D1 (2026-09-28 usage evaluation): a first backfill can run for minutes, and an
    /// incremental that only waited then skipped left every edit of that window out of
    /// the answers. The incremental now asks the backfill to yield at its next batch
    /// boundary and runs; the backfill restarts afterwards.
    #[test]
    fn test_incremental_asks_a_running_backfill_to_yield_and_runs() {
        use std::fs;
        let project = TempDir::new().unwrap();
        fs::write(project.path().join("a.rs"), "fn alpha() {}\n").unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        fs::write(project.path().join("beta.rs"), "fn beta_fn() {}\n").unwrap();

        // A backfill that honours the yield request at its next batch boundary.
        server
            .indexing
            .embedding_in_progress
            .store(true, Ordering::SeqCst);
        let in_progress = Arc::clone(&server.indexing.embedding_in_progress);
        let yield_flag = Arc::clone(&server.indexing.embedding_yield);
        let backfill = std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            while t0.elapsed() < std::time::Duration::from_secs(10) {
                if yield_flag.load(Ordering::Acquire) {
                    in_progress.store(false, Ordering::Release);
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            false
        });
        server
            .run_incremental_with_cache_restore(project.path(), None)
            .unwrap();
        assert!(
            backfill.join().unwrap(),
            "the incremental must ask the backfill to yield"
        );
        assert!(
            !crate::storage::queries::get_node_ids_by_name(server.db.conn(), "beta_fn")
                .unwrap()
                .is_empty(),
            "the incremental ran instead of skipping"
        );
        assert!(!server.indexing.pending_incremental.load(Ordering::SeqCst));
        assert!(
            !server.indexing.embedding_yield.load(Ordering::SeqCst),
            "the request is withdrawn once the incremental is done, or every later backfill would stop at once"
        );
    }

    /// The backfill side of D1: asked to yield, it stops before its next batch
    /// (here the first) and reports it; not asked, it drains. Needs the embedding
    /// model on disk; without it the backfill reports NoModel and there is nothing
    /// to check.
    #[cfg(feature = "embed-model")]
    #[test]
    fn a_backfill_asked_to_yield_stops_between_batches() {
        use std::fs;
        let project = TempDir::new().unwrap();
        fs::write(
            project.path().join("a.rs"),
            "fn alpha() {}\nfn beta() { alpha(); }\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let db_path = project.path().join(CODE_GRAPH_DIR).join("index.db");
        let in_progress = AtomicBool::new(false);
        let asked = AtomicBool::new(true);
        match McpServer::run_guarded_backfill(&db_path, &in_progress, &asked) {
            Some(super::backfill::BackfillOutcome::NoModel) => return,
            Some(super::backfill::BackfillOutcome::Yielded) => {}
            other => panic!("asked to yield, got {other:?}"),
        }
        assert!(
            !in_progress.load(Ordering::SeqCst),
            "the write path is released"
        );
        let not_asked = AtomicBool::new(false);
        assert!(matches!(
            McpServer::run_guarded_backfill(&db_path, &in_progress, &not_asked),
            Some(super::backfill::BackfillOutcome::Drained)
        ));
    }

    #[test]
    fn a_yielded_backfill_leaves_the_floor_where_it_was() {
        assert_eq!(
            super::backfill::apply_backfill_outcome(
                7,
                1,
                super::backfill::BackfillOutcome::Yielded,
                40
            ),
            (7, 1)
        );
    }

    /// W2: with a watcher ACTIVE but NO fresh events, `ensure_indexed` must still run an
    /// incremental that's owed via `pending_incremental` — `owed` is the SOLE trigger here.
    /// (A watcher being present makes the no-watcher debounce path — which would otherwise
    /// mask `owed` — unreachable, so reverting the `|| owed` wiring makes this test fail.)
    #[test]
    fn test_ensure_indexed_honors_owed_pending_without_new_events() {
        use std::fs;
        let project = TempDir::new().unwrap();
        fs::write(project.path().join("a.rs"), "fn alpha() {}\n").unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        // Make `has_watcher == true` (so ensure_indexed's no-watcher debounce branch is
        // skipped) while guaranteeing `drain_watcher_events()` returns false — so `owed` is
        // provably the only thing that can run the incremental.
        //
        // Keep a REAL watcher alive on an idle dir (for has_watcher) but route ITS events to a
        // sink we never read, and drain a SEPARATE channel nothing ever sends to. Why the
        // decoupling: macOS FSEvents can emit a coalesced bare Any/Other event when a watch
        // starts, and since 823a561 `is_content_event` treats Any/Other as content — so such a
        // startup event now reaches the channel and made this precondition flaky on macos-no-embed
        // CI. Draining an isolated channel removes that platform-specific fs-event race.
        let idle = TempDir::new().unwrap();
        let (sink_tx, _sink_rx) =
            mpsc::sync_channel(crate::indexer::watcher::WATCHER_CHANNEL_BOUND);
        let fw = FileWatcher::start(idle.path(), sink_tx).expect("watcher must start");
        let (_quiet_tx, quiet_rx) =
            mpsc::sync_channel(crate::indexer::watcher::WATCHER_CHANNEL_BOUND);
        *lock_or_recover(&server.watcher, "watcher") = Some(WatcherState {
            _watcher: fw,
            receiver: quiet_rx,
        });

        // Stranded state: a real change on disk + pending armed (as a prior embedding-skip
        // would leave it), with a watcher active and no events for it.
        fs::write(project.path().join("gamma.rs"), "fn gamma_fn() {}\n").unwrap();
        server
            .indexing
            .pending_incremental
            .store(true, Ordering::SeqCst);
        assert!(
            !server.drain_watcher_events(),
            "precondition: no watcher events queued"
        );

        server.ensure_indexed().unwrap();
        assert!(
            !server.indexing.pending_incremental.load(Ordering::SeqCst),
            "ensure_indexed must run and clear the owed incremental"
        );
        assert!(
            !crate::storage::queries::get_node_ids_by_name(server.db.conn(), "gamma_fn")
                .unwrap()
                .is_empty(),
            "owed incremental must index the stranded change (watcher active, no new events)"
        );
    }

    #[test]
    fn test_ensure_indexed_non_blocking_when_indexing_in_progress() {
        // Setup: create a server with startup_indexing=true and condvar never signaled
        let project_dir = TempDir::new().unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());

        // Simulate background indexing in progress
        server
            .indexing
            .startup_indexing
            .store(true, Ordering::SeqCst);
        *server.indexing.startup_indexing_done.0.lock().unwrap() = false;

        // Call ensure_indexed and verify it returns within 5 seconds
        let start = std::time::Instant::now();
        let result = server.ensure_indexed();
        let elapsed = start.elapsed();

        // Must complete quickly (under 5 seconds), not block for 300 seconds
        assert!(
            elapsed.as_secs() < 5,
            "ensure_indexed should return within 5 seconds, took {}s",
            elapsed.as_secs()
        );

        // Should return an error indicating indexing is in progress
        assert!(
            result.is_err(),
            "ensure_indexed should return Err when indexing is in progress"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("ndexing in progress") || err_msg.contains("retry"),
            "error message should mention indexing in progress or retry, got: {}",
            err_msg
        );
    }

    #[test]
    fn test_ensure_indexed_non_blocking_survives_spurious_wakeups() {
        // Regression for the windows-with-embed flake: ensure_indexed's condvar wait
        // checked wait_result.timed_out() exactly once, so a SPURIOUS wakeup (the
        // condvar returning before the grace deadline without `done` being set —
        // common on a loaded runner) made it fall through and return Ok instead of
        // staying non-blocking. Inject spurious wakeups deterministically by
        // notifying the condvar without ever setting done=true: the wait MUST loop
        // until the real deadline and still return Err.
        let project_dir = TempDir::new().unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());
        server
            .indexing
            .startup_indexing
            .store(true, Ordering::SeqCst);
        *server.indexing.startup_indexing_done.0.lock().unwrap() = false;

        let dvar = std::sync::Arc::clone(&server.indexing.startup_indexing_done);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_c = std::sync::Arc::clone(&stop);
        let notifier = std::thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                dvar.1.notify_all(); // wake the waiter WITHOUT setting done — spurious
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });

        let start = std::time::Instant::now();
        let result = server.ensure_indexed();
        let elapsed = start.elapsed();
        stop.store(true, Ordering::Relaxed);
        notifier.join().unwrap();

        assert!(
            elapsed.as_secs() < 5,
            "must stay non-blocking even under spurious wakeups, took {}s",
            elapsed.as_secs()
        );
        assert!(
            result.is_err(),
            "ensure_indexed must return Err under spurious wakeups while indexing is unfinished"
        );
    }

    /// Audit 2026-09-02 P2-4: the FK-recovery arm ran the OLD shape —
    /// `DELETE FROM files`, **commit**, then rebuild outside the transaction —
    /// which `tool_rebuild_index` had already been fixed away from, with a
    /// comment naming the empty mid-rebuild window as the reason. Both now go
    /// through `wipe_and_rebuild`, and this asserts the property that shape
    /// buys, from the only place it is observable: a SEPARATE connection.
    ///
    /// The observation point is the progress callback, which `run_full_index`
    /// fires from INSIDE the open transaction, after the DELETE. A fresh
    /// read-only connection opened at that moment must still see the previous —
    /// complete — index, because in WAL mode it reads the last committed
    /// snapshot. Under the old shape the DELETE was already committed and that
    /// same reader saw zero nodes for the whole multi-second rebuild.
    #[test]
    fn a_reader_never_sees_an_empty_index_while_a_wipe_and_rebuild_is_running() {
        use std::sync::Arc;

        // Enough files that the rebuild spans MULTIPLE progress events. With three
        // files the whole index lands in one batch, so every sample happens to
        // equal the final count and the assertion below is vacuous — the first
        // draft of this test passed against the broken shape for exactly that
        // reason.
        let project_dir = TempDir::new().unwrap();
        for i in 0..60 {
            std::fs::write(
                project_dir.path().join(format!("f{i}.ts")),
                format!("export function fn{i}() {{ return {i}; }}\n"),
            )
            .unwrap();
        }
        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let db_path = project_dir.path().join(CODE_GRAPH_DIR).join("index.db");
        let count_nodes = |path: &Path| -> i64 {
            let c = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .expect("an independent reader must be able to open the DB mid-rebuild");
            c.query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
                .unwrap()
        };
        let before = count_nodes(&db_path);
        assert!(before > 0, "precondition: the old index has nodes");

        // Make the REBUILT index differ from the old one. Without this the two
        // have identical node counts, and a reader that is wrongly seeing the
        // new index reads back the same number as one correctly seeing the old —
        // which is how the first draft of this test passed against the broken
        // shape.
        for i in 0..30 {
            std::fs::remove_file(project_dir.path().join(format!("f{i}.ts"))).unwrap();
        }

        /// Samples an INDEPENDENT read-only connection on every progress
        /// notification the rebuild emits — i.e. from inside the transaction,
        /// after `DELETE FROM files`.
        struct SampleEveryProgress {
            db_path: std::path::PathBuf,
            samples: Arc<Mutex<Vec<i64>>>,
        }
        impl Write for SampleEveryProgress {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if String::from_utf8_lossy(buf).contains("notifications/progress") {
                    let c = rusqlite::Connection::open_with_flags(
                        &self.db_path,
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                    )
                    .expect("independent reader must not be locked out mid-rebuild");
                    let n: i64 = c
                        .query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
                        .unwrap();
                    lock_or_recover(&self.samples, "samples").push(n);
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let samples: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
        server.set_notify_writer(Box::new(SampleEveryProgress {
            db_path: db_path.clone(),
            samples: Arc::clone(&samples),
        }));

        let result = server
            .wipe_and_rebuild(project_dir.path(), None, "test-rebuild")
            .expect("rebuild must succeed");
        assert_eq!(
            result.files_indexed, 30,
            "only the surviving files are re-indexed"
        );

        let samples = lock_or_recover(&samples, "samples").clone();
        assert!(
            samples.len() >= 2,
            "only {} progress sample(s) — the rebuild did not span multiple events, so \
             the assertion below would be vacuous",
            samples.len()
        );
        assert!(
            samples.iter().all(|&n| n == before),
            "an independent reader saw {samples:?} nodes at successive points during the \
             rebuild, but the old index had {before} throughout: the wipe (and the \
             partially rebuilt index behind it) is visible outside its transaction"
        );
        let after = count_nodes(&db_path);
        assert!(
            after > 0 && after < before,
            "after commit the reader must see the SMALLER rebuilt index ({after}) rather \
             than the old one ({before}) — otherwise the samples above proved nothing"
        );
    }

    /// Drives the REAL FK-recovery arm, which had no end-to-end coverage: the
    /// test below re-implements the recovery inline, so reverting
    /// `self.wipe_and_rebuild(...)` at the arm's call site back to the old
    /// DELETE-commit-then-rebuild left the whole suite green — the one mutation
    /// nothing caught (pre-tag review P2-4).
    ///
    /// Asserts the property the shape buys, from the only place it is
    /// observable: an independent read-only connection sampled on every progress
    /// event, i.e. from inside the still-open transaction. Same two vacuity
    /// traps as the direct `wipe_and_rebuild` test, avoided the same way — 60
    /// files so the rebuild spans several progress events, and a rebuild that
    /// SHRINKS the index so a reader wrongly seeing the new one reads a
    /// different number than a reader correctly seeing the old.
    #[test]
    fn the_fk_recovery_arm_never_exposes_an_empty_index_to_another_reader() {
        use std::sync::Arc;

        let project_dir = TempDir::new().unwrap();
        for i in 0..60 {
            std::fs::write(
                project_dir.path().join(format!("f{i}.ts")),
                format!("export function fn{i}() {{ return {i}; }}\n"),
            )
            .unwrap();
        }
        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        let db_path = project_dir.path().join(CODE_GRAPH_DIR).join("index.db");
        let count_nodes = |path: &Path| -> i64 {
            let c = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .expect("an independent reader must be able to open the DB mid-rebuild");
            c.query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
                .unwrap()
        };
        let before = count_nodes(&db_path);
        assert!(before > 0, "precondition: the old index has nodes");

        // Shrink the tree so the rebuilt index differs from the committed one.
        for i in 0..30 {
            std::fs::remove_file(project_dir.path().join(format!("f{i}.ts"))).unwrap();
        }

        struct SampleEveryProgress {
            db_path: std::path::PathBuf,
            samples: Arc<Mutex<Vec<i64>>>,
        }
        impl Write for SampleEveryProgress {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if String::from_utf8_lossy(buf).contains("notifications/progress") {
                    let c = rusqlite::Connection::open_with_flags(
                        &self.db_path,
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                    )
                    .expect("independent reader must not be locked out mid-rebuild");
                    let n: i64 = c
                        .query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0))
                        .unwrap();
                    lock_or_recover(&self.samples, "samples").push(n);
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let samples: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
        server.set_notify_writer(Box::new(SampleEveryProgress {
            db_path: db_path.clone(),
            samples: Arc::clone(&samples),
        }));

        // Consumed before the incremental runs, so the arm wipes the index that
        // is committed right now — the 60-file one.
        FORCE_FK_ERROR_ONCE.with(|f| f.set(true));
        server
            .run_incremental_with_cache_restore(project_dir.path(), None)
            .expect("the FK arm must recover, not propagate");

        let samples = lock_or_recover(&samples, "samples").clone();
        assert!(
            samples.len() >= 2,
            "only {} progress sample(s) — the rebuild did not span multiple events, so the \
             assertion below would be vacuous",
            samples.len()
        );
        assert!(
            samples.iter().all(|&n| n == before),
            "an independent reader saw {samples:?} nodes during the FK-recovery rebuild, but \
             the committed index had {before} throughout: the wipe is visible outside its \
             transaction"
        );
        let after = count_nodes(&db_path);
        assert!(
            after > 0 && after < before,
            "after commit the reader must see the SMALLER rebuilt index ({after}) rather than \
             the old one ({before}) — otherwise the samples above proved nothing"
        );
        assert!(
            !server.indexing.pending_incremental.load(Ordering::Acquire),
            "a completed full rebuild captured on-disk state, so no incremental stays owed"
        );
    }

    /// Covers the truncate→rebuild RECOVERY MECHANISM with injected stale data.
    /// It does its own `DELETE FROM files` rather than driving the FK arm, so it
    /// says nothing about the arm's transaction shape — that is
    /// `the_fk_recovery_arm_never_exposes_an_empty_index_to_another_reader`
    /// above. An earlier version of this comment claimed removing the
    /// production `DELETE FROM files` would fail this test; it would not, and
    /// the FK branch no longer contains that statement at all.
    #[test]
    fn test_fk_fallback_truncate_purges_stale_state_and_rebuild_recovers() {
        // Regression for v0.11.x-v0.14.4 "FOREIGN KEY constraint failed" bubbling
        // to agents via project_map / module_overview / semantic_code_search.
        // Recovery wipes `files` before re-running run_full_index, because
        // run_full_index on its own does per-file upsert — orphan rows from the
        // failed incremental survive and re-trigger FK on retry.
        //
        // Injected stale data stands in for the dirty state the FK branch exists
        // to recover from: phantom files with no on-disk counterpart, plus their
        // nodes and edges. The original in-flight FK race is not reproducible by
        // black-box injection (internal JOINs in get_inbound_cross_file_edges
        // filter out orphan rows), which is why the arm itself is driven through
        // a test seam in the sibling test rather than from here.
        let project_dir = TempDir::new().unwrap();
        std::fs::write(project_dir.path().join("a.ts"), "function alpha() {}").unwrap();
        std::fs::write(
            project_dir.path().join("b.ts"),
            "function beta() { alpha(); }",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project_dir.path());
        server.ensure_indexed().unwrap();

        // Inject a phantom file row plus its nodes and an edge. FK=OFF lets us
        // plant data unreachable via normal indexing — simulates residue from a
        // previous crashed session or external DB modification.
        server.db().conn().execute_batch(
            "PRAGMA foreign_keys = OFF;\n\
             INSERT INTO files (id, path, blake3_hash, last_modified, language, indexed_at) \
                 VALUES (9999, 'phantom.ts', 'stale', 0, 'typescript', 0);\n\
             INSERT INTO nodes (id, file_id, type, name, qualified_name, start_line, end_line, code_content) \
                 VALUES (88888, 9999, 'function', 'phantom_fn', 'phantom_fn', 1, 5, 'function phantom_fn() {}');\n\
             INSERT INTO edges (source_id, target_id, relation) VALUES (88888, 88888, 'calls');\n\
             PRAGMA foreign_keys = ON;"
        ).unwrap();
        let count =
            |sql: &str| -> i64 { server.db().conn().query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(
            count("SELECT COUNT(*) FROM nodes WHERE name = 'phantom_fn'"),
            1,
            "phantom injected"
        );

        // Step 1 of the fallback: truncate (same SQL as mod.rs:987's FK branch).
        {
            let tx = server.db().conn().unchecked_transaction().unwrap();
            tx.execute("DELETE FROM files", []).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(count("SELECT COUNT(*) FROM files"), 0, "files truncated");
        assert_eq!(
            count("SELECT COUNT(*) FROM nodes"),
            0,
            "nodes CASCADE-deleted (schema: nodes.file_id ON DELETE CASCADE)"
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM edges"),
            0,
            "edges CASCADE-deleted (schema: edges.source_id/target_id ON DELETE CASCADE)"
        );

        // Step 2 of the fallback: run_full_index rebuilds from clean state.
        let result =
            crate::indexer::pipeline::run_full_index(server.db(), project_dir.path(), None, None)
                .unwrap();
        assert!(
            result.files_indexed >= 2,
            "both on-disk files re-indexed (got {})",
            result.files_indexed
        );

        // Post-recovery invariants: on-disk symbols restored, phantom gone.
        let alpha = queries::get_nodes_by_name(server.db().conn(), "alpha").unwrap();
        assert_eq!(alpha.len(), 1, "alpha re-indexed after truncate+rebuild");
        let beta = queries::get_nodes_by_name(server.db().conn(), "beta").unwrap();
        assert_eq!(beta.len(), 1, "beta re-indexed after truncate+rebuild");
        assert_eq!(
            count("SELECT COUNT(*) FROM nodes WHERE name = 'phantom_fn'"),
            0,
            "phantom purged by fallback"
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM files WHERE path = 'phantom.ts'"),
            0,
            "phantom file row purged by fallback"
        );
    }

    /// Inode-safety contract: when a snapshot is installed into .code-graph/index.db
    /// BEFORE from_project_root opens self.db, the connection sees the snapshot data.
    ///
    /// Regression test for the POSIX rename(2) inode-swap problem:
    /// If snapshot were installed AFTER self.db was opened (old approach), self.db.conn()
    /// would point at the old empty inode while the snapshot data landed on a new inode.
    /// With Approach A (maybe_install_snapshot in from_project_root before open_db_for_role),
    /// the connection is opened on the post-install file, so snapshot rows are visible.
    ///
    /// Note: resolve_snapshot_source rejects file:// URLs from .code-graph.toml (https-only
    /// policy). We use crate::snapshot::try_install directly here to simulate what
    /// maybe_install_snapshot does when a valid HTTPS URL is configured, verifying the
    /// contract that snapshot data installed before open is visible via self.db.
    #[test]
    fn test_snapshot_data_visible_via_self_db_after_from_project_root() {
        use std::process::Command;

        // Build a snapshot from a git fixture with one indexable Rust file.
        let source = TempDir::new().unwrap();
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(source.path())
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "t@t"])
            .current_dir(source.path())
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "t"])
            .current_dir(source.path())
            .status()
            .unwrap();
        std::fs::write(
            source.path().join("lib.rs"),
            "pub fn snapshot_sentinel() {}\npub fn snapshot_caller() { snapshot_sentinel(); }\n",
        )
        .unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(source.path())
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(source.path())
            .status()
            .unwrap();

        let raw_db = source.path().join("snap.db");
        crate::snapshot::create(source.path(), &raw_db, false).unwrap();
        let raw = std::fs::read(&raw_db).unwrap();
        let compressed = zstd::encode_all(&raw[..], 9).unwrap();
        let zst_path = source.path().join("snap.db.zst");
        std::fs::write(&zst_path, &compressed).unwrap();

        // Consumer project: same files, but fresh .code-graph/ directory (no prior index).
        // Install the snapshot into the consumer BEFORE calling from_project_root — this
        // is what maybe_install_snapshot does in production when index.db does not exist.
        let consumer = TempDir::new().unwrap();
        std::fs::write(
            consumer.path().join("lib.rs"),
            "pub fn snapshot_sentinel() {}\npub fn snapshot_caller() { snapshot_sentinel(); }\n",
        )
        .unwrap();
        let url = format!("file://{}", zst_path.display());
        crate::snapshot::try_install(&url, consumer.path()).unwrap();

        // Verify snapshot was installed.
        let index_db = consumer.path().join(".code-graph").join("index.db");
        assert!(
            index_db.exists(),
            "snapshot must be installed before from_project_root"
        );

        // Open the server — from_project_root skips maybe_install_snapshot because
        // index.db already exists (the guard condition is !db_path.exists()).
        // self.db is opened on the snapshot file directly.
        let server = McpServer::from_project_root(consumer.path()).unwrap();

        // KEY ASSERTION: self.db sees the snapshot nodes without calling ensure_indexed.
        // If the inode-swap bug were present (install after open), this would return empty.
        let nodes = queries::get_nodes_by_name(server.db().conn(), "snapshot_sentinel").unwrap();
        assert!(
            !nodes.is_empty(),
            "self.db must see snapshot_sentinel from the pre-installed snapshot; \
             got {} nodes — inode-swap regression if 0",
            nodes.len()
        );

        // ensure_indexed should run incrementally (not full) since has_existing = true.
        // This verifies the ensure_indexed drift-correction path works correctly.
        server.ensure_indexed().unwrap();
        let nodes_after =
            queries::get_nodes_by_name(server.db().conn(), "snapshot_sentinel").unwrap();
        assert!(
            !nodes_after.is_empty(),
            "snapshot_sentinel must still be present after incremental drift-check"
        );
        let caller_nodes =
            queries::get_nodes_by_name(server.db().conn(), "snapshot_caller").unwrap();
        assert!(
            !caller_nodes.is_empty(),
            "snapshot_caller must be present after drift-check"
        );
    }

    // ---------------------------------------------------------------------
    // P1-4: a secondary must re-evaluate its role instead of answering from a
    // frozen index for the rest of the session.
    // ---------------------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn test_secondary_promotes_to_primary_after_lock_frees() {
        use std::os::unix::io::AsRawFd;
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join("alpha.rs"), "fn alpha_fn() {}\n").unwrap();

        // Bootstrap an on-disk index so the read-only secondary open succeeds.
        {
            let boot = McpServer::new_test_with_project(project.path());
            boot.ensure_indexed().unwrap();
        }

        // Stand in for a live primary: hold the flock from a separate fd. flock is
        // tied to the open file description, so this excludes us in-process too.
        let cg_dir = project.path().join(CODE_GRAPH_DIR);
        let holder = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(cg_dir.join("index.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );

        let mut server = McpServer::from_project_root(project.path()).unwrap();
        assert!(
            !server.is_primary(),
            "precondition: the held lock must force secondary mode"
        );

        // A change made while the primary is alive stays unindexed by us.
        std::fs::write(project.path().join("beta.rs"), "fn beta_fn() {}\n").unwrap();
        server.timing.promotion_retry = std::time::Duration::ZERO;
        server.ensure_indexed().unwrap();
        assert!(
            !server.is_primary(),
            "must not steal the lock while another process holds it"
        );

        // Primary exits. With the retry throttle wide open, the next tool call
        // must still NOT re-probe — this is the "one flock attempt per tool call"
        // cost the throttle exists to prevent.
        drop(holder);
        server.timing.promotion_retry = std::time::Duration::from_secs(3600);
        *lock_or_recover(&server.last_promotion_attempt, "last_promotion_attempt") =
            std::time::Instant::now();
        server.ensure_indexed().unwrap();
        assert!(
            !server.is_primary(),
            "throttled window must suppress the re-acquire attempt"
        );
        assert!(
            crate::storage::queries::get_node_ids_by_name(server.db().conn(), "beta_fn")
                .unwrap()
                .is_empty(),
            "still secondary: nothing may have been indexed yet"
        );

        // Throttle window elapsed → promote, and the promotion must leave the
        // index actually caught up (not merely flip a flag).
        //
        // Bounded poll rather than a single attempt, for the same reason the
        // `indexed` loop below has one: the bootstrap server above spawns
        // background work that owns its own handles, and `drop(holder)` frees
        // OUR stand-in lock without proving that leftover work has finished with
        // the file. When it has not, `try_promote_to_primary` correctly fails to
        // flock and stays secondary — the contract is "promotes once the lock is
        // free", which is eventual, not instantaneous. Asserting on the first
        // attempt made this test fail roughly 1 run in 4 locally (it shipped that
        // way in v0.113.0 and would have reddened the release gate at random).
        // Bounded, so a promotion that never happens still fails the test.
        let mut promoted = false;
        for _ in 0..40 {
            // Re-open the throttle each round: `ensure_indexed` stamps
            // `last_promotion_attempt` on every probe, so without this only the
            // first iteration would actually retry. This is also what opens it
            // for the FIRST iteration — the preceding stamp this replaced was
            // redundant with it.
            *lock_or_recover(&server.last_promotion_attempt, "last_promotion_attempt") =
                std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(7200))
                    .unwrap();
            server.ensure_indexed().unwrap();
            if server.is_primary() {
                promoted = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            promoted,
            "with the lock free and the throttle elapsed, the secondary must promote"
        );
        // Promotion also starts the background startup-repair thread, which writes
        // through its own connection; if it wins the write path first, the owed
        // incremental is skipped (not failed) and retried. Poll rather than assume
        // the first attempt got through — bounded, so a genuine failure to index
        // still fails the test.
        let mut indexed = false;
        for _ in 0..40 {
            server.ensure_indexed().unwrap();
            indexed = !crate::storage::queries::get_node_ids_by_name(server.db().conn(), "beta_fn")
                .unwrap()
                .is_empty();
            if indexed {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            indexed,
            "promotion must run the owed incremental — and the read-only `db` handle \
             must see the promoted write handle's commits"
        );
    }

    // ---------------------------------------------------------------------
    // D1/D2 (idle demotion): a primary whose host session goes quiet must
    // release the lock when the idle checker demotes it, so the next live
    // instance can promote — the mirror of the promote test above.
    // ---------------------------------------------------------------------

    #[test]
    fn idle_demoted_primary_releases_lock_for_next_instance() {
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join("alpha.rs"), "fn alpha_fn() {}\n").unwrap();

        // A: primary from start (holds the flock via its own _index_lock).
        let a = McpServer::from_project_root(project.path()).unwrap();
        assert!(
            a.is_primary(),
            "precondition: fresh project must be primary"
        );
        std::fs::write(project.path().join("beta.rs"), "fn beta_fn() {}\n").unwrap();

        // B: same project from a second handle — must stay secondary while A
        // holds the lock.
        let mut b = McpServer::from_project_root(project.path()).unwrap();
        assert!(
            !b.is_primary(),
            "precondition: held lock must force secondary"
        );
        b.timing.promotion_retry = std::time::Duration::ZERO;

        // A demotes — exactly what the idle checker thread does after the
        // threshold elapses with no requests.
        idle::demote_primary(
            &a.is_primary,
            &a.watcher,
            &a.promoted_db,
            &a._index_lock,
            1800,
        );
        assert!(!a.is_primary(), "demotion must flip the flag");

        // B's next ensure_indexed must now promote (bounded poll — the
        // contract is eventual, same reasoning as the promote test above).
        let mut promoted = false;
        for _ in 0..40 {
            *lock_or_recover(&b.last_promotion_attempt, "last_promotion_attempt") =
                std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(7200))
                    .unwrap();
            b.ensure_indexed().unwrap();
            if b.is_primary() {
                promoted = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            promoted,
            "after demotion the freed lock must let the live instance promote"
        );

        // And B must actually own the write path now (beta_fn indexed).
        let mut indexed = false;
        for _ in 0..40 {
            b.ensure_indexed().unwrap();
            indexed = !crate::storage::queries::get_node_ids_by_name(b.db().conn(), "beta_fn")
                .unwrap()
                .is_empty();
            if indexed {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            indexed,
            "promoted B must run the owed incremental — A's demotion must not \
             leave the index frozen"
        );
    }

    // ---------------------------------------------------------------------
    // FRS-1 / FRS-3 / P3-2: freshness debounces are now state, not cfg(test)
    // constants, so each branch has a case that turns red when it is removed.
    // ---------------------------------------------------------------------

    /// Install a REAL watcher on an unrelated idle dir (so `is_watching()` is true)
    /// whose events go to a sink we never read, and hand the server a receiver
    /// nothing ever sends to. That is a watcher which is present but deaf — the
    /// inotify-limit / network-FS / bind-mount failure mode, made deterministic.
    fn attach_deaf_watcher(server: &McpServer, idle: &TempDir) {
        let (sink_tx, _sink_rx) =
            mpsc::sync_channel(crate::indexer::watcher::WATCHER_CHANNEL_BOUND);
        let fw = FileWatcher::start(idle.path(), sink_tx).expect("watcher must start");
        let (_quiet_tx, quiet_rx) =
            mpsc::sync_channel(crate::indexer::watcher::WATCHER_CHANNEL_BOUND);
        std::mem::forget(_quiet_tx); // keep the channel connected, never send
        *lock_or_recover(&server.watcher, "watcher") = Some(WatcherState {
            _watcher: fw,
            receiver: quiet_rx,
        });
    }

    #[test]
    fn test_deaf_watcher_is_bounded_by_the_backstop_debounce() {
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join("a.rs"), "fn alpha() {}\n").unwrap();
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        let idle = TempDir::new().unwrap();
        attach_deaf_watcher(&server, &idle);
        assert!(
            !server.drain_watcher_events(),
            "precondition: the deaf watcher delivers no events"
        );
        std::fs::write(project.path().join("late.rs"), "fn late_fn() {}\n").unwrap();

        // Negative control — without it this test would also pass if the code
        // rescanned unconditionally, which would defeat the debounce entirely.
        server.ensure_indexed().unwrap();
        assert!(
            crate::storage::queries::get_node_ids_by_name(server.db().conn(), "late_fn")
                .unwrap()
                .is_empty(),
            "inside the backstop window a watcher-active call must NOT rescan"
        );

        // Backstop window elapsed: the session must not stay stale indefinitely
        // just because a FileWatcher object exists.
        server.timing.watcher_backstop = std::time::Duration::ZERO;
        server.ensure_indexed().unwrap();
        assert!(
            !crate::storage::queries::get_node_ids_by_name(server.db().conn(), "late_fn")
                .unwrap()
                .is_empty(),
            "once the backstop elapses, a deaf watcher must not suppress the rescan"
        );
    }

    #[test]
    fn test_no_watcher_debounce_suppresses_then_allows_rescan() {
        // P3-2: with the interval hard-compiled to 0 in test builds, deleting the
        // debounce branch left the suite green. As state, both directions bite.
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join("a.rs"), "fn alpha() {}\n").unwrap();
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        assert!(
            !server.is_watching(),
            "precondition: no watcher in this test"
        );

        std::fs::write(project.path().join("mid.rs"), "fn mid_fn() {}\n").unwrap();
        server.timing.incremental_debounce = std::time::Duration::from_secs(3600);
        *lock_or_recover(&server.last_incremental_check, "last_incremental_check") =
            std::time::Instant::now();
        server.ensure_indexed().unwrap();
        assert!(
            crate::storage::queries::get_node_ids_by_name(server.db().conn(), "mid_fn")
                .unwrap()
                .is_empty(),
            "inside the debounce window the no-watcher path must skip the rescan"
        );

        server.timing.incremental_debounce = std::time::Duration::ZERO;
        server.ensure_indexed().unwrap();
        assert!(
            !crate::storage::queries::get_node_ids_by_name(server.db().conn(), "mid_fn")
                .unwrap()
                .is_empty(),
            "past the debounce window the no-watcher path must rescan"
        );
    }

    #[test]
    fn test_drain_watcher_events_ignores_our_own_data_dir_writes() {
        // FRS-3: the payload used to be discarded, so `.code-graph/` WAL and
        // usage.jsonl writes reported "changes" continuously — every tool call
        // paid a full-tree merkle stat and the debounce above was unreachable.
        let project = TempDir::new().unwrap();
        let server = McpServer::new_test_with_project(project.path());
        let idle = TempDir::new().unwrap();
        let (sink_tx, _sink_rx) =
            mpsc::sync_channel(crate::indexer::watcher::WATCHER_CHANNEL_BOUND);
        let fw = FileWatcher::start(idle.path(), sink_tx).expect("watcher must start");
        let (tx, rx) = mpsc::sync_channel(crate::indexer::watcher::WATCHER_CHANNEL_BOUND);
        *lock_or_recover(&server.watcher, "watcher") = Some(WatcherState {
            _watcher: fw,
            receiver: rx,
        });

        for p in [
            ".code-graph/index.db-wal",
            ".code-graph/usage.jsonl",
            ".git/index",
        ] {
            tx.send(WatchEvent::Changed(vec![p.to_string()])).unwrap();
        }
        assert!(
            !server.drain_watcher_events(),
            "self-inflicted .code-graph/.git writes must not count as project changes"
        );

        tx.send(WatchEvent::Changed(vec!["src/a.rs".to_string()]))
            .unwrap();
        assert!(
            server.drain_watcher_events(),
            "a real source change must still register"
        );

        // Mixed batch: a real path alongside ignored ones still counts.
        tx.send(WatchEvent::Changed(vec![
            ".code-graph/usage.jsonl".to_string(),
            "src/b.rs".to_string(),
        ]))
        .unwrap();
        assert!(
            server.drain_watcher_events(),
            "an ignored path must not mask a real one in the same event"
        );
    }

    // ---------------------------------------------------------------------
    // FRS-2: the 5 tools that take no `file_path` argument get result-set
    // freshness, so a query issued right after an Edit doesn't answer with
    // pre-edit line numbers (and says so when it cannot refresh).
    // ---------------------------------------------------------------------

    /// Shut every OTHER freshness path so a test can only pass through the
    /// result-set refresh: no watcher exists, and the no-watcher debounce is
    /// closed. This is the production shape of FRS-2 — a watcher IS active there,
    /// but its event for the edit has not been delivered yet.
    pub(super) fn close_other_freshness_paths(server: &mut McpServer) {
        assert!(
            !server.is_watching(),
            "precondition: no watcher in this test"
        );
        server.timing.incremental_debounce = std::time::Duration::from_secs(3600);
        *lock_or_recover(&server.last_incremental_check, "last_incremental_check") =
            std::time::Instant::now();
    }

    fn ast_search_first_line(server: &McpServer, query: &str) -> (serde_json::Value, Option<i64>) {
        let req = tool_call_json("ast_search", json!({ "query": query }));
        let resp = server.handle_message(&req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        let payload: serde_json::Value = serde_json::from_str(text).unwrap();
        let line = payload["results"][0]["start_line"].as_i64();
        (payload, line)
    }

    /// 2.3b: the first call after an edit classifies the files its result
    /// cites, queues what changed, and answers from the index it has — with a
    /// `freshness` object saying so. The re-index lands on the actor once that
    /// call is out of the way (D1: no tool call ever waits for a write), and
    /// the next call reads the refreshed index and carries no disclosure.
    #[test]
    fn test_result_set_freshness_queues_on_the_first_call_and_answers_fresh_on_the_next() {
        let project = TempDir::new().unwrap();
        let file = project.path().join("a.rs");
        std::fs::write(&file, "fn frs_two_target() {}\n").unwrap();
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        let (_, before) = ast_search_first_line(&server, "frs_two_target");
        assert_eq!(before, Some(1), "precondition: indexed at line 1");

        close_other_freshness_paths(&mut server);
        // Edit pushes the symbol down three lines — exactly the "Edit then ask"
        // sequence that used to be answered from the pre-edit index, silently.
        std::fs::write(&file, "\n\n\nfn frs_two_target() {}\n").unwrap();

        let (payload, queued) = ast_search_first_line(&server, "frs_two_target");
        assert_eq!(
            queued,
            Some(1),
            "the first call answers from the index it has: {payload}"
        );
        assert_eq!(
            payload["freshness"]["reindex_queued"],
            json!(1),
            "{payload}"
        );
        assert!(
            payload["freshness"]["note"]
                .as_str()
                .unwrap_or("")
                .contains("call again"),
            "the note says what to do: {payload}"
        );

        // No second call needed for the write: the actor applies what the first
        // one queued as soon as that call is out of the way.
        assert!(
            server.actor.wait_idle(std::time::Duration::from_secs(10)),
            "the queued file is applied without another call"
        );
        let (payload, after) = ast_search_first_line(&server, "frs_two_target");
        assert_eq!(
            after,
            Some(4),
            "the next call reads the refreshed index: {payload}"
        );
        assert!(
            payload.get("freshness").is_none(),
            "a fresh answer carries no disclosure: {payload}"
        );
    }

    /// 2.3b, the asynchronous form of CON-10: a by-id call never re-indexes in
    /// the call, so it must never cut the CURRENT file at the PRE-EDIT line
    /// numbers either. For a file queued this call it answers from the stored
    /// snapshot (pre-edit line numbers, pre-edit source) and says so; the next
    /// call reads the refreshed index, and its line numbers agree with a by-name
    /// lookup in the same file.
    #[test]
    fn test_get_ast_node_by_id_never_slices_pre_edit_offsets_from_post_edit_bytes() {
        let project = TempDir::new().unwrap();
        let file = project.path().join("con10.rs");
        std::fs::write(&file, "fn con10_target() {}\n").unwrap();
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let removed_id = server
            .db
            .conn()
            .query_row(
                "SELECT id FROM nodes WHERE name = 'con10_target'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        close_other_freshness_paths(&mut server);

        // Ten blank lines inserted ABOVE the symbol: its stored start_line is
        // 1, the live one is further down, and a window cut live at the stored
        // offsets would return padding under the symbol's name.
        std::fs::write(
            &file,
            format!("{}fn con10_target() {{}}\n", "\n".repeat(10)),
        )
        .unwrap();

        let by_id = ast_node_call(&server, json!({"node_id": removed_id, "context_lines": 0}));
        let code = by_id["code_content"].as_str().unwrap_or_default();
        assert!(
            code.contains("con10_target"),
            "the returned source window does not contain the symbol it claims to describe — it \
             was cut from the CURRENT file at PRE-EDIT offsets. code_content was:\n{code}\n\
             full response: {by_id}"
        );
        assert_eq!(
            by_id["start_line"].as_i64(),
            Some(1),
            "the snapshot's line numbers, said to be pre-edit: {by_id}"
        );
        assert_eq!(by_id["freshness"]["reindex_queued"], json!(1), "{by_id}");

        assert!(
            server.actor.wait_idle(std::time::Duration::from_secs(10)),
            "the queued file is applied without another call"
        );
        let by_id = ast_node_call(&server, json!({"node_id": removed_id, "context_lines": 0}));
        let code = by_id["code_content"].as_str().unwrap_or_default();
        assert!(
            code.contains("con10_target"),
            "the returned source window does not contain the symbol it claims to describe; \
             code_content was:\n{code}\nfull response: {by_id}"
        );
        let by_name = ast_node_call(
            &server,
            json!({"symbol_name": "con10_target", "file_path": "con10.rs"}),
        );
        assert_eq!(
            by_id["start_line"], by_name["start_line"],
            "after the refresh the id and the name must agree on where the symbol is: {by_id} vs {by_name}"
        );
        assert!(
            by_id["start_line"].as_i64().unwrap_or(0) > 1,
            "and that is not the pre-edit line any more: {by_id}"
        );
        assert!(by_id.get("freshness").is_none(), "{by_id}");
    }

    /// Helper: one `get_ast_node` call, parsed.
    fn ast_node_call(server: &McpServer, args: serde_json::Value) -> serde_json::Value {
        let resp = server
            .handle_message(&tool_call_json("get_ast_node", args))
            .unwrap()
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    /// Helper: any tool call, parsed — the object the tool returned, with the
    /// `freshness` disclosure the dispatch attached to it.
    fn tool_json(server: &McpServer, tool: &str, args: serde_json::Value) -> serde_json::Value {
        let resp = server
            .handle_message(&tool_call_json(tool, args))
            .unwrap()
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    /// 2.3b: there is no in-call re-index, so there is no in-call renumbering
    /// to disclose either (design S3). What the call does say is that the
    /// node's file was queued; the id stays the caller's, and the next call
    /// reads the refreshed index with it.
    #[test]
    fn test_get_ast_node_by_id_discloses_the_queued_refresh_and_never_renumbers_in_call() {
        let project = TempDir::new().unwrap();
        let file = project.path().join("con10.rs");
        std::fs::write(&file, "fn con10_target() {}\n").unwrap();
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let removed_id = server
            .db
            .conn()
            .query_row(
                "SELECT id FROM nodes WHERE name = 'con10_target'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        close_other_freshness_paths(&mut server);

        // Three lines inserted ABOVE the symbol: stored start_line 1, live 4.
        std::fs::write(&file, "\n\n\nfn con10_target() {}\n").unwrap();

        let by_id = ast_node_call(&server, json!({"node_id": removed_id}));
        assert_eq!(by_id["node_id"], json!(removed_id), "{by_id}");
        assert_eq!(
            by_id["start_line"].as_i64(),
            Some(1),
            "the snapshot's line numbers, said to be pre-edit: {by_id}"
        );
        assert_eq!(by_id["freshness"]["reindex_queued"], json!(1), "{by_id}");
        assert!(
            by_id.get("node_id_renumbered").is_none(),
            "nothing was re-indexed in this call, so nothing was renumbered: {by_id}"
        );

        assert!(
            server.actor.wait_idle(std::time::Duration::from_secs(10)),
            "the queued file is applied without another call"
        );
        let by_id = ast_node_call(&server, json!({"node_id": removed_id}));
        assert_eq!(
            by_id["start_line"].as_i64(),
            Some(4),
            "start_line must reflect the edited file (symbol moved down 3 lines): {by_id}"
        );
        assert_eq!(
            by_id["name"], "con10_target",
            "same id, same symbol: {by_id}"
        );
        assert!(
            by_id.get("node_id_renumbered").is_none(),
            "a fresh file is not re-indexed, so the id is not renumbered: {by_id}"
        );
        assert!(by_id.get("freshness").is_none(), "{by_id}");
    }

    /// 2.3b: a by-id call answers the symbol the id named when it was issued,
    /// read from the stored snapshot — there is no in-call re-index whose
    /// renumbering could make it answer about a different symbol. What the call
    /// does not cover is the NEXT call: once the file is re-indexed without the
    /// symbol, its id may be inherited by another row (SURF-16). That gap is
    /// disclosed rather than resolved (design S3) and is 2.4's subject; this
    /// test pins the first call.
    #[test]
    fn test_get_ast_node_by_id_answers_the_symbol_the_id_named_from_the_snapshot() {
        let project = TempDir::new().unwrap();
        let file = project.path().join("con10.rs");
        std::fs::write(&file, "fn con10_removed() {}\nfn con10_kept() {}\n").unwrap();
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let removed_id = server
            .db
            .conn()
            .query_row(
                "SELECT id FROM nodes WHERE name = 'con10_removed'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();

        close_other_freshness_paths(&mut server);
        // Delete the symbol, so that the id — rowid alias, no AUTOINCREMENT —
        // would be inherited by the next row once the file is re-indexed.
        std::fs::write(&file, "fn con10_kept() {}\n").unwrap();

        let by_id = ast_node_call(&server, json!({"node_id": removed_id}));
        assert_eq!(
            by_id["name"], "con10_removed",
            "a node_id must resolve to the symbol it named when issued: {by_id}"
        );
        assert_eq!(by_id["freshness"]["reindex_queued"], json!(1), "{by_id}");
    }

    /// Helper: one `find_references` call, parsed.
    fn find_refs_call(server: &McpServer, args: serde_json::Value) -> serde_json::Value {
        let resp = server
            .handle_message(&tool_call_json("find_references", args))
            .unwrap()
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    /// 2.3b: no in-call re-index, so no identity re-resolution — the by-id
    /// answer is the symbol the id named when issued, read from the stored
    /// snapshot, and the call queues the file(s) its answer stands on (the
    /// target's through the id, the references' through the result). A
    /// `node_id_renumbered` / `node_id_now` disclosure belongs to the re-run
    /// that no longer happens.
    #[test]
    fn test_find_references_by_id_answers_the_snapshot_and_queues_the_files_behind_it() {
        let project = TempDir::new().unwrap();
        let file = project.path().join("a.rs");
        std::fs::write(
            &file,
            "fn surf16_helper() {}\nfn surf16_main() { surf16_helper(); }\n",
        )
        .unwrap();
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let helper_id = server
            .db
            .conn()
            .query_row(
                "SELECT id FROM nodes WHERE name = 'surf16_helper'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();

        close_other_freshness_paths(&mut server);
        // A line above pushes BOTH functions down: the helper to line 2, the
        // reference inside surf16_main to line 3.
        std::fs::write(
            &file,
            "\nfn surf16_helper() {}\nfn surf16_main() { surf16_helper(); }\n",
        )
        .unwrap();

        let out = tool_json(
            &server,
            "find_references",
            json!({"node_id": helper_id, "include_tests": false}),
        );
        assert_eq!(out["symbol"], "surf16_helper", "{out}");
        let names: Vec<serde_json::Value> = out["references"]
            .as_array()
            .map(|refs| refs.iter().map(|r| r["name"].clone()).collect())
            .unwrap_or_default();
        assert_eq!(names, vec![json!("surf16_main")], "{out}");
        assert_eq!(
            out["references"][0]["start_line"],
            json!(2),
            "the snapshot's line numbers, read before any write: {out}"
        );
        assert!(
            out.get("node_id_renumbered").is_none() && out.get("node_id_now").is_none(),
            "nothing was re-indexed in this call: {out}"
        );
        assert_eq!(
            out["freshness"]["reindex_queued"],
            json!(1),
            "one file stands behind this answer, queued once: {out}"
        );
    }

    /// 2.3b: both files behind a by-id answer — the target's own (through the
    /// id) and the reference's (through the result) — are classified and queued
    /// by the same call, and the answer is the stored snapshot. The old test
    /// survived a synchronous re-run of the result set on top of the refresh;
    /// neither happens in a call any more. What it does not cover is the id
    /// across the apply (rowids are reused — SURF-16); that is disclosed, not
    /// resolved (design S3), and is 2.4's subject.
    #[test]
    fn test_find_references_by_id_queues_the_target_and_reference_files_and_answers_the_snapshot() {
        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(
            project.path().join("z_target.rs"),
            "pub fn surf32_helper() {}\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("a_ref.rs"),
            "fn surf32_caller() { surf32_helper(); }\n",
        )
        .unwrap();
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let helper_id = server
            .db
            .conn()
            .query_row(
                "SELECT id FROM nodes WHERE name = 'surf32_helper'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();

        close_other_freshness_paths(&mut server);
        // Both files change; the target's gains two symbols ABOVE the helper.
        std::fs::write(
            project.path().join("z_target.rs"),
            "pub fn surf32_zeta_a() {}\npub fn surf32_zeta_b() { surf32_helper(); }\nfn surf32_helper() {}\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("a_ref.rs"),
            "\nfn surf32_caller() { surf32_helper(); }\n",
        )
        .unwrap();

        let out = tool_json(
            &server,
            "find_references",
            json!({"node_id": helper_id, "include_tests": false}),
        );
        assert_eq!(out["symbol"], "surf32_helper", "{out}");
        let names: Vec<serde_json::Value> = out["references"]
            .as_array()
            .map(|refs| refs.iter().map(|r| r["name"].clone()).collect())
            .unwrap_or_default();
        assert_eq!(
            names,
            vec![json!("surf32_caller")],
            "the stored snapshot knows nothing of the new zeta_b yet: {out}"
        );
        assert_eq!(
            out["references"][0]["start_line"],
            json!(1),
            "pre-edit line: {out}"
        );
        assert_eq!(
            out["freshness"]["reindex_queued"],
            json!(2),
            "both files behind the answer are queued: {out}"
        );

        // And both really reach the index, with no further call.
        assert!(
            server.actor.wait_idle(std::time::Duration::from_secs(10)),
            "the queued files are applied without another call"
        );
        let mut stmt = server
            .db
            .conn()
            .prepare(
                "SELECT n.name FROM nodes n JOIN files f ON f.id = n.file_id \
                 WHERE f.path LIKE '%z_target.rs' AND n.name != '<module>' ORDER BY n.name",
            )
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(names, ["surf32_helper", "surf32_zeta_a", "surf32_zeta_b"]);
    }

    /// 2.3b: a deleted symbol is still answered, from the stored snapshot, by
    /// the id that named it — the call does not re-index the file, so the id
    /// cannot be inherited mid-answer by the symbol that now owns its row.
    /// Both files the answer stands on are queued and disclosed.
    #[test]
    fn test_result_refresh_answers_the_snapshot_when_the_symbol_is_deleted() {
        let project = TempDir::new().unwrap();
        std::fs::write(
            project.path().join("z_target.rs"),
            "fn gone_helper() {}\nfn gone_local() { gone_helper(); }\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("a_ref.rs"),
            "fn gone_caller() { gone_helper(); }\n",
        )
        .unwrap();
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let gone_id = server
            .db
            .conn()
            .query_row(
                "SELECT id FROM nodes WHERE name = 'gone_helper'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();

        close_other_freshness_paths(&mut server);
        // Delete the symbol from both files.
        std::fs::write(project.path().join("z_target.rs"), "fn gone_local() {}\n").unwrap();
        std::fs::write(project.path().join("a_ref.rs"), "fn gone_caller() {}\n").unwrap();

        let out = tool_json(
            &server,
            "find_references",
            json!({"node_id": gone_id, "include_tests": false}),
        );
        assert_eq!(out["symbol"], "gone_helper", "{out}");
        let names: Vec<serde_json::Value> = out["references"]
            .as_array()
            .map(|refs| refs.iter().map(|r| r["name"].clone()).collect())
            .unwrap_or_default();
        assert_eq!(
            names,
            vec![json!("gone_caller"), json!("gone_local")],
            "{out}"
        );
        assert_eq!(
            out["references"][0]["start_line"],
            json!(1),
            "the snapshot's line numbers: {out}"
        );
        assert_eq!(out["freshness"]["reindex_queued"], json!(2), "{out}");
        assert!(
            out.get("node_id_renumbered").is_none(),
            "nothing was re-indexed in this call: {out}"
        );
    }

    /// SURF-17's MCP half. The envelope is the shared one from
    /// `crate::resolve`, not a fifth hand-written wording — a caller comparing
    /// two tools' verdicts for one symbol must not have to tell a wording
    /// difference from a verdict difference.
    /// SURF-34, round 2: every surface that RENDERS `ambiguity_message` must cap
    /// its own list to match it.
    ///
    /// The message gained "Showing the first 5 of N." and four of the five MCP
    /// sites go through `ambiguity_response`, which caps internally. The fifth —
    /// `get_call_graph` — is hand-rolled because it also carries
    /// `function`/`direction`, and it kept an uncapped `candidates_to_json`. So
    /// the fix turned a truthful envelope into one that announced a cap it had
    /// not applied: seven suggestions under a note claiming five, on the surface
    /// an LLM reads. A pre-ship reviewer caught it on a 7-overload fixture.
    ///
    /// This asserts the INVARIANT rather than the one site: message says N, list
    /// carries min(N, cap), for every tool that answers ambiguity.
    #[test]
    fn every_ambiguity_surface_lists_as_many_definitions_as_its_message_promises() {
        let project = TempDir::new().unwrap();
        let mut src = String::new();
        for i in 0..7 {
            src.push_str(&format!(
                "pub struct S{i};\nimpl S{i} {{ pub fn surf34_dup(&self) {{}} }}\n"
            ));
        }
        std::fs::write(project.path().join("a.rs"), src).unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        let cap = crate::resolve::SUGGESTION_CAP;
        for (tool, args, list_key) in [
            (
                "get_call_graph",
                json!({ "function_name": "surf34_dup", "direction": "callers" }),
                "suggestions",
            ),
            (
                "get_ast_node",
                json!({ "symbol_name": "surf34_dup" }),
                "suggestions",
            ),
            (
                "find_references",
                json!({ "symbol_name": "surf34_dup" }),
                "suggestions",
            ),
        ] {
            let out = server.dispatch_tool(tool, &args).unwrap();
            let err = out["error"].as_str().unwrap_or_default();
            assert!(
                err.contains("7 definitions") || err.contains("7 matches"),
                "{tool}: fixture precondition — the message must report all seven: {out}"
            );
            assert!(
                err.contains("Showing the first 5 of 7"),
                "{tool}: the message must disclose the cap: {out}"
            );
            assert_eq!(
                out[list_key].as_array().map(|a| a.len()),
                Some(cap),
                "{tool}: the list must carry exactly what the message promised: {out}"
            );
        }
    }

    /// The FUZZY arm of `get_call_graph` — "no exact match, here are near
    /// misses" — was the one changed surface with no coverage at all: nothing
    /// under src/ or tests/ matched "No exact match for". It shipped a new cap
    /// AND new wording untested, while the CLI's twin has been capping at five
    /// all along, so the same query answered with a different number of
    /// candidates depending on which surface asked.
    #[test]
    fn the_fuzzy_call_graph_arm_caps_and_discloses_like_its_cli_twin() {
        let project = TempDir::new().unwrap();
        let mut src = String::new();
        for i in 0..7 {
            src.push_str(&format!(
                "pub struct F{i};\nimpl F{i} {{ pub fn surf34_fuzzy_hit(&self) {{}} }}\n"
            ));
        }
        std::fs::write(project.path().join("a.rs"), src).unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        // A partial name: no exact match, seven near misses.
        let out = server
            .dispatch_tool(
                "get_call_graph",
                &json!({ "function_name": "surf34_fuzzy_hi", "direction": "callers" }),
            )
            .unwrap();
        let suggestion = out["suggestion"].as_str().unwrap_or_default();
        assert!(
            suggestion.starts_with("No exact match for"),
            "fixture precondition: this must take the fuzzy arm, not the exact one: {out}"
        );
        assert!(
            suggestion.contains("Showing the first 5 of 7"),
            "the fuzzy arm hides two candidates and must say so, like the CLI's: {out}"
        );
        assert_eq!(
            out["candidates"].as_array().map(|a| a.len()),
            Some(crate::resolve::SUGGESTION_CAP),
            "and cap the list it disclosed: {out}"
        );
    }

    #[test]
    fn test_find_references_same_file_multi_def_uses_the_shared_ambiguity_envelope() {
        let project = TempDir::new().unwrap();
        let file = project.path().join("a.rs");
        std::fs::write(
            &file,
            "pub struct A;\npub struct B;\nimpl A { pub fn surf17_dup(&self) {} }\n\
             impl B { pub fn surf17_dup(&self) {} }\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        let out = find_refs_call(
            &server,
            json!({ "symbol_name": "surf17_dup", "file_path": "a.rs" }),
        );
        assert_eq!(
            out["error"].as_str(),
            Some(
                crate::resolve::ambiguity_message(
                    "surf17_dup",
                    &[
                        queries::NameCandidate {
                            name: "surf17_dup".into(),
                            file_path: "a.rs".into(),
                            node_type: "function".into(),
                            node_id: 0,
                            start_line: 3,
                        },
                        queries::NameCandidate {
                            name: "surf17_dup".into(),
                            file_path: "a.rs".into(),
                            node_type: "function".into(),
                            node_id: 0,
                            start_line: 4,
                        },
                    ],
                    crate::resolve::Surface::Mcp,
                )
                .as_str()
            ),
            "the message must be byte-identical to the shared renderer's: {out}"
        );
        assert_eq!(
            out["suggestions"].as_array().map(|a| a.len()),
            Some(2),
            "both definitions must be offered with their node_ids: {out}"
        );
    }

    /// D#231, end to end: two callers named `new` in one file, on two impls.
    /// tokio's `broadcast.rs` has exactly this (`Waiter::new`, `Recv::new`) and
    /// `find_references` listed one of them.
    #[test]
    fn test_find_references_lists_both_same_named_callers_in_one_file() {
        let project = TempDir::new().unwrap();
        std::fs::write(
            project.path().join("c.rs"),
            "pub struct P;\nimpl P { pub fn d231_make() -> P { P } }\n\
             pub struct A;\nimpl A { pub fn new() -> A { P::d231_make(); A } }\n\
             pub struct B;\nimpl B { pub fn new() -> B { P::d231_make(); B } }\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        let out = find_refs_call(&server, json!({ "symbol_name": "d231_make" }));
        let lines: Vec<u64> = out["references"]
            .as_array()
            .unwrap_or_else(|| panic!("no references array: {out}"))
            .iter()
            .filter_map(|r| r["start_line"].as_u64())
            .collect();
        assert_eq!(lines, vec![4, 6], "A::new and B::new both call it: {out}");
        assert_eq!(out["total_references"], 2, "{out}");
    }

    /// `include_tests: false` hides test callers by the AST flag, not only by
    /// the name/path heuristic. A helper with a descriptive name inside
    /// `#[cfg(test)] mod tests` passed the heuristic and was listed as a
    /// production reference (tokio: `entry` at `linked_list.rs:498`).
    #[test]
    fn test_find_references_without_tests_hides_an_inline_cfg_test_helper() {
        let project = TempDir::new().unwrap();
        std::fs::write(
            project.path().join("b.rs"),
            // The test module comes FIRST, so source order lists the helper
            // before the production caller.
            "pub fn leak_target() {}\n#[cfg(test)]\nmod tests {\n    use super::*;\n    \
             fn checks_leak_target() { leak_target(); }\n}\n\
             pub fn leak_prod_caller() { leak_target(); }\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        // With tests included they still sort after production callers — the
        // truncation window keeps the head — by the same predicate as the filter.
        let all = find_refs_call(&server, json!({ "symbol_name": "leak_target" }));
        let order: Vec<&str> = all["references"]
            .as_array()
            .unwrap_or_else(|| panic!("no references array: {all}"))
            .iter()
            .filter_map(|r| r["name"].as_str())
            .collect();
        assert_eq!(
            order,
            vec!["leak_prod_caller", "checks_leak_target"],
            "{all}"
        );
        let prod = find_refs_call(
            &server,
            json!({ "symbol_name": "leak_target", "include_tests": false }),
        );
        let names: Vec<&str> = prod["references"]
            .as_array()
            .unwrap_or_else(|| panic!("no references array: {prod}"))
            .iter()
            .filter_map(|r| r["name"].as_str())
            .collect();
        assert_eq!(names, vec!["leak_prod_caller"], "{prod}");
        assert_eq!(prod["test_references_filtered"], 1, "{prod}");
    }

    /// D#240 through the MCP entry: naming a file by a path through an
    /// in-project symlink, or by a `./` spelling, indexed it a second time
    /// under that key, and the next by-name lookup answered "Ambiguous
    /// symbol" between the file and its copy.
    #[cfg(unix)]
    #[test]
    fn test_path_args_through_a_symlink_add_no_second_copy_of_a_file() {
        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(
            project.path().join("src/a.rs"),
            "pub fn d240_target() {}\npub fn d240_caller() { d240_target(); }\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(project.path().join("src"), project.path().join("link"))
            .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let files = |server: &McpServer| {
            let mut keys: Vec<String> = queries::get_all_file_hashes(server.db().conn())
                .unwrap()
                .into_keys()
                .collect();
            keys.sort();
            keys
        };
        assert_eq!(files(&server), ["src/a.rs"]);

        // The absolute spelling through the link is what the D#228 review's
        // round 4 found: mapped onto `link/a.rs` under the root, it reached
        // the refresh, where 0.165.1 had answered "not found".
        let root = project.path().to_string_lossy();
        let spellings = [
            "link/a.rs".to_string(),
            "./src/a.rs".to_string(),
            format!("{root}/link/a.rs"),
            format!("{root}/src/./a.rs"),
        ];
        for spelling in &spellings {
            for tool in ["get_ast_node", "find_references"] {
                let req = tool_call_json(
                    tool,
                    json!({ "symbol_name": "d240_target", "file_path": spelling }),
                );
                server.handle_message(&req).unwrap();
                assert_eq!(files(&server), ["src/a.rs"], "{tool} {spelling}");
            }
        }
        let req = tool_call_json("get_ast_node", json!({ "symbol_name": "d240_target" }));
        let result = parse_tool_result(&server.handle_message(&req).unwrap());
        assert!(result.get("error").is_none(), "{result}");
        assert_eq!(result["name"], "d240_target", "{result}");
    }

    /// E2E 2026-10-16 round 2 (verification QA, P0-1/P2-4): once a README
    /// heading stopped counting as ambiguity beside code, `get_ast_node Flask`
    /// answered with the README's `# Flask` (the lowest id of a list that still
    /// held it) and `find_references Flask` still refused over it. Both take
    /// the definition the CLI takes: the class, not the heading or the
    /// constructor beside it.
    #[test]
    fn test_symbol_tools_take_the_code_definition_over_a_heading_or_constructor() {
        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("README.md"), "# Widget\n\nDocs.\n").unwrap();
        std::fs::write(
            project.path().join("src/widget.py"),
            "class Widget:\n    def __init__(self, n):\n        self.n = n\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("src/app.py"),
            "from widget import Widget\n\n\ndef build():\n    return Widget(1)\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("src/Owner.java"),
            "public class Owner {\n  public Owner() {}\n  public int id() { return 1; }\n}\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let call = |tool: &str, args: serde_json::Value| {
            let resp = server
                .handle_message(&tool_call_json(tool, args))
                .unwrap()
                .unwrap();
            serde_json::from_str::<serde_json::Value>(&resp).unwrap()["result"].clone()
        };
        for (name, file, ty) in [
            ("Widget", "src/widget.py", "class"),
            ("Owner", "src/Owner.java", "class"),
        ] {
            let r = call("get_ast_node", json!({"symbol_name": name}));
            assert_ne!(r["isError"], json!(true), "{name}: {r}");
            let node: serde_json::Value =
                serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(node["file_path"], file, "{name}: {node}");
            assert_eq!(node["type"], ty, "{name}: {node}");
        }
        let r = call("find_references", json!({"symbol_name": "Widget"}));
        assert_ne!(r["isError"], json!(true), "{r}");
        assert!(
            r["content"][0]["text"].as_str().unwrap().contains("build"),
            "{r}"
        );
        // Round 3: get_call_graph's fuzzy step listed the class and its
        // constructor as "No exact match for 'Owner'. Did you mean one of these?"
        let r = call("get_call_graph", json!({"function_name": "Owner"}));
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("No exact match"), "{r}");
        assert!(!text.contains("candidates"), "{r}");
    }

    /// A name the project only imports has no call graph, and says so:
    /// `get_call_graph` answered flask `ssl` for `PassList` and `datetime` for
    /// `TagDateTime` (near names, with a note), or "not found in the index" of
    /// a name the index holds. `find_references` keeps answering the import.
    #[test]
    fn test_get_call_graph_on_an_import_only_name_says_it_is_external() {
        let project = TempDir::new().unwrap();
        std::fs::write(
            project.path().join("app.py"),
            "import ssl\nimport datetime\nimport zlib\nfrom ctxvars import _cv_app\n\n\n\
             class TagDateTime:\n    pass\n\n\nclass PassList:\n    pass\n\n\n\
             def use():\n    return zlib.crc32(b'')\n",
        )
        .unwrap();
        // Defined here, as flask's globals.py does, yet held only as the
        // import's external row: whatever the tool answers must not say the
        // name is outside the project (a node for it later is no regression).
        std::fs::write(
            project.path().join("ctxvars.py"),
            "from contextvars import ContextVar\n_cv_app = ContextVar('app')\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let call = |tool: &str, args: serde_json::Value| {
            let resp = server
                .handle_message(&tool_call_json(tool, args))
                .unwrap()
                .unwrap();
            let result =
                serde_json::from_str::<serde_json::Value>(&resp).unwrap()["result"].clone();
            let text = result["content"][0]["text"].as_str().unwrap().to_string();
            (result["isError"].as_bool().unwrap_or(false), text)
        };
        for name in ["datetime", "ssl", "zlib"] {
            let (is_error, text) = call("get_call_graph", json!({"symbol_name": name}));
            assert!(is_error, "{name}: {text}");
            assert_eq!(
                text,
                format!(
                    "Error: Symbol '{name}' has no definition in the index (it holds the name \
                     only as an external name, such as an import), so it has no call graph. \
                     Use find_references to list where it is referenced."
                )
            );
            let (is_error, text) = call("find_references", json!({"symbol_name": name}));
            assert!(!is_error, "{name}: {text}");
            assert!(text.contains("imports"), "{name}: {text}");
        }
        let (_, text) = call("get_call_graph", json!({"symbol_name": "_cv_app"}));
        assert!(!text.contains("outside this project"), "{text}");
    }

    /// D#436(1): a C++ constructor defined out of line in the `.cc` beside its
    /// class's `.h` (leveldb's layout) counted as a second definition of the
    /// class name: `DBImpl`, `Status`, `VersionSet` and 26 more refused on every
    /// surface, `--file` included. Two classes of one name stay ambiguous.
    #[test]
    fn test_a_cpp_class_with_its_constructor_in_another_file_is_the_class() {
        let project = TempDir::new().unwrap();
        let write = |path: &str, src: &str| {
            let full = project.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, src).unwrap();
        };
        write(
            "db/db_impl.h",
            "class DBImpl {\n public:\n  DBImpl();\n  void Write();\n};\n",
        );
        write(
            "db/db_impl.cc",
            "#include \"db/db_impl.h\"\nDBImpl::DBImpl() {}\nvoid DBImpl::Write() {}\n",
        );
        write(
            "db/open.cc",
            "#include \"db/db_impl.h\"\nvoid Open() {\n  DBImpl* d = new DBImpl();\n  d->Write();\n}\n",
        );
        write(
            "a/state.h",
            "namespace a {\nclass State {\n public:\n  State();\n};\n}\n",
        );
        write("a/state.cc", "namespace a {\nState::State() {}\n}\n");
        write(
            "b/state.h",
            "namespace b {\nclass State {\n public:\n  int n;\n};\n}\n",
        );
        // A `T::T` whose class is not indexed does not yield to a class of
        // another language that happens to share the name (review round 1).
        write("src/config.cc", "Config::Config() {}\n");
        write("tools/config_tool.py", "class Config:\n    pass\n");
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let answer = |tool: &str, args: serde_json::Value| {
            let resp = server
                .handle_message(&tool_call_json(tool, args.clone()))
                .unwrap()
                .unwrap();
            let result =
                serde_json::from_str::<serde_json::Value>(&resp).unwrap()["result"].clone();
            let text = result["content"][0]["text"].as_str().unwrap().to_string();
            assert!(
                !result["isError"].as_bool().unwrap_or(false),
                "{tool} {args}: {text}"
            );
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };
        let out = answer("get_ast_node", json!({"symbol_name": "DBImpl"}));
        assert_eq!(out["type"], "class", "{out}");
        assert_eq!(out["file_path"], "db/db_impl.h", "{out}");
        for tool in ["find_references", "get_call_graph"] {
            let out = answer(tool, json!({"symbol_name": "DBImpl"}));
            assert!(out.get("error").is_none(), "{tool}: {out}");
        }
        for (tool, name) in [
            ("get_ast_node", "State"),
            ("find_references", "State"),
            ("get_call_graph", "State"),
            ("get_ast_node", "Config"),
            ("find_references", "Config"),
            ("get_call_graph", "Config"),
        ] {
            let out = answer(tool, json!({"symbol_name": name}));
            let error = out["error"].as_str().unwrap_or_default();
            assert!(
                error.starts_with(&format!("Ambiguous symbol '{name}': 2 matches")),
                "{tool} {name}: {out}"
            );
        }
    }

    /// E2E 2026-10-16 round 2: get_ast_node's impact counted pruned edges into
    /// its deepest (third) layer of callers, whose callers lie past the depth at
    /// any floor — same overcount as `cmd_impact`.
    #[test]
    fn test_impact_summary_counts_no_excluded_callers_past_its_depth() {
        let project = TempDir::new().unwrap();
        let w = |name: &str, body: &str| std::fs::write(project.path().join(name), body).unwrap();
        w("core.py", "def uniq_target():\n    return 1\n");
        w(
            "c1.py",
            "from core import uniq_target\n\ndef c1():\n    return uniq_target()\n",
        );
        w("c2.py", "from c1 import c1\n\ndef c2():\n    return c1()\n");
        w("a.py", "from c2 import c2\n\ndef amb():\n    return c2()\n");
        w("a2.py", "def amb():\n    return 2\n");
        // An ambiguous call into `amb`, which sits at depth 3: past the depth.
        w("b.py", "def caller_b():\n    return amb()\n");
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let req = tool_call_json(
            "get_ast_node",
            json!({ "symbol_name": "uniq_target", "include_impact": true }),
        );
        let result = parse_tool_result(&server.handle_message(&req).unwrap());
        let impact = &result["impact"];
        assert_eq!(
            impact["transitive_callers"], 2,
            "c2 and amb within depth 3: {result}"
        );
        assert!(
            impact.get("ambiguous_callers_excluded").is_none(),
            "caller_b is past the depth; nothing within it was excluded: {result}"
        );
    }

    /// D#426 (4): get_ast_node by node_id seeded its impact by name + file, so
    /// it counted every same-named definition in that file. leveldb's five
    /// `Slice` constructors reported 520 excluded edges each where
    /// `impact --node-id` reported 104.
    #[test]
    fn test_impact_summary_of_a_node_id_counts_that_node_only() {
        let project = TempDir::new().unwrap();
        let w = |name: &str, body: &str| std::fs::write(project.path().join(name), body).unwrap();
        w(
            "Cargo.toml",
            "[package]\nname = \"fx\"\nversion = \"0.1.0\"\n",
        );
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        w(
            "src/main.rs",
            "mod a;\nmod b;\nfn main() {\n    let x = plat();\n    println!(\"{}\", x);\n}\n",
        );
        // cfg twins: two `plat` definitions in one file, plus one elsewhere, so
        // main's bare `plat()` is an ambiguous edge into each of the three.
        w(
            "src/a.rs",
            "#[cfg(unix)]\npub fn plat() -> i32 { 1 }\n#[cfg(not(unix))]\npub fn plat() -> i32 { 2 }\n",
        );
        w("src/b.rs", "pub fn plat() -> i32 { 3 }\n");
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let twins: Vec<i64> = queries::get_nodes_by_name(server.db.conn(), "plat")
            .unwrap()
            .into_iter()
            .filter(|n| {
                queries::get_file_path(server.db.conn(), n.file_id)
                    .unwrap()
                    .as_deref()
                    == Some("src/a.rs")
            })
            .map(|n| n.id)
            .collect();
        assert_eq!(twins.len(), 2, "{twins:?}");
        for id in twins {
            let req = tool_call_json(
                "get_ast_node",
                json!({ "node_id": id, "include_impact": true }),
            );
            let result = parse_tool_result(&server.handle_message(&req).unwrap());
            assert_eq!(
                result["impact"]["ambiguous_callers_excluded"], 1,
                "one ambiguous edge into node {id}, not one per twin: {result}"
            );
        }
    }

    /// D#426 (4), the other side: by name, a class's impact still takes its
    /// same-named constructors, as `impact Slice` does (3 here). Seeding every
    /// path by node dropped leveldb's `get_ast_node Slice` from 624 to 104.
    #[test]
    fn test_impact_summary_by_name_keeps_the_same_named_constructors() {
        let project = TempDir::new().unwrap();
        let w = |name: &str, body: &str| std::fs::write(project.path().join(name), body).unwrap();
        w(
            "slice.h",
            "class Slice {\n public:\n  Slice() {}\n  Slice(const char* s) {}\n};\n",
        );
        // `Slice("x")` is an ambiguous call edge into the class and both
        // constructors.
        w(
            "use.cc",
            "#include \"slice.h\"\n\nint Use() {\n  Slice s = Slice(\"x\");\n  return 0;\n}\n",
        );
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let excluded = |args: serde_json::Value| {
            let req = tool_call_json("get_ast_node", args);
            let result = parse_tool_result(&server.handle_message(&req).unwrap());
            (
                result["type"].clone(),
                result["impact"]["ambiguous_callers_excluded"].clone(),
            )
        };
        assert_eq!(
            excluded(json!({ "symbol_name": "Slice", "include_impact": true })),
            (json!("class"), json!(3))
        );
        for n in queries::get_nodes_by_name(server.db.conn(), "Slice").unwrap() {
            if n.node_type == "method" {
                assert_eq!(
                    excluded(json!({ "node_id": n.id, "include_impact": true })),
                    (json!("method"), json!(1)),
                    "constructor {}",
                    n.id
                );
            }
        }
    }

    /// E2E 2026-10-16 round 4: a `::` name in a file added since the last index
    /// was mapped to `.` before the tool indexed that file, so the first
    /// `get_ast_node Zed::Gadgetron` said "Symbol 'Zed.Gadgetron' not found"
    /// and the second found it; 0.170.1 found it the first time.
    #[test]
    fn test_a_colon_colon_name_in_a_new_file_is_found_the_first_time() {
        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join("lib")).unwrap();
        std::fs::write(
            project.path().join("lib/old.rb"),
            "class Old
  def run
    1
  end
end
",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        std::fs::write(
            project.path().join("lib/new2.rb"),
            "class Zed::Gadgetron
  def spin
    2
  end
end
",
        )
        .unwrap();
        let req = tool_call_json("get_ast_node", json!({"symbol_name": "Zed::Gadgetron"}));
        let resp = server.handle_message(&req).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_ne!(v["result"]["isError"], json!(true), "{v}");
        let text = v["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("lib/new2.rb"), "{text}");
    }

    /// D#432 (8): `skip_indexing` holds for a `::` name too. The step above
    /// that indexes a new file before mapping `::` is skipped with it, so the
    /// file stays out of the index; dropping that check survived every test.
    #[test]
    fn test_skip_indexing_holds_for_a_colon_colon_name() {
        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join("lib")).unwrap();
        std::fs::write(
            project.path().join("lib/old.rb"),
            "class Old\n  def run\n    1\n  end\nend\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        std::fs::write(
            project.path().join("lib/new2.rb"),
            "class Zed::Gadgetron\n  def spin\n    2\n  end\nend\n",
        )
        .unwrap();
        let indexed = || -> i64 {
            server
                .db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM files WHERE path = 'lib/new2.rb'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let call = |args: serde_json::Value| {
            let resp = server
                .handle_message(&tool_call_json("get_ast_node", args))
                .unwrap()
                .unwrap();
            serde_json::from_str::<serde_json::Value>(&resp).unwrap()["result"].clone()
        };
        let skipped = call(json!({"symbol_name": "Zed::Gadgetron", "skip_indexing": true}));
        assert_eq!(skipped["isError"], json!(true), "{skipped}");
        assert_eq!(
            indexed(),
            0,
            "skip_indexing must leave the new file unindexed"
        );
        // Control: without it the file is indexed and the name found.
        let found = call(json!({"symbol_name": "Zed::Gadgetron"}));
        assert_ne!(found["isError"], json!(true), "{found}");
        assert_eq!(indexed(), 1);
    }

    /// E2E 2026-10-16: `Type::method` — how Rust and C++ spell a member, and how
    /// a model writes it — was "not found" where `Type.method` answered. Every
    /// tool taking a symbol must answer both spellings identically.
    #[test]
    fn test_symbol_args_accept_the_colon_colon_spelling() {
        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(
            project.path().join("src/db.rs"),
            "pub struct Database;\nimpl Database {\n    pub fn open() -> Database { Database }\n}\n\n\
             pub fn boot() -> Database {\n    Database::open()\n}\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        for (tool, key, extra) in [
            ("get_ast_node", "symbol_name", json!({})),
            (
                "get_call_graph",
                "symbol_name",
                json!({"direction": "callers"}),
            ),
            (
                "get_call_graph",
                "function_name",
                json!({"direction": "callers"}),
            ),
            ("find_references", "symbol_name", json!({})),
        ] {
            let call = |spelling: &str| {
                let mut args = extra.clone();
                args[key] = json!(spelling);
                let resp = server
                    .handle_message(&tool_call_json(tool, args))
                    .unwrap()
                    .unwrap();
                let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
                parsed["result"].clone()
            };
            let dotted = call("Database.open");
            assert_ne!(dotted["isError"], json!(true), "control {tool}: {dotted}");
            let colons = call("Database::open");
            assert_eq!(colons, dotted, "{tool} {key}: `::` must answer as `.` does");
        }

        // A `::` spelling the index stores (Ruby `class Acme::Widget`) is kept.
        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join("lib")).unwrap();
        std::fs::write(
            project.path().join("lib/t.rb"),
            "class Acme::Widget\n  def render\n    1\n  end\nend\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let resp = server
            .handle_message(&tool_call_json(
                "get_ast_node",
                json!({"symbol_name": "Acme::Widget"}),
            ))
            .unwrap()
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_ne!(parsed["result"]["isError"], json!(true), "{parsed}");
    }

    /// D#426 (7): `DBImpl::Write ` with a trailing space missed every exact
    /// lookup, and get_call_graph and find_references answered through the
    /// fuzzy step for leveldb's out-of-line `struct DBImpl::Writer`, the one
    /// name within edit distance. Whitespace around a name is not part of it.
    #[test]
    fn test_symbol_args_answer_without_the_whitespace_around_them() {
        let project = TempDir::new().unwrap();
        let w = |name: &str, body: &str| std::fs::write(project.path().join(name), body).unwrap();
        w(
            "db.h",
            "class DBImpl {\n public:\n  int Write(int x);\n private:\n  struct Writer;\n};\n",
        );
        w(
            "db.cc",
            "#include \"db.h\"\n\nstruct DBImpl::Writer {\n  int n;\n};\n\n\
             int DBImpl::Write(int x) { return x; }\n\nint Put(DBImpl* d) { return d->Write(1); }\n",
        );
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        for (tool, key) in [
            ("get_ast_node", "symbol_name"),
            ("get_call_graph", "symbol_name"),
            ("get_call_graph", "function_name"),
            ("find_references", "symbol_name"),
            ("find_similar_code", "symbol_name"),
        ] {
            let call = |spelling: &str| {
                let resp = server
                    .handle_message(&tool_call_json(tool, json!({ key: spelling })))
                    .unwrap()
                    .unwrap();
                serde_json::from_str::<serde_json::Value>(&resp).unwrap()["result"].clone()
            };
            let control = call("DBImpl::Write");
            if tool != "find_similar_code" {
                assert_ne!(control["isError"], json!(true), "control {tool}: {control}");
            }
            for padded in ["DBImpl::Write ", " DBImpl::Write", "\tDBImpl::Write\n"] {
                assert_eq!(
                    call(padded),
                    control,
                    "{tool} {key} {padded:?} must answer as `DBImpl::Write` does"
                );
            }
            // A name without `::` too (trimming only `::` names survived).
            let plain = call("Put");
            for padded in ["Put ", " Put", "\tPut\n"] {
                assert_eq!(call(padded), plain, "{tool} {key} {padded:?}");
            }
        }
    }

    /// D#431: when the fuzzy step finds one close name, get_call_graph and
    /// find_references answer for it, and said nothing about the switch:
    /// flask's `Flask.route` answered for `FlaskGroup`. CLI `callgraph` prints
    /// "Resolved 'X' → 'Y'" for the same input, and the note says what it says:
    /// the step also runs on a name defined only in test files, so "no exact
    /// match" was false there (0.171.3 pre-tag review).
    #[test]
    fn test_a_fuzzy_answer_says_which_symbol_it_answers_for() {
        let project = TempDir::new().unwrap();
        std::fs::write(
            project.path().join("auth.py"),
            "def validate_token(t):\n    return t\n\n\ndef login(t):\n    return validate_token(t)\n",
        )
        .unwrap();
        std::fs::create_dir_all(project.path().join("tests")).unwrap();
        std::fs::write(
            project.path().join("tests/test_auth.py"),
            "def validate(t):\n    return t\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let call = |tool: &str, args: serde_json::Value| {
            parse_tool_result(&server.handle_message(&tool_call_json(tool, args)).unwrap())
        };
        for (tool, key, name_key) in [
            ("get_call_graph", "symbol_name", "function"),
            ("get_call_graph", "function_name", "function"),
            ("find_references", "symbol_name", "symbol"),
        ] {
            // A typo, a prefix, and a dotted name only edit distance reaches.
            for typed in ["validate_tokn", "validate_to", "X.validate_token"] {
                let out = call(tool, json!({ key: typed }));
                assert_eq!(out[name_key], "validate_token", "{tool} {typed}: {out}");
                assert_eq!(
                    out["note"],
                    format!("Resolved '{typed}' → 'validate_token'."),
                    "{tool} {key} {typed}: {out}"
                );
            }
            // A name defined only in a test file is that name, not a switch
            // (D#440). find_references refuses it as it refuses any name only
            // tests define: `test_an_exact_definition_is_answered_not_a_near_name`.
            if tool == "get_call_graph" {
                let out = call(tool, json!({ key: "validate" }));
                assert_eq!(out[name_key], "validate", "{tool} {key}: {out}");
                assert!(out.get("note").is_none(), "{tool} {key}: {out}");
            }
            let exact = call(tool, json!({ key: "validate_token" }));
            assert_eq!(exact[name_key], "validate_token", "{tool}: {exact}");
            assert!(exact.get("note").is_none(), "{tool}: {exact}");
        }
        // With a file_path that holds the definition it resolves to.
        let out = call(
            "get_call_graph",
            json!({"symbol_name": "validate_tokn", "file_path": "auth.py"}),
        );
        assert_eq!(out["function"], "validate_token", "{out}");
        assert_eq!(
            out["note"], "Resolved 'validate_tokn' → 'validate_token'.",
            "{out}"
        );
    }

    /// D#440: the fuzzy step is for a name nothing is called, and it ran over
    /// two kinds of exact definition. A name only test files define: flask
    /// `after` answered for `after_request`. An exact qualified name with no
    /// edge in the asked direction: leveldb `Block.size` callees answered for
    /// the heading `Block size`, where CLI `callgraph` skips the step.
    #[test]
    fn test_an_exact_definition_is_answered_not_a_near_name() {
        let project = TempDir::new().unwrap();
        std::fs::write(
            project.path().join("app.py"),
            "import test_support\n\n\ndef after_request(f):\n    return f\n\n\nclass Block:\n    def size(self):\n        return 1\n",
        )
        .unwrap();
        std::fs::create_dir_all(project.path().join("tests")).unwrap();
        std::fs::write(
            project.path().join("tests/test_app.py"),
            "def after(r):\n    return r\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("tests/conftest.py"),
            "def test_support():\n    return 1\n",
        )
        .unwrap();
        std::fs::create_dir_all(project.path().join("doc")).unwrap();
        std::fs::write(
            project.path().join("doc/index.md"),
            "# Index\n\n## Block size\n\nText.\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let call = |tool: &str, args: serde_json::Value| {
            let resp = server
                .handle_message(&tool_call_json(tool, args))
                .unwrap()
                .unwrap();
            let result =
                serde_json::from_str::<serde_json::Value>(&resp).unwrap()["result"].clone();
            let text = result["content"][0]["text"].as_str().unwrap().to_string();
            (result["isError"].as_bool().unwrap_or(false), text)
        };
        let answer = |tool: &str, args: serde_json::Value| {
            let (is_error, text) = call(tool, args.clone());
            assert!(!is_error, "{tool} {args}: {text}");
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };
        for direction in ["both", "callers", "callees"] {
            for typed in ["after", "Block.size"] {
                let out = answer(
                    "get_call_graph",
                    json!({"symbol_name": typed, "direction": direction}),
                );
                assert_eq!(out["function"], typed, "{direction}: {out}");
                assert!(out.get("note").is_none(), "{direction}: {out}");
            }
        }
        // find_references gives the answer it gives any name only test files
        // define, whatever else is named like it: that definition (D#446).
        let out = answer("find_references", json!({"symbol_name": "after"}));
        assert_eq!(out["symbol"], "after", "{out}");
        assert!(out.get("note").is_none(), "{out}");
        // Beside an `<external>` import of the same name, that answer is the
        // import's references, as 0.171.3 gave: the test-path refusal named
        // `<external>` a test path (pre-tag review).
        let out = answer("find_references", json!({"symbol_name": "test_support"}));
        assert_eq!(out["by_relation"], json!({"imports": 1}), "{out}");
        // A name nothing is called still gets the near match, and says so,
        // whether or not test code is among its near rows.
        for (tool, key) in [
            ("get_call_graph", "function"),
            ("find_references", "symbol"),
        ] {
            for typed in ["after_req", "afte"] {
                let out = answer(tool, json!({"symbol_name": typed}));
                assert_eq!(out[key], "after_request", "{tool} {typed}: {out}");
                assert_eq!(
                    out["note"],
                    format!("Resolved '{typed}' → 'after_request'."),
                    "{tool} {typed}: {out}"
                );
            }
        }
    }

    /// The MCP tools pick a symbol by the rules CLI `callgraph` / `refs` pick
    /// it by (`resolve::select_symbol`), where each had its own:
    /// - D#435: a dotted name nothing is qualified-named answers for its last
    ///   part, as the CLI does and 0.152.0 said; MCP ran the fuzzy step over
    ///   the whole string (flask `Flask.route` → `FlaskGroup`) or said not found.
    /// - D#447: two test-code definitions of one qualified name are ambiguous;
    ///   `get_call_graph` merged them.
    /// - D#445: `find_references` judged exact names on the fuzzy query's first
    ///   10 rows: 12 definitions read as 10, and a name production defines
    ///   beyond 10 test rows read as test-only.
    #[test]
    fn test_mcp_selects_the_symbol_the_cli_selects() {
        let project = TempDir::new().unwrap();
        let write = |path: &str, src: &str| {
            let full = project.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, src).unwrap();
        };
        write(
            "app.py",
            "import json\nimport xml.etree.ElementTree\n\n\nclass Widget:\n    def spin(self):\n        return zap()\n\n\n\
             def zap():\n    return 1\n\n\ndef caller():\n    return zap()\n\n\n\
             def json_dump(v):\n    return json.dumps(v)\n",
        );
        // `## Widget.zap` yields to the code `zap` names (review round 2).
        write(
            "README.md",
            "# Guide\n\n## 1. Scan\n\nText.\n\n## Widget.zap\n\nText.\n",
        );
        write(
            "tests/test_views.py",
            "class Index:\n    def get(self):\n        return 1\n",
        );
        write(
            "tests/test_more.py",
            "class Index:\n    def get(self):\n        return 2\n",
        );
        for i in 0..11 {
            write(
                &format!("tests/a{i:02}.py"),
                "def run_job():\n    return 0\n\n\ndef job_once():\n    return 0\n",
            );
        }
        // Indexed after `tests/`, so beyond the fuzzy query's 10 rows.
        write(
            "worker/z1.py",
            "def run_job():\n    return 1\n\n\ndef job_once():\n    return 1\n",
        );
        write("worker/z2.py", "def run_job():\n    return 2\n");
        for i in 0..12 {
            write(
                &format!("src/p{i:02}.py"),
                "def append_row():\n    return 0\n",
            );
        }
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let rows = queries::find_functions_by_fuzzy_name(server.db.conn(), "run_job").unwrap();
        assert!(
            rows.iter()
                .all(|c| crate::domain::is_test_symbol(&c.name, &c.file_path)),
            "precondition: the fuzzy rows are all test code, got {:?}",
            rows.iter().map(|c| &c.file_path).collect::<Vec<_>>()
        );
        let call = |tool: &str, args: serde_json::Value| {
            let resp = server
                .handle_message(&tool_call_json(tool, args))
                .unwrap()
                .unwrap();
            let result =
                serde_json::from_str::<serde_json::Value>(&resp).unwrap()["result"].clone();
            let text = result["content"][0]["text"].as_str().unwrap().to_string();
            (result["isError"].as_bool().unwrap_or(false), text)
        };
        let answer = |tool: &str, args: serde_json::Value| {
            let (is_error, text) = call(tool, args.clone());
            assert!(!is_error, "{tool} {args}: {text}");
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };

        // D#435: answered for `zap`, and saying so.
        let note = "Resolved 'Widget.zap' → 'zap'.";
        for direction in ["both", "callers", "callees"] {
            let out = answer(
                "get_call_graph",
                json!({"symbol_name": "Widget.zap", "direction": direction}),
            );
            assert_eq!(out["function"], "zap", "{direction}: {out}");
            assert_eq!(out["note"], note, "{direction}: {out}");
        }
        let out = answer("find_references", json!({"symbol_name": "Widget.zap"}));
        assert_eq!(out["symbol"], "zap", "{out}");
        assert_eq!(out["note"], note, "{out}");
        assert_eq!(out["by_relation"], json!({"calls": 2}), "{out}");
        let out = answer("get_ast_node", json!({"symbol_name": "Widget.zap"}));
        assert_eq!(out["name"], "zap", "{out}");
        assert_eq!(out["note"], note, "{out}");
        // With a file_path the dotted name is a miss in that file, as on the
        // CLI and `find_references`; `get_call_graph` said "not found in the
        // index".
        for tool in ["get_call_graph", "find_references"] {
            let (is_error, text) = call(
                tool,
                json!({"symbol_name": "Widget.zap", "file_path": "app.py"}),
            );
            assert!(is_error, "{tool}: {text}");
            assert_eq!(
                text,
                "Error: Symbol 'Widget.zap' not found in file 'app.py'. Defined in: README.md",
                "{tool}"
            );
        }
        // An exact qualified name is its own answer, with nothing to say.
        let out = answer(
            "get_call_graph",
            json!({"symbol_name": "Widget.spin", "direction": "callees"}),
        );
        assert_eq!(out["function"], "Widget.spin", "{out}");
        assert!(out.get("note").is_none(), "{out}");

        // D#447: two test-code `Index.get`s are two symbols on every tool.
        for direction in ["both", "callers", "callees"] {
            let out = answer(
                "get_call_graph",
                json!({"symbol_name": "Index.get", "direction": direction}),
            );
            assert!(
                out["error"]
                    .as_str()
                    .is_some_and(|e| e.starts_with("Ambiguous symbol 'Index.get': 2 matches")),
                "{direction}: {out}"
            );
        }
        for tool in ["find_references", "get_ast_node"] {
            let out = answer(tool, json!({"symbol_name": "Index.get"}));
            assert!(
                out["error"]
                    .as_str()
                    .is_some_and(|e| e.starts_with("Ambiguous symbol 'Index.get': 2 matches")),
                "{tool}: {out}"
            );
        }

        // D#445: every definition counts, not the fuzzy query's first 10 rows.
        for (typed, n) in [("run_job", 2), ("append_row", 12)] {
            let out = answer("find_references", json!({"symbol_name": typed}));
            assert!(
                out["error"]
                    .as_str()
                    .is_some_and(|e| e.starts_with(&format!(
                        "Ambiguous symbol '{typed}': {n} matches in different files"
                    ))),
                "{typed}: {out}"
            );
        }
        // One production definition beyond 10 test rows is the answer, not
        // "all in test/bench paths".
        let out = answer("find_references", json!({"symbol_name": "job_once"}));
        assert_eq!(out["symbol"], "job_once", "{out}");
        assert!(out.get("note").is_none(), "{out}");
        // A name only an import binds is that import, not a near definition.
        let out = answer("find_references", json!({"symbol_name": "json"}));
        assert_eq!(out["symbol"], "json", "{out}");
        assert_eq!(out["by_relation"], json!({"imports": 1}), "{out}");
        assert!(out.get("note").is_none(), "{out}");
        // Reached as a dotted name's last part, it says so.
        let out = answer("find_references", json!({"symbol_name": "codec.json"}));
        assert_eq!(out["symbol"], "json", "{out}");
        assert_eq!(out["note"], "Resolved 'codec.json' → 'json'.", "{out}");
        // A dotted name a node has is that node, not its last part: a dotted
        // import (flask `click.core` answered for `copy`) and a heading.
        let out = answer(
            "find_references",
            json!({"symbol_name": "xml.etree.ElementTree"}),
        );
        assert_eq!(out["symbol"], "xml.etree.ElementTree", "{out}");
        assert_eq!(out["by_relation"], json!({"imports": 1}), "{out}");
        assert!(out.get("note").is_none(), "{out}");
        let out = answer("get_ast_node", json!({"symbol_name": "1. Scan"}));
        assert_eq!(out["name"], "1. Scan", "{out}");
        let out = answer(
            "get_call_graph",
            json!({"symbol_name": "1. Scan", "file_path": "README.md"}),
        );
        assert_eq!(out["function"], "1. Scan", "{out}");
        assert!(out.get("error").is_none(), "{out}");
        // An import is in no file: with one, the name is a miss there, as
        // it was before a node's name was kept (review round 2).
        let (is_error, text) = call(
            "get_call_graph",
            json!({"symbol_name": "xml.etree.ElementTree", "file_path": "app.py"}),
        );
        assert!(is_error, "{text}");
        assert_eq!(
            text,
            "Error: Symbol 'xml.etree.ElementTree' not found in file 'app.py'."
        );
    }

    /// D#435: a C++ nested type typed with dots is that type. Its stored
    /// spelling is `Table::Rep`, so `Table.Rep` named no definition, and the
    /// dotted fallback answered for its last part: the one `Rep` the ambiguity
    /// check counts, `TableBuilder::Rep`'s constructor. 0.171.4 reached the
    /// type through the fuzzy step's edit distance.
    #[test]
    fn test_a_nested_type_typed_with_dots_is_that_type() {
        let project = TempDir::new().unwrap();
        for (path, src) in [
            (
                "table/block.h",
                "class Block {\n public:\n  class Iter;\n};\n",
            ),
            (
                "table/block.cc",
                "class Block::Iter {\n public:\n  void Seek() {}\n};\n",
            ),
            ("table/table.cc", "struct Table::Rep {\n  ~Rep() {}\n};\n"),
            (
                "table/table_builder.cc",
                "struct TableBuilder::Rep {\n  Rep() {}\n};\n",
            ),
            (
                "util/cache_test.cc",
                "class CacheTest {\n public:\n  void Erase(int k);\n};\n\
                 void CacheTest::Erase(int k) {}\n\
                 TEST(CacheTest, Erase) {\n  CacheTest t;\n  t.Erase(1);\n}\n",
            ),
        ] {
            let full = project.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, src).unwrap();
        }
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        let answer = |tool: &str, args: serde_json::Value| {
            let resp = server
                .handle_message(&tool_call_json(tool, args.clone()))
                .unwrap()
                .unwrap();
            let result =
                serde_json::from_str::<serde_json::Value>(&resp).unwrap()["result"].clone();
            let text = result["content"][0]["text"].as_str().unwrap().to_string();
            assert!(
                !result["isError"].as_bool().unwrap_or(false),
                "{tool} {args}: {text}"
            );
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };
        for typed in ["Table.Rep", "Table::Rep"] {
            let out = answer("get_ast_node", json!({"symbol_name": typed}));
            assert_eq!(out["qualified_name"], "Table::Rep", "{typed}: {out}");
            assert_eq!(out["file_path"], "table/table.cc", "{typed}: {out}");
            assert!(out.get("note").is_none(), "{typed}: {out}");
        }
        let out = answer(
            "get_call_graph",
            json!({"symbol_name": "Block.Iter", "direction": "callees"}),
        );
        assert_eq!(out["function"], "Block::Iter", "{out}");
        assert!(out.get("note").is_none(), "{out}");
        for typed in ["Block.Iter.Seek", "Block::Iter::Seek"] {
            let out = answer("get_ast_node", json!({"symbol_name": typed}));
            assert_eq!(out["qualified_name"], "Block::Iter.Seek", "{typed}: {out}");
        }
        // A gtest case and the method it is named after share a qualified
        // name: `get_call_graph` refuses, where answering seeded both and
        // merged them (review round 2).
        let out = answer(
            "get_call_graph",
            json!({"symbol_name": "CacheTest.Erase", "direction": "callees"}),
        );
        assert!(
            out["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("Ambiguous symbol 'CacheTest.Erase'")),
            "{out}"
        );
    }

    /// D#446: a name only test code defines is answered by `find_references`
    /// and `get_ast_node`, as `get_call_graph` and CLI `refs` answer it.
    /// `find_references` refused it ("all N match(es) are in test/bench
    /// paths", also for a `test_`-named function in `src/`) and
    /// `get_ast_node` said not found. Several test definitions are ambiguous,
    /// not merged as CLI `refs` merges them.
    #[test]
    fn test_a_name_only_test_code_defines_is_answered() {
        let project = TempDir::new().unwrap();
        let write = |path: &str, src: &str| {
            let full = project.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, src).unwrap();
        };
        write(
            "app.py",
            "import test_support\n\n\ndef ping():\n    return test_connection()\n",
        );
        write(
            "src/util.py",
            "def test_connection():\n    return 1\n\n\n\
             class Job:\n    def test_step(self):\n        return 1\n",
        );
        write(
            "tests/test_job.py",
            "class Job:\n    def test_step(self):\n        return 2\n",
        );
        write(
            "tests/test_app.py",
            "def make_client():\n    return 1\n\n\ndef make_fixture():\n    return 2\n\n\n\
             def test_one():\n    return make_client()\n",
        );
        write("tests/test_a.py", "def shared_helper():\n    return 1\n");
        write("tests/test_b.py", "def shared_helper():\n    return 2\n");
        write(
            "tests/test_views.py",
            "class IndexView:\n    def fetch_page(self):\n        return 1\n\n\n\
             class ListView:\n    def fetch_page(self):\n        return 2\n",
        );
        write("tests/conftest.py", "def test_support():\n    return 1\n");
        // A heading yields to code it names, as among production definitions;
        // a heading alone is the answer.
        write(
            "tests/README.md",
            "# Tests\n\n## make_fixture\n\nText.\n\n## Fixture setup\n\nText.\n",
        );
        // A test class's constructor yields to the class.
        write(
            "tests/FooTest.java",
            "class FooTest {\n    FooTest() {}\n    void check() {}\n}\n",
        );
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        // The test tier holds test code only, whatever its callers check first.
        assert!(
            crate::resolve::test_code_definitions(server.db.conn(), "ping")
                .unwrap()
                .is_empty()
        );
        let answer = |tool: &str, args: serde_json::Value| {
            let resp = server
                .handle_message(&tool_call_json(tool, args.clone()))
                .unwrap()
                .unwrap();
            let result =
                serde_json::from_str::<serde_json::Value>(&resp).unwrap()["result"].clone();
            let text = result["content"][0]["text"].as_str().unwrap().to_string();
            assert!(
                !result["isError"].as_bool().unwrap_or(false),
                "{tool} {args}: {text}"
            );
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };

        // One definition: that definition, with every reference to it.
        for (typed, file, calls) in [
            ("make_client", "tests/test_app.py", 1),
            (" make_client ", "tests/test_app.py", 1),
            ("test_connection", "src/util.py", 1),
            ("make_fixture", "tests/test_app.py", 0),
            ("FooTest", "tests/FooTest.java", 0),
        ] {
            let out = answer("get_ast_node", json!({"symbol_name": typed}));
            assert_eq!(out["name"], typed.trim(), "{typed}: {out}");
            assert_eq!(out["file_path"], file, "{typed}: {out}");
            assert!(
                matches!(out["type"].as_str(), Some("function" | "class")),
                "{typed}: {out}"
            );
            assert!(out.get("note").is_none(), "{typed}: {out}");
            let out = answer("find_references", json!({"symbol_name": typed}));
            assert_eq!(out["symbol"], typed.trim(), "{typed}: {out}");
            assert_eq!(out["total_references"], calls, "{typed}: {out}");
            assert!(out.get("note").is_none(), "{typed}: {out}");
        }
        let out = answer("get_ast_node", json!({"symbol_name": "Fixture setup"}));
        assert_eq!(out["file_path"], "tests/README.md", "{out}");
        // An exact qualified name is the definition `find_references`
        // answers it with: by location, the production one beside a test
        // file's twin, though its name reads as a test.
        let out = answer("get_ast_node", json!({"symbol_name": "Job.test_step"}));
        assert_eq!(out["file_path"], "src/util.py", "{out}");
        let out = answer("find_references", json!({"symbol_name": "Job.test_step"}));
        assert_eq!(out["by_relation"], json!({}), "{out}");
        // Production callers only: the answer stands, the test caller is
        // counted as filtered.
        let out = answer(
            "find_references",
            json!({"symbol_name": "make_client", "include_tests": false}),
        );
        assert_eq!(out["total_references"], 0, "{out}");
        assert_eq!(out["test_references_filtered"], 1, "{out}");
        // Reached as a dotted name's last part, it says so.
        let note = "Resolved 'Harness.make_client' → 'make_client'.";
        for (tool, key) in [("get_ast_node", "name"), ("find_references", "symbol")] {
            let out = answer(tool, json!({"symbol_name": "Harness.make_client"}));
            assert_eq!(out[key], "make_client", "{tool}: {out}");
            assert_eq!(out["note"], note, "{tool}: {out}");
        }

        // Several test definitions are several symbols.
        for (typed, wording) in [
            ("shared_helper", "2 matches in different files"),
            ("fetch_page", "2 definitions in the same file"),
        ] {
            for tool in ["get_ast_node", "find_references"] {
                let out = answer(tool, json!({"symbol_name": typed}));
                let error = out["error"].as_str().unwrap_or_default();
                assert!(
                    error.starts_with(&format!("Ambiguous symbol '{typed}': {wording}")),
                    "{tool} {typed}: {out}"
                );
                assert_eq!(out["suggestions"].as_array().map(Vec::len), Some(2));
            }
        }

        // Beside an `<external>` import, `find_references` still answers the
        // import; `get_ast_node` shows the definition.
        let out = answer("find_references", json!({"symbol_name": "test_support"}));
        assert_eq!(out["by_relation"], json!({"imports": 1}), "{out}");
        let out = answer("get_ast_node", json!({"symbol_name": "test_support"}));
        assert_eq!(out["file_path"], "tests/conftest.py", "{out}");
    }

    /// D#228: an absolute path under the project root, and a `./` spelling, name
    /// the same file as the root-relative path the index stores. Every tool that
    /// takes a path answered "not found" (or a false-clean empty result) for
    /// them; models pass absolute paths (Haiku did, in the tokio pilot).
    #[test]
    fn test_path_args_accept_absolute_and_dot_slash_spellings_under_the_root() {
        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        std::fs::write(
            project.path().join("src/a.rs"),
            "pub fn d228_target() {}\npub fn d228_caller() { d228_target(); }\n\
             fn d228_unused() {\n    let x = 1;\n    let _ = x;\n}\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        let abs_file = project
            .path()
            .join("src/a.rs")
            .to_string_lossy()
            .into_owned();
        let abs_dir = project.path().join("src").to_string_lossy().into_owned();
        // (tool, args for a path, [relative, absolute, ./], what the relative
        // answer must show — `!` prefix: must NOT show — so a spelling that
        // misses the index cannot match an equally empty answer).
        type Case<'a> = (
            &'a str,
            Box<dyn Fn(&str) -> serde_json::Value>,
            [&'a str; 3],
            &'a str,
        );
        let abs_dotted = project
            .path()
            .join("src/./a.rs")
            .to_string_lossy()
            .into_owned();
        let file = ["src/a.rs", abs_file.as_str(), "./src/a.rs"];
        let dir = ["src", abs_dir.as_str(), "./src"];
        let cases: Vec<Case> = vec![
            (
                "find_references",
                Box::new(|p| json!({ "symbol_name": "d228_target", "file_path": p })),
                file,
                "d228_caller",
            ),
            (
                "get_ast_node",
                Box::new(|p| json!({ "symbol_name": "d228_target", "file_path": p })),
                file,
                "d228_target",
            ),
            (
                "get_call_graph",
                Box::new(
                    |p| json!({ "function_name": "d228_target", "file_path": p, "direction": "callers" }),
                ),
                file,
                "d228_caller",
            ),
            (
                "dependency_graph",
                Box::new(|p| json!({ "file_path": p })),
                file,
                "src/a.rs",
            ),
            (
                "module_overview",
                Box::new(|p| json!({ "path": p })),
                dir,
                "d228_target",
            ),
            (
                "find_dead_code",
                Box::new(|p| json!({ "path": p })),
                dir,
                "d228_unused",
            ),
            (
                "find_dead_code",
                Box::new(|p| json!({ "path": "src", "ignore_paths": [p] })),
                dir,
                "!d228_unused",
            ),
        ];
        for (tool, args, [relative, absolute, dotted], marker) in &cases {
            let want = server
                .dispatch_tool(tool, &args(relative))
                .unwrap_or_else(|e| panic!("{tool} with {relative}: {e}"));
            let text = want.to_string();
            let shown = match marker.strip_prefix('!') {
                Some(m) => !text.contains(m),
                None => text.contains(marker),
            };
            assert!(
                shown && !text.contains("not found"),
                "fixture precondition: {tool} with {relative} must answer `{marker}`: {want}"
            );
            for spelling in [absolute, dotted] {
                let got = server
                    .dispatch_tool(tool, &args(spelling))
                    .unwrap_or_else(|e| panic!("{tool} with {spelling}: {e}"));
                assert_eq!(got, want, "{tool}: {spelling} must answer like {relative}");
            }
        }

        // A `.` / `..` segment names the same file too, and must not reach the
        // freshness refresh as a new key: it indexed `src/./a.rs` as a second
        // file, after which every by-name query for its symbols was ambiguous.
        let want = server
            .dispatch_tool("get_ast_node", &json!({ "symbol_name": "d228_target" }))
            .unwrap();
        for spelling in [abs_dotted.as_str(), "src/./a.rs", "src/../src/a.rs"] {
            let got = server
                .dispatch_tool(
                    "get_ast_node",
                    &json!({ "symbol_name": "d228_target", "file_path": spelling }),
                )
                .unwrap_or_else(|e| panic!("get_ast_node with {spelling}: {e}"));
            assert_eq!(got, want, "{spelling} must answer like the by-name lookup");
        }
        let indexed: Vec<String> = server
            .db
            .conn()
            .prepare("SELECT path FROM files ORDER BY path")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(indexed, vec!["src/a.rs"], "no spelling may add a file row");
    }

    /// A directory path covers that directory, not its siblings that share a
    /// name prefix: `src` is not `src2/`. `module_overview` listed `src2/`'s
    /// symbols under `src`, and `find_dead_code ignore_paths: ["src"]` hid
    /// `src2/`'s dead code too, answering a false "No dead code". The CLI had
    /// it for relative and absolute spellings alike; D#228's mapping of
    /// `<root>/src` and `./src` onto `src` carried it into MCP's.
    #[test]
    fn test_directory_paths_stop_at_a_path_boundary() {
        let project = TempDir::new().unwrap();
        for dir in ["src", "src2"] {
            std::fs::create_dir_all(project.path().join(dir)).unwrap();
        }
        std::fs::write(
            project.path().join("src/a.rs"),
            "fn bnd_src_dead() {\n    let x = 1;\n    let _ = x;\n}\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("src2/b.rs"),
            "fn bnd_src2_dead() {\n    let x = 1;\n    let _ = x;\n}\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        let root = project.path().to_string_lossy();
        let mut wrong = Vec::new();
        for spelling in [
            "src".to_string(),
            "src/".to_string(),
            "./src".to_string(),
            format!("{root}/src"),
        ] {
            let overview = server
                .dispatch_tool("module_overview", &json!({ "path": spelling }))
                .unwrap()
                .to_string();
            if !overview.contains("bnd_src_dead") || overview.contains("bnd_src2_dead") {
                wrong.push(format!("module_overview {spelling}: {overview}"));
            }
            let dead = server
                .dispatch_tool(
                    "find_dead_code",
                    &json!({ "ignore_paths": [spelling], "min_lines": 1 }),
                )
                .unwrap()
                .to_string();
            if dead.contains("bnd_src_dead") || !dead.contains("bnd_src2_dead") {
                wrong.push(format!("find_dead_code ignore_paths {spelling}: {dead}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// CORE-11's MCP half. `get_ast_node include_impact` derives `risk_level`,
    /// `direct_callers` and `affected_files` from the same truncatable caller
    /// traversal `get_call_graph` reports `limit_hit` for — and reported them
    /// as totals.
    #[test]
    fn test_get_ast_node_impact_discloses_a_truncated_caller_traversal() {
        let over = crate::graph::query::CALL_GRAPH_ROW_LIMIT + 20;
        let project = TempDir::new().unwrap();
        let file = project.path().join("a.rs");
        let mut body = String::from("pub fn core11_hot() {}\n");
        for i in 0..over {
            body.push_str(&format!("pub fn core11_c{i}() {{ core11_hot(); }}\n"));
        }
        std::fs::write(&file, body).unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        let out = ast_node_call(
            &server,
            json!({ "symbol_name": "core11_hot", "file_path": "a.rs", "include_impact": true }),
        );
        assert_eq!(
            out["impact"]["callers_truncated"],
            json!(true),
            "the traversal saturated, so every count in this object is a floor: {out}"
        );
        assert!(
            out["impact"]["callers_truncated_note"]
                .as_str()
                .is_some_and(|n| n.contains("FLOOR")),
            "{out}"
        );

        // Negative control: a small graph must publish no truncation key.
        let small = TempDir::new().unwrap();
        std::fs::write(
            small.path().join("a.rs"),
            "pub fn core11_hot() {}\npub fn core11_c0() { core11_hot(); }\n",
        )
        .unwrap();
        let s2 = McpServer::new_test_with_project(small.path());
        s2.ensure_indexed().unwrap();
        let quiet = ast_node_call(
            &s2,
            json!({ "symbol_name": "core11_hot", "file_path": "a.rs", "include_impact": true }),
        );
        assert!(
            quiet["impact"].get("callers_truncated").is_none(),
            "nothing was cut — claiming a truncation here would make the flag noise: {quiet}"
        );
    }

    /// CON-01's gate still binds on this branch: `skip_indexing` means no write
    /// handle and no resync, so the caller knowingly gets the pre-edit row.
    #[test]
    fn test_get_ast_node_by_id_honors_skip_indexing() {
        let project = TempDir::new().unwrap();
        let file = project.path().join("a.rs");
        std::fs::write(&file, "fn con10_skip() -> i32 { 3 }\n").unwrap();
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        let node_id = ast_node_call(
            &server,
            json!({ "symbol_name": "con10_skip", "file_path": "a.rs" }),
        )["node_id"]
            .as_i64()
            .unwrap();

        close_other_freshness_paths(&mut server);
        std::fs::write(&file, "\n\n\nfn con10_skip() -> i32 { 3 }\n").unwrap();

        let out = ast_node_call(
            &server,
            json!({ "node_id": node_id, "skip_indexing": true }),
        );
        assert_eq!(
            out["start_line"].as_i64(),
            Some(1),
            "skip_indexing must suppress the refresh, leaving the pre-edit row: {out}"
        );
        assert!(
            out.get("node_id_renumbered").is_none(),
            "nothing was re-indexed, so nothing was renumbered: {out}"
        );
    }

    /// 2.3b: the result-set leg runs after the route for every tool that can
    /// answer with line numbers, with or without a `file_path` argument — and
    /// like the rest it queues instead of re-indexing. Each tool gets its own
    /// edit, because the actor applies the previous tool's queue as soon as
    /// that call is out of the way.
    #[test]
    fn test_result_set_freshness_queues_for_call_graph_and_references() {
        /// The callers of `validateToken` as `tool` reports them: the tool's
        /// text, where the caller names and the disclosure both live.
        fn callers_of(server: &McpServer, tool: &str) -> String {
            let resp = server
                .handle_message(&tool_call_json(
                    tool,
                    json!({ "symbol_name": "validateToken", "direction": "callers" }),
                ))
                .unwrap()
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
            parsed["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        }

        let project = TempDir::new().unwrap();
        let src = project.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("target.ts"),
            "export function validateToken(t: string): boolean { return t.length > 0; }\n",
        )
        .unwrap();
        let caller = src.join("caller.ts");
        std::fs::write(
            &caller,
            "import { validateToken } from './target';\n             export function handleLogin(t: string) { return validateToken(t); }\n",
        )
        .unwrap();
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        for tool in ["get_call_graph", "find_references"] {
            assert!(
                callers_of(&server, tool).contains("handleLogin"),
                "precondition: {tool} sees the indexed caller"
            );
        }

        close_other_freshness_paths(&mut server);
        for (n, tool) in ["get_call_graph", "find_references"]
            .into_iter()
            .enumerate()
        {
            // A caller added AFTER the index — the "Edit then ask" sequence.
            let content = std::fs::read_to_string(&caller).unwrap();
            std::fs::write(
                &caller,
                format!("{content}export function handle{n}(t: string) {{ return validateToken(t); }}\n"),
            )
            .unwrap();

            let payload = callers_of(&server, tool);
            assert!(
                !payload.contains(&format!("handle{n}\"")),
                "{tool} must answer from the index it has, not from the disk: {payload}"
            );
            assert!(
                payload.contains("\"reindex_queued\":1"),
                "{tool} must queue the file its own result names: {payload}"
            );

            assert!(
                server.actor.wait_idle(std::time::Duration::from_secs(10)),
                "{tool}: the queued file is applied without another call"
            );
            let payload = callers_of(&server, tool);
            assert!(
                payload.contains(&format!("handle{n}\"")),
                "{tool} must read the refreshed index on the next call: {payload}"
            );
            assert!(
                !payload.contains("freshness"),
                "{tool}: a fresh answer is silent: {payload}"
            );
        }
    }

    #[test]
    fn test_result_set_refresh_keeps_and_discloses_stale_data_over_budget() {
        let project = TempDir::new().unwrap();
        let file = project.path().join("a.rs");
        std::fs::write(&file, "fn frs_budget_target() {}\n").unwrap();
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        close_other_freshness_paths(&mut server);
        server.result_refresh_budget = 0; // every stale file is over budget
        std::fs::write(&file, "\n\n\nfn frs_budget_target() {}\n").unwrap();

        let (payload, after) = ast_search_first_line(&server, "frs_budget_target");
        assert_eq!(
            after,
            Some(1),
            "over budget the STALE row must be kept, not dropped: {payload}"
        );
        assert_eq!(
            payload["freshness"]["stale_kept"].as_u64(),
            Some(1),
            "an unrefreshed stale file must be disclosed, not silently returned: {payload}"
        );
    }

    /// B7 (2026-09-29 usage evaluation): files past the 32-file scan cap were
    /// never compared with the disk, yet they were counted into `stale_kept`
    /// under a note saying they "changed on disk" — 40 untouched files read as
    /// 8 changed ones. Unchecked is its own count, with its own wording.
    #[test]
    fn test_result_set_refresh_reports_files_past_the_scan_cap_as_unchecked() {
        let project = TempDir::new().unwrap();
        for i in 0..40 {
            std::fs::write(
                project.path().join(format!("m{i:02}.rs")),
                format!("fn b7cap_target_{i:02}() {{}}\n"),
            )
            .unwrap();
        }
        let mut server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        close_other_freshness_paths(&mut server);

        let req = tool_call_json(
            "ast_search",
            json!({ "query": "b7cap_target", "limit": 100 }),
        );
        let resp = server.handle_message(&req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        let payload: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            payload["count"].as_u64(),
            Some(40),
            "precondition: the result names 40 files (display keeps fewer): {payload}"
        );
        let freshness = &payload["freshness"];
        assert_eq!(freshness["unchecked"].as_u64(), Some(8), "{payload}");
        assert_eq!(
            freshness["stale_kept"].as_u64(),
            Some(0),
            "nothing changed on disk: {payload}"
        );
        let note = freshness["note"].as_str().unwrap_or_default();
        assert!(
            !note.contains("changed on disk") && note.contains("not checked"),
            "{note}"
        );

        // Both at once: one checked file changed and kept (no budget), and the
        // same eight past the cap.
        server.result_refresh_budget = 0;
        std::fs::write(
            project.path().join("m00.rs"),
            "\n\nfn b7cap_target_00() {}\n",
        )
        .unwrap();
        let resp = server.handle_message(&req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        let payload: serde_json::Value = serde_json::from_str(text).unwrap();
        let freshness = &payload["freshness"];
        assert_eq!(freshness["stale_kept"].as_u64(), Some(1), "{payload}");
        assert_eq!(freshness["unchecked"].as_u64(), Some(8), "{payload}");
        let note = freshness["note"].as_str().unwrap_or_default();
        assert!(
            note.contains("changed on disk") && note.contains("8 more were not checked"),
            "{note}"
        );
    }

    #[test]
    fn test_db_busy_is_classified_as_transient_not_failure() {
        // The distinction decides whether a tool call returns an error or keeps
        // the incremental owed and retries. SQLITE_BUSY_SNAPSHOT is not retried
        // by SQLite's busy handler, so it reaches us as a plain error.
        assert!(is_db_busy_error(&anyhow!("database is locked")));
        assert!(is_db_busy_error(&anyhow!(
            "index sqlite failure: database table is locked: files"
        )));
        assert!(!is_db_busy_error(&anyhow!("FOREIGN KEY constraint failed")));
        assert!(!is_db_busy_error(&anyhow!("no such column: blake3_hash")));
        // The two classifiers must stay disjoint — an FK error routed into the
        // "transient, retry later" arm would silently skip the truncate+rebuild
        // recovery it needs.
        let fk = anyhow!("FOREIGN KEY constraint failed");
        assert!(is_fk_constraint_error(&fk) && !is_db_busy_error(&fk));
    }

    #[test]
    fn test_collect_result_paths_covers_every_emitted_key() {
        let value = json!({
            "results": [{"file_path": "src/a.rs", "start_line": 1}],
            "hotspots": [{"file": "src/b.rs"}],
            "modules": [{"path": "src/mod_dir"}],
            "nested": {"chain": [{"handler": {"file_path": "src/c.rs"}}]},
            "external": [{"file_path": "<external>"}, {"file_path": ""}],
        });
        let mut paths = Vec::new();
        super::freshness::collect_result_paths(&value, &mut paths);
        paths.sort_unstable();
        assert_eq!(
            paths,
            vec!["src/a.rs", "src/b.rs", "src/c.rs", "src/mod_dir"],
            "all three key spellings, nested arbitrarily deep; `<external>` and \
             empty placeholders excluded"
        );
    }

    /// A server started before an upgrade keeps running after the upgraded binary
    /// has rebuilt the index under it. It must keep answering from that index
    /// and stop writing to it: every file it re-indexed used to be stored as its
    /// older parse under the newer version stamp, which no later run repairs.
    #[test]
    fn test_older_server_answers_but_does_not_index_a_newer_index() {
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join("alpha.rs"), "fn alpha_fn() {}\n").unwrap();
        {
            let boot = McpServer::new_test_with_project(project.path());
            boot.ensure_indexed().unwrap();
            boot.db
                .conn()
                .pragma_update(None, "application_id", crate::domain::INDEX_VERSION + 1)
                .unwrap();
        }

        let server = McpServer::new_test_with_project(project.path());
        std::fs::write(project.path().join("beta.rs"), "fn beta_fn() {}\n").unwrap();
        server
            .ensure_indexed()
            .expect("tool calls must keep working over a newer index");
        assert_eq!(
            queries::get_nodes_by_name(server.db.conn(), "alpha_fn")
                .unwrap()
                .len(),
            1,
            "the newer index still answers"
        );
        assert!(
            queries::get_nodes_by_name(server.db.conn(), "beta_fn")
                .unwrap()
                .is_empty(),
            "an older server must not write its parse into a newer index"
        );
        assert!(
            *lock_or_recover(&server.indexed, "indexed"),
            "the data it answers from counts as indexed, so later calls skip the indexing path"
        );
    }

    /// The case the fix exists for: the server was ALREADY running when the newer
    /// binary rebuilt and stamped the index. A version read once at open still
    /// says "current", so the check has to look at the index as it is now.
    #[test]
    fn test_running_server_stops_writing_once_the_index_becomes_newer() {
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join("alpha.rs"), "fn alpha_fn() {}\n").unwrap();
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();

        let other = Database::open(&project.path().join(CODE_GRAPH_DIR).join("index.db")).unwrap();
        other
            .conn()
            .pragma_update(None, "application_id", crate::domain::INDEX_VERSION + 1)
            .unwrap();
        drop(other);

        std::fs::write(project.path().join("beta.rs"), "fn beta_fn() {}\n").unwrap();
        server
            .indexing
            .pending_incremental
            .store(true, Ordering::Release);
        server
            .ensure_indexed()
            .expect("tool calls must keep working after the index becomes newer");
        assert!(
            queries::get_nodes_by_name(server.db.conn(), "beta_fn")
                .unwrap()
                .is_empty(),
            "a server opened before the newer stamp must not write into the newer index"
        );
    }

    /// A tool given a `file_path` refreshes that file before answering. Over a
    /// newer index the refresh is refused, and the tool must answer from the
    /// index as it stands rather than turn the refusal into an error.
    #[test]
    fn test_file_path_tool_answers_over_a_newer_index() {
        let project = TempDir::new().unwrap();
        std::fs::write(
            project.path().join("alpha.rs"),
            "fn alpha_fn() { beta_fn(); }\nfn beta_fn() {}\n",
        )
        .unwrap();
        {
            let boot = McpServer::new_test_with_project(project.path());
            boot.ensure_indexed().unwrap();
            boot.db
                .conn()
                .pragma_update(None, "application_id", crate::domain::INDEX_VERSION + 1)
                .unwrap();
        }
        let server = McpServer::new_test_with_project(project.path());
        server.ensure_indexed().unwrap();
        std::fs::write(
            project.path().join("alpha.rs"),
            "fn alpha_fn() { beta_fn(); }\nfn beta_fn() {}\nfn gamma_fn() {}\n",
        )
        .unwrap();

        for req in [
            tool_call_json(
                "get_call_graph",
                json!({"symbol_name": "alpha_fn", "file_path": "alpha.rs", "direction": "callees"}),
            ),
            tool_call_json(
                "find_references",
                json!({"symbol_name": "beta_fn", "file_path": "alpha.rs"}),
            ),
        ] {
            let resp = server.handle_message(&req).unwrap().unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
            assert_ne!(
                parsed["result"]["isError"],
                serde_json::json!(true),
                "a refused refresh must not fail the tool: {resp}"
            );
        }
        assert!(
            queries::get_nodes_by_name(server.db.conn(), "gamma_fn")
                .unwrap()
                .is_empty(),
            "and the refresh must not have written"
        );
    }

    /// A tool whose result names files cannot refresh them over a newer index,
    /// and the response has to say why — not blame a budget or a busy database.
    #[test]
    fn test_result_set_tool_discloses_a_newer_index() {
        let project = TempDir::new().unwrap();
        std::fs::write(
            project.path().join("alpha.rs"),
            "fn alpha_fn() { beta_fn(); }\nfn beta_fn() {}\n",
        )
        .unwrap();
        {
            let boot = McpServer::new_test_with_project(project.path());
            boot.ensure_indexed().unwrap();
            boot.db
                .conn()
                .pragma_update(None, "application_id", crate::domain::INDEX_VERSION + 1)
                .unwrap();
        }
        let server = McpServer::new_test_with_project(project.path());
        std::fs::write(
            project.path().join("alpha.rs"),
            "fn alpha_fn() { beta_fn(); }\nfn beta_fn() {}\nfn gamma_fn() {}\n",
        )
        .unwrap();
        let req = tool_call_json(
            "get_call_graph",
            json!({"symbol_name": "alpha_fn", "direction": "callees"}),
        );
        let resp = server.handle_message(&req).unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("built by a newer code-graph"),
            "the response must name the newer index as the reason: {text}"
        );
        assert!(
            !text.contains("busy database"),
            "and not blame a busy database: {text}"
        );
    }

    /// The startup repair rewrites context strings in this binary's format, so it
    /// is not armed over an index a newer binary owns.
    #[test]
    fn test_startup_repair_does_not_run_over_a_newer_index() {
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join("alpha.rs"), "fn alpha_fn() {}\n").unwrap();
        {
            let boot = McpServer::new_test_with_project(project.path());
            boot.ensure_indexed().unwrap();
            boot.db
                .conn()
                .pragma_update(None, "application_id", crate::domain::INDEX_VERSION + 1)
                .unwrap();
        }
        let server = McpServer::new_test_with_project(project.path());
        server.spawn_startup_repair(project.path());
        assert!(
            !server.indexing.startup_repair_done.load(Ordering::Acquire),
            "the repair must not be started over a newer index"
        );
    }

    /// A secondary whose primary exits must not promote itself over an index a
    /// newer binary owns: promotion starts the startup repair and embedding,
    /// which write.
    #[cfg(unix)]
    #[test]
    fn test_secondary_does_not_promote_over_a_newer_index() {
        use std::os::unix::io::AsRawFd;
        let project = TempDir::new().unwrap();
        std::fs::write(project.path().join("alpha.rs"), "fn alpha_fn() {}\n").unwrap();
        {
            let boot = McpServer::new_test_with_project(project.path());
            boot.ensure_indexed().unwrap();
            boot.db
                .conn()
                .pragma_update(None, "application_id", crate::domain::INDEX_VERSION + 1)
                .unwrap();
        }
        let cg_dir = project.path().join(CODE_GRAPH_DIR);
        let holder = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(cg_dir.join("index.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let mut server = McpServer::from_project_root(project.path()).unwrap();
        assert!(!server.is_primary(), "precondition: secondary");
        // Unlocked before the close, or a sibling test's fork-to-exec copy of
        // the fd keeps it held and the server stays secondary for that reason.
        // SAFETY: `holder` is still open here.
        assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_UN) }, 0);
        drop(holder);

        server.timing.promotion_retry = std::time::Duration::ZERO;
        server.ensure_indexed().unwrap();
        assert!(
            !server.is_primary(),
            "the lock is free, but the index belongs to a newer binary"
        );
    }

    /// D#406: SessionStart's CLI refresh started first and the server's startup
    /// run started beside it, so two runs wrote one database. On django (1,500
    /// changed files, the server 0.3-1.5 s after the CLI) 6 of 6 runs ended
    /// UNHEALTHY with a dead run's marker, the CLI failed every time, and the
    /// edge count landed anywhere from 171k to 254k (a clean index: 250,731).
    /// The run lock could not prevent it: a run takes that only after walking
    /// and diffing the tree. The startup run now waits while another build
    /// holds `index-build.lock`, and reports a build meanwhile.
    #[cfg(unix)]
    #[test]
    fn test_startup_run_waits_for_another_build() {
        use std::os::unix::io::AsRawFd;
        let project = TempDir::new().unwrap();
        std::fs::write(
            project.path().join("alpha.py"),
            "def alpha():\n    return 1\n",
        )
        .unwrap();
        let server = McpServer::new_test_with_project(project.path());
        let cg_dir = project.path().join(CODE_GRAPH_DIR);
        let build = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(cg_dir.join("index-build.lock"))
            .unwrap();
        // SAFETY: `build` is an open File owned by this scope.
        assert_eq!(
            unsafe { libc::flock(build.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let files = || {
            queries::get_index_status(server.db.conn(), false)
                .unwrap()
                .files_count
        };

        server.spawn_startup_indexing(project.path().to_path_buf(), false, None);
        std::thread::sleep(std::time::Duration::from_millis(800));
        assert_eq!(files(), 0, "the startup run indexed beside another build");
        assert!(
            cg_dir.join(INDEXING_STATUS_FILE).exists(),
            "a build is running, so the status file must say so"
        );

        drop(build);
        let (lock, cvar) = &*server.indexing.startup_indexing_done;
        let mut done = lock.lock().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !*done {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !left.is_zero(),
                "the startup run never ran after the build ended"
            );
            done = cvar.wait_timeout(done, left).unwrap().0;
        }
        drop(done);
        assert_eq!(files(), 1, "and it indexes once the other build is done");
    }

    /// D#406: the build a starting server waits for can be the one that creates
    /// the index (SessionStart's refresh of a version-stale index rebuilds it in
    /// full). The server decided "no index, full build" before waiting; after
    /// the wait it indexes only what that build left undone.
    #[cfg(unix)]
    #[test]
    fn test_startup_run_after_a_build_that_created_the_index_is_incremental() {
        use std::os::unix::io::AsRawFd;
        let project = TempDir::new().unwrap();
        for name in ["alpha", "beta", "gamma"] {
            std::fs::write(
                project.path().join(format!("{name}.py")),
                format!("def {name}():\n    return 1\n"),
            )
            .unwrap();
        }
        let server = McpServer::new_test_with_project(project.path());
        let cg_dir = project.path().join(CODE_GRAPH_DIR);
        let build = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(cg_dir.join("index-build.lock"))
            .unwrap();
        // SAFETY: `build` is an open File owned by this scope.
        assert_eq!(
            unsafe { libc::flock(build.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        server.spawn_startup_indexing(project.path().to_path_buf(), false, None);
        {
            let other = Database::open(&cg_dir.join("index.db")).unwrap();
            crate::indexer::pipeline::run_full_index(&other, project.path(), None, None).unwrap();
        }
        drop(build);

        let (lock, cvar) = &*server.indexing.startup_indexing_done;
        let mut done = lock.lock().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !*done {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "the startup run never finished");
            done = cvar.wait_timeout(done, left).unwrap().0;
        }
        drop(done);
        let result = server.indexing.startup_index_result.lock().unwrap().take();
        let result = result.expect("the startup run must report a result");
        assert!(!result.was_full, "a full build over the index just built");
        assert_eq!(result.files_indexed, 0, "nothing changed since that build");
    }
