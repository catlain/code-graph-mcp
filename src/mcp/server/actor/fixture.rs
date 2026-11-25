//! Fixtures shared by the actor's test files: `tests.rs` (queue and apply)
//! and `gate_tests.rs` (the dispatch gate and the role re-check).

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::embedding::model::EmbeddingModel;
use crate::indexer::pipeline::{plan_file_refresh, run_full_index, FileRefresh, RefreshScope};
use crate::mcp::server::{lock_or_recover, CODE_GRAPH_DIR};
use crate::storage::db::Database;

use super::*;

/// A two-file project, fully indexed, plus a handle for assertions.
pub(super) fn indexed_project() -> (tempfile::TempDir, PathBuf, Database) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    put(&root, "src/lib.rs", "pub fn alpha() {}\n");
    put(
        &root,
        "src/next.rs",
        "use crate::lib::alpha;\npub fn beta() { alpha(); }\n",
    );
    // `open_with_vec` does not create the index directory (the server does at
    // startup); a bare fixture has to.
    std::fs::create_dir_all(root.join(CODE_GRAPH_DIR)).unwrap();
    let db = Database::open_with_vec(&root.join(CODE_GRAPH_DIR).join("index.db")).unwrap();
    run_full_index(&db, &root, None, None).unwrap();
    (tmp, root, db)
}

pub(super) fn put(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A primary's handle over a real project with both caches pre-populated, so
/// an apply's invalidation has something to clear. The model travels with it —
/// holding its lock parks the actor before it applies, which makes the
/// in-flight state observable without racing the thread.
pub(super) struct Armed {
    pub(super) handle: ActorHandle,
    pub(super) cache: Arc<CacheState>,
    pub(super) stale: Arc<StaleSignal>,
    pub(super) embedding_model: Arc<Mutex<Option<EmbeddingModel>>>,
}

pub(super) fn armed_handle(root: &Path) -> Armed {
    let embedding_model = Arc::new(Mutex::new(None::<EmbeddingModel>));
    let cache = Arc::new(CacheState::new());
    *lock_or_recover(&cache.cached_project_map, "cached_pmap") =
        Some((Instant::now(), serde_json::json!({ "stale": true })));
    lock_or_recover(&cache.cached_module_overviews, "cached_movw").insert(
        "src/lib.rs".into(),
        (Instant::now(), serde_json::json!({ "stale": true })),
    );
    let stale = Arc::new(StaleSignal::new());
    let handle = ActorHandle::spawn(
        Some(root),
        Arc::new(AtomicBool::new(true)),
        Arc::clone(&embedding_model),
        Arc::clone(&cache),
        Arc::clone(&stale),
    );
    Armed {
        handle,
        cache,
        stale,
        embedding_model,
    }
}

/// Classify one edited file the way the query side will, as a plan.
pub(super) fn plan_one(db: &Database, root: &Path, rel: &str) -> ActorCommand {
    match plan_file_refresh(db, root, rel, RefreshScope::IncludeNew).unwrap() {
        FileRefresh::Reindex(hash) => ActorCommand::ApplyFileRefreshes {
            drop_rows: Vec::new(),
            reindex: vec![(rel.to_string(), hash)],
        },
        _ => panic!("{rel} should classify as Reindex after the edit"),
    }
}

pub(super) fn is_fresh(db: &Database, root: &Path, rel: &str) -> bool {
    matches!(
        plan_file_refresh(db, root, rel, RefreshScope::IncludeNew).unwrap(),
        FileRefresh::Fresh
    )
}
