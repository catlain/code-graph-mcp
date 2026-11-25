// `pub(crate)` for one item only: `helpers::count_range_hint`, which
// `mcp::tools` calls so the published schema text is DERIVED from
// `COUNT_RANGES` instead of restating its numbers. Everything else in here
// stays `pub(super)`.
pub(crate) mod helpers;
mod query_ctx;
mod stale_signal;
mod tools;

pub(crate) use query_ctx::QueryCtx;
pub(crate) use stale_signal::StaleSignal;

use helpers::*;

use anyhow::{anyhow, Result};
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};

/// MCP `instructions` field (quiet variant) returned by `initialize` when
/// `CODE_GRAPH_QUIET_HOOKS=1` — a one-line pointer to the full decision table.
///
/// Module-level `pub const` (not function-local) so `tests/doc_cli_alignment.rs`
/// can scan every `` `code-graph-mcp <cmd> [--flags]` `` token in it against the
/// real clap surface. This string + the `.claude/plugin_code_graph_mcp.md` detail
/// doc are the two steering "sync faces" that (unlike the CLAUDE.md managed block)
/// have no generator↔mirror byte check — see [`project_claude_md_steering`].
// Two self-contained seams lifted out of this file (audit 2026-08-22 P2-8),
// which had grown to ~2,850 lines of production code spanning startup
// indexing, cache invalidation, lock recovery, dispatch, and these. Both are
// `impl McpServer` blocks in their own files: same type, same privacy scope,
// no API change.
mod actor;
mod backfill;
mod freshness;
mod idle;
mod panic_guard;
use actor::ActorHandle;
use freshness::{
    collect_result_paths, input_candidates, FreshnessDisclosure, RESULT_REFRESH_TOOLS,
    SYMBOL_ADDRESSING_TOOLS,
};

pub const INSTRUCTIONS_QUIET: &str = "code-graph-mcp ready: `code-graph-mcp callgraph X` / `impact X` / `affected <files>` / `refs X` / `show X` / `overview <dir>`; all commands: `code-graph-mcp --help`.";

/// MCP `instructions` field (default/noisy variant). v0.49: CLI form leads. In
/// Claude Code the MCP tools are deferred (a ToolSearch load must precede the
/// first call) while Bash is always live — the only conversions observed on real
/// coding nights (2026-06-12) were CLI invocations seconds after a deny. Trigger
/// phrases keep the literal questions first (routing memo). Drift-checked against
/// the live clap CLI by `tests/doc_cli_alignment.rs`.
pub const INSTRUCTIONS_NOISY: &str = concat!(
    "Code Graph MCP \u{2014} project indexed. Fastest path is the CLI via Bash (no tool loading): ",
    "\"who calls X?\" \u{2192} `code-graph-mcp callgraph X`; before changing a fn's signature \u{2192} `code-graph-mcp impact X`; tests to re-run after changing files \u{2192} `code-graph-mcp affected <files>`; rename/remove audit \u{2192} `code-graph-mcp refs X`, then `grep -w X`; ",
    "module map \u{2192} `code-graph-mcp overview <dir>`; symbol source \u{2192} `code-graph-mcp show X`; text search with AST context \u{2192} `code-graph-mcp grep \"pat\" [paths]` (-i/-w/-F/-l, -c count, -t <lang>/-g <glob> scope, -A/-B/-C ctx, -M col-cap; grep exits).\n",
    "MCP tools (same data; load via ToolSearch): get_call_graph, get_ast_node include_impact=true, find_references, semantic_code_search for concept search without an exact symbol.\n",
    "The graph holds the calls it could resolve: dynamic dispatch, reflection and unresolved imports leave no edge, so an empty caller list is not proof that nothing calls X.\n",
    "Still Grep for exact strings/regex; still Read files you will edit.\n",
    "Diagnostics: `code-graph-mcp health-check`."
);

// Compile-time guard: calibrated from observed Claude Code truncation at ~2048
// bytes; 1500 leaves ~25% margin. Future edits that blow the budget fail
// `cargo check` instead of silently getting truncated.
const _: () = assert!(
    INSTRUCTIONS_NOISY.len() <= 1500,
    "MCP noisy instructions exceed 1500-byte budget; Claude Code will truncate."
);
// The quiet variant had no budget at all, and it grew in the same edit that grew
// the noisy one (pre-ship review). It is a one-line pointer, so 400 is generous
// and still catches anyone turning it back into prose.
const _: () = assert!(
    INSTRUCTIONS_QUIET.len() <= 400,
    "MCP quiet instructions exceed 400-byte budget; it is meant to be one line."
);

/// Arguments the handlers genuinely HONOR but the published schema does not
/// declare — `("*", arg)` for every tool, `(tool_name, arg)` for one.
///
/// `note_ignored_arguments` reports "the tool did nothing with this", and the
/// schema is the wrong source of truth for that claim on its own: an honored
/// argument that is merely undocumented would be reported as dropped while it is
/// in force, which inverts the whole point of the disclosure. `function_name` is
/// the live legacy alias for `get_call_graph`'s `symbol_name` (callgraph.rs) and
/// `skip_indexing` is read by every tool through `should_skip_indexing`
/// (helpers.rs) — a caller passing either gets the behaviour it asked for.
///
/// The other undeclared-but-read keys in this crate — `confirm` (rebuild_index),
/// `min_lines` / `ignore_paths` (find_dead_code) — belong to tools with no
/// published schema at all, which are skipped before this list is consulted, so
/// listing them here would be dead configuration. `test_no_new_undeclared_mcp_args`
/// in tests/hardening.rs pins that whole set: adding a handler that reads a new
/// undeclared key fails there until it is classified here.
const HONORED_UNDECLARED_ARGS: &[(&str, &str)] = &[
    ("*", "skip_indexing"),
    ("get_call_graph", "function_name"),
    // `ast_search` spells this filter `type`; its sibling `semantic_code_search`
    // (and CLI `search` / `dead-code`) spell it `node_type`, so callers carry the
    // wrong one over. The handler honors both (ast_search.rs) — without this
    // entry the very response that applied the filter also announced it had
    // ignored the argument.
    ("ast_search", "node_type"),
];

/// The mirror image of [`HONORED_UNDECLARED_ARGS`]: arguments a tool DECLARES
/// and honors in one mode, while the other mode's backend never reads them.
///
/// `(tool, the argument that selects the mode, the arguments that mode drops)`.
///
/// `get_call_graph` with `route_path` delegates the whole call to
/// `tool_trace_http_chain`, which reads `route_path`, `depth`,
/// `include_middleware`, `include_tests` and `min_confidence` — and nothing
/// else (audit 2026-08-29 CON-14). So `file_path`, `direction` and `compact`
/// are all inert there. `compact` was missed on the first pass and found by
/// pre-tag review: it is the one whose description makes no exception at all
/// ("Compact mode: name+file+depth only"), so a caller asking a route trace for
/// a smaller answer got the full one with nothing to indicate it — the very
/// shape this table exists to disclose.
///
/// The schema cannot express a per-mode property set, and the descriptions
/// carry it unevenly: `direction`'s says "ignored when route_path is set",
/// the other two say nothing. Disclosure at answer time is the one channel that
/// cannot go stale relative to the code.
///
/// `max_tokens` (P1 #2) selects the budgeted answer, which is built from the
/// full envelope and sized to the budget, so `compact` does nothing beside it.
/// A numeric selector counts as selected when it is a number.
const MODE_INERT_ARGS: &[(&str, &str, &[&str])] = &[
    (
        "get_call_graph",
        "route_path",
        &["compact", "direction", "file_path", "max_tokens"],
    ),
    ("get_call_graph", "max_tokens", &["compact"]),
    ("project_map", "max_tokens", &["compact"]),
    ("module_overview", "max_tokens", &["compact"]),
    ("get_ast_node", "max_tokens", &["compact"]),
];

/// `(tool, argument, gate)` — `argument` is read only when `gate` is present and
/// true. Used by `note_clamped_arguments` so a clamp is not reported for a value
/// the call never consulted: `similar_top_k: 9999` without `include_similar`
/// reaches no code that could clamp it, and saying it was clamped is a small
/// false statement inside a field whose whole job is to stop those.
///
/// This is a mirror of handler logic and therefore the piece that can drift; it
/// is pinned in BOTH directions by
/// `a_clamp_is_not_reported_for_an_argument_the_gate_left_unread`.
///
/// Coarse on purpose: it models the boolean gate only. `module_overview` also
/// ignores `deps_depth` when `path` names a directory rather than a file, and
/// that shape is NOT modelled here — a directory call with an out-of-range
/// `deps_depth` still reports the clamp. Stated rather than silently approximated.
const READ_GATES: &[(&str, &str, &str)] = &[
    ("get_ast_node", "similar_top_k", "include_similar"),
    ("module_overview", "deps_depth", "include_deps"),
    ("project_map", "centrality_limit", "include_centrality"),
];

use super::metrics::ErrKind;
use super::protocol::{JsonRpcRequest, JsonRpcResponse};
use super::tools::ToolRegistry;
use crate::domain::CODE_GRAPH_DIR;
use crate::embedding::model::EmbeddingModel;
use crate::indexer::lock::{
    acquire_index_lock_at_startup, release_index_lock, try_acquire_index_lock,
};
use crate::indexer::pipeline::{
    remove_stale_indexing_status, run_full_index, run_incremental_index_cached, IndexPhase,
    IndexStats, INDEXING_STATUS_FILE,
};
use crate::indexer::watcher::{FileWatcher, WatchEvent};
use crate::search::fusion::weighted_rrf_fusion;
use crate::storage::db::Database;
use crate::storage::queries;

/// Whether a symbol is a test-only symbol (by name or file path convention).
pub(super) fn is_test_symbol(name: &str, file_path: &str) -> bool {
    crate::domain::is_test_symbol(name, file_path)
}

/// Lock a Mutex, recovering from poison but logging a warning.
pub(super) fn lock_or_recover<'a, T>(mutex: &'a Mutex<T>, label: &str) -> MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|e| {
        tracing::warn!(
            "Recovering poisoned mutex ({}): prior panic in critical section",
            label
        );
        e.into_inner()
    })
}

pub(super) struct WatcherState {
    pub(super) _watcher: FileWatcher,
    pub(super) receiver: mpsc::Receiver<WatchEvent>,
}

/// Debounce interval for no-watcher incremental checks.
pub(super) const INCREMENTAL_DEBOUNCE_SECS: u64 = 30;

/// Upper bound on how long a session may answer from an index that no
/// incremental scan has revalidated, *while a watcher is active*.
///
/// The watcher is trusted but not infallible: `notify` reports backend errors
/// (inotify watch-limit exhaustion, network filesystems, container bind mounts)
/// through the error callback, which only logs — the `FileWatcher` object stays
/// in place, so `is_watching()` keeps reporting true while no event ever
/// arrives again. Before this backstop the no-event branch simply skipped the
/// rescan, making staleness in that state unbounded for the whole session.
/// Five minutes is far above the cost of a merkle stat pass and far below "the
/// rest of the session".
pub(super) const WATCHER_BACKSTOP_SECS: u64 = 300;

/// Minimum spacing between secondary → primary lock re-acquisition attempts.
pub(super) const PROMOTION_RETRY_SECS: u64 = 30;

/// Freshness timings, held as server state rather than read from consts at the
/// use site.
///
/// These used to be `#[cfg(test)]`-swapped constants, which made the branches
/// they gate untestable: with every interval compiled to 0 in test builds,
/// deleting a debounce branch outright left the suite green. As fields, a test
/// can set a *non-zero* interval and observe suppression, and a zero one and
/// observe the rescan — so each branch has a case that turns red when it is
/// removed.
#[derive(Debug, Clone, Copy)]
pub(super) struct TimingConfig {
    /// Debounce for the rescan taken when no watcher is active.
    pub(super) incremental_debounce: std::time::Duration,
    /// Backstop rescan interval while a watcher IS active (see [`WATCHER_BACKSTOP_SECS`]).
    pub(super) watcher_backstop: std::time::Duration,
    /// Throttle for secondary → primary re-acquisition attempts.
    pub(super) promotion_retry: std::time::Duration,
}

impl Default for TimingConfig {
    fn default() -> Self {
        Self {
            incremental_debounce: std::time::Duration::from_secs(INCREMENTAL_DEBOUNCE_SECS),
            watcher_backstop: std::time::Duration::from_secs(WATCHER_BACKSTOP_SECS),
            promotion_retry: std::time::Duration::from_secs(PROMOTION_RETRY_SECS),
        }
    }
}

impl TimingConfig {
    /// Timings for unit tests: preserves the pre-existing test behaviour (the
    /// no-watcher debounce was compiled to 0, and no backstop existed at all)
    /// so tests that don't care about timing keep their old semantics. Tests
    /// that DO care set the field they exercise explicitly.
    #[cfg(test)]
    fn for_tests() -> Self {
        Self {
            incremental_debounce: std::time::Duration::ZERO,
            watcher_backstop: std::time::Duration::from_secs(3600),
            promotion_retry: std::time::Duration::ZERO,
        }
    }
}

/// How long an incremental waits for a backfill it asked to yield (D1): one batch
/// of 32 nodes, plus a model load when the backfill is just starting. Past it the
/// incremental skips and stays owed via `pending_incremental`. (It waited 2 s and
/// asked nothing before.) Short in tests, where no backfill answers the skip-path
/// test's request.
#[cfg(not(test))]
const EMBEDDING_YIELD_WAIT_SECS: u64 = 20;
#[cfg(test)]
const EMBEDDING_YIELD_WAIT_SECS: u64 = 2;

/// Poll interval for the no-traffic embedding backfill driver.
/// Nodes can be added to the index by a SHORT-LIVED CLI process — the PreToolUse
/// grep/read/edit hooks call `ensure_file_indexed` with `model=None` for speed — which
/// never triggers the server's tool-call-gated `ensure_indexed` backfill. With the file
/// watcher off, such a session would strand those nodes unembedded until restart. This
/// interval bounds how long the long-lived primary server takes to notice and embed them.
/// In tests, poll fast so the driver converges within the test timeout.
#[cfg(not(test))]
pub(super) const PERIODIC_BACKFILL_SECS: u64 = 60;
#[cfg(test)]
pub(super) const PERIODIC_BACKFILL_SECS: u64 = 1;

/// True if `e`'s anyhow cause chain contains a SQLite FOREIGN KEY constraint failure.
/// Matches the FULL chain (`{:#}`), not just the outer `to_string()`: the incremental
/// pipeline today surfaces rusqlite's message verbatim, but a future `.context()` wrapper
/// would hide it from a `to_string()` substring check and silently bypass the truncate+
/// rebuild recovery — regressing to the v0.11–0.14 "raw FK bubbles to the tool handler" bug.
fn is_fk_constraint_error(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains("FOREIGN KEY constraint failed")
}

#[cfg(test)]
thread_local! {
    /// One-shot seam letting a test drive the REAL FK-recovery arm.
    ///
    /// The arm cannot be reached by black-box injection — the original in-flight
    /// FK race needs orphan rows that `get_inbound_cross_file_edges` filters out
    /// — so the arm shipped with no end-to-end coverage at all, and the test
    /// named after it re-implemented the recovery inline: DELETE, commit, then
    /// rebuild, a verbatim copy of the shape the arm was fixed AWAY from. Both
    /// halves of that are the failure: reverting the production call left the
    /// suite green, and the fixture preserved the bug as its own reference
    /// implementation (pre-tag review P2-4).
    ///
    /// Consumed before the incremental runs, so the committed index the arm
    /// wipes is the pre-existing one — which is what lets a test make the
    /// rebuilt index differ and catch a reader that is wrongly seeing it.
    static FORCE_FK_ERROR_ONCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// False in every non-test build, so the branch it guards folds away.
#[cfg(not(test))]
fn take_forced_fk_error() -> bool {
    false
}

#[cfg(test)]
fn take_forced_fk_error() -> bool {
    FORCE_FK_ERROR_ONCE.with(|f| f.replace(false))
}

/// Whether an indexing error is "another connection holds the write path right
/// now", as opposed to a real failure.
///
/// The server writes from more than one connection (the startup-repair thread,
/// the embedding backfill, and — after a secondary→primary promotion — the
/// read-write handle opened at promotion). WAL absorbs most of that through
/// `busy_timeout`, but a deferred read transaction that must upgrade to a write
/// after another connection committed fails immediately with
/// `SQLITE_BUSY_SNAPSHOT`, which the busy handler never retries. Surfacing that
/// as a tool error would fail a perfectly good query for a transient condition;
/// the caller instead keeps the incremental owed and retries on the next call.
fn is_db_busy_error(e: &anyhow::Error) -> bool {
    let msg = format!("{e:#}");
    msg.contains("database is locked") || msg.contains("database table is locked")
}

/// Token threshold for auto-compressing tool results.
/// Results exceeding this estimated token count are returned as summaries
/// with node_ids for expansion via get_ast_node.
pub(super) const COMPRESSION_TOKEN_THRESHOLD: usize = 2000;

/// Result of fuzzy name resolution.
pub(super) enum FuzzyResolution {
    /// Exactly one candidate matched — use this name.
    Unique(String),
    /// Multiple candidates. Carries the CANDIDATES, not pre-rendered JSON: each
    /// consumer needs a different envelope (an error object for the by-name
    /// lookups, a "did you mean" empty-result envelope for `get_call_graph`), and
    /// rendering early is what let four hand-written shapes accumulate for one
    /// verdict (2026-08-16 audit §四/§六). Render with
    /// `crate::resolve::ambiguity_response` or `candidates_to_json`.
    Ambiguous(Vec<queries::NameCandidate>),
    /// No candidate outside test code, as `crate::resolve::FuzzyResolution`
    /// says: test code alone may define the name (D#440).
    NotFound,
}

/// The `note` an answer carries when the fuzzy step resolved `typed` to
/// another name (D#431). Without it `get_call_graph` and `find_references`
/// answered flask's `Flask.route` for `FlaskGroup` with nothing but the
/// changed `function` / `symbol` field to show it; CLI `callgraph` and `refs`
/// print "Resolved 'X' → 'Y'" on stderr, which an MCP answer does not have.
/// Their wording, which claims nothing about `X`: the step also runs on a name
/// defined only in test files, or with no edges, so "no exact match" was false
/// there (0.171.3 pre-tag review).
pub(super) fn fuzzy_switch_note(typed: &str, resolved: &str) -> Option<String> {
    (typed != resolved).then(|| format!("Resolved '{typed}' → '{resolved}'."))
}

/// Result from background startup indexing, consumed by post-index processing.
pub(super) struct StartupIndexResult {
    pub(super) files_indexed: usize,
    pub(super) nodes_created: usize,
    pub(super) edges_created: usize,
    pub(super) elapsed_ms: u64,
    pub(super) was_full: bool,
    pub(super) new_cache: Option<crate::indexer::merkle::DirectoryCache>,
    pub(super) stats: IndexStats,
}

/// Background indexing state: tracks startup indexing lifecycle.
pub(super) struct IndexingState {
    /// Set to true when `notifications/initialized` is received, signaling
    /// the main loop to run initial indexing and auto-start the file watcher.
    pub(super) startup_index_pending: Mutex<bool>,
    /// True while background startup indexing is running.
    pub(super) startup_indexing: Arc<AtomicBool>,
    /// Signaled when background startup indexing completes.
    pub(super) startup_indexing_done: Arc<(Mutex<bool>, Condvar)>,
    /// Pending result from background startup indexing, consumed by post-index processing.
    pub(super) startup_index_result: Arc<Mutex<Option<StartupIndexResult>>>,
    /// Error message from a failed background startup indexing attempt.
    pub(super) startup_index_error: Arc<Mutex<Option<String>>>,
    /// True while a background embedding thread is running.
    pub(super) embedding_in_progress: Arc<AtomicBool>,
    /// True once the Phase-3 startup repair has run in this session.
    /// Used to guarantee `repair_null_context_strings` fires exactly once per process,
    /// covering the case where a prior session crashed mid-Phase-3 and left nodes
    /// with NULL context_string.
    pub(super) startup_repair_done: Arc<AtomicBool>,
    /// True once the periodic no-traffic backfill driver has been spawned this
    /// session. `start_post_index_services` runs on every tool call, so this guards
    /// the driver thread to exactly one per process.
    pub(super) periodic_backfill_started: Arc<AtomicBool>,
    /// Set when a watcher-triggered incremental was SKIPPED mid-flight (background
    /// embedding held the write path past the wait deadline). `drain_watcher_events`
    /// already consumed the signal that triggered it, so without this the change would
    /// strand until an unrelated future edit re-signals or the server restarts. The
    /// next `ensure_indexed` honors this flag and runs the owed incremental even with
    /// no fresh watcher event; cleared once an incremental actually completes.
    pub(super) pending_incremental: Arc<AtomicBool>,
    /// Set by an incremental that finds a backfill holding the write path: the
    /// backfill stops at its next batch boundary and releases it (D1, 2026-09-28
    /// usage evaluation — a first backfill runs for minutes, and a skip-only wait
    /// left that whole window's edits out of every answer). Cleared when the
    /// incremental is done; the backfill is then respawned.
    pub(super) embedding_yield: Arc<AtomicBool>,
}

impl IndexingState {
    fn new() -> Self {
        Self {
            startup_index_pending: Mutex::new(false),
            startup_indexing: Arc::new(AtomicBool::new(false)),
            startup_indexing_done: Arc::new((Mutex::new(false), Condvar::new())),
            startup_index_result: Arc::new(Mutex::new(None)),
            startup_index_error: Arc::new(Mutex::new(None)),
            embedding_in_progress: Arc::new(AtomicBool::new(false)),
            startup_repair_done: Arc::new(AtomicBool::new(false)),
            periodic_backfill_started: Arc::new(AtomicBool::new(false)),
            pending_incremental: Arc::new(AtomicBool::new(false)),
            embedding_yield: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Cached query results with TTL-based invalidation.
///
/// Project scoping (daemon-query-actorization 3.2): keys are bare paths —
/// safe today because one McpServer instance IS one project domain (single
/// `db`, single `project_root`, one actor; one server per process via
/// `from_project_root`, no multi-project routing exists in this fork), so
/// cross-project key collisions cannot occur. Cross-instance concurrency is
/// handled by the index file lock (primary/secondary), and a secondary
/// instance never funnels another project's data through this cache. When C3
/// daemonizes multiple projects into one process, this state moves down with
/// the per-project ProjectActor (the writer side already invalidates it from
/// write commands: actor/writer.rs, actor/rebuild.rs) — re-keying to
/// (project_id, path) now would be over-design.
pub(crate) struct CacheState {
    /// Cached project_map result: (timestamp, json_value). Invalidated on re-index.
    pub(super) cached_project_map: Mutex<Option<(std::time::Instant, serde_json::Value)>>,
    /// Cached module_overview results: path -> (timestamp, json_value). Invalidated on re-index.
    pub(super) cached_module_overviews:
        Mutex<std::collections::HashMap<String, (std::time::Instant, serde_json::Value)>>,
}

impl CacheState {
    fn new() -> Self {
        Self {
            cached_project_map: Mutex::new(None),
            cached_module_overviews: Mutex::new(std::collections::HashMap::new()),
        }
    }
}

/// MCP server for code graph operations. Single-threaded (stdio loop).
///
/// Lock ordering (acquire in this order to avoid deadlocks):
///   1. indexing.startup_index_pending
///   2. indexed
///   3. dir_cache / last_incremental_check / last_index_stats
///   4. watcher
///   5. cache.cached_project_map / cache.cached_module_overviews
///   6. embedding_model
///   7. promoted_db (innermost; `write_db()` may be called under 6 but never
///      the reverse, and it must NOT be re-entered while a `WriteDb` is alive)
///   8. metrics
///
/// `last_promotion_attempt` is leaf-only (taken and released inside
/// `try_promote_to_primary` before any other lock).
///
// 3.3: test-only progress tap callback (see `McpServer::progress_tap`).
// Absent from every non-test build.
#[cfg(test)]
pub(super) type ProgressTap = std::sync::Arc<dyn Fn(&str, usize, usize) + Send + Sync>;

/// In practice, only one lock is held at a time due to the single-threaded
/// stdio loop. This ordering documents the safe sequence if concurrency is added.
pub struct McpServer {
    pub(super) registry: ToolRegistry,
    pub(super) db: Database,
    pub(super) embedding_model: Arc<Mutex<Option<EmbeddingModel>>>,
    pub(super) project_root: Option<PathBuf>,
    pub(super) indexed: Mutex<bool>,
    pub(super) watcher: Arc<Mutex<Option<WatcherState>>>,
    pub(super) last_incremental_check: Mutex<std::time::Instant>,
    pub(super) dir_cache: Mutex<Option<crate::indexer::merkle::DirectoryCache>>,
    /// 3.3: test-only progress tap, replacing the removed stdio progress
    /// notifications. The transaction-visibility tests in tests.rs need an
    /// event-driven sampler during inline indexing and `wipe_and_rebuild`;
    /// production progress goes to `tracing` (the C2 HTTP transport has no
    /// notification channel). Absent from every non-test build.
    #[cfg(test)]
    pub(super) progress_tap: Mutex<Option<ProgressTap>>,
    /// Background indexing state (startup indexing lifecycle + embedding flag).
    pub(super) indexing: IndexingState,
    /// Cached query results (project_map, module_overviews) with TTL invalidation.
    pub(super) cache: std::sync::Arc<CacheState>,
    /// Freshness signal read-side contexts share (armed by the 2.3 writer).
    pub(super) stale: std::sync::Arc<StaleSignal>,
    /// The project's one write-side worker for query-time freshness (2.3):
    /// classified refresh plans go to it and the query never waits (D1).
    /// Joined in `Drop` before the index lock is released.
    actor: ActorHandle,
    /// Last indexing stats (skipped files, truncations) for observability.
    pub(super) last_index_stats: Mutex<IndexStats>,
    /// Aggregated session metrics, flushed to .code-graph/usage.jsonl at shutdown.
    pub(super) metrics: Mutex<super::metrics::SessionMetrics>,
    /// True if this instance holds the index lock (primary indexer).
    /// Secondary instances skip indexing/watching and read the DB in read-only mode.
    ///
    /// Mutable state, not a construction-time constant: a secondary re-attempts
    /// the lock from `ensure_indexed` (throttled by `timing.promotion_retry`)
    /// and flips this on when the previous primary is gone. Read through
    /// [`McpServer::is_primary`].
    is_primary: Arc<AtomicBool>,
    /// Held lock file handle — on Unix, flock is released when this is dropped.
    /// Behind a mutex because promotion installs it after construction.
    _index_lock: Arc<Mutex<Option<std::fs::File>>>,
    /// Read-write DB handle opened at promotion time. `None` for an instance
    /// that was primary from the start (its `db` is already read-write) and for
    /// a secondary that never won the lock. See [`McpServer::write_db`].
    promoted_db: Arc<Mutex<Option<Database>>>,
    /// Last secondary → primary re-acquisition attempt (throttle anchor).
    last_promotion_attempt: Mutex<std::time::Instant>,
    /// Last MCP request arrival (idle-demotion heartbeat). Updated at the top
    /// of `handle_message`; read by the idle-demotion checker (see `idle.rs`).
    last_request_at: Arc<Mutex<std::time::Instant>>,
    /// Freshness/debounce timings (see [`TimingConfig`]).
    pub(super) timing: TimingConfig,
    /// Max files re-indexed per result-set refresh (see
    /// [`crate::indexer::resync::RESYNC_BUDGET`]).
    /// Overridable via `CODE_GRAPH_RESYNC_BUDGET`, the same knob the CLI resync uses.
    pub(super) result_refresh_budget: usize,
}

/// A database handle valid for WRITES.
///
/// For an instance that was primary from the start this is just `&self.db`. An
/// instance promoted from secondary keeps `db` read-only — SQLite cannot
/// re-flag an already-open connection — and writes through the read-write
/// connection opened at promotion. Both live in this process, so the read-only
/// handle sees the writer's commits through WAL.
pub(super) enum WriteDb<'a> {
    Startup(&'a Database),
    Promoted(MutexGuard<'a, Option<Database>>),
}

impl std::ops::Deref for WriteDb<'_> {
    type Target = Database;
    fn deref(&self) -> &Database {
        match self {
            WriteDb::Startup(db) => db,
            // Only ever constructed from a `Some`; see `McpServer::write_db`.
            WriteDb::Promoted(guard) => guard
                .as_ref()
                .expect("promoted write handle is present by construction"),
        }
    }
}

impl McpServer {
    fn open_db(db_path: &Path) -> Result<Database> {
        // Always open with vec support — model may be downloaded later (hot-loading)
        // and the background embedding thread needs vec tables to exist.
        // 3.4: legal writer path — the server process is the primary writer
        // from construction (from_project_root / first build).
        Database::open_with_vec(db_path)
    }

    /// Open the DB with the flag set appropriate for this instance's role.
    /// Primary (holds flock): full read-write, migrations enabled.
    /// Secondary (flock denied): strict read-only. We briefly wait for the
    /// primary to bootstrap the DB and then bail if it never appears, rather
    /// than fall through to read-write — a read-write open would run
    /// migrations and potentially `DELETE FROM nodes/edges/files` on the
    /// primary's DB via the INDEX_VERSION sweep at `db.rs:138-141`, defeating
    /// the whole purpose of the primary/secondary split.
    fn open_db_for_role(db_path: &Path, is_primary: bool) -> Result<Database> {
        if is_primary {
            return Self::open_db(db_path);
        }
        // Poll up to SECONDARY_DB_WAIT for primary to create the file.
        const SECONDARY_DB_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
        let deadline = std::time::Instant::now() + SECONDARY_DB_WAIT;
        while !db_path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if !db_path.exists() {
            anyhow::bail!(
                "Secondary instance cannot open DB at {}: the primary has not yet \
                 bootstrapped the index. Wait for the primary to finish its initial \
                 indexing, then restart this instance.",
                db_path.display()
            );
        }
        Database::open_readonly(db_path).map_err(|e| {
            anyhow::anyhow!(
                "Secondary read-only open failed at {}: {}. \
                 Primary may be mid-bootstrap — retry in a moment.",
                db_path.display(),
                e
            )
        })
    }

    /// Create from project root path: auto-creates .code-graph/ directory and its git ignore rule
    pub fn from_project_root(project_root: &Path) -> Result<Self> {
        let db_dir = project_root.join(CODE_GRAPH_DIR);
        // Same refusal the CLI index path makes: a symlinked `.code-graph`
        // relocates the whole data directory outside the project root and
        // `create_dir_all` calls that success (audit 2026-08-29 SEC-03).
        crate::utils::owned::ensure_owned_dir(&db_dir)?;
        let db_path = db_dir.join("index.db");

        // Ensure git ignores .code-graph/ (via info/exclude). Shared with the CLI index
        // commands so the two entry points cannot drift: this used to be the
        // ONLY writer, which left pure-CLI installs (hook-driven
        // `incremental-index`, MCP server never started) one `git add -A` away
        // from committing a multi-hundred-MB index (audit 2026-08-02 DB-4).
        crate::utils::gitignore::ensure_code_graph_dir_ignored(project_root);

        let index_lock = acquire_index_lock_at_startup(&db_dir);
        let is_primary = index_lock.is_some();

        let embedding_model = Arc::new(Mutex::new(EmbeddingModel::load()?));
        let cache = Arc::new(CacheState::new());
        let stale = Arc::new(StaleSignal::new());
        // One flag for the server and its actor: the actor re-reads it per
        // command, so it must be the same atomics the demotion path flips.
        let is_primary_flag = Arc::new(AtomicBool::new(is_primary));
        // 3.5: spawn BEFORE the read connection opens. The actor's first-build
        // step is the snapshot install (inside `spawn`), which must land before
        // any descriptor lands on index.db — POSIX rename swaps the inode, and a
        // pre-install open would keep reading the old (empty) file for the whole
        // session. With this order the connection below opens on installed data.
        let actor = ActorHandle::spawn(
            Some(project_root),
            Arc::clone(&is_primary_flag),
            Arc::clone(&embedding_model),
            Arc::clone(&cache),
            Arc::clone(&stale),
        );
        let db = Self::open_db_for_role(&db_path, is_primary)?;
        Ok(Self {
            registry: ToolRegistry::new(),
            db,
            embedding_model,
            project_root: Some(project_root.to_path_buf()),
            indexed: Mutex::new(false),
            watcher: Arc::new(Mutex::new(None)),
            last_incremental_check: Mutex::new(
                std::time::Instant::now() - std::time::Duration::from_secs(60),
            ),
            dir_cache: Mutex::new(None),
            #[cfg(test)]
            progress_tap: Mutex::new(None),
            indexing: IndexingState::new(),
            cache,
            stale,
            actor,
            last_index_stats: Mutex::new(IndexStats::default()),
            metrics: Mutex::new(super::metrics::SessionMetrics::new()),
            is_primary: is_primary_flag,
            _index_lock: Arc::new(Mutex::new(index_lock)),
            promoted_db: Arc::new(Mutex::new(None)),
            last_promotion_attempt: Mutex::new(std::time::Instant::now()),
            last_request_at: Arc::new(Mutex::new(std::time::Instant::now())),
            timing: TimingConfig::default(),
            result_refresh_budget: crate::indexer::resync::resync_budget(),
        })
    }

    /// Whether this instance currently holds the index lock (primary indexer).
    pub(super) fn is_primary(&self) -> bool {
        self.is_primary.load(Ordering::Acquire)
    }

    /// Handle to use for WRITES (indexing, repair, rebuild). See [`WriteDb`].
    ///
    /// Callers must bind the result to a local before using it across more than
    /// one expression, and must not call `write_db()` again while that local is
    /// alive — the promoted variant holds a non-reentrant mutex.
    pub(super) fn write_db(&self) -> WriteDb<'_> {
        let guard = lock_or_recover(&self.promoted_db, "promoted_db");
        if guard.is_some() {
            WriteDb::Promoted(guard)
        } else {
            drop(guard);
            WriteDb::Startup(&self.db)
        }
    }

    /// Whether this instance may write to the index: it holds the write role, and
    /// the index is not one a newer binary built. The second half is read live
    /// (see [`Database::newer_index_version`]), because the newer binary can
    /// rebuild the index while this server runs.
    pub(super) fn may_write_index(&self) -> bool {
        self.is_primary() && self.write_db().newer_index_version().is_none()
    }

    /// Re-attempt the index lock from a secondary instance, throttled.
    ///
    /// `try_acquire_index_lock` used to run exactly once, in the constructor, so
    /// a secondary stayed read-only for its entire process lifetime: once the
    /// primary exited, the session answered every query from a frozen index for
    /// the rest of the session, with no upper bound and — on the success path —
    /// no disclosure at all (only "not found" errors carry the secondary hint).
    /// Running here bounds that to `timing.promotion_retry` while keeping the
    /// common case (primary alive) to one throttled `flock` probe rather than
    /// one per tool call.
    ///
    /// Returns true when this call won the lock and the instance is now primary.
    fn try_promote_to_primary(&self) -> bool {
        let Some(root) = self.project_root.clone() else {
            return false;
        };
        {
            let mut last = lock_or_recover(&self.last_promotion_attempt, "last_promotion_attempt");
            if last.elapsed() < self.timing.promotion_retry {
                return false;
            }
            *last = std::time::Instant::now();
        }
        let db_dir = root.join(CODE_GRAPH_DIR);
        let Some(lock) = try_acquire_index_lock(&db_dir) else {
            return false;
        };
        // Writes need their own read-write connection: `self.db` was opened
        // read-only and stays the read path for the rest of the session.
        // 3.4: legal writer path — flock promotion grants the writer role.
        let write_db = match Database::open_with_vec(&db_dir.join("index.db")) {
            Ok(db) => db,
            Err(e) => {
                // Dropping `lock` releases the flock, so the next live primary
                // (or the next attempt) can take it.
                tracing::warn!(
                    "Won the index lock but could not open the DB read-write ({}) — staying secondary",
                    e
                );
                return false;
            }
        };
        // The lock is free because the old primary exited — possibly a newer
        // binary's server that rebuilt the index. Promoting would start the
        // startup repair and embedding, which write; stay a reader instead.
        if let Some(newer) = write_db.newer_index_version() {
            tracing::warn!(
                "Won the index lock, but the index was built by a newer code-graph (v{} > v{}) — staying secondary",
                newer,
                crate::domain::INDEX_VERSION
            );
            return false;
        }
        *lock_or_recover(&self.promoted_db, "promoted_db") = Some(write_db);
        *lock_or_recover(&self._index_lock, "index_lock") = Some(lock);
        self.is_primary.store(true, Ordering::Release);
        // The index we inherited is as stale as the moment the old primary died;
        // arm the owed flag so the caller's very next step is an authoritative
        // merkle rescan rather than a debounced one.
        self.indexing
            .pending_incremental
            .store(true, Ordering::Release);
        tracing::info!(
            "Acquired the index lock — promoted from secondary to primary; \
             indexing and file watching are now active."
        );
        self.start_post_index_services(&root);
        true
    }

    /// 3.5: the actor's first-build step — install a snapshot for `project_root`
    /// before ANY connection opens. Called from `ActorHandle::spawn` (pre-thread);
    /// `from_project_root` spawns the actor before opening its read connection
    /// for exactly this order: a pre-install descriptor pins the pre-rename
    /// inode (POSIX) and would keep reading the old file for the whole session.
    pub(in crate::mcp::server) fn install_snapshot_on_first_build(
        project_root: Option<&Path>,
        is_primary: &AtomicBool,
    ) {
        let Some(root) = project_root else { return };
        if !is_primary.load(Ordering::Acquire) {
            return;
        }
        if root.join(CODE_GRAPH_DIR).join("index.db").exists() {
            return;
        }
        Self::maybe_install_snapshot(root);
    }

    /// Attempt to install a snapshot for `project_root` without logging (no `&self`).
    /// Called from `ActorHandle::spawn` (via `install_snapshot_on_first_build`), the
    /// actor's first-build step, so before the db connection is opened.
    /// Succeeds silently, fails silently (snapshot is best-effort).
    fn maybe_install_snapshot(project_root: &Path) {
        let url = match crate::snapshot::resolve_snapshot_source(project_root) {
            Some(u) => u,
            None => {
                tracing::debug!("snapshot: no source configured, skipping pre-open install");
                return;
            }
        };
        match crate::snapshot::try_install(&url, project_root) {
            Ok(commit) => {
                tracing::info!(
                    "snapshot installed at commit {} (incremental drift-check will follow)",
                    commit
                );
            }
            Err(e) => {
                tracing::warn!("snapshot install failed ({}), will run full index", e);
            }
        }
    }

    #[cfg(test)]
    pub fn new_test() -> Self {
        let db = Database::open(Path::new(":memory:")).unwrap();
        let embedding_model = Arc::new(Mutex::new(None));
        let cache = Arc::new(CacheState::new());
        let stale = Arc::new(StaleSignal::new());
        // No project: nothing to refresh, `enqueue` reports "not queued".
        let actor = ActorHandle::spawn(
            None,
            Arc::new(AtomicBool::new(true)),
            Arc::clone(&embedding_model),
            Arc::clone(&cache),
            Arc::clone(&stale),
        );
        Self {
            registry: ToolRegistry::new(),
            db,
            embedding_model,
            project_root: None,
            indexed: Mutex::new(false),
            watcher: Arc::new(Mutex::new(None)),
            last_incremental_check: Mutex::new(
                std::time::Instant::now() - std::time::Duration::from_secs(60),
            ),
            dir_cache: Mutex::new(None),
            #[cfg(test)]
            progress_tap: Mutex::new(None),
            indexing: IndexingState::new(),
            cache,
            stale,
            actor,
            last_index_stats: Mutex::new(IndexStats::default()),
            metrics: Mutex::new(super::metrics::SessionMetrics::new()),
            is_primary: Arc::new(AtomicBool::new(true)),
            _index_lock: Arc::new(Mutex::new(None)),
            promoted_db: Arc::new(Mutex::new(None)),
            last_promotion_attempt: Mutex::new(std::time::Instant::now()),
            last_request_at: Arc::new(Mutex::new(std::time::Instant::now())),
            timing: TimingConfig::for_tests(),
            result_refresh_budget: crate::indexer::resync::RESYNC_BUDGET,
        }
    }

    #[cfg(test)]
    pub fn new_test_with_project(project_root: &Path) -> Self {
        let db_dir = project_root.join(CODE_GRAPH_DIR);
        std::fs::create_dir_all(&db_dir).unwrap();
        let db = Database::open(&db_dir.join("index.db")).unwrap();
        let embedding_model = Arc::new(Mutex::new(None));
        let cache = Arc::new(CacheState::new());
        let stale = Arc::new(StaleSignal::new());
        let actor = ActorHandle::spawn(
            Some(project_root),
            Arc::new(AtomicBool::new(true)),
            Arc::clone(&embedding_model),
            Arc::clone(&cache),
            Arc::clone(&stale),
        );
        Self {
            registry: ToolRegistry::new(),
            db,
            embedding_model,
            project_root: Some(project_root.to_path_buf()),
            indexed: Mutex::new(false),
            watcher: Arc::new(Mutex::new(None)),
            last_incremental_check: Mutex::new(
                std::time::Instant::now() - std::time::Duration::from_secs(60),
            ),
            dir_cache: Mutex::new(None),
            #[cfg(test)]
            progress_tap: Mutex::new(None),
            indexing: IndexingState::new(),
            cache,
            stale,
            actor,
            last_index_stats: Mutex::new(IndexStats::default()),
            metrics: Mutex::new(super::metrics::SessionMetrics::new()),
            is_primary: Arc::new(AtomicBool::new(true)),
            _index_lock: Arc::new(Mutex::new(None)),
            promoted_db: Arc::new(Mutex::new(None)),
            last_promotion_attempt: Mutex::new(std::time::Instant::now()),
            last_request_at: Arc::new(Mutex::new(std::time::Instant::now())),
            timing: TimingConfig::for_tests(),
            result_refresh_budget: crate::indexer::resync::RESYNC_BUDGET,
        }
    }

    /// Flush aggregated session metrics to .code-graph/usage.jsonl.
    /// Called once at server shutdown (EOF). Skips only when the session had
    /// neither tool calls nor in-window recommendation events — a 0-tool-call
    /// session that saw deny/hint/bypass/cli-use traffic still writes, so the
    /// deny→use funnel denominator includes non-converting sessions (without
    /// this, 0% conversion was structurally unobservable).
    ///
    /// It also CALLS `release_index_lock`, which is a documented no-op on both
    /// platforms — the lock is the open handle, so the real release is this
    /// server's `File` dropping at process exit. The call and its `is_primary`
    /// guard are kept as the statement of where release belongs; see
    /// [`crate::indexer::lock::release_index_lock`] for why unlinking the lock
    /// file instead would break mutual exclusion.
    pub fn flush_metrics(&self) {
        if let Some(ref root) = self.project_root {
            let metrics = lock_or_recover(&self.metrics, "metrics");
            let cg_dir = root.join(CODE_GRAPH_DIR);
            if !metrics.is_empty() || metrics.has_recs_in_window(&cg_dir) {
                metrics.flush(&cg_dir.join("usage.jsonl"), env!("CARGO_PKG_VERSION"));
            }
            if self.is_primary() {
                release_index_lock(&cg_dir);
            }
        }
    }

    /// Run startup tasks if triggered by `notifications/initialized`.
    /// Called from the main loop after each message. Spawns background indexing
    /// (non-blocking) and starts watcher/embedding once indexing completes.
    /// Secondary instances (no index lock) skip indexing and watcher entirely.
    pub fn run_startup_tasks(&self) {
        // Phase 1: On notifications/initialized, spawn background indexing
        let pending = {
            let mut guard = lock_or_recover(
                &self.indexing.startup_index_pending,
                "startup_index_pending",
            );
            let was_pending = *guard;
            *guard = false;
            was_pending
        };

        if pending {
            let project_root = match &self.project_root {
                Some(p) => p.clone(),
                None => return,
            };

            // Secondary instances: skip indexing/watcher, but still do embedding
            if !self.is_primary() {
                // Secondaries never index, so nothing on this path would ever clear
                // a progress file orphaned by a killed primary. Stale-only removal:
                // a LIVE primary's file has a fresh mtime and is left untouched.
                remove_stale_indexing_status(&project_root);
                let has_data = queries::get_index_status(self.db.conn(), false)
                    .map(|s| s.files_count > 0)
                    .unwrap_or(false);
                if has_data {
                    *lock_or_recover(&self.indexed, "indexed") = true;
                    tracing::info!("Secondary instance: using existing index (read-only).");
                    // Embedding uses its own DB connection and is append-only — safe for secondary
                    self.spawn_background_embedding();
                } else {
                    tracing::info!("Secondary instance: no index available yet. Queries will work once the primary instance finishes indexing.");
                }
                return;
            }

            let is_indexed = *lock_or_recover(&self.indexed, "indexed");
            if !is_indexed {
                let has_existing = queries::get_index_status(self.db.conn(), false)
                    .map(|s| s.files_count > 0)
                    .unwrap_or(false);
                // Take dir_cache for background thread (incremental can use it)
                let dir_cache = if has_existing {
                    lock_or_recover(&self.dir_cache, "dir_cache").take()
                } else {
                    None
                };
                self.spawn_startup_indexing(project_root, has_existing, dir_cache);
                // The watcher and other post-index services wait for the first tool call
                // (consume_startup_index_result), but the embedding backfill driver must
                // run even in a NO-tool-call session — that's exactly when out-of-band
                // CLI/hook node additions would otherwise strand unembedded. It polls the
                // DB independently and no-ops while the startup backfill holds the flag.
                if cfg!(feature = "embed-model") {
                    self.spawn_periodic_backfill();
                }
                return;
            }

            // Already indexed — just start watcher + embedding
            self.start_post_index_services(&project_root);
            return;
        }

        // Phase 2: Check if background indexing completed, do post-index work
        self.consume_startup_index_result();
    }

    /// Spawn a background thread for startup indexing (non-blocking).
    /// Writes progress to `.code-graph/indexing-status.json` for statusline.
    ///
    /// Write-access model: SQLite WAL mode with busy_timeout=5000ms.
    /// Background threads (indexing, embedding) each open their own connection.
    /// The startup_indexing flag + condvar prevents concurrent full indexes.
    /// If SQLITE_BUSY occurs (e.g., embedding vs incremental index), the 5s
    /// busy_timeout provides automatic retry. No write queue needed at current scale.
    fn spawn_startup_indexing(
        &self,
        project_root: PathBuf,
        has_existing_index: bool,
        dir_cache: Option<crate::indexer::merkle::DirectoryCache>,
    ) {
        if self.indexing.startup_indexing.swap(true, Ordering::AcqRel) {
            return; // already running
        }

        // Reset condvar done flag for this indexing session
        *lock_or_recover(
            &self.indexing.startup_indexing_done.0,
            "startup_indexing_done",
        ) = false;

        if has_existing_index {
            tracing::info!("Updating index in background (incremental)...");
        } else {
            tracing::info!("Building index in background...");
        }

        let db_path = project_root.join(CODE_GRAPH_DIR).join("index.db");
        let indexing_flag = Arc::clone(&self.indexing.startup_indexing);
        let done_signal = Arc::clone(&self.indexing.startup_indexing_done);
        let result_slot = Arc::clone(&self.indexing.startup_index_result);
        let error_slot = Arc::clone(&self.indexing.startup_index_error);
        let progress_file = project_root.join(CODE_GRAPH_DIR).join(INDEXING_STATUS_FILE);
        // A progress file left by a killed predecessor (session exit / SIGKILL skips
        // IndexGuard::drop) would pin the statusline at a phantom "indexing N/M"
        // until some future run's guard removed it. We hold the primary index lock,
        // so no other process is writing this file — remove it unconditionally; our
        // own progress writes recreate it.
        let _ = std::fs::remove_file(&progress_file);
        // Say a build is starting before the tree walk, which can take a second
        // on a large repo and writes no progress: queries in that window read,
        // and wrote into, the index being built (E2E 2026-10-16 round 2). The
        // pid lets a reader tell a killed server's leftover file from a build.
        let _ = std::fs::write(
            &progress_file,
            format!(r#"{{"s":"starting","pid":{}}}"#, std::process::id()),
        );
        let embedding_flag = Arc::clone(&self.indexing.embedding_in_progress);
        let embedding_yield = Arc::clone(&self.indexing.embedding_yield);
        // Kept out of the closure so the spawn-failure path below can still clear
        // the flags the closure's IndexGuard would have cleared.
        let spawn_fail_flag = Arc::clone(&self.indexing.startup_indexing);
        let spawn_fail_done = Arc::clone(&self.indexing.startup_indexing_done);
        let spawn_fail_progress = progress_file.clone();
        let spawn_fail_error = Arc::clone(&self.indexing.startup_index_error);

        // Explicit stack size, not `thread::spawn`'s 2 MiB default: the relation
        // walker recurses to MAX_RELATION_DEPTH and a stack overflow here is an
        // abort that bypasses the serve loop's catch_unwind, killing the session.
        // See domain::INDEX_THREAD_STACK_SIZE.
        let spawned = std::thread::Builder::new()
            .name("code-graph-index".to_string())
            .stack_size(crate::domain::INDEX_THREAD_STACK_SIZE)
            .spawn(move || {
                // The index work runs under IndexGuard (clears the startup flag, removes
                // the progress file, signals the done condvar on drop). Scoped to its own
                // block so the guard drops — and `startup_indexing` reads false — BEFORE
                // the embedding backfill below, which can run for minutes; otherwise the
                // server would look "still indexing" for the whole embed.
                {
                    // Guard ensures flags are always cleared, even on panic
                    struct IndexGuard {
                        flag: Arc<AtomicBool>,
                        done: Arc<(Mutex<bool>, Condvar)>,
                        progress_file: PathBuf,
                    }
                    impl Drop for IndexGuard {
                        fn drop(&mut self) {
                            self.flag.store(false, Ordering::Release);
                            let _ = std::fs::remove_file(&self.progress_file);
                            let (lock, cvar) = &*self.done;
                            if let Ok(mut done) = lock.lock() {
                                *done = true;
                            }
                            cvar.notify_all();
                        }
                    }
                    let _guard = IndexGuard {
                        flag: indexing_flag,
                        done: done_signal,
                        progress_file: progress_file.clone(),
                    };

                    // One build at a time (D#406): a CLI `incremental-index` —
                    // SessionStart's refresh, started before this server — holds
                    // the build lock to the end of its index, and is waited for,
                    // not built beside. The status file written above keeps reporting a
                    // build meanwhile, which there is.
                    let _build = crate::indexer::lock::acquire_build_lock(
                        &project_root.join(CODE_GRAPH_DIR),
                        crate::indexer::lock::BUILD_WAIT,
                        &mut || {
                            tracing::info!(
                                "Another index build is running; the startup index waits for it"
                            )
                        },
                    );

                    // 3.4: legal writer path — startup indexing rebuilds in
                    // the same breath, so the destructive revalidate is safe.
                    let db = match Database::open_with_vec(&db_path) {
                        Ok(db) => db,
                        Err(e) => {
                            tracing::error!("Background indexing: failed to open DB: {}", e);
                            return;
                        }
                    };
                    // The build waited for may have created the index, and a
                    // full index over it would redo the whole tree.
                    let has_existing_index = has_existing_index
                        || queries::get_index_status(db.conn(), false)
                            .map(|s| s.files_count > 0)
                            .unwrap_or(false);

                    let pf = progress_file.clone();
                    let progress_cb = move |phase: IndexPhase, current: usize, total: usize| {
                        // "finalizing" marks the post-batch full-graph phases where the
                        // file count no longer moves; each write also refreshes mtime,
                        // which is the statusline's liveness signal (stale-file gate).
                        let s = match phase {
                            IndexPhase::Files => "indexing",
                            IndexPhase::Finalizing => "finalizing",
                        };
                        let json = format!(
                            r#"{{"s":"{}","d":{},"t":{},"pid":{}}}"#,
                            s,
                            current,
                            total,
                            std::process::id()
                        );
                        let _ = std::fs::write(&pf, json);
                    };

                    let index_start = std::time::Instant::now();
                    let result = if has_existing_index {
                        run_incremental_index_cached(
                            &db,
                            &project_root,
                            None,
                            dir_cache.as_ref(),
                            Some(&progress_cb),
                        )
                        .map(|(r, cache)| (r, Some(cache)))
                    } else {
                        run_full_index(&db, &project_root, None, Some(&progress_cb))
                            .map(|r| (r, None))
                    };

                    match result {
                        Ok((result, new_cache)) => {
                            let elapsed_ms = index_start.elapsed().as_millis() as u64;
                            tracing::info!(
                                "Background indexing complete: {} files, {} nodes in {}ms",
                                result.files_indexed,
                                result.nodes_created,
                                elapsed_ms
                            );
                            match result_slot.lock() {
                                Ok(mut slot) => {
                                    *slot = Some(StartupIndexResult {
                                        files_indexed: result.files_indexed,
                                        nodes_created: result.nodes_created,
                                        edges_created: result.edges_created,
                                        elapsed_ms,
                                        was_full: !has_existing_index,
                                        new_cache,
                                        stats: result.stats,
                                    });
                                }
                                Err(e) => {
                                    tracing::error!(
                                        "Background indexing: result slot poisoned: {}",
                                        e
                                    )
                                }
                            }
                        }
                        Err(e) => {
                            let msg = format!("Background indexing failed: {}", e);
                            tracing::error!("{}", msg);
                            if let Ok(mut slot) = error_slot.lock() {
                                *slot = Some(msg);
                            }
                        }
                    }
                    // IndexGuard drops here: clears startup flag, removes progress file, signals condvar.
                }

                // Embed the freshly-indexed nodes right here, in the same background
                // thread. The index is committed and `startup_indexing` is now clear, so
                // a long embed won't masquerade as "still indexing". Driving the backfill
                // from the index thread — not only from consume_startup_index_result(),
                // which fires solely on an incoming MCP message — means an edit-only
                // session that issues NO code-graph tool call still gets a fully embedded
                // index instead of stranding the vectors at whatever a prior search left.
                // Guarded by embedding_in_progress so it never double-runs with a
                // search-triggered embed; no-ops when no model is available locally.
                // Skipped in no-embed builds (`default = []`): with no model to embed
                // with, spawning the backfill + its model-load attempt is pure per-session
                // waste (the message-driven spawn_background_embedding is already guarded).
                if cfg!(feature = "embed-model") {
                    let _ = Self::run_guarded_backfill(&db_path, &embedding_flag, &embedding_yield);
                }
            });

        // A failed spawn drops the closure, so the IndexGuard that normally clears
        // `startup_indexing` and signals the done condvar never exists. Without this
        // arm the flag stays set forever, `consume_startup_index_result` bails on it
        // every time, and nothing downstream of indexing — the watcher, the embedding
        // backfill — ever starts for the session. Each ensure_indexed() caller still
        // returns after its bounded grace wait, so the session is degraded rather
        // than hung.
        //
        // The error goes into the same slot a failed index run uses, so it reaches
        // the MCP client instead of living only in stderr `tracing` where no client
        // can see it (pre-tag review, Minor #2).
        if let Err(e) = spawned {
            tracing::error!("Failed to spawn background indexing thread: {}", e);
            *lock_or_recover(&spawn_fail_error, "startup_error") =
                Some(format!("could not start background indexing: {e}"));
            spawn_fail_flag.store(false, Ordering::Release);
            let (lock, cvar) = &*spawn_fail_done;
            *lock_or_recover(lock, "startup_indexing_done") = true;
            cvar.notify_all();
            let _ = std::fs::remove_file(&spawn_fail_progress);
        }
    }

    /// Check if background startup indexing completed and process the result.
    /// Called from `run_startup_tasks()` and `ensure_indexed()`.
    fn consume_startup_index_result(&self) {
        if self.indexing.startup_indexing.load(Ordering::Acquire) {
            return; // still running
        }

        // Check for indexing errors and surface them to the MCP client
        if let Some(err_msg) =
            lock_or_recover(&self.indexing.startup_index_error, "startup_error").take()
        {
            tracing::error!("{err_msg}");
        }

        let result = lock_or_recover(&self.indexing.startup_index_result, "startup_result").take();
        let Some(r) = result else { return };

        *lock_or_recover(&self.indexed, "indexed") = true;

        // Invalidate caches after background startup indexing
        if r.files_indexed > 0 {
            *lock_or_recover(&self.cache.cached_project_map, "cached_pmap") = None;
            lock_or_recover(&self.cache.cached_module_overviews, "cached_movw").clear();
        }

        // Store indexing stats for observability (exposed via get_index_status)
        *lock_or_recover(&self.last_index_stats, "last_index_stats") = r.stats;

        // Store new dir_cache if available
        if let Some(cache) = r.new_cache {
            *lock_or_recover(&self.dir_cache, "dir_cache") = Some(cache);
        }

        // Record metrics
        lock_or_recover(&self.metrics, "metrics").record_index(
            r.files_indexed as u64,
            r.nodes_created as u64,
            r.was_full,
            r.elapsed_ms,
        );

        if r.files_indexed > 0 {
            tracing::info!(
                "Indexed {} files ({} nodes, {} edges).",
                r.files_indexed,
                r.nodes_created,
                r.edges_created
            );
        } else {
            tracing::info!("Index is up to date.");
        }

        // Safety net: ensure progress file is removed (normally done by IndexGuard)
        if let Some(ref root) = self.project_root {
            let _ = std::fs::remove_file(root.join(CODE_GRAPH_DIR).join(INDEXING_STATUS_FILE));
        }

        // Start watcher + embedding
        if let Some(ref root) = self.project_root {
            self.start_post_index_services(root);
        }
    }

    /// Start file watcher and background embedding (called after indexing completes).
    fn start_post_index_services(&self, project_root: &Path) {
        // Auto-start file watcher
        let mut watcher_guard = lock_or_recover(&self.watcher, "watcher");
        if watcher_guard.is_none() {
            let (tx, rx) = mpsc::sync_channel(crate::indexer::watcher::WATCHER_CHANNEL_BOUND);
            match FileWatcher::start(project_root, tx) {
                Ok(fw) => {
                    *watcher_guard = Some(WatcherState {
                        _watcher: fw,
                        receiver: rx,
                    });
                    tracing::info!("File watcher started automatically.");
                }
                Err(e) => {
                    tracing::warn!("Could not start file watcher: {}", e);
                }
            }
        }
        drop(watcher_guard);

        // Repair Phase-3 casualties (NULL context_string from prior-session crashes)
        // BEFORE spawning embedding, so rebuilt context strings get vectorized in the
        // same run. Fires at most once per process.
        self.spawn_startup_repair(project_root);

        self.spawn_background_embedding();

        // Watcher- and traffic-independent backfill: drains nodes added out-of-band by
        // the CLI/hook freshness path (which never triggers the tool-call backfill).
        if cfg!(feature = "embed-model") {
            self.spawn_periodic_backfill();
        }

        #[cfg(feature = "embed-model")]
        self.spawn_model_download();
    }

    /// Spawn a background thread that runs `repair_null_context_strings` once per
    /// process. Covers the failure path where a prior session crashed mid-Phase-3
    /// (post-node-insert, before context_string/embedding commit). Primary-only:
    /// secondary instances can't write.
    fn spawn_startup_repair(&self, project_root: &Path) {
        // The repair rewrites context strings in this binary's format; not over an
        // index a newer binary owns.
        if !self.may_write_index() {
            return;
        }
        if self
            .indexing
            .startup_repair_done
            .swap(true, Ordering::AcqRel)
        {
            return; // already ran this session
        }
        let db_path = project_root.join(CODE_GRAPH_DIR).join("index.db");
        std::thread::spawn(move || {
            let outcome = (|| -> Result<(usize, usize, usize, usize, usize)> {
                // 3.4: legal writer path — startup repair rewrites repaired
                // rows, a rebuild follows in the same breath.
                let db = Database::open_with_vec(&db_path)?;
                #[cfg(feature = "embed-model")]
                let model = EmbeddingModel::load().ok().flatten();
                #[cfg(not(feature = "embed-model"))]
                let model: Option<EmbeddingModel> = None;
                let repaired =
                    crate::indexer::pipeline::repair_null_context_strings(&db, model.as_ref())?;
                // Sweep orphan vectors (vectors whose node was deleted) accumulated across index
                // generations — the backfill-race residue now prevented at the insert site, plus
                // any predating that guard (daagu carried 157 at rowids past the live range). Runs
                // here because the startup index has already populated `nodes`; reap_orphan_vectors
                // additionally no-ops on an empty nodes table, so a transient mid-rebuild window
                // can never nuke live vectors. Independent of embed-model: the vec table exists in
                // all builds and reap is a cheap anti-join + point deletes.
                let reaped = crate::storage::queries::reap_orphan_vectors(db.conn())?;
                // Reclaim the chunk slots that churn strands (audit 2026-08-29 STO-01).
                // sqlite-vec only ever inserts into the newest chunk and never reuses a
                // deleted slot, so every generation — incremental re-index, re-embed,
                // INDEX_VERSION wipe — leaves its vectors' space allocated forever: this
                // repo reached 189 MB of chunks for ~7.7 MB of live vectors. Runs after
                // the reap so the rewrite carries the smallest possible set, and inside
                // this same once-per-session thread because it takes the write lock.
                // Independent of embed-model for the same reason the reap is: it moves
                // bytes that already exist and never reaches the model.
                let compacted =
                    crate::storage::queries::compact_node_vectors_if_wasteful(db.conn())?;
                // Same-dim model-swap guard BEFORE seeding (ordering matters): if the model
                // changed, drop the stale cache + node_vectors now so the seed below cannot
                // repopulate the cache with OLD-model embeddings that a matching-but-stale
                // fingerprint would then treat as valid. No-op when unchanged / first run.
                // best-effort — a failed check must not abort the rest of the repair.
                #[cfg(feature = "embed-model")]
                if let Err(e) = crate::storage::queries::ensure_embedding_cache_valid(
                    db.conn(),
                    EmbeddingModel::MODEL_CONTENT_BLAKE3,
                ) {
                    tracing::warn!(
                        "[embed-cache] startup validity check failed (continuing): {}",
                        e
                    );
                }
                // Seed the content-hash cache from existing vectors (once) so an already-embedded
                // index reuses on its NEXT version bump instead of paying one more full re-embed.
                let seeded = crate::storage::queries::seed_embedding_cache_from_vectors(db.conn())?;
                // Bound the cache to live nodes (prune entries whose content no longer exists).
                // Same empty-nodes safety valve as the reap, so a mid-rebuild window can't wipe
                // the reuse cache.
                let pruned = crate::storage::queries::gc_embedding_cache(db.conn())?;
                Ok((repaired, reaped, compacted, seeded, pruned))
            })();
            match outcome {
                Ok((0, 0, 0, 0, 0)) => {}
                Ok((repaired, reaped, compacted, seeded, pruned)) => tracing::info!(
                    "[startup-repair] Rebuilt {} NULL context_string rows; reaped {} orphan vectors; \
                     compacted {} vectors; seeded {} cache entries; pruned {} stale",
                    repaired, reaped, compacted, seeded, pruned
                ),
                Err(e) => tracing::warn!("[startup-repair] Failed: {}", e),
            }
        });
    }

    /// Spawn a background thread to embed nodes that don't yet have vectors.
    /// The thread opens its own DB connection and model (EmbeddingModel is not Send)
    /// to avoid blocking the main stdio loop.
    pub(super) fn spawn_background_embedding(&self) {
        // Guard: only spawn if model and vec are available
        if lock_or_recover(&self.embedding_model, "embedding_model").is_none()
            || !self.db.vec_enabled()
        {
            return;
        }

        let db_path = match &self.project_root {
            Some(p) => p.join(CODE_GRAPH_DIR).join("index.db"),
            None => return,
        };

        // Cheap pre-filter to skip spawning a doomed thread; run_guarded_backfill
        // re-checks authoritatively via swap, so the small load→swap race is benign.
        if self.indexing.embedding_in_progress.load(Ordering::Acquire) {
            return; // already running
        }
        let flag = Arc::clone(&self.indexing.embedding_in_progress);
        let yield_flag = Arc::clone(&self.indexing.embedding_yield);
        std::thread::spawn(move || {
            let _ = Self::run_guarded_backfill(&db_path, &flag, &yield_flag);
        });
    }

    /// Spawn a background thread to download the embedding model if not available.
    /// On success, the model files are placed in the cache directory; lazy loading
    /// in tool_semantic_search will pick them up on the next call.
    #[cfg(feature = "embed-model")]
    fn spawn_model_download(&self) {
        // Only if model is not already loaded
        if lock_or_recover(&self.embedding_model, "embedding_model").is_some() {
            return;
        }

        // Test/CI escape hatch. `cargo test --features embed-model` (the embed-check
        // CI job + the integration harness) builds this bin WITH embedding and
        // spawns `serve` many times; on a cache-less runner each spawn would
        // background-download the ~90 MB model from the GitHub release — slow,
        // and flaky because cache population mid-suite flips which model-requiring
        // tests skip vs run. The flag (set by ci.yml's embed-check job and by the
        // test harness `McpClient::spawn`) disables only the AUTO-DOWNLOAD; a model
        // already cached is still loaded and used, so local embed tests with a
        // cached model are unaffected.
        if std::env::var("CODE_GRAPH_DISABLE_MODEL_DOWNLOAD")
            .ok()
            .as_deref()
            == Some("1")
        {
            EmbeddingModel::record_download_state("disabled", 0, None);
            return;
        }

        std::thread::spawn(move || {
            let cache_dir = match EmbeddingModel::cache_models_dir() {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!("[model-dl] Cannot resolve cache dir: {}", e);
                    EmbeddingModel::record_download_state("failed", 0, Some(&e.to_string()));
                    return;
                }
            };

            // Version/identity-aware, not existence-only: a cached model that
            // doesn't match the weights this binary expects (older release, or
            // tampered cache) re-downloads instead of staying pinned forever —
            // same fault class as the native-binary pin fixed in v0.45.x.
            if EmbeddingModel::cached_model_is_current(&cache_dir) {
                EmbeddingModel::record_download_state("ok", 0, None);
                return; // Already downloaded and matching
            }
            if cache_dir.join("model.safetensors").exists() {
                tracing::info!("[model-dl] Cached model does not match this binary's pinned weights — re-downloading");
            }

            let url = EmbeddingModel::model_download_url();
            // Bounded retry with backoff. A single transient failure (flaky net, slow
            // mirror, brief 5xx) otherwise leaves the user silently FTS5-only for the
            // ENTIRE session until a manual restart. Retry a few times before giving
            // up; a later server start still re-attempts (cached_model_is_current).
            const MAX_ATTEMPTS: u32 = 3;
            let mut downloaded = false;
            let mut last_error = String::new();
            for attempt in 1..=MAX_ATTEMPTS {
                // Recorded BEFORE the call: an attempt that hangs or dies with
                // the process still leaves "in_flight" behind, which `doctor`
                // reports as in-flight rather than as the indistinguishable
                // "never attempted" silence issue #35 describes.
                EmbeddingModel::record_download_state("in_flight", attempt, None);
                match EmbeddingModel::download_model_to(&url, &cache_dir) {
                    Ok(trust_path) => {
                        tracing::info!(
                            "[model-dl] Model downloaded successfully (attempt {}/{}, {} trust path)",
                            attempt,
                            MAX_ATTEMPTS,
                            trust_path
                        );
                        EmbeddingModel::record_download_state_trusted(
                            "ok",
                            attempt,
                            None,
                            Some(trust_path),
                        );
                        downloaded = true;
                        break;
                    }
                    Err(e) => {
                        tracing::warn!(
                            "[model-dl] Download attempt {}/{} failed: {}",
                            attempt,
                            MAX_ATTEMPTS,
                            e
                        );
                        last_error = e.to_string();
                        if attempt < MAX_ATTEMPTS {
                            // Exponential backoff: 4s, then 8s (background thread — sleeping is fine).
                            std::thread::sleep(std::time::Duration::from_secs(
                                4u64 * (1u64 << (attempt - 1)),
                            ));
                        }
                    }
                }
            }
            if !downloaded {
                tracing::warn!("[model-dl] All {} download attempts failed — staying in FTS5-only mode; will retry on next server start.", MAX_ATTEMPTS);
                EmbeddingModel::record_download_state("failed", MAX_ATTEMPTS, Some(&last_error));
            }
        });
    }

    /// Try lazy loading: if model was None but cache now has files, load it.
    /// Called at the start of semantic search / find_similar_code.
    pub(super) fn try_lazy_load_model(&self) {
        let needs_load = lock_or_recover(&self.embedding_model, "embedding_model").is_none();
        if !needs_load {
            return;
        }
        // Try loading — if files were downloaded in background, this will find them
        if let Ok(Some(model)) = EmbeddingModel::load() {
            *lock_or_recover(&self.embedding_model, "embedding_model") = Some(model);
            tracing::info!("[model] Embedding model hot-loaded from cache");
            // Trigger background embedding for existing nodes
            self.spawn_background_embedding();
        }
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    /// 3.3: install the test-only progress tap that replaced observing
    /// `notifications/progress` on the notify writer. Production indexing
    /// progress is a tracing::debug line; HTTP (C2) has no notification
    /// channel at all, so no production path ever reaches this tap.
    #[cfg(test)]
    pub(crate) fn set_progress_tap(&self, tap: ProgressTap) {
        *lock_or_recover(&self.progress_tap, "progress_tap") = Some(tap);
    }

    #[cfg(test)]
    fn tap_progress(&self, label: &str, current: usize, total: usize) {
        let tap = lock_or_recover(&self.progress_tap, "progress_tap").clone();
        if let Some(tap) = tap.as_ref() {
            tap(label, current, total);
        }
    }

    /// Ensure index is up-to-date. On first call, runs full index.
    /// If background startup indexing is running, waits for it to complete.
    /// If watcher is active, checks for pending events to decide if incremental needed.
    pub(super) fn ensure_indexed(&self) -> Result<()> {
        let project_root = match &self.project_root {
            Some(p) => p.clone(),
            None => return Ok(()),
        };

        // Secondary instances: re-attempt the lock (throttled) before settling for
        // read-only. Winning it falls through to the primary path below, which the
        // promotion armed `pending_incremental` for.
        if !self.is_primary() && !self.try_promote_to_primary() {
            let is_indexed = *lock_or_recover(&self.indexed, "indexed");
            if !is_indexed {
                let has_data = queries::get_index_status(self.db.conn(), false)
                    .map(|s| s.files_count > 0)
                    .unwrap_or(false);
                if has_data {
                    *lock_or_recover(&self.indexed, "indexed") = true;
                }
            }
            return Ok(());
        }

        // Non-blocking check for background startup indexing with short grace period.
        // Instead of blocking the stdio loop for up to 300s (which prevents all other
        // MCP requests), we wait at most 2s then return an error asking the client to retry.
        if self.indexing.startup_indexing.load(Ordering::Acquire) {
            let (lock, cvar) = &*self.indexing.startup_indexing_done;
            let mut done = lock_or_recover(lock, "startup_indexing_done");
            // Wait at most this grace for background indexing, then return Err so the
            // stdio loop stays responsive (vs blocking up to 300s). Loop against an
            // Instant deadline rather than trusting a single wait_timeout: a spurious
            // condvar wakeup — or wait_result.timed_out() being unreliable under load,
            // as on slow Windows CI — must NOT fall through and let us start indexing.
            // It re-waits the remaining grace and only bails once the deadline has
            // truly passed with indexing still unfinished.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !*done {
                let remaining = match deadline.checked_duration_since(std::time::Instant::now()) {
                    Some(r) if !r.is_zero() => r,
                    _ => anyhow::bail!(
                        "Indexing in progress — results will be available shortly. \
                         Please retry your request in a few seconds or run `code-graph-mcp health-check` for details."
                    ),
                };
                let (guard, _) = cvar.wait_timeout(done, remaining).unwrap_or_else(|e| {
                    tracing::warn!("Recovering poisoned condvar (startup_indexing_done)");
                    let guard = e.into_inner();
                    (guard.0, guard.1)
                });
                done = guard;
            }
        }
        // Consume result whether we waited or it completed before this call
        self.consume_startup_index_result();

        // A newer binary rebuilt the index under this session. `index_files`
        // refuses to write to it, so indexing here would fail every tool call;
        // answer from it read-only instead, the way a secondary does, until the
        // session restarts on the newer version.
        if !self.may_write_index() {
            let has_data = queries::get_index_status(self.db.conn(), false)
                .map(|s| s.files_count > 0)
                .unwrap_or(false);
            if has_data {
                *lock_or_recover(&self.indexed, "indexed") = true;
            }
            return Ok(());
        }

        // Read the indexed flag (short lock scope to avoid holding across I/O)
        let is_indexed = *lock_or_recover(&self.indexed, "indexed");

        if !is_indexed {
            // Check whether the DB already has data (e.g. snapshot installed in
            // from_project_root before this connection was opened). If so, run
            // incremental (drift-correction) instead of a full reindex.
            let has_existing = queries::get_index_status(self.db.conn(), false)
                .map(|s| s.files_count > 0)
                .unwrap_or(false);
            // 3.3: stdio progress notifications removed (C2's HTTP transport
            // has no channel); progress is tracing-debug, and the cfg(test)
            // tap keeps event-driven sampling for the transaction-visibility
            // tests.
            let progress_cb = |_phase: IndexPhase, current: usize, total: usize| {
                tracing::debug!("[index-progress] {}/{} files", current, total);
                #[cfg(test)]
                self.tap_progress("indexing", current, total);
            };
            let write_db = self.write_db();
            let result = if has_existing {
                tracing::info!("Snapshot data present — running incremental drift-check...");
                use crate::indexer::pipeline::run_incremental_index;
                run_incremental_index(&write_db, &project_root, None, Some(&progress_cb))?
            } else {
                tracing::info!("Scanning and indexing project files...");
                // Skip inline embedding for full index (too slow), background thread handles it
                run_full_index(&write_db, &project_root, None, Some(&progress_cb))?
            };
            drop(write_db);
            *lock_or_recover(&self.last_index_stats, "last_index_stats") = result.stats;
            *lock_or_recover(&self.indexed, "indexed") = true;
            // Invalidate caches after re-index
            *lock_or_recover(&self.cache.cached_project_map, "cached_pmap") = None;
            lock_or_recover(&self.cache.cached_module_overviews, "cached_movw").clear();
            // Note: model lock is NOT held here — spawn_background_embedding locks it internally
            self.spawn_background_embedding();
        } else {
            // Check if watcher detected changes (locks watcher only)
            let has_changes = self.drain_watcher_events();
            // An incremental owed from a prior skip (embedding held the write path) must
            // run even with no fresh event — `drain_watcher_events` already consumed the
            // original signal, so this sticky flag is the only record the change exists.
            let owed = self.indexing.pending_incremental.load(Ordering::Acquire);
            if has_changes || owed {
                // Skip inline embedding — background thread handles it (avoids holding model lock across I/O)
                self.run_incremental_with_cache_restore(&project_root, None)?;
                // An authoritative merkle pass just ran; restart both debounce
                // windows from here so the backstop below measures "time since
                // the index was last revalidated", not "time since the last
                // event-less tool call".
                *lock_or_recover(&self.last_incremental_check, "last_incremental_check") =
                    std::time::Instant::now();
            } else {
                // No events. Two different debounces, never a permanent skip:
                //   - no watcher: the only rescan trigger there is, so it runs often.
                //   - watcher active: a watcher can be present yet deaf (notify
                //     reports backend errors through a callback that only logs —
                //     inotify limits, network FS, container bind mounts), and its
                //     absent events are indistinguishable from "nothing changed".
                //     The longer backstop bounds that staleness instead of trusting
                //     the watcher for the rest of the session.
                let has_watcher = lock_or_recover(&self.watcher, "watcher").is_some();
                let debounce = if has_watcher {
                    self.timing.watcher_backstop
                } else {
                    self.timing.incremental_debounce
                };
                let mut last_check =
                    lock_or_recover(&self.last_incremental_check, "last_incremental_check");
                if last_check.elapsed() > debounce {
                    self.run_incremental_with_cache_restore(&project_root, None)?;
                    *last_check = std::time::Instant::now();
                }
            }
        }
        Ok(())
    }

    /// Wipe every `files` row and rebuild the whole index — inside ONE
    /// transaction, so external readers never see the gap.
    ///
    /// 2.5 note on callers: the `rebuild_index` tool no longer comes through
    /// here — it enqueues `ActorCommand::RebuildIndex` and the actor runs its
    /// own wipe+reindex (`actor/rebuild.rs`), same transaction shape, plus the
    /// actor-owned resets (caches, stale signal). What remains on this path
    /// is the FK-recovery arm below (`ensure_indexed`'s repair after an
    /// incremental crash), so instance-side bookkeeping stays as-is.
    ///
    /// Two callers used to spell this out separately and had drifted into
    /// OPPOSITE transaction shapes (audit 2026-09-02 P2-4): `tool_rebuild_index`
    /// wrapped DELETE + rebuild in one `unchecked_transaction`, with a comment
    /// naming the alternative as the bug it had fixed, while the FK-recovery arm
    /// still ran the old "DELETE, commit, then rebuild in place" — leaving the
    /// index EMPTY for the whole multi-second rebuild for any fresh-connection
    /// reader (a CLI `grep`, a secondary instance), and leaving it empty for good
    /// if the rebuild then failed.
    ///
    /// In WAL mode a reader keeps seeing the last committed — old, complete —
    /// index until this commits. `run_full_index`'s phase transactions are
    /// SAVEPOINTs (see `index_files`), so they nest inside this BEGIN rather than
    /// erroring with "cannot start a transaction within a transaction". The CLI's
    /// temp-file + atomic-rename swap can't be reused here: this server holds a
    /// persistent `self.db` connection whose fd would keep pointing at the old
    /// unlinked inode after a rename.
    ///
    /// Caller-side state that is NOT hoisted, because it differs by caller and
    /// hoisting it would silently drop it: the FK arm's pre-wipe `dir_cache` /
    /// `indexed` invalidation (it must happen BEFORE the wipe) and its
    /// `pending_incremental` clear (only an incremental owes one).
    fn wipe_and_rebuild(
        &self,
        project_root: &Path,
        model: Option<&EmbeddingModel>,
        progress_label: &str,
    ) -> Result<crate::indexer::pipeline::IndexResult> {
        // 3.3: stdio progress notifications removed (C2's HTTP transport has
        // no channel); tracing-debug plus the cfg(test) tap for the
        // transaction-visibility tests that sample on every event.
        let progress_cb = |_phase: IndexPhase, current: usize, total: usize| {
            tracing::debug!(
                "[index-progress:{}] {}/{} files",
                progress_label,
                current,
                total
            );
            #[cfg(test)]
            self.tap_progress(progress_label, current, total);
        };

        let result = {
            // `write_db()` is `self.db` for a normal primary and the read-write
            // handle opened at promotion for an instance that started as a
            // secondary — `self.db` is read-only in that case and every write
            // below would fail with SQLITE_READONLY. Scoped to this block so the
            // handle (lock order 7) is released before the bookkeeping locks
            // (2/3/5) below, which is the ordering the type's doc comment forbids
            // inverting. It is also why the caller must not already hold one: the
            // promoted variant's mutex is not reentrant.
            let write_db = self.write_db();
            let tx = write_db.conn().unchecked_transaction()?;
            tx.execute("DELETE FROM files", [])?; // CASCADE nodes→edges→node_vectors
            let result = run_full_index(&write_db, project_root, model, Some(&progress_cb))?;
            tx.commit()?;
            result
        };

        *lock_or_recover(&self.last_index_stats, "last_index_stats") = result.stats.clone();
        *lock_or_recover(&self.indexed, "indexed") = true;
        *lock_or_recover(&self.cache.cached_project_map, "cached_pmap") = None;
        lock_or_recover(&self.cache.cached_module_overviews, "cached_movw").clear();
        self.spawn_background_embedding();

        Ok(result)
    }

    /// Run incremental index with cache snapshot/restore on failure.
    ///
    /// If background embedding is in progress, waits briefly for it to finish
    /// to avoid a race condition where the embedding thread inserts vectors for
    /// node IDs that are being deleted and re-inserted by the incremental index.
    fn run_incremental_with_cache_restore(
        &self,
        project_root: &Path,
        model: Option<&EmbeddingModel>,
    ) -> Result<()> {
        // Mark an incremental owed for the whole attempt, cleared only on success below.
        // The caller (`ensure_indexed`) already drained the watcher event that triggered
        // us, so this flag is the sole surviving record of the change. Arming up front (vs
        // only on the embedding-skip path) means a hard error ALSO leaves the obligation
        // recorded, so the next `ensure_indexed` retries instead of stranding the change.
        self.indexing
            .pending_incremental
            .store(true, Ordering::Release);
        let yielded = self.indexing.embedding_in_progress.load(Ordering::Acquire);
        if yielded {
            // Ask the backfill to stop at its next batch boundary (D1); withdrawn on
            // every way out of this function, or each later backfill would stop at once.
            struct Withdraw<'a>(&'a AtomicBool);
            impl Drop for Withdraw<'_> {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            self.indexing.embedding_yield.store(true, Ordering::Release);
            let _withdraw = Withdraw(&self.indexing.embedding_yield);
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_secs(EMBEDDING_YIELD_WAIT_SECS);
            while self.indexing.embedding_in_progress.load(Ordering::Acquire) {
                if std::time::Instant::now() > deadline {
                    // Embedding still holds the write path — skip; the incremental stays owed
                    // (flag set above) so the next ensure_indexed runs it once embedding frees up.
                    tracing::info!("Skipping incremental re-index: background embedding still in progress (incremental still owed)");
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }

        let mut cache_guard = lock_or_recover(&self.dir_cache, "dir_cache");
        let cache_snapshot = cache_guard.clone();
        let cache = cache_guard.take();
        drop(cache_guard); // Release lock during I/O

        let write_db = self.write_db();
        let outcome = if take_forced_fk_error() {
            Err(anyhow!("FOREIGN KEY constraint failed"))
        } else {
            run_incremental_index_cached(&write_db, project_root, model, cache.as_ref(), None)
        };
        // Release the promoted-DB handle BEFORE any of the bookkeeping locks
        // below. `write_db()` may hold the `promoted_db` mutex (level 7 in this
        // type's lock ordering) and every lock touched from here down —
        // `dir_cache`/`last_index_stats` (3), `indexed` (2), the two caches (5) —
        // sits ABOVE it in that order. Holding 7 while taking 5 is the ordering
        // the doc comment exists to forbid; it survived because the stdio loop is
        // single-threaded today, which is precisely the assumption the ordering is
        // written to outlive (2026-08-16 audit §四). Nothing below needs the
        // handle: the FK-recovery arm re-acquires it explicitly once the
        // lower-order locks are released again.
        drop(write_db);
        match outcome {
            Ok((result, new_cache)) => {
                if result.files_indexed > 0 {
                    // Invalidate caches when files actually changed
                    *lock_or_recover(&self.cache.cached_project_map, "cached_pmap") = None;
                    lock_or_recover(&self.cache.cached_module_overviews, "cached_movw").clear();
                    // Refill vectors: the incremental path runs with model=None, so
                    // regenerate_context_strings invalidated (dropped) vectors for any
                    // cross-file dirty nodes, and newly-added nodes have none yet. Spawn
                    // the background embedder to backfill both. spawn_background_embedding
                    // self-guards on model-present + vec_enabled + embedding_in_progress,
                    // so it's a cheap no-op when there's nothing to embed. This single
                    // call covers both incremental callers (watcher-changes + debounce).
                    self.spawn_background_embedding();
                }
                if yielded && result.files_indexed == 0 {
                    // The backfill stopped for us; resume it (with files indexed the
                    // branch above already did).
                    self.indexing
                        .embedding_yield
                        .store(false, Ordering::Release);
                    self.spawn_background_embedding();
                }
                *lock_or_recover(&self.last_index_stats, "last_index_stats") = result.stats;
                *lock_or_recover(&self.dir_cache, "dir_cache") = Some(new_cache);
                // Authoritative merkle scan completed — any owed incremental is now satisfied.
                self.indexing
                    .pending_incremental
                    .store(false, Ordering::Release);
                Ok(())
            }
            Err(e) => {
                if is_fk_constraint_error(&e) {
                    // DB state is inconsistent with in-memory caches (e.g., DB replaced
                    // externally, stale node IDs from a previous session, orphan rows
                    // left by the failed incremental, or — the cause this list used to
                    // omit — a CLI `index`/`reindex` writing the same DB concurrently,
                    // which `warn_if_index_locked` warns about but does not prevent).
                    // Naming it matters: everything else here is a rare fault, while the
                    // concurrent-CLI case is a routine user action whose price is the
                    // wipe-and-rebuild below (2026-08-16 audit §四). Recovery must
                    // truncate first —
                    // run_full_index does per-file upsert, not a global wipe, so orphan
                    // rows survive and re-trigger FK on the second attempt. Without this
                    // the fallback silently bubbles FK up to tool handlers (agent sees
                    // raw "FOREIGN KEY constraint failed" on project_map / module_overview).
                    tracing::warn!(
                        "Incremental index hit FK constraint — DB state is inconsistent. \
                         Truncating and rebuilding from scratch."
                    );
                    // BEFORE the wipe, and deliberately not hoisted into
                    // `wipe_and_rebuild`: the in-memory caches are the ones known
                    // to disagree with the DB, so they must stop being trusted
                    // even if the rebuild below never completes.
                    *lock_or_recover(&self.dir_cache, "dir_cache") = None;
                    *lock_or_recover(&self.indexed, "indexed") = false;
                    *lock_or_recover(&self.cache.cached_project_map, "cached_pmap") = None;
                    lock_or_recover(&self.cache.cached_module_overviews, "cached_movw").clear();
                    // The handle from above was already released, so
                    // `wipe_and_rebuild` may acquire its own (the promoted
                    // variant's mutex is not reentrant).
                    match self.wipe_and_rebuild(project_root, model, "indexing") {
                        Ok(_) => {
                            // Full rebuild captured current on-disk state — clear owed flag.
                            self.indexing
                                .pending_incremental
                                .store(false, Ordering::Release);
                            tracing::info!("Full re-index recovery successful");
                            Ok(())
                        }
                        Err(e2) => {
                            // The DELETE rolled back with it, so the old index is
                            // still there to answer queries — unlike the old shape,
                            // which left it wiped.
                            tracing::error!("Full re-index recovery also failed: {}", e2);
                            Err(e2)
                        }
                    }
                } else if is_db_busy_error(&e) {
                    // Transient: another connection (startup repair, embedding
                    // backfill) held the write path. The incremental stays owed
                    // via `pending_incremental`, so the next tool call retries it
                    // — same precedent as the embedding-in-progress skip above.
                    // Returning Err here would turn a healthy query into a tool
                    // error for a condition that resolves in milliseconds.
                    tracing::info!(
                        "Skipping incremental re-index: database busy ({}); incremental still owed",
                        e
                    );
                    *lock_or_recover(&self.dir_cache, "dir_cache") = cache_snapshot;
                    Ok(())
                } else {
                    tracing::error!("Incremental index failed, restoring cache: {}", e);
                    *lock_or_recover(&self.dir_cache, "dir_cache") = cache_snapshot;
                    Err(e)
                }
            }
        }
    }

    /// Drain all pending events from the watcher receiver.
    /// Returns true if any file change events were received.
    /// Note: acquires `watcher` lock briefly; callers must not hold `dir_cache` to avoid deadlock.
    fn drain_watcher_events(&self) -> bool {
        let watcher_guard = lock_or_recover(&self.watcher, "watcher");
        if let Some(ref state) = *watcher_guard {
            let mut has_changes = false;
            // The payload matters: this used to discard it and treat ANY event as
            // a change, so the server's own `.code-graph/` writes (usage.jsonl,
            // recommendations.jsonl, SQLite WAL) reported changes continuously and
            // every tool call paid a full-tree merkle stat. Keep draining after the
            // first real change — leftovers would re-trigger on the next call.
            while let Ok(WatchEvent::Changed(paths)) = state.receiver.try_recv() {
                if paths
                    .iter()
                    .any(|p| !crate::indexer::watcher::is_ignored_watch_path(p))
                {
                    has_changes = true;
                }
            }
            has_changes
        } else {
            false
        }
    }

    /// Returns whether the file watcher is currently active.
    pub(super) fn is_watching(&self) -> bool {
        lock_or_recover(&self.watcher, "watcher").is_some()
    }

    pub fn handle_message(&self, line: &str) -> Result<Option<String>> {
        // Idle-demotion heartbeat: any inbound request (even a notification)
        // proves the host session is alive, keeping this instance's primary
        // claim meaningful. See `idle.rs`.
        *lock_or_recover(&self.last_request_at, "last_request_at") = std::time::Instant::now();
        let req: JsonRpcRequest = match serde_json::from_str(line) {
            Ok(req) => req,
            // Deserialization failed. Fall back to a loose re-parse so we can tell
            // genuinely-invalid JSON (-32700 Parse error) apart from valid JSON
            // that just isn't a conforming Request object (-32600 Invalid Request),
            // and recover the id for response correlation. The happy path stays a
            // single allocation-free from_str; the Value re-parse only runs on error.
            Err(fast_err) => return self.reject_unparsable(line, fast_err),
        };

        // Per JSON-RPC 2.0, notifications (no id) must never receive a response
        if req.id.is_none() {
            if req.validate().is_ok() && req.method == "notifications/initialized" {
                *lock_or_recover(
                    &self.indexing.startup_index_pending,
                    "startup_index_pending",
                ) = true;
            }
            return Ok(None);
        }

        // Validate JSON-RPC version (only for requests with id)
        if let Err(msg) = req.validate() {
            let resp = JsonRpcResponse::error(
                req.id,
                super::protocol::JSONRPC_INVALID_REQUEST,
                msg.to_string(),
            );
            return Ok(Some(serde_json::to_string(&resp)?));
        }

        let response = match req.method.as_str() {
            "initialize" => self.handle_initialize(req.id),
            "ping" => JsonRpcResponse::success(req.id, json!({})),
            "tools/list" => self.handle_tools_list(req.id),
            "tools/call" => self.handle_tools_call(req.id, req.params),
            "resources/list" => self.handle_resources_list(req.id),
            "resources/read" => self.handle_resources_read(req.id, req.params),
            "prompts/list" => self.handle_prompts_list(req.id),
            "prompts/get" => self.handle_prompts_get(req.id, req.params),
            _ => JsonRpcResponse::error(
                req.id,
                super::protocol::JSONRPC_METHOD_NOT_FOUND,
                format!("Method not found: {}", req.method),
            ),
        };

        Ok(Some(serde_json::to_string(&response)?))
    }

    /// Build the correct JSON-RPC error reply for a `line` that failed to
    /// deserialize into a [`JsonRpcRequest`]. Distinguishes malformed JSON
    /// (`-32700` Parse error) from valid JSON that is not a conforming Request
    /// object (`-32600` Invalid Request), and echoes the request `id` when one
    /// can be recovered so a client can still correlate the failure to its call
    /// (JSON-RPC 2.0 §5). A malformed message with no `id` member is treated as
    /// a Notification and receives no reply, matching the spec rule that
    /// Notifications are never answered.
    fn reject_unparsable(&self, line: &str, fast_err: serde_json::Error) -> Result<Option<String>> {
        let value: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                // Genuinely invalid JSON: nothing to correlate, id is null.
                let resp = JsonRpcResponse::error(
                    None,
                    super::protocol::JSONRPC_PARSE_ERROR,
                    format!("Parse error: {}", fast_err),
                );
                return Ok(Some(serde_json::to_string(&resp)?));
            }
        };

        // Top-level arrays (JSON-RPC batches, which this server does not support)
        // and bare scalars can never be a single Request object. A client that
        // sent one is still waiting for a reply, so answer with Invalid Request
        // (id null) rather than hanging it or leaking a serde type error.
        if !value.is_object() {
            let detail = if value.is_array() {
                "batch requests are not supported"
            } else {
                "expected a JSON-RPC request object"
            };
            let resp = JsonRpcResponse::error(
                None,
                super::protocol::JSONRPC_INVALID_REQUEST,
                format!("Invalid Request: {}", detail),
            );
            return Ok(Some(serde_json::to_string(&resp)?));
        }

        // Valid JSON object that isn't a conforming Request (missing/mistyped
        // `method`, wrong `jsonrpc` type, …). No `id` member marks a (malformed)
        // Notification — never answered. Otherwise echo a recoverable id.
        if value.get("id").is_none() {
            return Ok(None);
        }
        let recovered_id = match value.get("id") {
            Some(id) if id.is_number() || id.is_string() => Some(id.clone()),
            _ => None,
        };
        let resp = JsonRpcResponse::error(
            recovered_id,
            super::protocol::JSONRPC_INVALID_REQUEST,
            format!("Invalid Request: {}", fast_err),
        );
        Ok(Some(serde_json::to_string(&resp)?))
    }

    fn handle_initialize(&self, id: Option<serde_json::Value>) -> JsonRpcResponse {
        // CODE_GRAPH_QUIET_HOOKS=1 → ship a one-liner pointer; full decision
        // rules live in the project's .claude/plugin_code_graph_mcp.md (the
        // CLAUDE.md managed block points to it; written by `code-graph-mcp adopt`).
        let quiet = std::env::var("CODE_GRAPH_QUIET_HOOKS").ok().as_deref() == Some("1");
        let instructions = if quiet {
            INSTRUCTIONS_QUIET
        } else {
            INSTRUCTIONS_NOISY
        };
        JsonRpcResponse::success(
            id,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false },
                    "prompts": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "code-graph-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": instructions
            }),
        )
    }

    fn handle_tools_list(&self, id: Option<serde_json::Value>) -> JsonRpcResponse {
        let tools: Vec<serde_json::Value> = self
            .registry
            .list_tools()
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": t.input_schema,
                })
            })
            .collect();

        JsonRpcResponse::success(id, json!({ "tools": tools }))
    }

    fn handle_tools_call(
        &self,
        id: Option<serde_json::Value>,
        params: Option<serde_json::Value>,
    ) -> JsonRpcResponse {
        let params = match params {
            Some(p) => p,
            None => {
                return JsonRpcResponse::error(
                    id,
                    super::protocol::JSONRPC_INVALID_PARAMS,
                    "Missing params".into(),
                )
            }
        };

        let tool_name = match params["name"].as_str() {
            Some(name) => name,
            None => {
                return JsonRpcResponse::error(
                    id,
                    super::protocol::JSONRPC_INVALID_PARAMS,
                    "Missing or invalid 'name' in tool call params".into(),
                )
            }
        };
        let arguments = &params["arguments"];
        // CON-09 (audit 2026-08-29). A non-object `arguments` used to sail past
        // here: every tool reads its parameters with `args["path"]`, which yields
        // Null on a JSON string, so `{"name":"module_overview","arguments":"src/main.rs"}`
        // came back as "Error: Missing path" — a diagnosis pointing at the caller's
        // parameters when the problem is the shape of the envelope holding them.
        // `note_ignored_arguments` could not cover for it either: it bails when
        // `as_object()` is None, so nothing was disclosed. Absent/null stays
        // valid — plenty of tools take no arguments at all.
        if !arguments.is_null() && !arguments.is_object() {
            let got = match arguments {
                serde_json::Value::String(_) => "a string",
                serde_json::Value::Number(_) => "a number",
                serde_json::Value::Bool(_) => "a boolean",
                serde_json::Value::Array(_) => "an array",
                _ => "a non-object value",
            };
            return JsonRpcResponse::error(
                id,
                super::protocol::JSONRPC_INVALID_PARAMS,
                format!(
                    "'arguments' must be a JSON object mapping parameter names to values, got {got}"
                ),
            );
        }

        // 3.1 (daemon-query-actorization): the dispatch-layer panic firewall
        // and the whole tools/call reply shape (Ok content / Err isError with
        // the read-only secondary hint / panic -32603 echoing the caller id)
        // live in panic_guard::answer_tool_call. Kept out of this file so the
        // module shrinks as the transport split proceeds; the C2 HTTP handler
        // reuses that same call.
        panic_guard::answer_tool_call(id, tool_name, self.is_primary(), || {
            self.handle_tool(tool_name, arguments)
        })
    }

    fn handle_resources_list(&self, id: Option<serde_json::Value>) -> JsonRpcResponse {
        JsonRpcResponse::success(
            id,
            json!({
                "resources": [{
                    "uri": "code-graph://project-summary",
                    "name": "Code Graph Project Summary",
                    "description": "Overview of the indexed codebase: file count, node count, edge count, languages, and index health",
                    "mimeType": "application/json",
                    "annotations": {
                        "audience": ["assistant"]
                    }
                }]
            }),
        )
    }

    fn handle_resources_read(
        &self,
        id: Option<serde_json::Value>,
        params: Option<serde_json::Value>,
    ) -> JsonRpcResponse {
        let uri = params
            .as_ref()
            .and_then(|p| p["uri"].as_str())
            .unwrap_or("");

        match uri {
            "code-graph://project-summary" => {
                let status = match queries::get_index_status(self.db.conn(), self.is_watching()) {
                    Ok(s) => s,
                    Err(e) => {
                        return JsonRpcResponse::error(
                            id,
                            super::protocol::JSONRPC_INTERNAL_ERROR,
                            format!("Failed to get index status: {}", e),
                        )
                    }
                };

                let summary = json!({
                    "files": status.files_count,
                    "nodes": status.nodes_count,
                    "edges": status.edges_count,
                    "schema_version": status.schema_version,
                    "db_size_bytes": status.db_size_bytes,
                    "watching": status.is_watching,
                    "last_indexed_at": status.last_indexed_at,
                });

                JsonRpcResponse::success(
                    id,
                    json!({
                        "contents": [{
                            "uri": "code-graph://project-summary",
                            "mimeType": "application/json",
                            "text": serde_json::to_string_pretty(&summary).unwrap_or_default()
                        }]
                    }),
                )
            }
            _ => JsonRpcResponse::error(
                id,
                super::protocol::JSONRPC_INVALID_PARAMS,
                format!("Unknown resource URI: {}", uri),
            ),
        }
    }

    fn handle_prompts_list(&self, id: Option<serde_json::Value>) -> JsonRpcResponse {
        JsonRpcResponse::success(
            id,
            json!({
                "prompts": [
                    {
                        "name": "impact-analysis",
                        "description": "Analyze the blast radius of changing a symbol",
                        "arguments": [
                            { "name": "symbol_name", "description": "Symbol to analyze", "required": true }
                        ]
                    },
                    {
                        "name": "understand-module",
                        "description": "Deep dive into a module's architecture and relationships",
                        "arguments": [
                            { "name": "path", "description": "File or directory path", "required": true }
                        ]
                    },
                    {
                        "name": "trace-request",
                        "description": "Trace an HTTP request from route to data layer",
                        "arguments": [
                            { "name": "route", "description": "HTTP route path (e.g. /api/users)", "required": true }
                        ]
                    }
                ]
            }),
        )
    }

    fn handle_prompts_get(
        &self,
        id: Option<serde_json::Value>,
        params: Option<serde_json::Value>,
    ) -> JsonRpcResponse {
        let name = params
            .as_ref()
            .and_then(|p| p["name"].as_str())
            .unwrap_or("");
        let arguments = params.as_ref().and_then(|p| p["arguments"].as_object());

        match name {
            "impact-analysis" => {
                let symbol = arguments
                    .and_then(|a| a.get("symbol_name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("<symbol>");
                JsonRpcResponse::success(
                    id,
                    json!({
                        "messages": [{
                            "role": "user",
                            "content": {
                                "type": "text",
                                "text": format!(
                                    "Analyze the impact of changing the symbol '{}'. \
                                     Use get_ast_node with include_impact=true and symbol_name='{}' to get the blast radius, \
                                     then use get_call_graph to understand the full caller/callee chain. \
                                     Present: affected files, affected routes, risk level, and recommendations.",
                                    symbol, symbol
                                )
                            }
                        }]
                    }),
                )
            }
            "understand-module" => {
                let path = arguments
                    .and_then(|a| a.get("path"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("<path>");
                JsonRpcResponse::success(
                    id,
                    json!({
                        "messages": [{
                            "role": "user",
                            "content": {
                                "type": "text",
                                "text": format!(
                                    "Give me a deep understanding of the module at '{}'. \
                                     Use module_overview with include_deps=true to get exports, hot paths, \
                                     and what it depends on and what depends on it. \
                                     For the top 3 most-called exports, use get_call_graph to show their caller chain. \
                                     Present: purpose, public API, dependencies, dependents, and hot paths.",
                                    path
                                )
                            }
                        }]
                    }),
                )
            }
            "trace-request" => {
                let route = arguments
                    .and_then(|a| a.get("route"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("<route>");
                JsonRpcResponse::success(
                    id,
                    json!({
                        "messages": [{
                            "role": "user",
                            "content": {
                                "type": "text",
                                "text": format!(
                                    "Trace the complete HTTP request flow for route '{}'. \
                                     Use get_call_graph with route_path='{}' to get the full chain from route to data layer. \
                                     For each key node, use get_ast_node(node_id=N, context_lines=5) to show the implementation. \
                                     Map the flow: route → middleware → validation → business logic → data access → response. \
                                     Highlight error handling, auth checks, and database operations.",
                                    route, route
                                )
                            }
                        }]
                    }),
                )
            }
            _ => JsonRpcResponse::error(
                id,
                super::protocol::JSONRPC_INVALID_PARAMS,
                format!("Unknown prompt: {}", name),
            ),
        }
    }

    fn handle_tool(&self, name: &str, args: &serde_json::Value) -> Result<serde_json::Value> {
        let start = std::time::Instant::now();
        let result = self.dispatch_tool(name, args);
        let elapsed = start.elapsed();
        let err_msg = result.as_ref().err().map(|e| e.to_string());
        let err_kind = err_msg.as_deref().map(ErrKind::classify);
        lock_or_recover(&self.metrics, "metrics").record_tool_call(
            name,
            elapsed.as_millis() as u64,
            err_kind,
            err_msg.as_deref(),
        );
        if elapsed.as_millis() > 100 {
            tracing::info!("[tool] {} completed in {:.1}s", name, elapsed.as_secs_f64());
        } else {
            tracing::debug!("[tool] {} completed in {}ms", name, elapsed.as_millis());
        }
        // Centralized compression: safety net for any result exceeding the token threshold.
        // Handlers with custom compression (semantic_search, call_graph, http_chain, ast_node)
        // already return results with a "mode" key when compressed — those are left unchanged.
        //
        // The ignored-argument note is attached AFTER compression on purpose: every
        // compaction path in this codebase is an explicit field allowlist, and a new
        // top-level key that forgets to enrol in one gets silently dropped — the exact
        // bug the v0.97.1 audit found for `deps`. Attaching last makes that impossible.
        //
        // A call that carries `max_tokens` was sized by its handler to what the
        // caller asked for, so the threshold tier is skipped for it; a result
        // the tier cut names the command that returns the rest (P1 #2).
        result
            .map(|value| {
                if helpers::is_budgeted_call(name, args) {
                    value
                } else {
                    helpers::attach_compression_next(name, args, centralized_compress(value))
                }
            })
            .map(|value| self.note_ignored_arguments(name, args, value))
            .map(|value| self.note_clamped_arguments(name, args, value))
    }

    /// Name back any argument this call did nothing with, as
    /// `"ignored_arguments": ["language", …]` on the result object.
    ///
    /// Two sources feed that list, and they are different questions. An
    /// argument the tool does not DECLARE was never going to be read by anyone
    /// (the paragraph below). An argument the tool declares but this MODE does
    /// not read is [`MODE_INERT_ARGS`] — the caller consulted a schema that was
    /// telling the truth about the other mode.
    ///
    /// Undeclared members were dropped in silence, which is fine for a human
    /// reading a schema and fatal for the actual caller here: an LLM that sent
    /// `ast_search {"language": "banana"}` got the whole repo back and had no way
    /// to tell it apart from a language-filtered answer, so it reported the wrong
    /// scope downstream (QA ISSUE-015). Rejecting the call outright would be the
    /// other defensible reading, but it breaks the lenient-extra-members
    /// convention every JSON-RPC client relies on, and it would turn a mislabelled
    /// answer into no answer at all. Disclosure keeps the call working and lets
    /// the caller see what its argument did — none of it.
    ///
    /// Only tools that publish an inputSchema are covered — the 7 in the registry,
    /// plus `read_snippet`, which is a pure rename of `get_ast_node`. The hidden
    /// backends (`trace_http_chain`, `dependency_graph`, `find_similar_code`,
    /// `find_dead_code`, and the management tools) declare no properties anywhere,
    /// so there is nothing to check them against; they are skipped rather than
    /// reported against an empty allowlist, which would flag every real argument.
    ///
    /// The schema alone is NOT the honored set — see [`HONORED_UNDECLARED_ARGS`].
    fn note_ignored_arguments(
        &self,
        name: &str,
        args: &serde_json::Value,
        mut result: serde_json::Value,
    ) -> serde_json::Value {
        const MAX_REPORTED: usize = 10;
        let schema_name = if name == "read_snippet" {
            "get_ast_node"
        } else {
            name
        };
        let Some(sent) = args.as_object() else {
            return result;
        };
        let Some(declared) = self
            .registry
            .list_tools()
            .iter()
            .find(|t| t.name == schema_name)
            .and_then(|t| t.input_schema.get("properties"))
            .and_then(|p| p.as_object())
        else {
            return result;
        };
        let honored_undeclared = |key: &str| {
            HONORED_UNDECLARED_ARGS
                .iter()
                .any(|(tool, arg)| *arg == key && (*tool == "*" || *tool == schema_name))
        };
        let mut ignored: Vec<&str> = sent
            .keys()
            .filter(|k| !declared.contains_key(k.as_str()) && !honored_undeclared(k))
            .map(|k| k.as_str())
            .collect();
        // Declared, but inert in the mode this call selected (CON-14). Computed
        // here rather than in the handler so the two kinds of "your argument did
        // nothing" arrive in ONE key: a handler that inserted its own
        // `ignored_arguments` would be overwritten by this function a moment
        // later, and the caller would see whichever list happened to win.
        for (tool, selector, inert) in MODE_INERT_ARGS {
            if *tool != schema_name {
                continue;
            }
            let mode_selected = sent
                .get(*selector)
                .is_some_and(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()) || v.is_number());
            if !mode_selected {
                continue;
            }
            for key in *inert {
                // Only what the caller actually sent, and only once: a key can
                // reach here from the undeclared branch as well.
                if sent.contains_key(*key) && !ignored.contains(key) {
                    ignored.push(key);
                }
            }
        }
        if ignored.is_empty() {
            return result;
        }
        ignored.sort_unstable();
        ignored.truncate(MAX_REPORTED); // the list is caller-supplied; keep it bounded
        tracing::warn!(
            "[tool] {} ignored these arguments: {}",
            name,
            ignored.join(", ")
        );
        if let Some(obj) = result.as_object_mut() {
            obj.insert("ignored_arguments".into(), json!(ignored));
        }
        result
    }

    /// Disclose any count argument that was silently clamped, as
    /// `"clamped_arguments": [{"argument": "limit", "requested": 5000, …}]`.
    ///
    /// `limit: 5000` came back as 100 results with nothing saying so, which is
    /// the same class as the wrong-typed and negative arguments already refused:
    /// the caller gets an answer to a question it did not ask and cannot tell.
    /// Refusing is wrong here — clamping a too-large count is a sane default and
    /// callers legitimately pass "give me lots" — so this discloses instead.
    ///
    /// Bounds come from [`COUNT_RANGES`], the same rows [`arg_clamped`] enforces,
    /// so what is reported is what was applied.
    ///
    /// Attached AFTER compression for the reason given at the call site: every
    /// compaction path here is an explicit field allowlist and a new top-level key
    /// that forgets to enrol gets silently dropped.
    ///
    /// Only arguments the handler actually READ are reported. The one place that
    /// matters is `semantic_code_search`, where `limit` is an alias consulted only
    /// when `top_k` is absent — reporting a clamp on an alias that was never read
    /// would be its own false statement. That mirror of handler logic is the one
    /// piece of this that can drift; it is pinned by
    /// `clamped_arguments_are_disclosed_for_every_clamped_count`.
    fn note_clamped_arguments(
        &self,
        name: &str,
        args: &serde_json::Value,
        mut result: serde_json::Value,
    ) -> serde_json::Value {
        let Some(sent) = args.as_object() else {
            return result;
        };
        let mut notes = Vec::new();
        for (key, raw) in sent {
            // Two ways an argument can go unread, both of which would make a
            // clamp report a false statement.
            //
            // `semantic_code_search.limit` is an alias consulted only when
            // `top_k` is absent.
            if canonical_tool(name) == "semantic_code_search"
                && key == "limit"
                && !sent.get("top_k").is_none_or(serde_json::Value::is_null)
            {
                continue;
            }
            // A gated argument whose gate is absent or false — see `READ_GATES`.
            if READ_GATES.iter().any(|(tool, arg, gate)| {
                *tool == canonical_tool(name)
                    && arg == key
                    && sent.get(*gate).and_then(serde_json::Value::as_bool) != Some(true)
            }) {
                continue;
            }
            let Some((lo, hi)) = count_range(name, key) else {
                continue;
            };
            // A wrong type or a negative was already refused before reaching a
            // handler, so anything here is a well-formed count.
            let Some(requested) = raw.as_u64() else {
                continue;
            };
            let applied = requested.clamp(lo, hi);
            if applied != requested {
                notes.push(json!({
                    "argument": key,
                    "requested": requested,
                    "applied": applied,
                    "range": [lo, hi],
                }));
            }
        }
        if !notes.is_empty() {
            if let Some(obj) = result.as_object_mut() {
                obj.insert("clamped_arguments".to_string(), json!(notes));
            }
        }
        result
    }

    /// Data tools that pass through the unified index-freshness gate — the
    /// non-admin arms of the route `match` in `dispatch_tool`, spelled exactly
    /// as routed. Callable-only names included: the v0.18.4 folded backends and
    /// the `read_snippet` / `find_http_route` aliases (they are NOT all in
    /// `tools/list`, so the registry cannot answer this). Hand-mirrored from the
    /// route; tests/dispatch_gate_parity.rs fails if the two drift.
    const GATED_TOOLS: &[&str] = &[
        "semantic_code_search",
        "get_call_graph",
        "find_http_route",
        "trace_http_chain",
        "get_ast_node",
        "read_snippet",
        "module_overview",
        "dependency_graph",
        "find_similar_code",
        "project_map",
        "ast_search",
        "find_references",
        "find_dead_code",
    ];

    /// Route arms that bypass the gate: the watch lifecycle tools and
    /// `rebuild_index` manage indexing themselves, `get_index_status` only
    /// observes.
    const ADMIN_TOOLS: &[&str] = &[
        "start_watch",
        "stop_watch",
        "get_index_status",
        "rebuild_index",
    ];

    /// Test-only route arms (see the `#[cfg(test)]` arm at the bottom of the
    /// dispatch route): names exist here solely so the fast-fail check lets a
    /// panic-injection tool through under `cargo test`. The `#[cfg(not(test))`
    /// twin is an empty list, so release and non-test debug builds have no
    /// extra surface at all. Mirrored into the parity check by
    /// tests/dispatch_gate_parity.rs like the two lists above.
    #[cfg(test)]
    const TEST_ONLY_TOOLS: &[&str] = &["test_panic"];
    #[cfg(not(test))]
    const TEST_ONLY_TOOLS: &[&str] = &[];

    fn dispatch_tool(&self, name: &str, args: &serde_json::Value) -> Result<serde_json::Value> {
        // An unrecognized name never reaches the gate: it fails fast with the
        // very "Unknown tool" error it got before the gate existed — no
        // promotion attempt, no startup-indexing wait, no progress
        // notifications for a call that cannot be served (tests/plugin_e2e.rs
        // `test_stdio_unknown_tool`). The route `match` below is what makes a
        // name callable; the two lists above mirror it.
        let gated = Self::GATED_TOOLS.contains(&name);
        if !gated && !Self::ADMIN_TOOLS.contains(&name) && !Self::TEST_ONLY_TOOLS.contains(&name) {
            return Err(anyhow::anyhow!("Unknown tool: {}", name));
        }
        // CON-01: the gate and the handler must agree on what "skip indexing"
        // means, so this is the one place the flag is read.
        let skip = should_skip_indexing(args)?;
        // Unified freshness gate (daemon-query-actorization 2.1): every data
        // tool ensures the index exactly once, before its handler runs; the
        // handler bodies below no longer call ensure_indexed themselves. This
        // is the seam the read/write split lands on in the steps that follow.
        if gated && !skip {
            self.ensure_indexed()?;
        }
        // `Type::method` → the index's `Type.method`, once, for every tool that
        // takes a symbol, unless the index stores the `::` spelling; and a
        // dotted name nothing is called → the `::` spelling a C++ nested type
        // is stored under (see `resolve::canonical_symbol_spelling`). The
        // whitespace around a name goes before that (`resolve::trim_symbol_arg`).
        // (The freshness gate above already ran, so a spelling not stored yet
        // was indexed before we resolve — the conditional ensure_indexed this
        // paragraph used to carry is redundant now.)
        let mut canonical: Option<serde_json::Value> = None;
        for key in ["symbol_name", "function_name"] {
            if let Some(typed) = args.get(key).and_then(|v| v.as_str()) {
                let s = crate::resolve::trim_symbol_arg(typed);
                let mut spelled = s.to_string();
                if s.contains("::") || s.contains('.') {
                    spelled = crate::resolve::canonical_symbol_spelling(self.db.conn(), s);
                }
                if spelled != typed {
                    canonical.get_or_insert_with(|| args.clone())[key] = json!(spelled);
                }
            }
        }
        let args = canonical.as_ref().unwrap_or(args);

        // From here to the end of the call this dispatch is "in flight": the
        // actor lets it finish reading the state it classified before it
        // writes (D1 — the query never waits, the write does).
        let _dispatch = self.actor.enter_query();

        // One QueryCtx for the whole dispatch: the pure-read routes below and
        // the stale-signal read in the node-id hint both go through it, so
        // `QueryCtx::stale` has exactly one consumer shape (dispatch), not one
        // per handler.
        let q = self.query_ctx()?;

        // Freshness is detected here, once, for every tool that has a stake in
        // it — in the handlers it was three copies of the same call, each with
        // its own idea of the path.
        let mut handled = HashSet::new();
        let mut disclosure = FreshnessDisclosure::default();
        let mut stale_inputs = HashSet::new();
        if !skip {
            let candidates = input_candidates(self, name, args);
            disclosure.merge(self.queue_input_freshness(
                &candidates,
                &mut handled,
                &mut stale_inputs,
            ));
        }

        let value = match name {
            "semantic_code_search" => self.tool_semantic_search(args),
            "get_call_graph" => q.tool_get_call_graph(args),
            "find_http_route" | "trace_http_chain" => q.tool_trace_http_chain(args),
            "get_ast_node" | "read_snippet" => self.tool_get_ast_node(args, &stale_inputs),
            "start_watch" => self.tool_start_watch(),
            "stop_watch" => self.tool_stop_watch(),
            "get_index_status" => self.tool_get_index_status(),
            "rebuild_index" => self.tool_rebuild_index(args),
            "module_overview" => q.tool_module_overview(args),
            "dependency_graph" => q.tool_dependency_graph(args),
            "find_similar_code" => self.tool_find_similar_code(args),
            "project_map" => q.tool_project_map(args),
            "ast_search" => q.tool_ast_search(args),
            "find_references" => q.tool_find_references(args),
            "find_dead_code" => q.tool_find_dead_code(args),
            // Panic-injection arm for the dispatch-layer firewall test
            // (3.1): compiles only under `cargo test`, so release/non-test
            // debug builds have no surface. Uppercase-only message on purpose
            // — tests/dispatch_gate_parity.rs scans quoted idents in this
            // match and must not pick up prose. Listed in TEST_ONLY_TOOLS.
            #[cfg(test)]
            "test_panic" => panic!("PANIC-INJECTION-FOR-CATCH-UNWIND-TEST"),
            _ => Err(anyhow!("Unknown tool: {}", name)),
        }?;

        // The result-set leg: the files this answer cites, to the scan cap and
        // the budget. It runs after the route because only now are they known.
        if !skip && RESULT_REFRESH_TOOLS.contains(&name) {
            let mut paths = Vec::new();
            collect_result_paths(&value, &mut paths);
            disclosure.merge(self.queue_result_freshness(&paths, &mut handled));
        }
        let mut value = disclosure.attach(value);

        // (2.4) node-id cross-generation hint. The symbol-addressing tools
        // answer by ids minted by an earlier snapshot: when this call queued a
        // refresh for a stale file, or a queued refresh from an earlier call is
        // still unapplied (`q.stale`), the id may resolve to a different symbol
        // — or none — once the actor catches up. One top-level key, underscore
        // prefixed so BTreeMap sorting keeps it ahead of the 20KB read cut.
        if SYMBOL_ADDRESSING_TOOLS.contains(&name)
            && args.get("node_id").is_some_and(serde_json::Value::is_i64)
            && (!stale_inputs.is_empty() || q.stale.is_stale())
        {
            if let Some(obj) = value.as_object_mut() {
                obj.insert(
                    "_node_id_stale_hint".into(),
                    serde_json::json!(
                        "this node_id was minted by a pre-edit snapshot; a re-index \
                         is queued for file(s) this call touched, so the id may \
                         resolve to a different symbol or none once applied — \
                         re-resolve with symbol_name + file_path"
                    ),
                );
            }
        }
        Ok(value)
    }
}

impl Drop for McpServer {
    fn drop(&mut self) {
        // Stop the actor while the index lock is still ours: a refresh it is
        // applying must not outlive the lock that authorizes it. Dropping the
        // handle closes the channel and joins the thread (what is already
        // queued is drained first).
        let actor = std::mem::replace(
            &mut self.actor,
            ActorHandle::detached(Arc::clone(&self.stale)),
        );
        drop(actor);
        // Release the index lock on drop (covers panics, not SIGKILL)
        if self.is_primary() {
            if let Some(ref root) = self.project_root {
                release_index_lock(&root.join(CODE_GRAPH_DIR));
            }
        }
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_hint;
