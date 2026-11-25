//! The management half of the actor's writes: `RebuildIndex` (2.5). Split
//! from `writer.rs` because a rebuild and a refresh batch are two write
//! paths with different contracts — synchronous-by-reply vs
//! fire-and-disclose — and keeping them apart keeps each readable.
//!
//! See `actor.rs` for the design (D1, queue policy) and `writer.rs` for the
//! loop that dispatches here.

use std::path::Path;
use std::sync::atomic::AtomicUsize;

use crate::indexer::pipeline::{run_full_index, IndexResult};
use crate::storage::db::Database;

use super::super::{lock_or_recover, CacheState, StaleSignal, CODE_GRAPH_DIR};
use super::gate::wait_for_queries;

/// The heavy half of a management rebuild, on the actor's thread: wipe
/// `files` (CASCADE nodes → edges → vectors) and re-index inside ONE
/// transaction, then the actor-owned bookkeeping — cache invalidation and a
/// full stale reset (every pending plan referred to pre-wipe rows). The
/// caller keeps the instance-side bookkeeping (stats, `indexed` flag,
/// background embedding), which is the split that keeps `ActorDeps` from
/// growing server fields 2.5 does not need here.
pub(super) fn rebuild_on_actor(
    write_db: &mut Option<Database>,
    root: &Path,
    project_root: &Path,
    cache: &CacheState,
    stale: &StaleSignal,
    queries_in_flight: &AtomicUsize,
    is_primary: bool,
) -> anyhow::Result<IndexResult> {
    if !is_primary {
        anyhow::bail!("no longer primary — rebuild refused; retry on the primary instance");
    }
    if write_db.is_none() {
        // 3.4: legal writer path — actor rebuild is the designated primary
        // writer path for a full reindex.
        *write_db = Some(Database::open_with_vec(
            &root.join(CODE_GRAPH_DIR).join("index.db"),
        )?);
    }
    let db = write_db.as_ref().expect("opened above");
    // D1, same as a refresh batch: let an in-flight query finish reading the
    // state it classified before the ground shifts under it.
    wait_for_queries(queries_in_flight);
    let tx = db.conn().unchecked_transaction()?;
    tx.execute("DELETE FROM files", [])?; // CASCADE nodes→edges→node_vectors
                                          // No inline embedding and no progress callback here: the caller logs the
                                          // start, the reply carries the counts, and background embedding is
                                          // restarted by the tool after the reply — the stdio progress stream is
                                          // 3.3's cleanup, not something to rebuild on the actor side.
    let result = run_full_index(db, project_root, None, None)?;
    tx.commit()?;
    *lock_or_recover(&cache.cached_project_map, "cached_pmap") = None;
    lock_or_recover(&cache.cached_module_overviews, "cached_movw").clear();
    stale.rebuild_reset();
    Ok(result)
}
