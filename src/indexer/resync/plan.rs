//! Passes 1 + 2 of the query-time resync: classify, spend the budget, write
//! nothing. Split out of `resync.rs` so the MCP server's query thread can plan
//! on a read and leave the write to its project actor.

use std::path::Path;

use crate::indexer::pipeline::{plan_file_refresh, FileRefresh, RefreshScope};
use crate::storage::db::Database;

/// `paths` classified against the index and cut to `budget`, nothing written.
///
/// The hash of each file is computed here, once, and travels with the plan;
/// [`super::apply_resync_plan`] runs it on whatever connection applies it.
#[derive(Default, Debug)]
pub struct ResyncPlan {
    /// Indexed files no longer on disk: their rows go, cascades and all.
    pub drop_rows: Vec<String>,
    /// `(path, hash of the bytes that were classified)` to re-index.
    pub reindex: Vec<(String, String)>,
    /// Dirty files past the budget: still stale, rows untouched.
    pub skipped_over_budget: Vec<String>,
    /// Indexed but unreadable right now: still stale, rows untouched.
    pub failed: Vec<String>,
}

impl ResyncPlan {
    /// Files the plan would write for. Zero does not mean "nothing is stale":
    /// see [`ResyncPlan::skipped_over_budget`] and [`ResyncPlan::failed`].
    pub fn len(&self) -> usize {
        self.drop_rows.len() + self.reindex.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every path this plan found stale, written for or not.
    pub fn stale_paths(&self) -> impl Iterator<Item = &str> {
        self.drop_rows
            .iter()
            .map(String::as_str)
            .chain(self.reindex.iter().map(|(f, _)| f.as_str()))
            .chain(self.skipped_over_budget.iter().map(String::as_str))
            .chain(self.failed.iter().map(String::as_str))
    }
}

/// Classify `paths` (sorted and de-duplicated first) and spend `budget`.
///
/// `scope` decides what "never indexed" means: a RESULT SET is
/// [`RefreshScope::IndexedOnly`] — indexing a brand-new path from a read
/// command would pull gitignored supplement files into the index — and paths
/// the USER named are [`RefreshScope::IncludeNew`], the assertion an explicit
/// `file_path` argument makes.
pub fn plan_stale_files(
    db: &Database,
    root: &Path,
    paths: &[String],
    budget: usize,
    scope: RefreshScope,
) -> ResyncPlan {
    let mut plan = ResyncPlan::default();

    let mut files: Vec<&str> = paths.iter().map(String::as_str).collect();
    files.sort_unstable();
    files.dedup();

    // Pass 1 — classify. This is the only place the bytes are hashed; the hash
    // travels with the plan into the indexer.
    for f in files {
        match plan_file_refresh(db, root, f, scope) {
            Ok(FileRefresh::Fresh) => {}
            Ok(FileRefresh::DropStaleRow) => plan.drop_rows.push(f.to_string()),
            Ok(FileRefresh::Reindex(hash)) => plan.reindex.push((f.to_string(), hash)),
            // Indexed but unreadable now (EACCES / EIO — a file that is merely
            // GONE is planned as DropStaleRow, not an error). Nothing can be
            // refreshed, so say it is stale rather than imply it is current.
            Err(_) => plan.failed.push(f.to_string()),
        }
    }

    // Pass 2 — spend the budget. It bounds re-indexing, the expensive half;
    // dropping the rows of deleted files is a single statement and would leave
    // phantom nodes in the answer if it were deferred.
    if plan.reindex.len() > budget {
        for (f, _) in plan.reindex.drain(budget..) {
            plan.skipped_over_budget.push(f);
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::pipeline::run_full_index;

    /// Four indexed files; `f0` deleted, `f1` and `f3` edited.
    fn classified_project() -> (tempfile::TempDir, std::path::PathBuf, Database) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join("src")).unwrap();
        for i in 0..4 {
            std::fs::write(
                root.join(format!("src/f{i}.rs")),
                format!("pub fn f{i}() -> i32 {{ {i} }}\n"),
            )
            .unwrap();
        }
        std::fs::create_dir_all(root.join(".code-graph")).unwrap();
        let db = Database::open(&root.join(".code-graph/graph.db")).unwrap();
        run_full_index(&db, &root, None, None).unwrap();
        for i in [1, 3] {
            std::fs::write(
                root.join(format!("src/f{i}.rs")),
                format!("// edited\npub fn f{i}() -> i32 {{ {i} }}\n"),
            )
            .unwrap();
        }
        std::fs::remove_file(root.join("src/f0.rs")).unwrap();
        (tmp, root, db)
    }

    fn paths() -> Vec<String> {
        (0..4).map(|i| format!("src/f{i}.rs")).collect()
    }

    /// The query thread classifies here and writes nothing: the budget still
    /// cuts in sorted order, every stale file is named, and the rows are
    /// exactly as they were — which is what lets the next call plan the same
    /// way again.
    #[test]
    fn planning_classifies_without_writing() {
        let (_tmp, root, db) = classified_project();
        let plan = plan_stale_files(&db, &root, &paths(), 1, RefreshScope::IndexedOnly);

        assert_eq!(
            plan.drop_rows,
            vec!["src/f0.rs".to_string()],
            "deleted files are dropped regardless of the budget"
        );
        assert_eq!(plan.reindex.len(), 1, "one re-index fits the budget");
        assert_eq!(
            plan.reindex[0].0, "src/f1.rs",
            "and it is the first dirty file in sorted order"
        );
        assert_eq!(plan.skipped_over_budget, vec!["src/f3.rs".to_string()]);
        let stale: Vec<String> = plan.stale_paths().map(str::to_string).collect();
        assert_eq!(stale, vec!["src/f0.rs", "src/f1.rs", "src/f3.rs"]);

        // Nothing was written: the same classification still applies in full.
        let out =
            super::super::resync_stale_files(&db, &root, &paths(), 10, RefreshScope::IndexedOnly);
        assert_eq!(
            out.refreshed, 3,
            "one drop and two re-indexes were still owed"
        );
        assert!(out.stale_paths.is_empty());
    }

    /// Deduplicated and hash-carrying: the same path named twice plans once,
    /// and the hash is the bytes that were classified.
    #[test]
    fn planning_deduplicates_and_carries_the_hash() {
        let (_tmp, root, db) = classified_project();
        let mut twice = paths();
        twice.extend(paths());
        let plan = plan_stale_files(&db, &root, &twice, 10, RefreshScope::IndexedOnly);

        assert_eq!(plan.drop_rows.len(), 1);
        assert_eq!(plan.reindex.len(), 2);
        let (_, hash) = &plan.reindex[0];
        assert_eq!(
            hash,
            &blake3::hash(b"// edited\npub fn f1() -> i32 { 1 }\n")
                .to_hex()
                .to_string(),
            "the hash travels with the plan, computed from the bytes classified"
        );
    }
}
