use std::{
    collections::HashSet,
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use chrono::{DateTime, Utc};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use futures_util::FutureExt;
use indexmap::IndexMap;
use serde::Serialize;
use tokio::{
    sync::{Semaphore, mpsc, oneshot, watch},
    time::{Instant, MissedTickBehavior, interval, interval_at},
};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::boundary::{
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Result, Shutdown,
};

use crate::tools::drain::Cleanup;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::tools::drain::RETRY_INTERVAL;

use super::{
    history::{History, Replay},
    process::{self, Exit, Size},
};

const MAX_TERMINALS: usize = 8;
const VIEWER_QUEUE: usize = 64;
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
    reaper: Arc<Semaphore>,
    weak: Weak<Self>,
    replay_slots: Arc<Semaphore>,
    filesystem_slots: Arc<Semaphore>,
    reaped_exited: AtomicU64,
    reaped_idle: AtomicU64,
    cleanup: Arc<Cleanup>,
    #[cfg(test)]
    cleanup_gate: Mutex<Option<CancellationToken>>,
    pub(super) viewers: Arc<Semaphore>,
}

#[derive(Default)]
struct Registry {
    live: IndexMap<String, Arc<Terminal>>,
    closing: HashSet<String>,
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
    output: mpsc::Sender<Output>,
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

    pub fn close(&self, reason: Close) {
        let mut current = self.reason.lock().unwrap();
        if current.is_none() {
            *current = Some(reason);
        }
        self.stop.cancel();
    }
}

pub(super) enum Output {
    Data(Bytes),
    Exit(Exit),
}

pub(super) struct Attachment {
    pub viewer: Viewer,
    pub info: Info,
    pub replay: tokio::task::JoinHandle<Bytes>,
    pub truncated: bool,
    pub output: mpsc::Receiver<Output>,
}

pub(super) struct Viewer {
    pub lease: ViewerLease,
    terminal: Arc<Terminal>,
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let mut screen = self.terminal.screen.lock().unwrap();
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
    close_result: watch::Sender<Option<std::result::Result<(), String>>>,
    input: mpsc::Sender<Input>,
    resize: watch::Sender<(Size, bool)>,
}

struct Input {
    lease: ViewerLease,
    chunk: Bytes,
    ack: oneshot::Sender<()>,
}

impl Terminals {
    pub(in crate::tools) fn new() -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            registry: Mutex::default(),
            slots: Arc::new(Semaphore::new(MAX_TERMINALS)),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
            reaper: Arc::new(Semaphore::new(1)),
            weak: weak.clone(),
            replay_slots: Arc::new(Semaphore::new(4)),
            filesystem_slots: Arc::new(Semaphore::new(8)),
            reaped_exited: AtomicU64::new(0),
            reaped_idle: AtomicU64::new(0),
            cleanup: Arc::default(),
            #[cfg(test)]
            cleanup_gate: Mutex::default(),
            viewers: Arc::new(Semaphore::new(32)),
        })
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
            .map(|term| term.screen.lock().unwrap().info.clone())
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
                let _ = reply.send(Err(GatewayError::new(ErrorKind::InvalidInput, detail)));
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
                if !registry.live.contains_key(&id) && !registry.closing.contains(&id) {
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
                registry.closing.insert(id.clone());
            }
            (id, term, workers)
        };
        let stop = self.stop.clone();
        let service = Arc::downgrade(&self);
        let cleanup = self.cleanup.clone();
        #[cfg(test)]
        let gate = self.cleanup_gate.lock().unwrap().clone();
        drop(self);
        let run = std::panic::AssertUnwindSafe(term.io(&mut pty, workers, &stop))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(io::Error::other("terminal I/O task panicked")));
        let gateway = if let Some(service) = service.upgrade() {
            let mut registry = service.registry.lock().unwrap();
            if run.is_err() && registry.live.shift_remove(&id).is_some() {
                registry.closing.insert(id.clone());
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
        loop {
            let attempt = async {
                #[cfg(test)]
                if gate.as_ref().is_some_and(|gate| !gate.is_cancelled()) {
                    return Err(io::Error::other("terminal cleanup temporarily blocked"));
                }
                pty.stop(gateway).await
            }
            .await;
            match attempt {
                Ok((exit, diagnostic)) => {
                    term.exited(exit);
                    if let Some(error) = diagnostic {
                        warning
                            .get_or_insert_with(|| format!("terminal {id} reap failed: {error}"));
                    }
                    break;
                }
                Err(error) => {
                    let detail = format!("terminal {id} cleanup failed: {error}");
                    cleanup.pending(owner, &detail);
                    warning.get_or_insert_with(|| detail.clone());
                    term.close_result.send_replace(Some(Err(detail)));
                    tokio::time::sleep(RETRY_INTERVAL).await;
                }
            }
        }
        cleanup.settled(owner, warning.as_deref().filter(|_| stop.is_cancelled()));
        let result = warning.map_or(Ok(()), Err);
        if let Some(service) = service.upgrade() {
            service.registry.lock().unwrap().closing.remove(&id);
            if result.is_ok()
                && let Some(reason) = *term.reap_reason.lock().unwrap()
            {
                let (counter, reason) = match reason {
                    ReapReason::Exited => (&service.reaped_exited, "exited"),
                    ReapReason::Idle => (&service.reaped_idle, "idle"),
                };
                counter.fetch_add(1, Ordering::Relaxed);
                tracing::info!(terminal_id = %id, reason, "terminal reaped");
            }
        }
        if let Err(error) = &result {
            tracing::error!(%error, "terminal owner settled with an error");
        }
        drop(slot);
        term.close_result.send_replace(Some(result));
    }

    pub(super) async fn close(&self, id: &str) -> Result<bool> {
        let terminal = {
            let mut registry = self.registry.lock().unwrap();
            let Some(terminal) = registry.live.shift_remove(id) else {
                return Ok(false);
            };
            registry.closing.insert(id.to_owned());
            terminal.begin_close();
            terminal
        };
        terminal.wait_for_close().await?;
        Ok(true)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn start_reaper(&self) {
        let Ok(permit) = self.reaper.clone().try_acquire_owned() else {
            return;
        };
        let weak = self.weak.clone();
        let stop = self.stop.clone();
        self.tasks.spawn(async move {
            let _permit = permit;
            reap_periodically(weak, &stop, &stop).await;
        });
    }

    pub async fn reap(&self) -> Vec<String> {
        self.reap_at(Instant::now()).await
    }

    pub(super) async fn reap_at(&self, now: Instant) -> Vec<String> {
        let candidates = {
            let mut registry = self.registry.lock().unwrap();
            let mut victims = Vec::new();
            registry.live.retain(|id, terminal| {
                let screen = terminal.screen.lock().unwrap();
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
            registry
                .closing
                .extend(victims.iter().map(|(id, _)| id.clone()));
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
        let mut registry = self.registry.lock().unwrap();
        for terminal in registry.live.values() {
            terminal.close_viewer(Close(1000, "terminal closed"));
        }
        self.stop.cancel();
        self.tasks.close();
        registry.live.clear();
    }

    pub(in crate::tools) async fn drain(&self) -> Result<Option<GatewayError>> {
        self.begin_shutdown();
        self.cleanup.drain(&self.tasks).await
    }

    #[cfg(test)]
    pub(in crate::tools) fn block_cleanup(&self, resume: CancellationToken) {
        *self.cleanup_gate.lock().unwrap() = Some(resume);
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
        let _periodic = self.reaper.try_acquire().map_err(|_| {
            GatewayError::new(ErrorKind::Conflict, "terminal reaper already running")
        })?;
        reap_periodically(self.weak.clone(), &self.stop, &stop).await;
        Ok(())
    }
}

async fn reap_periodically(
    owner: Weak<Terminals>,
    stopped: &CancellationToken,
    stop: &CancellationToken,
) {
    let mut ticks = interval_at(Instant::now() + REAP_INTERVAL, REAP_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            () = stopped.cancelled() => return,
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

    fn attach(
        self: &Arc<Self>,
        size: Size,
    ) -> Option<(Viewer, Info, Replay, mpsc::Receiver<Output>)> {
        let mut screen = self.screen.lock().unwrap();
        if screen.closed {
            return None;
        }
        let lease = ViewerLease {
            identity: Uuid::new_v4(),
            stop: CancellationToken::new(),
            reason: Arc::default(),
        };
        let (sender, output) = mpsc::channel(VIEWER_QUEUE);
        if let Some(previous) = screen.viewer.replace(Attached {
            lease: lease.clone(),
            output: sender,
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

    fn close_viewer(&self, reason: Close) {
        self.screen.lock().unwrap().close_viewer(reason);
    }

    fn begin_close(&self) {
        self.close_viewer(Close(1000, "terminal closed"));
        self.close.cancel();
    }

    fn push(&self, data: Bytes) {
        let mut screen = self.screen.lock().unwrap();
        screen.history.append(data.clone());
        screen.emit(Output::Data(data));
    }

    fn exited(&self, exit: Exit) {
        let mut screen = self.screen.lock().unwrap();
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
        value
            .as_ref()
            .unwrap()
            .clone()
            .map_err(|error| GatewayError::new(ErrorKind::Internal, error))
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
            && viewer.output.try_send(output).is_err()
        {
            viewer.lease.close(Close(1013, "slow consumer"));
            self.viewer = None;
            self.detached = Instant::now();
        }
    }
}

impl Viewer {
    pub fn resize(&self, size: Size) {
        let mut screen = self.terminal.screen.lock().unwrap();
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
