//! What a call says about the freshness of its own answer.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::RESULT_REFRESH_SCAN_CAP;

/// Why stale files were left as they are. Ordered: the note lists them in this
/// order, whatever order the legs found them in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kept {
    /// Past the per-call re-index budget.
    Budget,
    /// Indexed, but could not be read from disk.
    Unreadable,
    /// This server is a read-only secondary.
    ReadOnly,
    /// The index was built by a newer code-graph.
    NewerIndex,
    /// The actor refused the plan: queue full or shutting down.
    NotQueued,
}

/// One per call. The legs add to it; the last step attaches it to the result.
/// Visible to `server` because `dispatch_tool` owns the instance and the
/// `attach`; everything that touches the fields lives in this module's parent.
#[derive(Default)]
pub(in crate::mcp::server) struct FreshnessDisclosure {
    pub(super) reindex_queued: usize,
    pub(super) kept: BTreeMap<Kept, usize>,
    pub(super) unchecked: usize,
    /// `(index version on disk, this server's)`, for [`Kept::NewerIndex`].
    pub(super) newer: Option<(i32, i32)>,
}

impl FreshnessDisclosure {
    pub(in crate::mcp::server) fn merge(&mut self, other: FreshnessDisclosure) {
        self.reindex_queued += other.reindex_queued;
        for (why, n) in other.kept {
            *self.kept.entry(why).or_default() += n;
        }
        self.unchecked += other.unchecked;
        self.newer = other.newer.or(self.newer);
    }

    fn is_silent(&self) -> bool {
        self.reindex_queued == 0 && self.kept.is_empty() && self.unchecked == 0
    }

    /// Put the `freshness` object on the result — or leave the result alone
    /// when there is nothing to disclose.
    pub(in crate::mcp::server) fn attach(self, mut value: Value) -> Value {
        if self.is_silent() {
            return value;
        }
        let Some(obj) = value.as_object_mut() else {
            return value;
        };
        obj.insert("freshness".to_string(), self.into_json());
        value
    }

    fn into_json(self) -> Value {
        let stale_kept: usize = self.kept.values().sum();
        json!({
            "reindex_queued": self.reindex_queued,
            "stale_kept": stale_kept,
            "unchecked": self.unchecked,
            "note": self.note(),
        })
    }

    fn note(&self) -> String {
        let mut parts = Vec::new();
        if self.reindex_queued > 0 {
            parts.push(format!(
                "{} file(s) in this result changed on disk and were queued for re-indexing. \
                 This answer comes from the index as it was — line numbers and snippets \
                 from those files may predate your last edit; call again to read the \
                 refreshed index.",
                self.reindex_queued
            ));
        }
        // Changed-and-kept and never-checked are different facts. Files past the
        // scan cap were not compared with the disk at all, so counting them as
        // "changed on disk" reported 8 changed files for 40 untouched ones (B7,
        // 2026-09-29 usage evaluation). The wording of the two kept sentences is
        // the pre-2.3b one: only what happens to a changed file moved — queued
        // instead of re-indexed in the call — and that is the sentence above.
        let kept = !self.kept.is_empty();
        let unchecked = self.unchecked > 0;
        if kept || unchecked {
            parts.push(match (kept, unchecked) {
                (true, false) => format!(
                    "{}. Their line numbers and snippets may predate your last edit — \
                     re-run the query, or pass an explicit file_path tool for those files.",
                    self.kept_head()
                ),
                (false, _) => format!(
                    "{} file(s) in this result were not checked against the disk (only \
                     the first {} are, per call). If you edited any of them, their line \
                     numbers and snippets may predate the edit — narrow the query to \
                     re-check them.",
                    self.unchecked, RESULT_REFRESH_SCAN_CAP
                ),
                (true, true) => format!(
                    "{}, and {} more were not checked (only the first {} are, per \
                     call). Line numbers and snippets from those files may predate your \
                     last edit — re-run or narrow the query.",
                    self.kept_head(),
                    self.unchecked,
                    RESULT_REFRESH_SCAN_CAP
                ),
            });
        }
        parts.join(" ")
    }

    /// "Some files in this result changed on disk and were not re-indexed
    /// (<reason>)" — the reasons are the kinds in `kept`, in the enum's order.
    fn kept_head(&self) -> String {
        let reasons: Vec<String> = self.kept.keys().map(|why| self.reason(why)).collect();
        format!(
            "Some files in this result changed on disk and were not re-indexed ({})",
            reasons.join(", ")
        )
    }

    fn reason(&self, why: &Kept) -> String {
        match why {
            Kept::Budget => "per-call budget".to_string(),
            Kept::Unreadable => "unreadable from disk".to_string(),
            Kept::ReadOnly => "this server is a read-only secondary".to_string(),
            Kept::NewerIndex => {
                let (their, ours) = self.newer.unwrap_or_default();
                format!("this index was built by a newer code-graph, index v{their} > this server v{ours}")
            }
            Kept::NotQueued => "the refresh queue is full or the indexer is stopping".to_string(),
        }
    }
}
