use std::{
    collections::BTreeMap,
    io,
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::http::HeaderValue;
use futures_util::{FutureExt, future::join_all};
use tokio::{
    sync::{Semaphore, mpsc, oneshot, watch},
    task::JoinHandle,
    time::sleep,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::boundary::{self, Document, ErrorKind, GatewayError, Shutdown};

use super::{
    FleetHealth, FleetHost, HostStatus,
    discovery::{self, HostSpec, Settings},
    http, ssh,
};

const COMMANDS: usize = 16;
const MAX_HTTP: usize = 512;
const MAX_HOST_HTTP: usize = 100;
const MAX_WS: usize = 128;
const MAX_HOST_WS: usize = 32;
const FAILURE_STREAK: u32 = 6;
const MAX_FAILURES: u32 = 16;

type HostMap = Arc<RwLock<BTreeMap<String, Arc<Host>>>>;

/// Owns Fleet discovery, host workers and upgraded WebSocket connections.
/// Register it with the platform before the first reconciliation.
pub struct Fleet {
    hosts: HostMap,
    stop: CancellationToken,
    tasks: TaskTracker,
    configuration: mpsc::Sender<Reconcile>,
    refreshes: mpsc::Sender<Refresh>,
    admission: Mutex<Admission>,
    refresh_limit: Semaphore,
    pub(super) http_limit: Arc<Semaphore>,
    pub(super) ws_limit: Arc<Semaphore>,
}

struct Admission {
    actor: Option<(Actor, Receivers)>,
    closed: bool,
}

struct Reconcile {
    settings: Option<Arc<Settings>>,
    reply: oneshot::Sender<boundary::Result<()>>,
}

type Refresh = oneshot::Sender<boundary::Result<Vec<Pending>>>;

struct Receivers {
    configuration: mpsc::Receiver<Reconcile>,
    refreshes: mpsc::Receiver<Refresh>,
}

impl Fleet {
    /// Use the default OpenSSH configuration, or an explicit user SSH config path.
    /// `stop` should be the platform ingress cancellation token.
    pub fn new(ssh_config: Option<PathBuf>, stop: CancellationToken) -> Arc<Self> {
        Self::with_ssh(ssh_config, stop, PathBuf::from("ssh"))
    }

    pub(super) fn with_ssh(
        ssh_config: Option<PathBuf>,
        stop: CancellationToken,
        ssh: PathBuf,
    ) -> Arc<Self> {
        let stop = stop.child_token();
        let hosts = HostMap::default();
        let (configuration, config_commands) = mpsc::channel(1);
        let (refreshes, refresh_commands) = mpsc::channel(COMMANDS);
        let receivers = Receivers {
            configuration: config_commands,
            refreshes: refresh_commands,
        };
        let actor = Actor {
            hosts: hosts.clone(),
            ssh_config,
            ssh,
            stop: stop.clone(),
            settings: None,
            workers: BTreeMap::new(),
        };
        Arc::new(Self {
            hosts,
            stop,
            tasks: TaskTracker::new(),
            configuration,
            refreshes,
            admission: Mutex::new(Admission {
                actor: Some((actor, receivers)),
                closed: false,
            }),
            refresh_limit: Semaphore::new(COMMANDS),
            http_limit: Arc::new(Semaphore::new(MAX_HTTP)),
            ws_limit: Arc::new(Semaphore::new(MAX_WS)),
        })
    }

    /// Atomically publish the discovered host set from an effective configuration.
    /// Pass `None` in repair mode. Discovery failure keeps the last applied host set,
    /// and a manual refresh retries the requested configuration.
    pub async fn reconcile(&self, effective: Option<&Document>) -> boundary::Result<()> {
        let settings = effective
            .map(Settings::parse)
            .transpose()?
            .filter(|settings| settings.enabled)
            .map(Arc::new);
        self.submit(&self.configuration, |reply| Reconcile { settings, reply })
            .await
    }

    /// Rediscover aliases and wait for a fresh probe of each currently configured host.
    pub async fn refresh(&self) -> boundary::Result<()> {
        let _permit = self.refresh_limit.try_acquire().map_err(|_| overloaded())?;
        let pending = self.submit(&self.refreshes, |reply| reply).await?;
        tokio::select! {
            biased;
            () = self.stop.cancelled() => Err(closing()),
            () = async { join_all(pending.into_iter().map(Pending::wait)).await; } => Ok(()),
        }
    }

    pub fn hosts(&self) -> Vec<FleetHost> {
        self.hosts
            .read()
            .unwrap()
            .values()
            .map(|host| host.snapshot())
            .collect()
    }

    pub(super) fn host(&self, alias: &str) -> Option<Arc<Host>> {
        self.hosts.read().unwrap().get(alias).cloned()
    }

    pub(super) fn stop(&self) -> &CancellationToken {
        &self.stop
    }

    pub(super) fn upgrade(
        &self,
        job: impl Future<Output = ()> + Send + 'static,
    ) -> boundary::Result<()> {
        let admission = self.admission.lock().unwrap();
        if admission.closed || self.stop.is_cancelled() {
            return Err(closing());
        }
        self.tasks.spawn(job);
        Ok(())
    }

    async fn submit<T, C>(
        &self,
        queue: &mpsc::Sender<C>,
        command: impl FnOnce(oneshot::Sender<boundary::Result<T>>) -> C,
    ) -> boundary::Result<T> {
        let (reply, result) = oneshot::channel();
        {
            let mut admission = self.admission.lock().unwrap();
            if admission.closed || self.stop.is_cancelled() {
                return Err(closing());
            }
            if let Some((actor, receiver)) = admission.actor.take() {
                self.tasks.spawn(actor.run(receiver));
            }
            queue.try_send(command(reply)).map_err(|error| {
                if matches!(error, mpsc::error::TrySendError::Full(_)) {
                    overloaded()
                } else {
                    GatewayError::new(ErrorKind::Unavailable, "Fleet supervisor stopped")
                }
            })?;
        }
        result
            .await
            .map_err(|_| GatewayError::new(ErrorKind::Unavailable, "Fleet supervisor stopped"))?
    }
}

impl Drop for Fleet {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[async_trait::async_trait]
impl Shutdown for Fleet {
    async fn shutdown(&self) -> boundary::Result<()> {
        {
            let mut admission = self.admission.lock().unwrap();
            admission.closed = true;
            admission.actor.take();
            self.stop.cancel();
            self.tasks.close();
        }
        self.tasks.wait().await;
        Ok(())
    }
}

fn overloaded() -> GatewayError {
    GatewayError::new(
        ErrorKind::Overloaded,
        "Fleet reconciliation capacity exceeded",
    )
}

fn closing() -> GatewayError {
    GatewayError::new(ErrorKind::Unavailable, "Fleet is shutting down")
}

struct Worker {
    host: Arc<Host>,
    job: JoinHandle<()>,
}

struct Actor {
    hosts: HostMap,
    ssh_config: Option<PathBuf>,
    ssh: PathBuf,
    stop: CancellationToken,
    settings: Option<Arc<Settings>>,
    workers: BTreeMap<String, Worker>,
}

enum Work {
    Configure(Reconcile),
    Refresh(Refresh),
}

impl Actor {
    async fn run(mut self, mut pending: Receivers) {
        let mut queued = None;
        while !self.stop.is_cancelled() {
            let work = if let Some(config) = queued.take() {
                Some(Work::Configure(config))
            } else {
                tokio::select! {
                    biased;
                    () = self.stop.cancelled() => break,
                    request = pending.configuration.recv() => request.map(Work::Configure),
                    refresh = pending.refreshes.recv() => refresh.map(Work::Refresh),
                }
            };
            let Some(work) = work else { break };
            if let Work::Configure(request) = &work {
                self.settings.clone_from(&request.settings);
            }
            let result = self
                .reconcile(&mut pending.configuration, &mut queued)
                .await;
            match work {
                Work::Configure(request) => {
                    let _ = request.reply.send(result);
                }
                Work::Refresh(reply) => {
                    let result = result.map(|()| {
                        self.workers
                            .values()
                            .map(|worker| worker.host.probe())
                            .collect()
                    });
                    let _ = reply.send(result);
                }
            }
        }
        drop(pending);
        self.hosts.write().unwrap().clear();
        join_workers(std::mem::take(&mut self.workers).into_values().collect()).await;
    }

    async fn reconcile(
        &mut self,
        commands: &mut mpsc::Receiver<Reconcile>,
        next: &mut Option<Reconcile>,
    ) -> boundary::Result<()> {
        let mut desired = Vec::new();
        let mut interval = Duration::ZERO;
        if let Some(settings) = self.settings.clone() {
            interval = settings.interval();
            let config = self.ssh_config.clone();
            let cancel = self.stop.child_token();
            let scan_stop = cancel.clone();
            let scan = tokio::task::spawn_blocking(move || {
                discovery::discover(config.as_deref(), &settings, &scan_stop)
            });
            desired = finish_discovery(scan, &self.stop, &cancel, commands, next).await?;
        }
        if self.stop.is_cancelled() {
            return Err(closing());
        }
        let mut previous = std::mem::take(&mut self.workers);
        let mut retired = Vec::new();
        let mut new = Vec::new();
        for spec in desired {
            let alias = spec.alias.clone();
            match previous.remove(&alias) {
                Some(worker) if worker.host.spec == spec && !worker.job.is_finished() => {
                    worker.host.set_interval(interval);
                    self.workers.insert(alias, worker);
                }
                replaced => {
                    retired.extend(replaced);
                    new.push(Host::new(spec, interval, self.stop.child_token()));
                }
            }
        }
        retired.extend(previous.into_values());
        let visible = self
            .workers
            .iter()
            .map(|(alias, worker)| (alias.clone(), worker.host.clone()))
            .chain(
                new.iter()
                    .map(|host| (host.spec.alias.clone(), host.clone())),
            )
            .collect();
        *self.hosts.write().unwrap() = visible;
        for host in new {
            let ssh = self.ssh.clone();
            let worker_host = host.clone();
            let job = tokio::spawn(async move {
                supervise_worker(&worker_host, || watch_host(&worker_host, &ssh)).await;
            });
            self.workers
                .insert(host.spec.alias.clone(), Worker { host, job });
        }
        join_workers(retired).await;
        Ok(())
    }
}

async fn finish_discovery(
    mut job: JoinHandle<io::Result<Vec<HostSpec>>>,
    stop: &CancellationToken,
    scan: &CancellationToken,
    commands: &mut mpsc::Receiver<Reconcile>,
    next: &mut Option<Reconcile>,
) -> boundary::Result<Vec<HostSpec>> {
    let result = tokio::select! {
        biased;
        () = stop.cancelled() => Err(closing()),
        request = commands.recv() => {
            *next = request;
            Err(GatewayError::new(ErrorKind::Conflict, "Fleet discovery superseded by configuration"))
        }
        result = &mut job => return result
            .map_err(|error| GatewayError::new(ErrorKind::Internal, format!("Fleet discovery stopped: {error}")))?
            .map_err(|error| GatewayError::new(ErrorKind::Unavailable, format!("Fleet discovery failed: {error}"))),
    };
    scan.cancel();
    if let Err(error) = job.await {
        tracing::error!(%error, "Could not join cancelled Fleet discovery");
    }
    result
}

async fn join_workers(workers: Vec<Worker>) {
    for worker in &workers {
        worker.host.stop.cancel();
    }
    for worker in workers {
        if let Err(error) = worker.job.await {
            tracing::error!(alias = %worker.host.spec.alias, %error, "Fleet host worker failed");
        }
    }
}

#[derive(Clone, Copy)]
struct Probe {
    generation: u64,
    interval: Duration,
}

struct Pending {
    generation: u64,
    completed: watch::Receiver<u64>,
    stop: CancellationToken,
}

impl Pending {
    async fn wait(mut self) {
        tokio::select! {
            () = self.stop.cancelled() => (),
            _ = self.completed.wait_for(|generation| *generation >= self.generation) => (),
        }
    }
}

pub(super) struct Host {
    pub spec: HostSpec,
    stop: CancellationToken,
    state: Mutex<HostState>,
    requested: watch::Sender<Probe>,
    completed: watch::Sender<u64>,
    pub http_limit: Arc<Semaphore>,
    pub ws_limit: Arc<Semaphore>,
}

struct HostState {
    status: HostStatus,
    health: Option<FleetHealth>,
    last_probe: Option<f64>,
    error: Option<String>,
    target: Option<Arc<Target>>,
}

impl HostState {
    fn offline(&mut self, error: String) {
        self.status = HostStatus::Offline;
        self.health = None;
        self.last_probe = Some(epoch_seconds());
        self.error = Some(error);
        self.target.take();
    }
}

pub(super) struct Target {
    pub port: u16,
    pub timeout: Duration,
    pub authorization: Option<HeaderValue>,
    pub stop: CancellationToken,
}

impl Host {
    fn new(spec: HostSpec, interval: Duration, stop: CancellationToken) -> Arc<Self> {
        Arc::new(Self {
            spec,
            stop,
            state: Mutex::new(HostState {
                status: HostStatus::Unknown,
                health: None,
                last_probe: None,
                error: None,
                target: None,
            }),
            requested: watch::Sender::new(Probe {
                generation: 0,
                interval,
            }),
            completed: watch::Sender::new(0),
            http_limit: Arc::new(Semaphore::new(MAX_HOST_HTTP)),
            ws_limit: Arc::new(Semaphore::new(MAX_HOST_WS)),
        })
    }

    fn set_interval(&self, interval: Duration) {
        self.requested.send_if_modified(|probe| {
            if probe.interval == interval {
                return false;
            }
            probe.interval = interval;
            probe.generation += 1;
            true
        });
    }

    fn probe(&self) -> Pending {
        let completed = self.completed.subscribe();
        self.requested.send_if_modified(|probe| {
            if probe.generation > *completed.borrow() {
                return false;
            }
            probe.generation += 1;
            true
        });
        Pending {
            generation: self.requested.borrow().generation,
            completed,
            stop: self.stop.clone(),
        }
    }

    fn snapshot(&self) -> FleetHost {
        let state = self.state.lock().unwrap();
        FleetHost {
            alias: self.spec.alias.clone(),
            hostname: Some(self.spec.hostname.clone()),
            user: self.spec.user.clone(),
            status: state.status,
            health: state.health.clone(),
            last_probe: state.last_probe,
            error: state.error.clone(),
        }
    }

    pub fn target(&self) -> Option<Arc<Target>> {
        self.state
            .lock()
            .unwrap()
            .target
            .as_ref()
            .filter(|target| !target.stop.is_cancelled())
            .cloned()
    }

    pub fn lost(&self, target: &Target) {
        let mut state = self.state.lock().unwrap();
        if state
            .target
            .as_deref()
            .is_some_and(|active| std::ptr::eq(active, target))
        {
            state.offline("Could not reach the remote Gateway through SSH".into());
            target.stop.cancel();
        }
    }

    fn online(&self, health: FleetHealth, target: &Arc<Target>) -> bool {
        let mut state = self.state.lock().unwrap();
        if target.stop.is_cancelled() {
            return false;
        }
        state.status = HostStatus::Online;
        state.health = Some(health);
        state.last_probe = Some(epoch_seconds());
        state.error = None;
        state.target = Some(target.clone());
        true
    }
}

fn epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn backoff(failures: u32, interval: Duration) -> Duration {
    let mut cap = interval.min(Duration::from_secs(60));
    if failures >= FAILURE_STREAK {
        cap = cap.max(interval.saturating_mul(30).min(Duration::from_secs(1800)));
    }
    Duration::from_secs(2_u64.pow(failures)).min(cap)
}

async fn supervise_worker<F: Future<Output = ()>>(host: &Host, mut run: impl FnMut() -> F) {
    let mut requested = host.requested.subscribe();
    let mut failures = 0;
    while !host.stop.is_cancelled() {
        let _ = AssertUnwindSafe(run()).catch_unwind().await;
        if host.stop.is_cancelled() {
            return;
        }
        let error = "Fleet host worker stopped unexpectedly";
        tracing::error!(alias = %host.spec.alias, "{error}");
        {
            let mut state = host
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(target) = state.target.as_ref() {
                target.stop.cancel();
            }
            state.offline(error.into());
            host.state.clear_poison();
        }
        let probe = *requested.borrow_and_update();
        host.completed.send_replace(probe.generation);
        let delay = backoff(failures, probe.interval);
        failures = (failures + 1).min(MAX_FAILURES);
        tokio::select! {
            () = host.stop.cancelled() => return,
            _ = requested.changed() => (),
            () = sleep(delay) => (),
        }
    }
}

async fn watch_host(host: &Host, ssh: &std::path::Path) {
    let mut requested = host.requested.subscribe();
    let mut failures = 0;
    let mut reported = None;
    while !host.stop.is_cancelled() {
        let probe = *requested.borrow_and_update();
        {
            let mut state = host.state.lock().unwrap();
            state.status = HostStatus::Connecting;
            state.error = None;
        }
        let (probe, error) = match ssh::open(ssh, &host.spec, &host.stop).await {
            Ok(mut tunnel) => {
                let target = Arc::new(Target {
                    port: tunnel.port,
                    timeout: host.spec.timeout,
                    authorization: host.spec.authorization.clone(),
                    stop: host.stop.child_token(),
                });
                let outcome = AssertUnwindSafe(watch_tunnel(
                    host,
                    &mut tunnel,
                    &target,
                    &mut requested,
                    &mut failures,
                    &mut reported,
                ))
                .catch_unwind()
                .await;
                let result = outcome.unwrap_or_else(|_| {
                    let message = "Fleet health worker stopped unexpectedly";
                    tracing::error!(alias = %host.spec.alias, "{message}");
                    (*requested.borrow(), message.into())
                });
                target.stop.cancel();
                {
                    let mut state = host
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.offline(result.1.clone());
                    host.state.clear_poison();
                }
                tunnel.close().await;
                result
            }
            Err(error) => {
                let detail = error.to_string();
                host.state.lock().unwrap().offline(detail.clone());
                (probe, detail)
            }
        };
        host.completed.send_replace(probe.generation);
        if host.stop.is_cancelled() {
            return;
        }
        if reported.as_ref() != Some(&error) {
            tracing::debug!(alias = %host.spec.alias, %error, "Fleet host unreachable");
            reported = Some(error.clone());
        }
        let interval = requested.borrow().interval;
        let delay = backoff(failures, interval);
        if failures == FAILURE_STREAK {
            tracing::warn!(alias = %host.spec.alias, %error, max_backoff = backoff(MAX_FAILURES, interval).as_secs_f64(), "Fleet host still unreachable after six consecutive failures");
        }
        failures = (failures + 1).min(MAX_FAILURES);
        tokio::select! {
            () = host.stop.cancelled() => return,
            _ = requested.changed() => (),
            () = sleep(delay) => (),
        }
    }
}

async fn watch_tunnel(
    host: &Host,
    tunnel: &mut ssh::Tunnel,
    target: &Arc<Target>,
    requested: &mut watch::Receiver<Probe>,
    failures: &mut u32,
    reported: &mut Option<String>,
) -> (Probe, String) {
    let wait = host.spec.timeout;
    let mut exited = std::pin::pin!(tunnel.wait());
    loop {
        let probe = *requested.borrow_and_update();
        let health = tokio::select! {
            biased;
            () = target.stop.cancelled() => return (probe, "SSH tunnel disconnected".into()),
            _ = &mut exited => return (probe, "SSH tunnel disconnected".into()),
            health = http::health(target.port, wait) => match health {
                Ok(health) => health,
                Err(error) => return (probe, error.to_string()),
            },
        };
        if !host.online(health, target) {
            return (probe, "SSH tunnel disconnected".into());
        }
        *failures = 0;
        *reported = None;
        host.completed.send_replace(probe.generation);
        tokio::select! {
            biased;
            () = target.stop.cancelled() => return (probe, "SSH tunnel disconnected".into()),
            _ = &mut exited => return (probe, "SSH tunnel disconnected".into()),
            _ = requested.changed() => (),
            () = sleep(probe.interval) => (),
        }
    }
}

#[cfg(all(test, unix))]
#[path = "tests/supervisor.rs"]
mod tests;
