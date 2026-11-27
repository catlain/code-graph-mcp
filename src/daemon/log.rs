//! daemon.log writer (1.1).
//!
//! Exactly five events land here: successful start (with listen address),
//! bind failure, panic-defense trigger, accept-thread death (daemon
//! shutdown), worker-thread death (a panic escaped the worker's entry
//! firewall, D2) — one timestamped line each, append-only, never rotated.
//!
//! The path is injectable: production uses
//! `%LOCALAPPDATA%\code-graph\daemon.log` ([`DaemonLog::default_path`]),
//! tests pass a temp dir ([`DaemonLog::at`]). When `LOCALAPPDATA` is unset
//! (non-Windows dev shells) the writer degrades to a no-op — logging is
//! best-effort and must never take the daemon down.

use std::io::Write;
use std::path::PathBuf;

/// Append-only writer for the daemon's five-event log.
#[derive(Clone)]
pub struct DaemonLog {
    path: Option<PathBuf>,
}

impl DaemonLog {
    /// Production path: `%LOCALAPPDATA%\code-graph\daemon.log`.
    pub fn default_path() -> Self {
        let path = std::env::var("LOCALAPPDATA")
            .ok()
            .map(|base| PathBuf::from(base).join("code-graph").join("daemon.log"));
        Self { path }
    }

    /// Test/explicit path.
    pub fn at(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// Append one timestamped line. Creates the parent directory on first
    /// write; every failure is swallowed (best-effort observability).
    pub fn write(&self, event: &str) {
        let Some(path) = &self.path else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let opened = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path);
        if let Ok(mut file) = opened {
            // D9: assemble the whole line first, then ONE write_all —
            // writeln! emits the format pieces as separate writes, and
            // concurrent appends from multiple workers could interleave
            // mid-line. A single write call on an append-mode handle is
            // atomic (O_APPEND semantics; one FILE_APPEND_DATA syscall on
            // Windows).
            let line = format!("{} {}\n", rfc3339_utc_now(), event);
            let _ = file.write_all(line.as_bytes());
        }
    }

    /// Worker-thread death (D2): the entry firewall in [`run`](super::run)
    /// caught a panic escaping `worker_loop`. Carries the thread name and
    /// the panic summary; the remaining workers drain via the shutdown
    /// flag and the process exits nonzero.
    pub fn log_worker_death(&self, thread_name: &str, panic_summary: &str) {
        self.write(&format!(
            "worker thread died: {thread_name}: {panic_summary}"
        ));
    }
}

/// RFC 3339 UTC timestamp with second precision, hand-rolled — the crate
/// carries no chrono/time dependency and the daemon log needs one line
/// prefix. Howard Hinnant's `civil_from_days` days→(y,m,d) algorithm.
fn rfc3339_utc_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (hour, min, sec) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}
