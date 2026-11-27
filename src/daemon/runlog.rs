//! Daemon run log: daily-rotated tracing file layer + retention sweep.
//!
//! Separate from [`super::log`] (the five-event lifecycle contract): this is
//! the operational firehose, bound in `main.rs` as a daily-rotating file under
//! `%LOCALAPPDATA%\code-graph\logs\`; the retention sweep
//! ([`sweep_stale_run_logs`]) runs at startup. Best-effort throughout, same
//! philosophy as [`super::log`]: an unset `LOCALAPPDATA` degrades to no file
//! layer (stderr-only binding). Logging must never take the daemon down.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Retention window for daily run-log files (days); older files are removed
/// at daemon startup. A constant by design (design.md D7): no config surface
/// for a personal tool.
pub const RUN_LOG_RETENTION_DAYS: u64 = 7;

/// Daily rolling file stem. `tracing_appender::rolling::daily` writes
/// `<stem>.YYYY-MM-DD`, so the sweep can date every file from its name
/// (robust against later `touch`ing, unlike mtime).
pub const RUN_LOG_FILE_STEM: &str = "code-graph-daemon.log";

/// Production log dir: `%LOCALAPPDATA%\code-graph\logs\`. `None` when
/// `LOCALAPPDATA` is unset (non-Windows dev shells).
pub fn default_log_dir() -> Option<PathBuf> {
    std::env::var("LOCALAPPDATA")
        .ok()
        .map(|base| PathBuf::from(base).join("code-graph").join("logs"))
}

/// Open the daily-rotating run log in the production dir, sweeping stale
/// files first. `None` when `LOCALAPPDATA` is unset.
pub fn open_daily_run_log() -> Option<tracing_appender::rolling::RollingFileAppender> {
    Some(open_daily_run_log_at(default_log_dir()?))
}

/// Open the daily-rotating run log in an explicit dir (tests inject a temp
/// dir; tests SHALL NOT write the real `%LOCALAPPDATA%`).
pub fn open_daily_run_log_at(dir: PathBuf) -> tracing_appender::rolling::RollingFileAppender {
    sweep_stale_run_logs(&dir, RUN_LOG_RETENTION_DAYS);
    tracing_appender::rolling::daily(dir, RUN_LOG_FILE_STEM)
}

/// Remove run-log files whose filename date is strictly older than
/// `retention_days` (UTC days) before today. Returns the number of files
/// removed. Best-effort: unreadable dirs / unparseable names / failed
/// deletes are skipped, never propagated.
pub fn sweep_stale_run_logs(dir: &Path, retention_days: u64) -> usize {
    let today_days = days_since_epoch(SystemTime::now());
    let mut removed = 0;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(days) = file_name.to_str().and_then(run_log_file_days) else {
            continue;
        };
        // Strictly older than the window: a file dated exactly
        // `retention_days` ago is the window's last keeper.
        if today_days.saturating_sub(days) > retention_days as i64
            && std::fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Days-since-epoch encoded in a run-log filename, or `None` for any other
/// name (daemon.log, temp files, other tenants of the dir).
fn run_log_file_days(name: &str) -> Option<i64> {
    let date = name.strip_prefix(RUN_LOG_FILE_STEM)?.strip_prefix('.')?;
    let mut it = date.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let d: i64 = it.next()?.parse().ok()?;
    if it.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

fn days_since_epoch(t: SystemTime) -> i64 {
    (t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / 86_400) as i64
}

/// Howard Hinnant's `days_from_civil` (date → days since epoch). Hand-rolled
/// like [`super::log`]'s timestamp: the crate carries no chrono dependency.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`] — test-side "today" naming.
#[cfg(test)]
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("code-graph-runlog-tests")
            .join(format!("{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn sweep_keeps_window_and_today_deletes_stale() {
        let dir = temp_dir("sweep");
        let today = days_since_epoch(SystemTime::now());
        let name = |days_ago: i64| -> String {
            let (y, m, d) = civil_from_days(today - days_ago);
            format!("{RUN_LOG_FILE_STEM}.{y:04}-{m:02}-{d:02}")
        };
        std::fs::write(dir.join(name(0)), "today").unwrap();
        std::fs::write(dir.join(name(1)), "yesterday").unwrap();
        std::fs::write(dir.join(name(RUN_LOG_RETENTION_DAYS as i64)), "window edge").unwrap();
        let stale_name = name(RUN_LOG_RETENTION_DAYS as i64 + 1);
        std::fs::write(dir.join(&stale_name), "stale").unwrap();
        std::fs::write(dir.join(name(RUN_LOG_RETENTION_DAYS as i64 + 30)), "ancient").unwrap();
        // Non-run-log tenants of the dir must survive untouched.
        std::fs::write(dir.join("daemon.log"), "lifecycle contract").unwrap();
        std::fs::write(dir.join("unrelated.txt"), "keep").unwrap();

        let removed = sweep_stale_run_logs(&dir, RUN_LOG_RETENTION_DAYS);
        assert_eq!(removed, 2, "stale + ancient removed, keepers spared");
        assert!(!dir.join(&stale_name).exists(), "stale file swept");
        assert!(dir.join(name(0)).exists(), "today kept");
        assert!(dir.join(name(1)).exists(), "yesterday kept");
        let window_edge = name(RUN_LOG_RETENTION_DAYS as i64);
        assert!(dir.join(&window_edge).exists(), "window-edge keeper (strictly-older rule)");
        assert!(dir.join("daemon.log").exists(), "lifecycle log untouched");
        assert!(dir.join("unrelated.txt").exists(), "other files untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_on_missing_dir_is_noop() {
        assert_eq!(sweep_stale_run_logs(&PathBuf::from("Z:/no/such/dir"), 7), 0);
    }

    #[test]
    fn daily_rotation_writes_todays_dated_file() {
        let dir = temp_dir("rotation");
        let mut appender = open_daily_run_log_at(dir.clone());
        // Raw appender writes synchronously: file exists immediately.
        writeln!(appender, "probe line").expect("write probe line");
        let today = days_since_epoch(SystemTime::now());
        let (y, m, d) = civil_from_days(today);
        let expected = format!("{RUN_LOG_FILE_STEM}.{y:04}-{m:02}-{d:02}");
        assert!(dir.join(&expected).exists(), "daily appender must create {expected}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn date_roundtrip_matches_hinnant_pair() {
        for days in [-719_468i64, -1, 0, 1, 19_000, 20_654, 60_000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days, "roundtrip {days}");
        }
    }

    #[test]
    fn run_log_file_days_rejects_non_run_log_names() {
        assert!(run_log_file_days("daemon.log").is_none());
        for bad in ["code-graph-daemon.log", ".2026-13-01", ".2026-01-32", ".2026-01"] {
            assert!(run_log_file_days(&format!("{RUN_LOG_FILE_STEM}{bad}")).is_none(), "{bad}");
        }
        let today = days_since_epoch(SystemTime::now());
        let (y, m, d) = civil_from_days(today);
        assert_eq!(
            run_log_file_days(&format!("{RUN_LOG_FILE_STEM}.{y:04}-{m:02}-{d:02}")),
            Some(today)
        );
    }
}
