//! Tracing-based logging with file output.
//!
//! TUI log policy:
//! - One file per **local** calendar day: `$WING_HOME/tui/logs/wing_YYYY-MM-DD.log`
//!   (default `~/.wing/tui/logs/`), opened in append mode so TUI restarts
//!   never truncate or fork the log. `tracing-appender`'s built-in daily
//!   rotation is UTC-based, hence this hand-rolled local-date writer.
//! - Files older than [`RETENTION_DAYS`] are pruned at startup. Only files
//!   this policy itself writes are recognised (and therefore pruned); anything
//!   else in the directory is left untouched.
//! - Console output is intentionally disabled — the TUI owns the terminal.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;

use chrono::{Datelike, Local, NaiveDate};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::prelude::*;

/// Days of log files kept on either side of the front/back split.
const RETENTION_DAYS: i64 = 7;

/// Initialize the tracing subscriber.
///
/// Idempotent: safe to call from every entry path (`dispatch` covers TUI,
/// stdio and all orchestration subcommands; the TUI / stdio paths keep their
/// own call). The **first** call installs the subscriber and returns the flush
/// guard — hold it for the lifetime of the program. Later calls are no-ops and
/// return `None`, which makes "who owns the guard" explicit instead of relying
/// on tracing's panic-prone `init()`.
pub fn init_logging() -> Option<WorkerGuard> {
    init_logging_in(log_dir())
}

/// [`init_logging`] against an explicit directory (test seam).
fn init_logging_in(dir: PathBuf) -> Option<WorkerGuard> {
    static INITIALIZED: OnceLock<()> = OnceLock::new();
    if INITIALIZED.get().is_some() {
        return None;
    }

    std::fs::create_dir_all(&dir).ok();
    prune_old_logs(&dir, Local::now().date_naive());

    let writer = DailyFileWriter::new(dir.clone());
    let (non_blocking, guard) = tracing_appender::non_blocking(writer);

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("wing=warn,tokio_tungstenite=warn"));

    // The ACP SDK logs entire JSON-RPC messages, including MCP headers and child environments.
    let safe_targets = tracing_subscriber::filter::filter_fn(|metadata| {
        !metadata.target().starts_with("agent_client_protocol")
    });
    let subscriber = tracing_subscriber::registry()
        .with(safe_targets)
        .with(filter)
        .with(
            fmt::layer()
                .with_writer(non_blocking)
                .with_timer(LocalTimer)
                .with_target(true)
                .with_thread_ids(true)
                .with_ansi(false),
        );

    // `try_init` instead of `init`: a global subscriber may already exist
    // (another component, or a second path within this process) — logging must
    // never take the process down.
    if subscriber.try_init().is_err() {
        return None;
    }
    let _ = INITIALIZED.set(());

    // `?dir` (not `%dir.display()`): a path is bytes, and the escaped form keeps
    // a non-UTF-8 directory recognisable in the log instead of collapsing it
    // into replacement characters.
    tracing::info!(log_dir = ?dir, "logging initialized");
    Some(guard)
}

/// Determine the log directory.
///
/// `$WING_HOME/tui/logs` — resolved by [`crate::util::wing_home`] so the
/// frontend keeps logging to the same root the backend uses, non-UTF-8 home
/// directory included.
fn log_dir() -> PathBuf {
    crate::util::wing_home::root().join("tui").join("logs")
}

/// File name for a given local date: `wing_YYYY-MM-DD.log`.
fn log_file_name(day: NaiveDate) -> String {
    format!(
        "wing_{:04}-{:02}-{:02}.log",
        day.year(),
        day.month(),
        day.day()
    )
}

/// Parse the local date out of a log file name: `wing_YYYY-MM-DD.log`.
///
/// Any other name (a foreign file, a hand-placed one) yields `None` and is left
/// untouched by pruning — this build only recognises the shape it writes.
fn parse_log_date(name: &str) -> Option<NaiveDate> {
    let rest = name.strip_prefix("wing_")?.strip_suffix(".log")?;
    let day = NaiveDate::parse_from_str(rest, "%Y-%m-%d").ok()?;
    // Match Python's date range and keep negative years from matching `{:04}` output.
    ((1..=9999).contains(&day.year()) && log_file_name(day) == name).then_some(day)
}

/// Delete log files whose embedded date is older than the retention window.
fn prune_old_logs(dir: &Path, today: NaiveDate) {
    let cutoff = today - chrono::Duration::days(RETENTION_DAYS - 1);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(day) = parse_log_date(&name.to_string_lossy())
            && day < cutoff
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

type NowFn = Arc<dyn Fn() -> NaiveDate + Send + Sync>;

/// Append-only daily log writer that rolls at **local** midnight.
///
/// The file is opened lazily on the first write and re-checked on every
/// write, so a long-running TUI crosses midnight without a restart.
struct DailyFileWriter {
    dir: PathBuf,
    now: NowFn,
    file: Option<(NaiveDate, File)>,
}

impl DailyFileWriter {
    fn new(dir: PathBuf) -> Self {
        Self::with_now(dir, Arc::new(|| Local::now().date_naive()))
    }

    fn with_now(dir: PathBuf, now: NowFn) -> Self {
        Self {
            dir,
            now,
            file: None,
        }
    }

    /// Ensure the writer points at today's file, rolling if the date changed.
    fn ensure_current(&mut self) -> io::Result<&mut File> {
        let today = (self.now)();
        if !matches!(&self.file, Some((day, _)) if *day == today) {
            let path = self.dir.join(log_file_name(today));
            let file = OpenOptions::new().create(true).append(true).open(path)?;
            self.file = Some((today, file));
        }
        Ok(&mut self.file.as_mut().expect("file set above").1)
    }
}

impl Write for DailyFileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.ensure_current()?.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.file {
            Some((_, file)) => file.flush(),
            None => Ok(()),
        }
    }
}

/// Timestamps in local time, matching the backend's `YYYY-MM-DD HH:MM:SS`
/// line prefix so both log families grep the same way.
struct LocalTimer;

impl FormatTime for LocalTimer {
    fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", Local::now().format("%Y-%m-%d %H:%M:%S%.3f"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wing-log-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_only_the_naming_this_writer_produces() {
        assert_eq!(
            parse_log_date("wing_2026-09-08.log"),
            NaiveDate::from_ymd_opt(2026, 9, 8)
        );
        assert_eq!(
            parse_log_date("wing_2024-02-29.log"),
            NaiveDate::from_ymd_opt(2024, 2, 29)
        );
        assert_eq!(
            parse_log_date("wing_0001-01-01.log"),
            NaiveDate::from_ymd_opt(1, 1, 1)
        );
        assert_eq!(
            parse_log_date("wing_9999-12-31.log"),
            NaiveDate::from_ymd_opt(9999, 12, 31)
        );

        // Parsed dates with non-writer formatting and unrelated names are foreign.
        for name in [
            "wing_26-09-08.log",
            "wing_2026-9-8.log",
            "wing_2026- 9- 8.log",
            "wing_+2026-09-08.log",
            "wing_+10000-01-01.log",
            "wing_-001-09-08.log",
            "wing_0000-01-01.log",
            "wing_2025-02-29.log",
            "wing.log.2026-09-07",
            "wing_2026-09-07-23-23-26.log",
            "new.log",
            "gateway.log",
            "wing_not-a-date.log",
        ] {
            assert_eq!(parse_log_date(name), None, "{name} should be foreign");
        }
    }

    #[test]
    fn prunes_old_files_keeps_recent() {
        let dir = scratch_dir("prune");
        let today = NaiveDate::from_ymd_opt(2026, 9, 8).unwrap();

        let expired = ["wing_2026-09-01.log"];
        let kept = ["wing_2026-09-02.log", "wing_2026-09-08.log"];
        let unrelated = [
            "wing_26-09-01.log",
            "wing_2026-9-1.log",
            "wing_2026- 9- 1.log",
            "wing_+2026-09-01.log",
            "wing_+10000-01-01.log",
            "wing_-001-09-01.log",
            "wing_0000-01-01.log",
            "wing_2025-02-29.log",
            "gateway.log",
            "wing.log.2026-08-20",
            "wing_2026-08-31-01-02-03.log",
            "wing_not-a-date.log",
            "new.log",
        ];

        for name in expired.iter().chain(kept.iter()).chain(unrelated.iter()) {
            std::fs::write(dir.join(name), name.as_bytes()).unwrap();
        }

        prune_old_logs(&dir, today);

        for name in expired {
            assert!(!dir.join(name).exists(), "{name} should have been pruned");
        }
        for name in kept.iter().chain(unrelated.iter()) {
            assert_eq!(
                std::fs::read(dir.join(name)).unwrap(),
                name.as_bytes(),
                "{name} should have been kept byte-for-byte"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn init_logging_is_idempotent_and_writes_todays_file() {
        let dir = scratch_dir("init");

        // First call: installs the subscriber and owns the flush guard.
        let guard = init_logging_in(dir.clone());
        assert!(guard.is_some(), "first init must return the flush guard");
        tracing::warn!("first init marker");

        // Second call (the TUI / stdio paths do this too): no-op, no panic.
        assert!(
            init_logging_in(dir.clone()).is_none(),
            "second init must be a no-op"
        );
        tracing::warn!("second init marker");

        drop(guard); // flush the non-blocking writer

        let path = dir.join(log_file_name(Local::now().date_naive()));
        assert!(
            path.exists(),
            "expected today's log file at {}",
            path.display()
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("first init marker"), "{text}");
        assert!(
            text.contains("second init marker"),
            "logging must keep working after a repeated init: {text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_file_name_matches_backend_convention() {
        // Same naming on both sides — the front/back log families grep alike.
        assert_eq!(
            log_file_name(NaiveDate::from_ymd_opt(2026, 9, 8).unwrap()),
            "wing_2026-09-08.log"
        );
    }

    #[test]
    fn daily_writer_appends_and_rolls_at_midnight() {
        let dir = scratch_dir("roll");
        let day = Arc::new(Mutex::new(NaiveDate::from_ymd_opt(2026, 9, 8).unwrap()));
        let clock = Arc::clone(&day);
        let mut writer =
            DailyFileWriter::with_now(dir.clone(), Arc::new(move || *clock.lock().unwrap()));

        writer.write_all(b"day one\n").unwrap();
        writer.flush().unwrap();

        *day.lock().unwrap() = NaiveDate::from_ymd_opt(2026, 9, 9).unwrap();
        writer.write_all(b"day two\n").unwrap();
        writer.flush().unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.join("wing_2026-09-08.log")).unwrap(),
            "day one\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("wing_2026-09-09.log")).unwrap(),
            "day two\n"
        );

        // Same-day re-open appends instead of truncating.
        let mut again = DailyFileWriter::with_now(
            dir.clone(),
            Arc::new(|| NaiveDate::from_ymd_opt(2026, 9, 9).unwrap()),
        );
        again.write_all(b"day two more\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("wing_2026-09-09.log")).unwrap(),
            "day two\nday two more\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
