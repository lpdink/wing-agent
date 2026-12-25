use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde::Serialize;
use tokio::{
    sync::{Notify, Semaphore, mpsc, oneshot, watch},
    time::{Instant, MissedTickBehavior, interval, interval_at},
};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::boundary::{
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Result, Shutdown,
};

use crate::tools::drain::Cleanup;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::tools::drain::{RETRY_INTERVAL, io_attempt};

use super::{
    blocking::Blocking,
    history::History,
    process::{self, Exit, Size},
};

const MAX_TERMINALS: usize = 8;
const INPUT_CHUNK: usize = 64 * 1024;
const IDLE: Duration = Duration::from_secs(30 * 60);
const REAP_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Serialize, Clone, Debug)]
pub(super) struct Info {
    pub id: String,
    title: String,
    cwd: PathBuf,
    shell: String,
    pub pid: u32,
    pub cols: u16,
    pub rows: u16,
    created_at: DateTime<Utc>,
    alive: bool,
    pub exit: Option<Exit>,
}

pub(super) struct Create {
    pub cwd: PathBuf,
    pub shell: String,
    pub session_id: Option<String>,
    pub size: Size,
}

pub struct Terminals {
    registry: Mutex<Registry>,
    slots: Arc<Semaphore>,
    creating: tokio::sync::Mutex<()>,
    stop: CancellationToken,
    tasks: TaskTracker,
    reaper: Mutex<Option<watch::Receiver<ReaperStatus>>>,
    weak: Weak<Self>,
    reaped_exited: AtomicU64,
    reaped_idle: AtomicU64,
    cleanup: Arc<Cleanup>,
    #[cfg(test)]
    cleanup_gate: Mutex<Option<CancellationToken>>,
    #[cfg(test)]
    io_panic: Mutex<Option<CancellationToken>>,
    #[cfg(test)]
    pub(super) replay_gate: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    pub(super) pty_started: Mutex<Option<Arc<PtyStarted>>>,
}

#[cfg(test)]
type PtyStarted = dyn Fn(u32) + Send + Sync;

#[derive(Default)]
struct Registry {
    live: IndexMap<String, Arc<Terminal>>,
    closing: HashMap<String, Arc<Terminal>>,
}

#[derive(Clone, Copy)]
enum ReapReason {
    Exited,
    Idle,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReapCounts {
    pub exited: u64,
    pub idle: u64,
}

struct Screen {
    info: Info,
    history: History,
    viewer: Option<Attached>,
    detached: Instant,
    closed: bool,
    output_finished: bool,
}

struct Attached {
    lease: ViewerLease,
    output: mpsc::UnboundedSender<Output>,
    ready: bool,
}

pub(super) enum Output {
    Data(Bytes),
    Exit(Exit),
}

#[derive(Clone)]
pub(super) struct ViewerLease {
    identity: Uuid,
    stop: CancellationToken,
    reason: Arc<Mutex<Option<Close>>>,
}

#[derive(Clone, Copy)]
pub(super) struct Close(pub u16, pub &'static str);

impl ViewerLease {
    pub async fn closed(&self) -> Close {
        self.stop.cancelled().await;
        self.reason.lock().unwrap().unwrap_or(Close(1000, ""))
    }

    pub fn close(&self, reason: Close) -> Close {
        let mut current = self.reason.lock().unwrap();
        let reason = *current.get_or_insert(reason);
        self.stop.cancel();
        reason
    }
}

pub(super) struct Attachment {
    pub viewer: Viewer,
    pub info: Info,
    pub replay: Blocking<Bytes>,
    pub truncated: bool,
    pub initial_resize: oneshot::Receiver<io::Result<()>>,
    pub output: mpsc::UnboundedReceiver<Output>,
}

pub(super) struct Viewer {
    pub lease: ViewerLease,
    terminal: Arc<Terminal>,
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let mut screen = self.terminal.screen();
        if screen
            .viewer
            .as_ref()
            .is_some_and(|attached| attached.lease.identity == self.lease.identity)
        {
            screen.viewer = None;
            screen.detached = Instant::now();
            self.terminal.output_ready.notify_one();
        }
    }
}

pub(super) struct Terminal {
    screen: Mutex<Screen>,
    close: CancellationToken,
    reap_reason: Mutex<Option<ReapReason>>,
    close_result: watch::Sender<Option<CloseProgress>>,
    input: mpsc::Sender<Input>,
    resize: mpsc::UnboundedSender<Resize>,
    output_ready: Notify,
}

#[derive(Clone, Default)]
enum ReaperStatus {
    #[default]
    Running,
    Stopped,
    Failed(String),
}

enum CloseProgress {
    Pending(String),
    Settled,
}

struct Resize {
    size: Option<Size>,
    ack: oneshot::Sender<io::Result<()>>,
}

struct Input {
    lease: ViewerLease,
    chunk: Bytes,
    ack: oneshot::Sender<io::Result<bool>>,
}

impl Terminals {
    pub(in crate::tools) fn new() -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            registry: Mutex::default(),
            slots: Arc::new(Semaphore::new(MAX_TERMINALS)),
            creating: tokio::sync::Mutex::new(()),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
            reaper: Mutex::default(),
            weak: weak.clone(),
            reaped_exited: AtomicU64::new(0),
            reaped_idle: AtomicU64::new(0),
            cleanup: Arc::default(),
            #[cfg(test)]
            cleanup_gate: Mutex::default(),
            #[cfg(test)]
            io_panic: Mutex::default(),
            #[cfg(test)]
            replay_gate: Mutex::default(),
            #[cfg(test)]
            pty_started: Mutex::default(),
        })
    }

    pub fn count(&self) -> usize {
        self.registry.lock().unwrap().live.len()
    }

    pub fn slots_in_use(&self) -> usize {
        MAX_TERMINALS - self.slots.available_permits()
    }

    pub(super) async fn probe_directory(
        &self,
        probe: impl FnOnce() -> io::Result<PathBuf> + Send + 'static,
    ) -> Result<PathBuf> {
        let cancel = self.stop.child_token();
        let _guard = cancel.clone().drop_guard();
        let work = {
            let _admission = self.registry.lock().unwrap();
            if cancel.is_cancelled() {
                return Err(not_running());
            }
            Blocking::spawn(&self.tasks, move || {
                if cancel.is_cancelled() {
                    return Err(not_running());
                }
                probe()
                    .map_err(|error| GatewayError::new(ErrorKind::InvalidInput, error.to_string()))
            })
        };
        work.join().await.map_err(|error| {
            tracing::error!(%error, "terminal directory probe failed");
            GatewayError::new(ErrorKind::Internal, "terminal directory probe failed")
        })?
    }

    pub fn reaped(&self) -> ReapCounts {
        ReapCounts {
            exited: self.reaped_exited.load(Ordering::Relaxed),
            idle: self.reaped_idle.load(Ordering::Relaxed),
        }
    }

    pub(super) fn list(&self) -> Vec<Info> {
        self.registry
            .lock()
            .unwrap()
            .live
            .values()
            .map(|term| term.screen().info.clone())
            .collect()
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.registry.lock().unwrap().live.contains_key(id)
    }

    pub(super) fn attach(&self, id: &str, size: Size) -> std::result::Result<Attachment, Close> {
        let registry = self.registry.lock().unwrap();
        if self.stop.is_cancelled() {
            return Err(Close(1001, "gateway shutting down"));
        }
        let missing = || Close(4004, "terminal not found");
        let terminal = registry.live.get(id).ok_or_else(missing)?;
        terminal.attach(size, self).ok_or_else(missing)
    }

    pub(super) async fn create(self: &Arc<Self>, create: Create) -> Result<Info> {
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = create;
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "PTY is unavailable on this platform",
            ));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let full = {
                let registry = self.registry.lock().unwrap();
                registry.live.len() + registry.closing.len() >= MAX_TERMINALS
            };
            if full && !self.stop.is_cancelled() {
                self.reap().await;
            }
            let cancel = self.stop.child_token();
            let _guard = cancel.clone().drop_guard();
            let (reply, response) = oneshot::channel();
            {
                let _admission = self.registry.lock().unwrap();
                if self.stop.is_cancelled() {
                    return Err(not_running());
                }
                self.start_reaper();
                let service = self.clone();
                self.tasks.spawn(async move {
                    service.start(create, reply, cancel).await;
                });
            }
            response.await.map_err(|_| {
                GatewayError::new(ErrorKind::Internal, "terminal startup owner stopped")
            })?
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn start(
        self: Arc<Self>,
        create: Create,
        reply: oneshot::Sender<Result<Info>>,
        cancel: CancellationToken,
    ) {
        // Python serializes slot admission through PTY startup and publication.
        let creating = tokio::select! {
            biased;
            () = cancel.cancelled() => { let _ = reply.send(Err(not_running())); return; }
            creating = self.creating.lock() => creating,
        };
        let slot = {
            let _registry = self.registry.lock().unwrap();
            if self.stop.is_cancelled() {
                let _ = reply.send(Err(not_running()));
                return;
            }
            let Ok(slot) = self.slots.clone().try_acquire_owned() else {
                let _ = reply.send(Err(GatewayError::new(
                    ErrorKind::Conflict,
                    "terminal limit reached",
                )));
                return;
            };
            slot
        };
        #[cfg(test)]
        let pty_started = self.pty_started.lock().unwrap().clone();
        let runtime = tokio::runtime::Handle::current();
        let started = Blocking::spawn(&self.tasks, move || {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            // Register the master and child with the gateway's reactor.
            let _runtime = runtime.enter();
            let pty = process::Pty::spawn(
                &create.shell,
                &create.cwd,
                create.session_id.as_deref(),
                create.size,
            )?;
            #[cfg(test)]
            if let Some(pty_started) = pty_started {
                pty_started(pty.pid());
            }
            Ok::<_, io::Error>(Some((create, pty)))
        })
        .join()
        .await;
        let (create, mut pty) = match started {
            Ok(Ok(Some(started))) => started,
            Ok(Ok(None)) => {
                let _ = reply.send(Err(not_running()));
                return;
            }
            Ok(Err(error)) => {
                let detail = match error.raw_os_error() {
                    Some(errno) => format!("[Errno {errno}] {error}"),
                    None => error.to_string(),
                };
                let kind = if error.kind() == io::ErrorKind::Unsupported {
                    ErrorKind::Unavailable
                } else {
                    ErrorKind::InvalidInput
                };
                let _ = reply.send(Err(GatewayError::new(kind, detail)));
                return;
            }
            Err(error) => {
                tracing::error!(%error, "terminal setup task failed");
                let _ = reply.send(Err(GatewayError::new(
                    ErrorKind::Internal,
                    "terminal setup task failed",
                )));
                return;
            }
        };
        let size = create.size;
        let (id, term, workers) = {
            let mut registry = self.registry.lock().unwrap();
            let id = loop {
                let id = format!("t-{}", &Uuid::new_v4().simple().to_string()[..8]);
                if !registry.live.contains_key(&id) && !registry.closing.contains_key(&id) {
                    break id;
                }
            };
            let info = Info {
                id: id.clone(),
                title: std::path::Path::new(&create.shell)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
                    .into(),
                cwd: create.cwd,
                shell: create.shell,
                pid: pty.pid(),
                cols: size.cols,
                rows: size.rows,
                created_at: Utc::now(),
                alive: true,
                exit: None,
            };
            let (term, workers) = Terminal::new(info.clone());
            if self.stop.is_cancelled() {
                let _ = reply.send(Err(not_running()));
                term.begin_close();
            } else if reply.send(Ok(info)).is_ok() {
                registry.live.insert(id.clone(), term.clone());
            } else {
                term.begin_close();
            }
            if term.close.is_cancelled() {
                registry.closing.insert(id.clone(), term.clone());
            }
            (id, term, workers)
        };
        drop(creating);
        let stop = self.stop.clone();
        let service = Arc::downgrade(&self);
        let cleanup = self.cleanup.clone();
        #[cfg(test)]
        let gate = self.cleanup_gate.lock().unwrap().clone();
        #[cfg(test)]
        let io_panic = self.io_panic.lock().unwrap().clone();
        drop(self);
        let run = term.io(&mut pty, workers, &stop);
        #[cfg(test)]
        let run = async {
            let panic_requested = async {
                match io_panic {
                    Some(panic_requested) => panic_requested.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                result = run => result,
                () = panic_requested => {
                    let _screen = term.screen();
                    panic!("terminal I/O panic with screen locked");
                }
            }
        };
        let run = io_attempt(run, "terminal I/O task panicked").await;
        let gateway = if let Some(service) = service.upgrade() {
            let mut registry = service.registry.lock().unwrap();
            if run.is_err() && registry.live.shift_remove(&id).is_some() {
                registry.closing.insert(id.clone(), term.clone());
            }
            stop.is_cancelled() && !term.close.is_cancelled()
        } else {
            stop.is_cancelled() && !term.close.is_cancelled()
        };
        let mut warning = run
            .err()
            .map(|error| format!("terminal {id} I/O failed: {error}"));
        if let Some(error) = &warning {
            tracing::error!(%error);
            term.close_viewer(Close(1011, "terminal I/O failed"));
        }
        let owner = Uuid::new_v4();
        let exit = loop {
            let attempt = io_attempt(
                async {
                    #[cfg(test)]
                    if gate.as_ref().is_some_and(|gate| !gate.is_cancelled()) {
                        return Err(io::Error::other("terminal cleanup temporarily blocked"));
                    }
                    pty.stop(gateway).await
                },
                "terminal cleanup task panicked",
            )
            .await;
            match attempt {
                Ok((exit, diagnostic)) => {
                    if let Some(error) = diagnostic {
                        warning
                            .get_or_insert_with(|| format!("terminal {id} reap failed: {error}"));
                    }
                    break exit;
                }
                Err(error) => {
                    let detail = format!("terminal {id} cleanup is pending: {error}");
                    cleanup.pending(owner, &detail);
                    warning.get_or_insert_with(|| detail.clone());
                    term.close_result
                        .send_replace(Some(CloseProgress::Pending(detail)));
                    tokio::time::sleep(RETRY_INTERVAL).await;
                }
            }
        };
        cleanup.settled(owner, warning.as_deref());
        term.finish_output(exit);
        if let Some(service) = service.upgrade() {
            let mut registry = service.registry.lock().unwrap();
            registry.closing.remove(&id);
            drop(slot);
            drop(registry);
            if let Some(reason) = *term.reap_reason.lock().unwrap() {
                let (counter, reason) = match reason {
                    ReapReason::Exited => (&service.reaped_exited, "exited"),
                    ReapReason::Idle => (&service.reaped_idle, "idle"),
                };
                counter.fetch_add(1, Ordering::Relaxed);
                tracing::info!(terminal_id = %id, reason, "terminal reaped");
            }
        }
        if let Some(error) = warning {
            tracing::error!(%error, "terminal owner settled with an error");
        }
        term.close_result.send_replace(Some(CloseProgress::Settled));
    }

    pub(super) async fn close(&self, id: &str) -> Result<bool> {
        let terminal = {
            let mut registry = self.registry.lock().unwrap();
            let Some(terminal) = registry.live.shift_remove(id) else {
                if let Some(term) = registry.closing.get(id)
                    && let Some(CloseProgress::Pending(error)) = term.close_result.borrow().as_ref()
                {
                    return Err(GatewayError::new(ErrorKind::Unavailable, error.clone()));
                }
                return Ok(false);
            };
            registry.closing.insert(id.to_owned(), terminal.clone());
            terminal.begin_close();
            terminal
        };
        terminal.wait_for_close().await?;
        Ok(true)
    }

    fn start_reaper(&self) -> watch::Receiver<ReaperStatus> {
        let mut reaper = self.reaper.lock().unwrap();
        reaper
            .get_or_insert_with(|| {
                let (report, receiver) = watch::channel(ReaperStatus::Running);
                let weak = self.weak.clone();
                let stop = self.stop.clone();
                self.tasks.spawn(async move {
                    let result = io_attempt(
                        async {
                            reap_periodically(weak, &stop).await;
                            Ok(())
                        },
                        "terminal reaper panicked",
                    )
                    .await;
                    let status = match result {
                        Ok(()) => ReaperStatus::Stopped,
                        Err(error) => {
                            tracing::error!(%error, "terminal reaper failed");
                            ReaperStatus::Failed(error.to_string())
                        }
                    };
                    report.send_replace(status);
                });
                receiver
            })
            .clone()
    }

    pub async fn reap(&self) -> Vec<String> {
        self.reap_at(Instant::now()).await
    }

    pub(super) async fn reap_at(&self, now: Instant) -> Vec<String> {
        let candidates: Vec<_> = self
            .registry
            .lock()
            .unwrap()
            .live
            .iter()
            .filter(|(_, terminal)| terminal.screen().reap_reason(now).is_some())
            .map(|(id, terminal)| (id.clone(), terminal.clone()))
            .collect();
        let mut reaped = Vec::new();
        for (id, terminal) in candidates {
            {
                let mut registry = self.registry.lock().unwrap();
                if !registry
                    .live
                    .get(&id)
                    .is_some_and(|live| Arc::ptr_eq(live, &terminal))
                {
                    continue;
                }
                let mut screen = terminal.screen();
                if screen.viewer.is_some() {
                    continue;
                }
                let reason = if screen.info.alive {
                    ReapReason::Idle
                } else {
                    ReapReason::Exited
                };
                *terminal.reap_reason.lock().unwrap() = Some(reason);
                screen.close_viewer(Close(1000, "terminal closed"));
                terminal.close.cancel();
                registry.live.shift_remove(&id);
                registry.closing.insert(id.clone(), terminal.clone());
            }
            match terminal.wait_for_close().await {
                Ok(()) => reaped.push(id),
                Err(error) => tracing::error!(terminal_id = %id, %error, "terminal reap failed"),
            }
        }
        reaped
    }
}

impl Terminals {
    pub(in crate::tools) fn begin_shutdown(&self) {
        self.begin_shutdown_reporting();
        let mut registry = self.registry.lock().unwrap();
        for terminal in registry.live.values() {
            terminal.close_viewer(Close(1000, "terminal closed"));
        }
        self.stop.cancel();
        self.tasks.close();
        registry.live.clear();
    }

    pub(in crate::tools) fn begin_shutdown_reporting(&self) {
        self.cleanup.begin_shutdown();
    }

    pub(in crate::tools) async fn wait_for_pending_cleanup(&self) -> GatewayError {
        self.cleanup.wait_for_pending().await
    }

    pub(in crate::tools) async fn drain(&self) -> Result<Option<GatewayError>> {
        self.begin_shutdown();
        self.cleanup.drain(&self.tasks).await
    }

    #[cfg(test)]
    pub(in crate::tools) fn block_cleanup(&self, resume: CancellationToken) {
        *self.cleanup_gate.lock().unwrap() = Some(resume);
    }

    #[cfg(test)]
    pub(super) fn panic_during_io(&self, panic_requested: CancellationToken) {
        *self.io_panic.lock().unwrap() = Some(panic_requested);
    }
}

#[async_trait::async_trait]
impl Shutdown for Terminals {
    async fn shutdown(&self) -> Result<()> {
        self.drain().await?.map_or(Ok(()), Err)
    }
}

#[async_trait::async_trait]
impl BackgroundService for Terminals {
    async fn run(&self, stop: CancellationToken) -> Result<()> {
        let mut reaper = {
            let _admission = self.registry.lock().unwrap();
            if self.stop.is_cancelled() || stop.is_cancelled() {
                return Ok(());
            }
            self.start_reaper()
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => Ok(()),
            status = reaper.wait_for(|status| !matches!(status, ReaperStatus::Running)) => {
                match status.as_deref() {
                    Ok(ReaperStatus::Stopped) => Ok(()),
                    Ok(ReaperStatus::Failed(error)) => Err(GatewayError::new(ErrorKind::Internal, error.clone())),
                    _ => Err(GatewayError::new(ErrorKind::Internal, "terminal reaper lost its owner")),
                }
            }
        }
    }
}

async fn reap_periodically(owner: Weak<Terminals>, stop: &CancellationToken) {
    let mut ticks = interval_at(Instant::now() + REAP_INTERVAL, REAP_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            _ = ticks.tick() => {
                let Some(terminals) = owner.upgrade() else { return };
                terminals.reap().await;
            }
        }
    }
}

impl Drop for Terminals {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

struct WorkerPorts {
    input: mpsc::Receiver<Input>,
    resize: mpsc::UnboundedReceiver<Resize>,
}

impl Terminal {
    fn new(info: Info) -> (Arc<Self>, WorkerPorts) {
        let (input, incoming) = mpsc::channel(1);
        let (resize, sizes) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                screen: Mutex::new(Screen {
                    info,
                    history: History::default(),
                    viewer: None,
                    detached: Instant::now(),
                    closed: false,
                    output_finished: false,
                }),
                close: CancellationToken::new(),
                reap_reason: Mutex::new(None),
                close_result: watch::channel(None).0,
                input,
                resize,
                output_ready: Notify::new(),
            }),
            WorkerPorts {
                input: incoming,
                resize: sizes,
            },
        )
    }

    fn attach(self: &Arc<Self>, size: Size, service: &Terminals) -> Option<Attachment> {
        let mut screen = self.screen();
        if screen.closed {
            return None;
        }
        let lease = ViewerLease {
            identity: Uuid::new_v4(),
            stop: CancellationToken::new(),
            reason: Arc::default(),
        };
        let (output, receiver) = mpsc::unbounded_channel();
        if screen.output_finished
            && let Some(exit) = screen.info.exit
        {
            let _ = output.send(Output::Exit(exit));
        }
        if let Some(previous) = screen.viewer.replace(Attached {
            lease: lease.clone(),
            output,
            ready: false,
        }) {
            previous.lease.close(Close(4009, "superseded"));
        }
        let initial_resize = self.set_size(&mut screen, Some(size));
        let mut info = screen.info.clone();
        info.cols = size.cols;
        info.rows = size.rows;
        let history = screen.history.snapshot();
        let truncated = history.truncated;
        #[cfg(test)]
        let gate = service.replay_gate.lock().unwrap().clone();
        let replay = Blocking::spawn(&service.tasks, move || {
            #[cfg(test)]
            if let Some(gate) = gate {
                gate();
            }
            history.into_bytes()
        });
        Some(Attachment {
            viewer: Viewer {
                lease,
                terminal: self.clone(),
            },
            info,
            replay,
            truncated,
            initial_resize,
            output: receiver,
        })
    }

    fn set_size(
        &self,
        screen: &mut Screen,
        size: Option<Size>,
    ) -> oneshot::Receiver<io::Result<()>> {
        let (ack, done) = oneshot::channel();
        let resize = Resize { size, ack };
        if screen.info.exit.is_some() {
            screen.resize_completed(resize, Ok(()));
        } else {
            let _ = self.resize.send(resize);
        }
        done
    }

    fn screen(&self) -> MutexGuard<'_, Screen> {
        // Viewer teardown remains possible if the I/O task unwound while updating history.
        self.screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn close_viewer(&self, reason: Close) {
        self.screen().close_viewer(reason);
    }

    fn begin_close(&self) {
        self.close_viewer(Close(1000, "terminal closed"));
        self.close.cancel();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn read_output(
        &self,
        master: &tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
        exited: bool,
    ) -> io::Result<bool> {
        loop {
            if !self.screen().can_read() {
                self.output_ready.notified().await;
                continue;
            }
            let mut ready = if exited {
                None
            } else {
                Some(master.readable().await?)
            };
            {
                let mut screen = self.screen();
                if !screen.can_read() {
                    continue;
                }
                let data = match ready.as_mut() {
                    Some(ready) => match ready.try_io(|io| process::drain(io.get_ref())) {
                        Ok(data) => data?,
                        Err(_) => continue,
                    },
                    None => match process::drain(master.get_ref()) {
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            return Ok(false);
                        }
                        data => data?,
                    },
                };
                if data.is_empty() {
                    return Ok(false);
                }
                screen.history.append(data.clone());
                if let Some(viewer) = &mut screen.viewer {
                    viewer.ready = false;
                    let _ = viewer.output.send(Output::Data(data));
                }
            }
            tokio::task::yield_now().await;
            return Ok(true);
        }
    }

    fn record_exit(&self, exit: Exit, pending_sizes: &mut mpsc::UnboundedReceiver<Resize>) {
        let mut screen = self.screen();
        screen.info.alive = false;
        screen.info.exit = Some(exit);
        while let Ok(resize) = pending_sizes.try_recv() {
            screen.resize_completed(resize, Ok(()));
        }
    }

    fn finish_output(&self, exit: Exit) {
        let mut screen = self.screen();
        screen.info.alive = false;
        screen.info.exit.get_or_insert(exit);
        if !std::mem::replace(&mut screen.output_finished, true)
            && let Some(viewer) = &screen.viewer
        {
            let _ = viewer.output.send(Output::Exit(exit));
        }
    }

    async fn wait_for_close(&self) -> Result<()> {
        let mut done = self.close_result.subscribe();
        let value = done
            .wait_for(Option::is_some)
            .await
            .expect("terminal completion channel retained");
        match value.as_ref().expect("terminal close state published") {
            CloseProgress::Pending(error) => {
                Err(GatewayError::new(ErrorKind::Unavailable, error.clone()))
            }
            CloseProgress::Settled => Ok(()),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn io(
        &self,
        pty: &mut process::Pty,
        ports: WorkerPorts,
        stop: &CancellationToken,
    ) -> io::Result<()> {
        let WorkerPorts {
            input,
            resize: mut sizes,
        } = ports;
        let mut incoming = Some(input);
        let mut status = interval(Duration::from_millis(20));
        status.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut staged: Option<Input> = None;
        let mut output_open = true;
        let mut exit = None;
        loop {
            if let Some(exit) = exit.filter(|_| !output_open) {
                self.finish_output(exit);
                pty.master.take();
                drop(incoming);
                drop(sizes);
                drop(staged);
                tokio::select! { () = stop.cancelled() => {}, () = self.close.cancelled() => {} }
                return Ok(());
            }
            let master = pty.master.as_ref().expect("live PTY master");
            tokio::select! {
                biased;
                () = stop.cancelled() => return Ok(()),
                () = self.close.cancelled() => return Ok(()),
                _ = status.tick(), if exit.is_none() => {
                    exit = pty.status()?;
                    if let Some(exit) = exit {
                        self.record_exit(exit, &mut sizes);
                        // The slave can still drain the staged chunk, even though no new chunks can start.
                        incoming = None;
                    }
                }
                Some(resize) = sizes.recv() => {
                    let size = resize.size.unwrap_or_else(|| {
                        let screen = self.screen();
                        Size { cols: screen.info.cols, rows: screen.info.rows }
                    });
                    let result = pty.resize(size, resize.size.is_none());
                    self.screen().resize_completed(resize, result);
                }
                result = async {
                    tokio::select! {
                        read = self.read_output(master, exit.is_some()), if output_open => {
                            output_open = read?;
                        }
                        Some(input) = async { incoming.as_mut()?.recv().await }, if staged.is_none() => {
                            if !input.lease.stop.is_cancelled() { staged = Some(input); }
                        }
                        written = write_chunk(master, staged.as_ref()), if staged.is_some() => {
                            let input = staged.as_mut().unwrap();
                            let result = match written {
                                Ok(n) if n != 0 => {
                                    let _ = input.chunk.split_to(n);
                                    if !input.chunk.is_empty() { return Ok(()); }
                                    Ok(true)
                                }
                                Ok(_) => Err(io::Error::from(io::ErrorKind::WriteZero)),
                                Err(error) if error.raw_os_error() == Some(libc::EIO) => Ok(false),
                                Err(error) => Err(error),
                            };
                            let _ = staged.take().unwrap().ack.send(result);
                        }
                        else => std::future::pending::<()>().await,
                    }
                    Ok::<_, io::Error>(())
                } => result?,
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn write_chunk(
    master: &tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    input: Option<&Input>,
) -> io::Result<usize> {
    match input {
        Some(input) => process::write(master, &input.chunk).await,
        None => std::future::pending().await,
    }
}

impl Screen {
    fn resize_completed(&mut self, resize: Resize, result: io::Result<()>) {
        if result.is_ok()
            && let Some(size) = resize.size
        {
            self.info.cols = size.cols;
            self.info.rows = size.rows;
        }
        let _ = resize.ack.send(result);
    }

    fn close_viewer(&mut self, reason: Close) {
        self.closed = true;
        if let Some(viewer) = self.viewer.take() {
            viewer.lease.close(reason);
        }
    }

    // The attached pump resumes after replay or the preceding live write completes.
    fn can_read(&self) -> bool {
        !self.closed && self.viewer.as_ref().is_none_or(|viewer| viewer.ready)
    }

    fn reap_reason(&self, now: Instant) -> Option<ReapReason> {
        if self.viewer.is_some() {
            return None;
        }
        if !self.info.alive {
            Some(ReapReason::Exited)
        } else if now.saturating_duration_since(self.detached) >= IDLE {
            Some(ReapReason::Idle)
        } else {
            None
        }
    }
}

impl Viewer {
    pub fn sent(&self) {
        let mut screen = self.terminal.screen();
        if let Some(viewer) = &mut screen.viewer
            && viewer.lease.identity == self.lease.identity
        {
            viewer.ready = true;
            self.terminal.output_ready.notify_one();
        }
    }

    pub async fn redraw(&self) -> io::Result<()> {
        self.update_size(None).await
    }

    pub async fn resize(&self, size: Size) -> io::Result<()> {
        self.update_size(Some(size)).await
    }

    async fn update_size(&self, size: Option<Size>) -> io::Result<()> {
        let ack = {
            let mut screen = self.terminal.screen();
            if !screen
                .viewer
                .as_ref()
                .is_some_and(|current| current.lease.identity == self.lease.identity)
            {
                return Ok(());
            }
            self.terminal.set_size(&mut screen, size)
        };
        ack.await
            .map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))?
    }

    pub async fn input(&self, mut bytes: Bytes) -> io::Result<()> {
        while !bytes.is_empty() {
            // A staged write outlives its caller, but must only retain the staged bytes.
            let chunk = Bytes::copy_from_slice(&bytes.split_to(bytes.len().min(INPUT_CHUNK)));
            let (ack, settled) = oneshot::channel();
            let input = Input {
                lease: self.lease.clone(),
                chunk,
                ack,
            };
            tokio::select! {
                biased;
                () = self.lease.stop.cancelled() => return Ok(()),
                result = self.terminal.input.send(input) => if result.is_err() { return Ok(()); },
            }
            tokio::select! {
                biased;
                () = self.lease.stop.cancelled() => return Ok(()),
                result = settled => match result {
                    Ok(Ok(true)) => {},
                    Ok(Err(error)) => return Err(error),
                    _ => return Ok(()),
                },
            }
        }
        Ok(())
    }
}

fn not_running() -> GatewayError {
    GatewayError::new(ErrorKind::Unavailable, "terminals are shutting down")
}
