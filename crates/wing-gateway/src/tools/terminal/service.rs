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
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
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
    history::{History, Replay},
    output::{Output, ViewerOutput},
    process::{self, Exit, Size},
};

const MAX_TERMINALS: usize = 8;
const INPUT_BYTES: usize = 64 * 1024 * 1024;
pub(super) const INTERACTIVE_BYTES: usize = 1024 * 1024;
pub(super) const INPUT_CHUNK: usize = 64 * 1024;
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
    stop: CancellationToken,
    tasks: TaskTracker,
    reaper: Mutex<Option<watch::Receiver<ReaperStatus>>>,
    weak: Weak<Self>,
    replay_slots: Arc<Semaphore>,
    filesystem_slots: Arc<Semaphore>,
    reaped_exited: AtomicU64,
    reaped_idle: AtomicU64,
    cleanup: Arc<Cleanup>,
    #[cfg(test)]
    cleanup_gate: Mutex<Option<CancellationToken>>,
    #[cfg(test)]
    io_panic: Mutex<Option<CancellationToken>>,
    pub(super) viewers: Arc<Semaphore>,
    input_bytes: Arc<Semaphore>,
    interactive_bytes: Arc<Semaphore>,
}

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
}

struct Attached {
    lease: ViewerLease,
    output: Arc<ViewerOutput>,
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
    pub replay: tokio::task::JoinHandle<Bytes>,
    pub truncated: bool,
    pub output: Arc<ViewerOutput>,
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
        }
    }
}

pub(super) struct Terminal {
    screen: Mutex<Screen>,
    close: CancellationToken,
    reap_reason: Mutex<Option<ReapReason>>,
    close_result: watch::Sender<Option<CloseProgress>>,
    input: mpsc::Sender<Input>,
    resize: watch::Sender<(Size, bool)>,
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

struct Input {
    lease: ViewerLease,
    chunk: Bytes,
    ack: oneshot::Sender<()>,
}

struct ViewerInput {
    data: Box<[u8]>,
    _permit: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for ViewerInput {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Terminals {
    pub(in crate::tools) fn new() -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            registry: Mutex::default(),
            slots: Arc::new(Semaphore::new(MAX_TERMINALS)),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
            reaper: Mutex::default(),
            weak: weak.clone(),
            replay_slots: Arc::new(Semaphore::new(4)),
            filesystem_slots: Arc::new(Semaphore::new(8)),
            reaped_exited: AtomicU64::new(0),
            reaped_idle: AtomicU64::new(0),
            cleanup: Arc::default(),
            #[cfg(test)]
            cleanup_gate: Mutex::default(),
            #[cfg(test)]
            io_panic: Mutex::default(),
            viewers: Arc::new(Semaphore::new(32)),
            input_bytes: Arc::new(Semaphore::new(INPUT_BYTES - INTERACTIVE_BYTES)),
            interactive_bytes: Arc::new(Semaphore::new(INTERACTIVE_BYTES)),
        })
    }

    pub(super) fn charge_input(&self, input: Bytes) -> std::result::Result<Bytes, Close> {
        let exhausted = Close(1013, "terminal input capacity exhausted");
        let size = u32::try_from(input.len()).map_err(|_| exhausted)?;
        // Slow large pastes cannot spend the credit reserved for interactive input.
        let interactive = (input.len() <= INPUT_CHUNK)
            .then(|| {
                self.interactive_bytes
                    .clone()
                    .try_acquire_many_owned(size)
                    .ok()
            })
            .flatten();
        let permit = interactive
            .map(Ok)
            .unwrap_or_else(|| self.input_bytes.clone().try_acquire_many_owned(size))
            .map_err(|_| exhausted)?;
        // Slices staged to the PTY retain this allocation and its charge across viewer changes.
        Ok(Bytes::from_owner(ViewerInput {
            data: Box::from(input.as_ref()),
            _permit: permit,
        }))
    }

    pub fn count(&self) -> usize {
        self.registry.lock().unwrap().live.len()
    }

    pub fn slots_in_use(&self) -> usize {
        MAX_TERMINALS - self.slots.available_permits()
    }

    pub(super) fn replay_slot(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.replay_slots.clone().try_acquire_owned().ok()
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
            let permit = self
                .filesystem_slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| {
                    GatewayError::new(
                        ErrorKind::Overloaded,
                        "terminal filesystem capacity exhausted",
                    )
                })?;
            self.tasks.spawn_blocking(move || {
                let _permit = permit;
                if cancel.is_cancelled() {
                    return Err(not_running());
                }
                probe()
                    .map_err(|error| GatewayError::new(ErrorKind::InvalidInput, error.to_string()))
            })
        };
        work.await.map_err(|error| {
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
        let permit = self
            .replay_slot()
            .ok_or(Close(1013, "terminal replay capacity exhausted"))?;
        let (viewer, info, history, output) = terminal.attach(size).ok_or_else(missing)?;
        let truncated = history.truncated;
        let replay = self.tasks.spawn_blocking(move || {
            let _permit = permit;
            history.into_bytes()
        });
        Ok(Attachment {
            viewer,
            info,
            truncated,
            replay,
            output,
        })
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
            if self.slots.available_permits() == 0 && !self.stop.is_cancelled() {
                self.reap().await;
            }
            let (reply, response) = oneshot::channel();
            {
                let _admission = self.registry.lock().unwrap();
                if self.stop.is_cancelled() {
                    return Err(not_running());
                }
                let permit = self.slots.clone().try_acquire_owned().map_err(|_| {
                    GatewayError::new(ErrorKind::Conflict, "terminal limit reached")
                })?;
                self.start_reaper();
                let service = self.clone();
                self.tasks.spawn(async move {
                    service.start(create, reply, permit).await;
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
        slot: tokio::sync::OwnedSemaphorePermit,
    ) {
        if reply.is_closed() || self.stop.is_cancelled() {
            let _ = reply.send(Err(not_running()));
            return;
        }
        let started = tokio::task::spawn_blocking(move || {
            let pty = process::Pty::spawn(
                &create.shell,
                &create.cwd,
                create.session_id.as_deref(),
                create.size,
            )?;
            Ok::<_, io::Error>((create, pty))
        })
        .await;
        let (create, mut pty) = match started {
            Ok(Ok(started)) => started,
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
            let (term, workers) = Terminal::new(info.clone(), size);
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
        term.exited(exit);
        drop(slot);
        if let Some(service) = service.upgrade() {
            service.registry.lock().unwrap().closing.remove(&id);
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
        let candidates = {
            let mut registry = self.registry.lock().unwrap();
            let mut victims = Vec::new();
            registry.live.retain(|id, terminal| {
                let screen = terminal.screen();
                if screen.viewer.is_some()
                    || (screen.info.alive && now.saturating_duration_since(screen.detached) < IDLE)
                {
                    return true;
                }
                let why = if screen.info.alive {
                    ReapReason::Idle
                } else {
                    ReapReason::Exited
                };
                drop(screen);
                *terminal.reap_reason.lock().unwrap() = Some(why);
                terminal.begin_close();
                victims.push((id.clone(), terminal.clone()));
                false
            });
            registry.closing.extend(victims.iter().cloned());
            victims
        };
        let mut reaped = Vec::new();
        for (id, terminal) in candidates {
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
    resize: watch::Receiver<(Size, bool)>,
}

impl Terminal {
    fn new(info: Info, size: Size) -> (Arc<Self>, WorkerPorts) {
        let (input, incoming) = mpsc::channel(1);
        let (resize, sizes) = watch::channel((size, false));
        (
            Arc::new(Self {
                screen: Mutex::new(Screen {
                    info,
                    history: History::default(),
                    viewer: None,
                    detached: Instant::now(),
                    closed: false,
                }),
                close: CancellationToken::new(),
                reap_reason: Mutex::new(None),
                close_result: watch::channel(None).0,
                input,
                resize,
            }),
            WorkerPorts {
                input: incoming,
                resize: sizes,
            },
        )
    }

    fn attach(self: &Arc<Self>, size: Size) -> Option<(Viewer, Info, Replay, Arc<ViewerOutput>)> {
        let mut screen = self.screen();
        if screen.closed {
            return None;
        }
        let lease = ViewerLease {
            identity: Uuid::new_v4(),
            stop: CancellationToken::new(),
            reason: Arc::default(),
        };
        let output = Arc::new(ViewerOutput::default());
        if let Some(previous) = screen.viewer.replace(Attached {
            lease: lease.clone(),
            output: output.clone(),
        }) {
            previous.lease.close(Close(4009, "superseded"));
        }
        self.set_size(&mut screen, size, true);
        Some((
            Viewer {
                lease,
                terminal: self.clone(),
            },
            screen.info.clone(),
            screen.history.snapshot(),
            output,
        ))
    }

    fn set_size(&self, screen: &mut Screen, size: Size, redraw: bool) {
        screen.info.cols = size.cols;
        screen.info.rows = size.rows;
        self.resize.send_replace((size, redraw));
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

    fn push(&self, data: Bytes) {
        let mut screen = self.screen();
        screen.history.append(data.clone());
        screen.emit(Output::Data(data));
    }

    fn exited(&self, exit: Exit) {
        let mut screen = self.screen();
        if screen.info.exit.is_some() {
            return;
        }
        screen.info.alive = false;
        screen.info.exit = Some(exit);
        screen.emit(Output::Exit(exit));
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
        mut ports: WorkerPorts,
        stop: &CancellationToken,
    ) -> io::Result<()> {
        let mut status = interval(Duration::from_millis(20));
        status.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut staged: Option<Input> = None;
        let mut output_open = true;
        loop {
            let master = pty.master.as_ref().expect("live PTY master");
            tokio::select! {
                biased;
                () = stop.cancelled() => return Ok(()),
                () = self.close.cancelled() => return Ok(()),
                Ok(()) = ports.resize.changed() => {
                    let (size, redraw) = *ports.resize.borrow_and_update();
                    pty.resize(size, redraw)?;
                }
                _ = status.tick() => {
                    if let Some(exit) = pty.status()? {
                        // Finish immediately available output before the exit frame.
                        for _ in 0..128 {
                            match process::drain(master) {
                                Ok(data) if data.is_empty() => break,
                                Ok(data) => { self.push(data); tokio::task::yield_now().await; },
                                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                                Err(error) => return Err(error),
                            }
                        }
                        self.exited(exit);
                        pty.master.take();
                        drop(ports);
                        drop(staged);
                        tokio::select! { () = stop.cancelled() => {}, () = self.close.cancelled() => {} }
                        return Ok(());
                    }
                }
                result = async {
                    tokio::select! {
                        data = process::read(master), if output_open => {
                            let data = data?;
                            if data.is_empty() { output_open = false; } else {
                                self.push(data);
                                tokio::task::yield_now().await;
                            }
                        }
                        Some(input) = ports.input.recv(), if staged.is_none() => {
                            if !input.lease.stop.is_cancelled() { staged = Some(input); }
                        }
                        written = write_chunk(master, staged.as_ref()), if staged.is_some() => {
                            let input = staged.as_mut().unwrap();
                            match written {
                                Ok(n) if n != 0 => { let _ = input.chunk.split_to(n); }
                                Ok(_) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                                Err(error) if error.raw_os_error() == Some(libc::EIO) => input.chunk.clear(),
                                Err(error) => return Err(error),
                            }
                            if input.chunk.is_empty() { let _ = staged.take().unwrap().ack.send(()); }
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
    fn close_viewer(&mut self, reason: Close) {
        self.closed = true;
        if let Some(viewer) = self.viewer.take() {
            viewer.lease.close(reason);
        }
    }

    fn emit(&mut self, output: Output) {
        if let Some(viewer) = &self.viewer
            && !viewer.output.send(output)
        {
            viewer.lease.close(Close(1013, "slow consumer"));
            self.viewer = None;
            self.detached = Instant::now();
        }
    }
}

impl Viewer {
    pub fn resize(&self, size: Size) {
        let mut screen = self.terminal.screen();
        if screen
            .viewer
            .as_ref()
            .is_some_and(|current| current.lease.identity == self.lease.identity)
        {
            self.terminal.set_size(&mut screen, size, false);
        }
    }

    pub async fn input(&self, mut bytes: Bytes) {
        while !bytes.is_empty() {
            let chunk = bytes.split_to(bytes.len().min(INPUT_CHUNK));
            let (ack, settled) = oneshot::channel();
            let input = Input {
                lease: self.lease.clone(),
                chunk,
                ack,
            };
            tokio::select! {
                biased;
                () = self.lease.stop.cancelled() => return,
                result = self.terminal.input.send(input) => if result.is_err() { return; },
            }
            tokio::select! {
                biased;
                () = self.lease.stop.cancelled() => return,
                result = settled => if result.is_err() { return; },
            }
        }
    }
}

fn not_running() -> GatewayError {
    GatewayError::new(ErrorKind::Unavailable, "terminals are shutting down")
}
