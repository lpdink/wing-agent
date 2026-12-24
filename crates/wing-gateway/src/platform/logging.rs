use std::{
    collections::VecDeque,
    fmt::{self, Write as _},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock, RwLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::SystemTime,
};

use async_trait::async_trait;
use chrono::{Days, Local, NaiveDate};
use tracing::Level;
use tracing_subscriber::{
    Registry,
    filter::{dynamic_filter_fn, filter_fn},
    fmt::MakeWriter,
    prelude::*,
};

use crate::{
    boundary::{ErrorKind, GatewayError, Result, Shutdown},
    services::ops::{CorrelationFormat, CorrelationLayer, LogSink, keep_correlation},
};

use super::PlatformContext;

const LOG_QUEUE: usize = 4096;
const WARNING_RESERVE: usize = 64;
const RETENTION_DAYS: u64 = 7;

static CONSOLE: OnceLock<io::Result<Console>> = OnceLock::new();

struct Console {
    pending: mpsc::Sender<ConsoleMessage>,
    failures: Arc<AtomicU64>,
}

enum ConsoleMessage {
    Line(Vec<u8>),
    Flush(tokio::sync::oneshot::Sender<io::Result<()>>),
}

impl Console {
    fn start(mut output: impl Write + Send + 'static) -> io::Result<Self> {
        let (pending, incoming) = mpsc::channel();
        let failures = Arc::new(AtomicU64::new(0));
        let failed = failures.clone();
        thread::Builder::new()
            .name("gateway stderr".into())
            .spawn(move || {
                let mut write_error = None;
                while let Ok(message) = incoming.recv() {
                    match message {
                        ConsoleMessage::Line(bytes) => {
                            if let Err(error) = output.write_all(&bytes) {
                                failed.fetch_add(1, Ordering::Relaxed);
                                write_error = Some(error);
                            }
                        }
                        ConsoleMessage::Flush(reply) => {
                            let flushed = output.flush().inspect_err(|_| {
                                failed.fetch_add(1, Ordering::Relaxed);
                            });
                            let _ = reply.send(flushed.and(write_error.take().map_or(Ok(()), Err)));
                        }
                    }
                }
            })?;
        Ok(Self { pending, failures })
    }

    fn flush(&self) -> Option<tokio::sync::oneshot::Receiver<io::Result<()>>> {
        let (send, receive) = tokio::sync::oneshot::channel();
        self.pending.send(ConsoleMessage::Flush(send)).ok()?;
        Some(receive)
    }
}

#[derive(Clone, Copy)]
struct ConsoleWriter<'a>(Option<&'a Console>);

impl Write for ConsoleWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(console) = self.0
            && console
                .pending
                .send(ConsoleMessage::Line(bytes.to_vec()))
                .is_err()
        {
            console.failures.fetch_add(1, Ordering::Relaxed);
            LogSink::Stderr.record_drop();
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn console() -> &'static io::Result<Console> {
    CONSOLE.get_or_init(|| Console::start(io::stderr()))
}

fn console_writer() -> ConsoleWriter<'static> {
    ConsoleWriter(console().as_ref().ok())
}

pub(super) fn report(message: fmt::Arguments<'_>) {
    let _ = console_writer().write_all(format!("wing-gateway: {message}\n").as_bytes());
}

pub(super) async fn flush_console() {
    if let Some(flushed) = console_writer().0.and_then(Console::flush) {
        let _ = flushed.await;
    }
}

#[derive(Clone)]
pub(super) struct ConsoleLevel {
    level: Arc<RwLock<Option<Level>>>,
    daily: Arc<DailyCounts>,
}

#[derive(Default)]
struct DailyCounts {
    errors: AtomicU64,
    stderr_errors: AtomicU64,
}

impl ConsoleLevel {
    pub(super) fn set(&self, level: &str) {
        *self.level.write().unwrap() = console_level(Some(level));
    }

    pub(super) fn samples(&self, output: &mut String) {
        let console = console().as_ref().ok();
        let daily_errors = self.daily.errors.load(Ordering::Relaxed);
        let stderr_errors = self.daily.stderr_errors.load(Ordering::Relaxed)
            + console.map_or(1, |sink| sink.failures.load(Ordering::Relaxed));
        let _ = writeln!(
            output,
            "# TYPE wing_log_write_errors_total counter\nwing_log_write_errors_total{{sink=\"daily\"}} {daily_errors}\nwing_log_write_errors_total{{sink=\"stderr\"}} {stderr_errors}"
        );
    }
}

pub(super) fn install(context: &PlatformContext) -> Result<ConsoleLevel> {
    let level = Arc::new(RwLock::new(Some(Level::INFO)));
    let daily = Arc::new(DailyCounts::default());
    match LogWriter::start(
        context.paths.core.join("logs"),
        daily.clone(),
        level.clone(),
        io::stderr(),
    ) {
        Ok(writer) => {
            let layer = tracing_subscriber::fmt::layer()
                .event_format(CorrelationFormat)
                .with_ansi(false)
                .with_writer(RecordFactory(writer.clone()))
                .with_filter(filter_fn(|meta| keep_correlation(meta, Level::DEBUG)));
            context.log_cleanup.register(writer)?;
            let _ = tracing::subscriber::set_global_default(
                Registry::default().with(CorrelationLayer).with(layer),
            );
        }
        Err(error) => {
            daily.errors.fetch_add(1, Ordering::Relaxed);
            report(format_args!("cannot start daily log writer: {error}"));
            let threshold = level.clone();
            let layer = tracing_subscriber::fmt::layer()
                .event_format(CorrelationFormat)
                .with_ansi(false)
                .with_writer(console_writer)
                .with_filter(dynamic_filter_fn(move |meta, _| {
                    match *threshold.read().unwrap() {
                        Some(level) => keep_correlation(meta, level),
                        None => meta.is_span() && keep_correlation(meta, Level::ERROR),
                    }
                }));
            let _ = tracing::subscriber::set_global_default(
                Registry::default().with(CorrelationLayer).with(layer),
            );
        }
    }
    Ok(ConsoleLevel { level, daily })
}

fn console_level(level: Option<&str>) -> Option<Level> {
    match level {
        Some(level) if level.eq_ignore_ascii_case("critical") => None,
        Some(level) if level.eq_ignore_ascii_case("warning") => Some(Level::WARN),
        Some(level) => Some(level.parse().unwrap_or(Level::INFO)),
        None => Some(Level::INFO),
    }
}

struct LogRecord {
    level: Level,
    created: SystemTime,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct LogQueue {
    pending: VecDeque<LogRecord>,
    dropped: u64,
    closed: bool,
}

struct LogWriter {
    queue: Arc<(Mutex<LogQueue>, Condvar)>,
    done: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    level: Arc<RwLock<Option<Level>>>,
}

impl LogWriter {
    fn start(
        path: PathBuf,
        counts: Arc<DailyCounts>,
        level: Arc<RwLock<Option<Level>>>,
        console_output: impl Write + Send + 'static,
    ) -> io::Result<Arc<Self>> {
        Self::start_with_console_status(path, counts, level, console_output, console)
    }

    fn start_with_console_status(
        path: PathBuf,
        counts: Arc<DailyCounts>,
        level: Arc<RwLock<Option<Level>>>,
        mut console_output: impl Write + Send + 'static,
        console_status: fn() -> &'static io::Result<Console>,
    ) -> io::Result<Arc<Self>> {
        let queue = Arc::new((Mutex::new(LogQueue::default()), Condvar::new()));
        let worker_queue = queue.clone();
        let console_level = level.clone();
        let (finished, done) = tokio::sync::oneshot::channel();
        thread::Builder::new()
            .name("gateway logs".into())
            .spawn(move || {
                let (queue, changed) = &*worker_queue;
                let mut daily = DailyLog {
                    dir: path,
                    open: None,
                };
                let day = Local::now().date_naive();
                daily.prune(day);
                let console_status = console_status().as_ref();
                if let Err(error) = console_status {
                    let _ = daily.append(
                        day,
                        format!("wing-gateway: cannot start console log writer: {error}\n")
                            .as_bytes(),
                    );
                }
                let console = console_status.ok();
                let mut file_failed = false;
                let mut console_failures = 0;
                let mut write = |level: Level, day: NaiveDate, bytes: &[u8]| {
                    let enabled = console_level
                        .read()
                        .unwrap()
                        .is_some_and(|threshold| level <= threshold);
                    if enabled
                        && let Err(error) = console_output
                            .write_all(bytes)
                            .and_then(|()| console_output.flush())
                    {
                        counts.stderr_errors.fetch_add(1, Ordering::Relaxed);
                        LogSink::Stderr.record_drop();
                        let _ = daily.append(
                            day,
                            format!("wing-gateway: console log write failed: {error}\n").as_bytes(),
                        );
                    }
                    daily.report_console_failures(&mut console_failures, console);
                    if let Err(error) = daily.append(day, bytes) {
                        counts.errors.fetch_add(1, Ordering::Relaxed);
                        LogSink::DailyFile.record_drop();
                        if !file_failed {
                            report(format_args!("daily log write failed: {error}"));
                        }
                        file_failed = true;
                    } else {
                        file_failed = false;
                    }
                };
                loop {
                    let record = changed
                        .wait_while(queue.lock().unwrap(), |q| q.pending.is_empty() && !q.closed)
                        .unwrap()
                        .pending
                        .pop_front();
                    let Some(record) = record else { break };
                    write(
                        record.level,
                        chrono::DateTime::<Local>::from(record.created).date_naive(),
                        &record.bytes,
                    );
                    let dropped = {
                        let mut queue = queue.lock().unwrap();
                        if queue.pending.len() <= LOG_QUEUE / 2 {
                            std::mem::take(&mut queue.dropped)
                        } else {
                            0
                        }
                    };
                    if dropped > 0 {
                        write(
                            Level::WARN,
                            Local::now().date_naive(),
                            format!(
                                "wing-gateway: log queue overloaded, dropped {dropped} records\n"
                            )
                            .as_bytes(),
                        );
                    }
                }
                daily.report_console_failures(&mut console_failures, console);
                let _ = finished.send(());
            })?;
        Ok(Arc::new(Self {
            queue,
            done: Mutex::new(Some(done)),
            level,
        }))
    }
}

struct RecordWriter<'a> {
    worker: &'a LogWriter,
    level: Level,
}

struct RecordFactory(Arc<LogWriter>);

impl<'a> MakeWriter<'a> for RecordFactory {
    type Writer = RecordWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        RecordWriter {
            worker: &self.0,
            level: Level::INFO,
        }
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        RecordWriter {
            worker: &self.0,
            level: *meta.level(),
        }
    }
}

impl Write for RecordWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let record = LogRecord {
            level: self.level,
            created: SystemTime::now(),
            bytes: bytes.to_vec(),
        };
        let (queue, changed) = &*self.worker.queue;
        let mut queue = queue.lock().unwrap();
        if !queue.closed {
            let capacity = if self.level <= Level::WARN {
                LOG_QUEUE
            } else {
                LOG_QUEUE - WARNING_RESERVE
            };
            if queue.pending.len() < capacity {
                queue.pending.push_back(record);
                changed.notify_one();
            } else {
                queue.dropped += 1;
                drop(queue);
                LogSink::DailyFile.record_drop();
                if self
                    .worker
                    .level
                    .read()
                    .unwrap()
                    .is_some_and(|level| self.level <= level)
                {
                    LogSink::Stderr.record_drop();
                }
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[async_trait]
impl Shutdown for LogWriter {
    async fn shutdown(&self) -> Result<()> {
        flush_console().await;
        let (queue, changed) = &*self.queue;
        queue.lock().unwrap().closed = true;
        changed.notify_one();
        let done = self.done.lock().unwrap().take();
        if let Some(done) = done {
            done.await
                .map_err(|_| GatewayError::new(ErrorKind::Internal, "daily log writer failed"))?;
        }
        Ok(())
    }
}

struct DailyLog {
    dir: PathBuf,
    open: Option<(NaiveDate, File)>,
}

impl DailyLog {
    fn report_console_failures(&mut self, reported: &mut u64, console: Option<&Console>) {
        if let Some(console) = console {
            self.report_failures(reported, console.failures.load(Ordering::Relaxed));
        }
    }

    fn report_failures(&mut self, reported: &mut u64, failures: u64) {
        if failures > *reported
            && self
                .append(
                    Local::now().date_naive(),
                    format!(
                        "wing-gateway: console log writes or flushes failed {failures} times\n"
                    )
                    .as_bytes(),
                )
                .is_ok()
        {
            *reported = failures;
        }
    }

    fn prune(&self, today: NaiveDate) {
        if !self.dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            return;
        }
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let cutoff = today - Days::new(RETENTION_DAYS - 1);
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some(day) = name.to_str().and_then(log_date)
                && day < cutoff
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn append(&mut self, date: NaiveDate, bytes: &[u8]) -> io::Result<()> {
        if self.open.as_ref().is_none_or(|(day, _)| *day != date) {
            fs::create_dir_all(&self.dir)?;
            if !self.dir.symlink_metadata()?.is_dir() {
                return Err(io::Error::other("log directory must be a directory"));
            }
            let path = self
                .dir
                .join(format!("wing_{}.log", date.format("%Y-%m-%d")));
            self.open = Some((date, open_log(&path)?));
            self.prune(date);
        }
        self.open.as_mut().unwrap().1.write_all(bytes)
    }
}

fn log_date(name: &str) -> Option<NaiveDate> {
    let day = name.strip_prefix("wing_")?.strip_suffix(".log")?;
    if day.len() != 10
        || day.starts_with("0000")
        || !day.as_bytes().iter().enumerate().all(|(index, &byte)| {
            if matches!(index, 4 | 7) {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
    {
        return None;
    }
    NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()
}

fn open_log(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("log path must be a regular file"));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn console_honors_configured_level_names() {
        assert_eq!(console_level(Some("CRITICAL")), None);
        assert_eq!(console_level(Some("WARNING")), Some(Level::WARN));
        assert_eq!(console_level(Some("DEBUG")), Some(Level::DEBUG));
        assert_eq!(console_level(Some("unknown")), Some(Level::INFO));
        assert_eq!(console_level(None), Some(Level::INFO));
    }

    struct BrokenConsole;

    impl Write for BrokenConsole {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn console_write_errors_are_acknowledged_and_have_a_file_diagnostic() {
        let console = Console::start(BrokenConsole).unwrap();
        ConsoleWriter(Some(&console))
            .write_all(b"will fail")
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), console.flush().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        let failures = console.failures.load(Ordering::Relaxed);
        assert_eq!(failures, 1);
        let root = tempfile::tempdir().unwrap();
        let mut file = DailyLog {
            dir: root.path().into(),
            open: None,
        };
        let mut reported = 0;
        file.report_failures(&mut reported, failures);
        file.report_failures(&mut reported, failures);
        assert_eq!(reported, 1);
        let entry = fs::read_dir(root.path()).unwrap().next().unwrap().unwrap();
        assert_eq!(
            fs::read_to_string(entry.path()).unwrap(),
            "wing-gateway: console log writes or flushes failed 1 times\n"
        );
    }

    #[tokio::test]
    async fn console_thread_start_failure_has_a_daily_diagnostic() {
        fn failed_console() -> &'static io::Result<Console> {
            static FAILED: OnceLock<io::Result<Console>> = OnceLock::new();
            FAILED.get_or_init(|| Err(io::Error::other("console thread creation failed")))
        }
        let temp = tempfile::tempdir().unwrap();
        let worker = LogWriter::start_with_console_status(
            temp.path().into(),
            Arc::default(),
            Arc::default(),
            io::sink(),
            failed_console,
        )
        .unwrap();
        let factory = RecordFactory(worker.clone());
        factory.make_writer().write_all(b"startup\n").unwrap();
        factory.make_writer().write_all(b"shutdown\n").unwrap();
        worker.shutdown().await.unwrap();
        let path = fs::read_dir(temp.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let contents = fs::read_to_string(path).unwrap();
        assert_eq!(
            contents
                .matches("cannot start console log writer: console thread creation failed")
                .count(),
            1
        );
        assert!(contents.ends_with("startup\nshutdown\n"));
    }

    #[tokio::test]
    async fn a_failed_console_still_leaves_the_record_and_diagnostic_on_disk() {
        let temp = tempfile::tempdir().unwrap();
        let counts = Arc::new(DailyCounts::default());
        let worker = LogWriter::start(
            temp.path().into(),
            counts.clone(),
            Arc::new(RwLock::new(Some(Level::INFO))),
            BrokenConsole,
        )
        .unwrap();
        RecordFactory(worker.clone())
            .make_writer()
            .write_all(b"accepted log record\n")
            .unwrap();
        worker.shutdown().await.unwrap();
        let path = fs::read_dir(temp.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let contents = fs::read_to_string(path).unwrap();
        assert!(contents.contains("console log write failed: broken pipe"));
        assert!(contents.ends_with("accepted log record\n"));
        assert_eq!(counts.stderr_errors.load(Ordering::Relaxed), 1);
        assert_eq!(counts.errors.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_failed_log_path_reports_real_write_errors_and_drains() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("not-a-directory");
        fs::write(&path, "preserve").unwrap();
        let counts = Arc::new(DailyCounts::default());
        let worker =
            LogWriter::start(path.clone(), counts.clone(), Arc::default(), io::sink()).unwrap();
        let factory = RecordFactory(worker.clone());
        let mut writer = factory.make_writer();
        writer.write_all(b"first failed write\n").unwrap();
        writer.write_all(b"second failed write\n").unwrap();
        worker.shutdown().await.unwrap();
        assert_eq!(counts.errors.load(Ordering::Relaxed), 2);
        assert_eq!(counts.stderr_errors.load(Ordering::Relaxed), 0);
        assert_eq!(fs::read_to_string(path).unwrap(), "preserve");
    }

    #[tokio::test]
    async fn daily_worker_drains_accepted_lines_on_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("logs");
        let worker =
            LogWriter::start(dir.clone(), Arc::default(), Arc::default(), io::sink()).unwrap();
        let writer = RecordFactory(worker.clone());
        let mut writer = writer.make_writer();
        writer.write_all(b"startup diagnostic\n").unwrap();
        writer.write_all(b"shutdown diagnostic\n").unwrap();
        writer.flush().unwrap();
        worker.shutdown().await.unwrap();
        writer.write_all(b"late line\n").unwrap();
        worker.shutdown().await.unwrap();
        let files = fs::read_dir(dir)
            .unwrap()
            .collect::<io::Result<Vec<_>>>()
            .unwrap();
        let mut complete = String::new();
        for entry in files {
            assert!(entry.file_name().to_string_lossy().starts_with("wing_"));
            complete.push_str(&fs::read_to_string(entry.path()).unwrap());
        }
        assert!(
            complete.contains("startup diagnostic\n") && complete.contains("shutdown diagnostic\n")
        );
        assert!(!complete.contains("late line"));
    }

    #[tokio::test]
    async fn stalled_output_uses_the_shared_record_limit_and_warning_reserve() {
        struct Stalled {
            entered: Option<tokio::sync::oneshot::Sender<()>>,
            release: mpsc::Receiver<()>,
        }
        impl Write for Stalled {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if let Some(entered) = self.entered.take() {
                    entered.send(()).unwrap();
                    self.release.recv().unwrap();
                }
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let (entered, inside) = tokio::sync::oneshot::channel();
        let (release, blocked) = mpsc::channel();
        let worker = LogWriter::start(
            temp.path().into(),
            Arc::default(),
            Arc::new(RwLock::new(Some(Level::INFO))),
            Stalled {
                entered: Some(entered),
                release: blocked,
            },
        )
        .unwrap();
        let factory = RecordFactory(worker.clone());
        let mut info = factory.make_writer();
        let mut warn = RecordWriter {
            worker: &worker,
            level: Level::WARN,
        };
        let large = vec![b'x'; 70 * 1024];
        info.write_all(&large).unwrap();
        tokio::time::timeout(Duration::from_secs(5), inside)
            .await
            .unwrap()
            .unwrap();
        for _ in 0..4032 {
            info.write_all(b"info accepted\n").unwrap();
        }
        info.write_all(b"info dropped\n").unwrap();
        for _ in 0..64 {
            warn.write_all(b"warn accepted\n").unwrap();
        }
        warn.write_all(b"warn dropped\n").unwrap();
        {
            let queue = worker.queue.0.lock().unwrap();
            assert_eq!(queue.pending.len(), 4096);
            assert_eq!(queue.dropped, 2);
        }
        release.send(()).unwrap();
        worker.shutdown().await.unwrap();
        let file = fs::read_dir(temp.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let contents = fs::read_to_string(file).unwrap();
        assert!(contents.as_bytes().starts_with(&large));
        assert_eq!(contents.matches("info accepted").count(), 4032);
        assert_eq!(contents.matches("warn accepted").count(), 64);
        assert_eq!(
            contents
                .matches("log queue overloaded, dropped 2 records")
                .count(),
            1
        );
        assert!(!contents.contains("info dropped") && !contents.contains("warn dropped"));
    }

    #[test]
    fn daily_retention_prunes_only_expired_daily_names() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp.path().join("wing_2026-12-01.log");
        fs::write(&old, "expired").unwrap();
        for name in [
            "wing_2026-12-02.log",
            "wing_2026-02-31.log",
            "wing_2026-1-02.log",
            "gateway.log",
        ] {
            fs::write(temp.path().join(name), "keep").unwrap();
        }
        let mut daily = DailyLog {
            dir: temp.path().into(),
            open: None,
        };
        daily
            .append(NaiveDate::from_ymd_opt(2026, 12, 8).unwrap(), b"today")
            .unwrap();
        assert!(!old.exists());
        for name in [
            "wing_2026-12-02.log",
            "wing_2026-02-31.log",
            "wing_2026-1-02.log",
            "gateway.log",
        ] {
            assert_eq!(fs::read_to_string(temp.path().join(name)).unwrap(), "keep");
        }
    }

    #[cfg(unix)]
    #[test]
    fn daily_path_refuses_symlinks_and_non_files() {
        let root = tempfile::tempdir().unwrap();
        let unrelated = root.path().join("unrelated");
        fs::write(&unrelated, b"original").unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&unrelated, &link).unwrap();
        assert!(open_log(&link).is_err());
        let fifo = root.path().join("pipe");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRUSR).unwrap();
        assert!(open_log(&fifo).is_err());
        let mut writer = DailyLog {
            dir: link,
            open: None,
        };
        assert!(
            writer
                .append(Local::now().date_naive(), b"unrelated")
                .is_err()
        );
        assert_eq!(fs::read(unrelated).unwrap(), b"original");
    }
}
