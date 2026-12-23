use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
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
    services::ops::{CorrelationFormat, CorrelationLayer, keep_correlation},
};

use super::PlatformContext;

const LOG_QUEUE: usize = 1024;
const LINE_LIMIT: usize = 64 * 1024;

pub(super) struct ConsoleLevel(Arc<RwLock<Option<Level>>>);

impl ConsoleLevel {
    pub(super) fn set(&self, level: &str) {
        *self.0.write().unwrap() = console_level(Some(level));
    }
}

pub(super) fn install(context: &PlatformContext) -> Result<ConsoleLevel> {
    let level = Arc::new(RwLock::new(Some(Level::INFO)));
    let filter_level = level.clone();
    let console = tracing_subscriber::fmt::layer()
        .event_format(CorrelationFormat)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .with_filter(dynamic_filter_fn(move |meta, _| {
            match *filter_level.read().unwrap() {
                Some(level) => keep_correlation(meta, level),
                None => meta.is_span() && keep_correlation(meta, Level::ERROR),
            }
        }));
    let subscriber = Registry::default().with(CorrelationLayer).with(console);
    match LogWriter::start(context.paths.core.join("logs")) {
        Ok(file) => {
            let file_output = tracing_subscriber::fmt::layer()
                .event_format(CorrelationFormat)
                .with_ansi(false)
                .with_writer(file.clone())
                .with_filter(filter_fn(|meta| keep_correlation(meta, Level::DEBUG)));
            context.register_process_shutdown(file)?;
            let _ = tracing::subscriber::set_global_default(subscriber.with(file_output));
        }
        Err(error) => {
            eprintln!("wing-gateway: cannot start daily log writer: {error}");
            let _ = tracing::subscriber::set_global_default(subscriber);
        }
    }
    Ok(ConsoleLevel(level))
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
    thread: Mutex<Option<thread::JoinHandle<()>>>,
    dropped: AtomicU64,
}

impl LogWriter {
    fn start(path: PathBuf) -> io::Result<Arc<Self>> {
        let (sender, incoming) = mpsc::sync_channel::<Vec<u8>>(LOG_QUEUE);
        let thread = thread::Builder::new()
            .name("gateway logs".into())
            .spawn(move || {
                let mut daily = DailyLog {
                    dir: path,
                    open: None,
                };
                let mut failed = false;
                while let Ok(bytes) = incoming.recv() {
                    if let Err(error) = daily.append(&bytes) {
                        if !failed {
                            eprintln!("wing-gateway: daily log write failed: {error}");
                        }
                        failed = true;
                    } else {
                        failed = false;
                    }
                }
            })?;
        Ok(Arc::new(Self {
            sender: Mutex::new(Some(sender)),
            thread: Mutex::new(Some(thread)),
            dropped: AtomicU64::new(0),
        }))
    }
}

impl Write for &LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let sender = self.sender.lock().unwrap();
        if let Some(sender) = sender.as_ref() {
            let bytes = &bytes[..bytes.len().min(LINE_LIMIT)];
            if sender.try_send(bytes.to_vec()).is_err()
                && self.dropped.fetch_add(1, Ordering::Relaxed) == 0
            {
                eprintln!("wing-gateway: daily log buffer full or unavailable; dropping log lines");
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
        self.sender.lock().unwrap().take();
        let thread = self.thread.lock().unwrap().take();
        if let Some(thread) = thread {
            tokio::task::spawn_blocking(move || thread.join().is_ok())
                .await
                .ok()
                .filter(|joined| *joined)
                .ok_or_else(|| {
                    GatewayError::new(ErrorKind::Internal, "daily log writer failed to join")
                })?;
        }
        Ok(())
    }
}

struct DailyLog {
    dir: PathBuf,
    open: Option<(chrono::NaiveDate, File)>,
}

impl DailyLog {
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
