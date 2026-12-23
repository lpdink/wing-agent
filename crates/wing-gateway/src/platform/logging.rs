use std::{
    fmt::{self, Write as _},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use async_trait::async_trait;
use tracing::Level;
use tracing_subscriber::{
    Registry,
    filter::{dynamic_filter_fn, filter_fn},
    prelude::*,
};

use crate::{
    boundary::{ErrorKind, GatewayError, Result, Shutdown},
    services::ops::{CorrelationFormat, CorrelationLayer, LogSink, keep_correlation},
};

use super::PlatformContext;

const LOG_QUEUE: usize = 1024;
const CONSOLE_QUEUE: usize = 32;
const LINE_LIMIT: usize = 64 * 1024;

static CONSOLE: OnceLock<io::Result<Console>> = OnceLock::new();

struct Console {
    pending: mpsc::SyncSender<ConsoleMessage>,
    dropped: Arc<AtomicU64>,
    failures: Arc<AtomicU64>,
    total_dropped: AtomicU64,
}

enum ConsoleMessage {
    Line(Vec<u8>),
    Flush(tokio::sync::oneshot::Sender<io::Result<()>>),
}

impl Console {
    fn start(mut output: impl Write + Send + 'static, capacity: usize) -> io::Result<Self> {
        let (pending, incoming) = mpsc::sync_channel(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        let failures = Arc::new(AtomicU64::new(0));
        let lost = dropped.clone();
        let failed = failures.clone();
        thread::Builder::new()
            .name("gateway stderr".into())
            .spawn(move || {
                let mut write_error = None;
                while let Ok(message) = incoming.recv() {
                    match message {
                        ConsoleMessage::Line(bytes) => {
                            let count = lost.swap(0, Ordering::Relaxed);
                            if count != 0
                                && let Err(error) = writeln!(
                                    output,
                                    "wing-gateway: dropped {count} console log lines"
                                )
                            {
                                lost.fetch_add(count, Ordering::Relaxed);
                                failed.fetch_add(1, Ordering::Relaxed);
                                write_error = Some(error);
                            }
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
        Ok(Self {
            pending,
            dropped,
            failures,
            total_dropped: AtomicU64::new(0),
        })
    }

    fn flush(&self) -> Option<tokio::sync::oneshot::Receiver<io::Result<()>>> {
        let (send, receive) = tokio::sync::oneshot::channel();
        self.pending.try_send(ConsoleMessage::Flush(send)).ok()?;
        Some(receive)
    }
}

#[derive(Clone, Copy)]
struct ConsoleWriter<'a>(Option<&'a Console>);

impl Write for ConsoleWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(console) = self.0 {
            let line = bytes[..bytes.len().min(LINE_LIMIT)].to_vec();
            if console
                .pending
                .try_send(ConsoleMessage::Line(line))
                .is_err()
            {
                console.dropped.fetch_add(1, Ordering::Relaxed);
                console.total_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn console() -> &'static io::Result<Console> {
    CONSOLE.get_or_init(|| Console::start(io::stderr(), CONSOLE_QUEUE))
}

fn console_writer() -> ConsoleWriter<'static> {
    ConsoleWriter(console().as_ref().ok())
}

pub(super) fn report(message: fmt::Arguments<'_>) {
    let _ = console_writer().write_all(format!("wing-gateway: {message}\n").as_bytes());
}

pub(super) async fn flush_console() {
    if let Some(flushed) = console_writer().0.and_then(Console::flush) {
        // A blocked terminal cannot delay releasing gateway resources or exiting.
        let _ = tokio::time::timeout(Duration::from_millis(100), flushed).await;
    }
}

#[derive(Clone)]
pub(super) struct ConsoleLevel {
    level: Arc<RwLock<Option<Level>>>,
    daily: Arc<DailyCounts>,
}

#[derive(Default)]
struct DailyCounts {
    dropped: AtomicU64,
    errors: AtomicU64,
}

impl ConsoleLevel {
    pub(super) fn set(&self, level: &str) {
        *self.level.write().unwrap() = console_level(Some(level));
    }

    pub(super) fn samples(&self, output: &mut String) {
        let console = console().as_ref().ok();
        let daily_dropped = self.daily.dropped.load(Ordering::Relaxed);
        let stderr_dropped = console.map_or(0, |sink| sink.total_dropped.load(Ordering::Relaxed));
        let daily_errors = self.daily.errors.load(Ordering::Relaxed);
        let stderr_errors = console.map_or(1, |sink| sink.failures.load(Ordering::Relaxed));
        // Ops declares the drop family in both operational and setup scrapes.
        let _ = writeln!(
            output,
            "wing_log_dropped_total{{sink=\"daily\"}} {daily_dropped}\nwing_log_dropped_total{{sink=\"stderr\"}} {stderr_dropped}"
        );
        let _ = writeln!(
            output,
            "# TYPE wing_log_write_errors_total counter\nwing_log_write_errors_total{{sink=\"daily\"}} {daily_errors}\nwing_log_write_errors_total{{sink=\"stderr\"}} {stderr_errors}"
        );
    }
}

pub(super) fn install(context: &PlatformContext) -> Result<ConsoleLevel> {
    let level = Arc::new(RwLock::new(Some(Level::INFO)));
    let filter_level = level.clone();
    let console = tracing_subscriber::fmt::layer()
        .event_format(CorrelationFormat)
        .with_ansi(false)
        .with_writer(console_writer)
        .with_filter(dynamic_filter_fn(move |meta, _| {
            match *filter_level.read().unwrap() {
                Some(level) => keep_correlation(meta, level),
                None => meta.is_span() && keep_correlation(meta, Level::ERROR),
            }
        }));
    let subscriber = Registry::default().with(CorrelationLayer).with(console);
    let daily = Arc::new(DailyCounts::default());
    match LogWriter::start_with_counts(context.paths.core.join("logs"), daily.clone()) {
        Ok(file) => {
            let file_output = tracing_subscriber::fmt::layer()
                .event_format(CorrelationFormat)
                .with_ansi(false)
                .with_writer(file.clone())
                .with_filter(filter_fn(|meta| keep_correlation(meta, Level::DEBUG)));
            context.log_cleanup.register(file)?;
            let _ = tracing::subscriber::set_global_default(subscriber.with(file_output));
        }
        Err(error) => {
            daily.errors.fetch_add(1, Ordering::Relaxed);
            report(format_args!("cannot start daily log writer: {error}"));
            let _ = tracing::subscriber::set_global_default(subscriber);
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

struct LogWriter {
    sender: Mutex<Option<mpsc::SyncSender<Vec<u8>>>>,
    done: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    counts: Arc<DailyCounts>,
}

impl LogWriter {
    #[cfg(test)]
    fn start(path: PathBuf) -> io::Result<Arc<Self>> {
        Self::start_with_counts(path, Arc::default())
    }

    fn start_with_counts(path: PathBuf, counts: Arc<DailyCounts>) -> io::Result<Arc<Self>> {
        let (sender, incoming) = mpsc::sync_channel::<Vec<u8>>(LOG_QUEUE);
        let (finished, done) = tokio::sync::oneshot::channel();
        let worker_counts = counts.clone();
        thread::Builder::new()
            .name("gateway logs".into())
            .spawn(move || {
                let mut daily = DailyLog {
                    dir: path,
                    open: None,
                };
                let mut failed = false;
                let mut console_failures = 0;
                if let Err(error) = console() {
                    let _ = daily.append(
                        format!("wing-gateway: cannot start console log writer: {error}\n")
                            .as_bytes(),
                    );
                }
                while let Ok(bytes) = incoming.recv() {
                    daily.report_console_failures(&mut console_failures);
                    if let Err(error) = daily.append(&bytes) {
                        worker_counts.errors.fetch_add(1, Ordering::Relaxed);
                        LogSink::DailyFile.record_drop();
                        if !failed {
                            report(format_args!("daily log write failed: {error}"));
                        }
                        failed = true;
                    } else {
                        failed = false;
                    }
                }
                daily.report_console_failures(&mut console_failures);
                let _ = finished.send(());
            })?;
        Ok(Arc::new(Self {
            sender: Mutex::new(Some(sender)),
            done: Mutex::new(Some(done)),
            counts,
        }))
    }
}

impl Write for &LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let sender = self.sender.lock().unwrap();
        if let Some(sender) = sender.as_ref() {
            let bytes = &bytes[..bytes.len().min(LINE_LIMIT)];
            if sender.try_send(bytes.to_vec()).is_err() {
                LogSink::DailyFile.record_drop();
                if self.counts.dropped.fetch_add(1, Ordering::Relaxed) == 0 {
                    report(format_args!(
                        "daily log buffer full or unavailable; dropping log lines"
                    ));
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
        self.sender.lock().unwrap().take();
        let done = self.done.lock().unwrap().take();
        if let Some(done) = done {
            tokio::time::timeout(Duration::from_secs(2), done)
                .await
                .map_err(|_| {
                    GatewayError::new(ErrorKind::TimedOut, "daily log writer did not drain")
                })?
                .map_err(|_| GatewayError::new(ErrorKind::Internal, "daily log writer failed"))?;
        }
        Ok(())
    }
}

struct DailyLog {
    dir: PathBuf,
    open: Option<(chrono::NaiveDate, File)>,
}

impl DailyLog {
    fn report_console_failures(&mut self, reported: &mut u64) {
        if let Ok(console) = console() {
            self.report_failures(reported, console.failures.load(Ordering::Relaxed));
        }
    }

    fn report_failures(&mut self, reported: &mut u64, failures: u64) {
        if failures > *reported
            && self
                .append(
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

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        let date = chrono::Local::now().date_naive();
        if self.open.as_ref().is_none_or(|(day, _)| *day != date) {
            fs::create_dir_all(&self.dir)?;
            if !self.dir.symlink_metadata()?.is_dir() {
                return Err(io::Error::other("log directory must be a directory"));
            }
            let path = self
                .dir
                .join(format!("wing_{}.log", date.format("%Y-%m-%d")));
            self.open = Some((date, open_log(&path)?));
        }
        self.open.as_mut().unwrap().1.write_all(bytes)
    }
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

    #[test]
    fn console_honors_configured_level_names() {
        assert_eq!(console_level(Some("CRITICAL")), None);
        assert_eq!(console_level(Some("WARNING")), Some(Level::WARN));
        assert_eq!(console_level(Some("DEBUG")), Some(Level::DEBUG));
        assert_eq!(console_level(Some("unknown")), Some(Level::INFO));
        assert_eq!(console_level(None), Some(Level::INFO));
    }

    #[tokio::test]
    async fn a_stalled_console_drops_lines_and_recovers_after_the_reader_returns() {
        struct Stalled {
            release: Option<mpsc::Receiver<()>>,
            entered: mpsc::Sender<()>,
            output: Arc<Mutex<Vec<u8>>>,
        }

        impl Write for Stalled {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if let Some(release) = self.release.take() {
                    self.entered.send(()).unwrap();
                    release.recv().unwrap();
                }
                self.output.lock().unwrap().write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (entered, inside) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let output = Arc::new(Mutex::new(Vec::new()));
        let console = Console::start(
            Stalled {
                release: Some(blocked),
                entered,
                output: output.clone(),
            },
            2,
        )
        .unwrap();
        let mut writer = ConsoleWriter(Some(&console));
        writer.write_all(b"first\n").unwrap();
        inside.recv_timeout(Duration::from_secs(5)).unwrap();
        writer.write_all(b"accepted while blocked\n").unwrap();
        let flushed = console.flush().unwrap();
        writer.write_all(b"dropped while blocked\n").unwrap();
        assert_eq!(console.dropped.load(Ordering::Relaxed), 1);
        assert!(console.flush().is_none());
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), flushed)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let contents = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert_eq!(
            contents,
            "first\nwing-gateway: dropped 1 console log lines\naccepted while blocked\n"
        );
    }

    #[tokio::test]
    async fn console_write_errors_are_acknowledged_and_have_a_file_diagnostic() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let console = Console::start(Broken, 4).unwrap();
        console.dropped.store(3, Ordering::Relaxed);
        ConsoleWriter(Some(&console))
            .write_all(b"will fail")
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), console.flush().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(console.dropped.load(Ordering::Relaxed), 3);
        let dropped = console.failures.load(Ordering::Relaxed);
        assert_eq!(dropped, 2);
        let root = tempfile::tempdir().unwrap();
        let mut file = DailyLog {
            dir: root.path().into(),
            open: None,
        };
        let mut reported = 0;
        file.report_failures(&mut reported, dropped);
        file.report_failures(&mut reported, dropped);
        assert_eq!(reported, 2);
        let entry = fs::read_dir(root.path()).unwrap().next().unwrap().unwrap();
        assert_eq!(
            fs::read_to_string(entry.path()).unwrap(),
            "wing-gateway: console log writes or flushes failed 2 times\n"
        );
    }

    #[tokio::test]
    async fn daily_worker_drains_accepted_lines_on_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("logs");
        let worker = LogWriter::start(dir.clone()).unwrap();
        let mut writer = worker.as_ref();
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
        assert!(writer.append(b"unrelated").is_err());
        assert_eq!(fs::read(unrelated).unwrap(), b"original");
    }
}
