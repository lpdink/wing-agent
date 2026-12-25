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
    sync::{mpsc, oneshot, watch},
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

const FAILURE_STREAK: u32 = 6;
const MAX_FAILURES: u32 = 16;

type HostMap = Arc<RwLock<BTreeMap<String, Arc<Host>>>>;
type PublishedSettings = Box<dyn Fn() -> boundary::Result<Publication> + Send + Sync>;

struct Publication {
    generation: Option<u64>,
    settings: Option<Arc<Settings>>,
}

/// Owns Fleet discovery, host workers and upgraded WebSocket connections.
/// Register it with the platform before the first reconciliation.
pub struct Fleet {
    hosts: HostMap,
    stop: CancellationToken,
    tasks: TaskTracker,
    commands: mpsc::UnboundedSender<Work>,
    admission: Mutex<Admission>,
}

struct Admission {
    actor: Option<(Actor, mpsc::UnboundedReceiver<Work>)>,
    closed: bool,
}

enum ReconcileSource {
    Explicit(Option<Arc<Settings>>),
    Published(Option<u64>),
}

struct Reconcile {
    source: ReconcileSource,
    reply: oneshot::Sender<boundary::Result<()>>,
}

type Refresh = oneshot::Sender<boundary::Result<Vec<Pending>>>;

impl Fleet {
    /// Use the default OpenSSH configuration, or an explicit user SSH config path.
    /// `stop` should be the platform ingress cancellation token.
    pub fn new(ssh_config: Option<PathBuf>, stop: CancellationToken) -> Arc<Self> {
        Self::assemble(ssh_config, stop, PathBuf::from("ssh"), None)
    }

    pub(in crate::config) fn with_config(
        ssh_config: Option<PathBuf>,
        stop: CancellationToken,
        service: std::sync::Weak<super::super::ConfigService>,
    ) -> Arc<Self> {
        let published = move || {
            let Some(service) = service.upgrade() else {
                return Err(closing());
            };
            let snapshot = service
                .state
                .read()
                .map_err(|_| super::super::state_error())?
                .effective_snapshot();
            Ok(Publication {
                generation: snapshot.as_ref().map(|snapshot| snapshot.generation),
                settings: settings_from(snapshot.as_ref().map(|snapshot| &snapshot.effective))?,
            })
        };
        Self::assemble(
            ssh_config,
            stop,
            PathBuf::from("ssh"),
            Some(Box::new(published)),
        )
    }

    #[cfg(test)]
    pub(super) fn with_ssh(
        ssh_config: Option<PathBuf>,
        stop: CancellationToken,
        ssh: PathBuf,
    ) -> Arc<Self> {
        Self::assemble(ssh_config, stop, ssh, None)
    }

    fn assemble(
        ssh_config: Option<PathBuf>,
        stop: CancellationToken,
        ssh: PathBuf,
        published: Option<PublishedSettings>,
    ) -> Arc<Self> {
        let stop = stop.child_token();
        let hosts = HostMap::default();
        let (commands, receiver) = mpsc::unbounded_channel();
        let actor = Actor {
            hosts: hosts.clone(),
            ssh_config,
            ssh,
            stop: stop.clone(),
            settings: None,
            published,
            workers: BTreeMap::new(),
        };
        Arc::new(Self {
            hosts,
            stop,
            tasks: TaskTracker::new(),
            commands,
            admission: Mutex::new(Admission {
                actor: Some((actor, receiver)),
                closed: false,
            }),
        })
    }

    /// Atomically publish the discovered host set from an effective configuration.
    /// Pass `None` in repair mode. Discovery failure keeps the last applied host set,
    /// and a manual refresh retries the requested configuration.
    pub async fn reconcile(&self, effective: Option<&Document>) -> boundary::Result<()> {
        let source = ReconcileSource::Explicit(settings_from(effective)?);
        self.submit(|reply| Work::Configure(Reconcile { source, reply }))
            .await
    }

    pub(in crate::config) async fn reconcile_generation(
        &self,
        generation: Option<u64>,
    ) -> boundary::Result<()> {
        let source = ReconcileSource::Published(generation);
        self.submit(|reply| Work::Configure(Reconcile { source, reply }))
            .await
    }

    /// Rediscover aliases and wait for a fresh probe of each currently configured host.
    pub async fn refresh(&self) -> boundary::Result<()> {
        let pending = self.submit(Work::Refresh).await?;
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

    async fn submit<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<boundary::Result<T>>) -> Work,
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
            self.commands.send(command(reply)).map_err(|_| {
                GatewayError::new(ErrorKind::Unavailable, "Fleet supervisor stopped")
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

fn settings_from(effective: Option<&Document>) -> boundary::Result<Option<Arc<Settings>>> {
    Ok(effective
        .map(Settings::parse)
        .transpose()?
        .filter(|value| value.enabled)
        .map(Arc::new))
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
    published: Option<PublishedSettings>,
    workers: BTreeMap<String, Worker>,
}

enum Work {
    Configure(Reconcile),
    Refresh(Refresh),
}

impl Actor {
    async fn run(mut self, mut pending: mpsc::UnboundedReceiver<Work>) {
        while let Some(work) = tokio::select! {
            biased;
            () = self.stop.cancelled() => None,
            command = pending.recv() => command,
        } {
            match work {
                Work::Configure(request) => {
                    let stop = self.stop.clone();
                    let result = match request.source {
                        ReconcileSource::Explicit(settings) => {
                            self.settings.clone_from(&settings);
                            self.reconcile(settings, &stop).await
                        }
                        ReconcileSource::Published(generation) => {
                            match self
                                .published
                                .as_ref()
                                .ok_or_else(closing)
                                .and_then(|published| published())
                            {
                                Ok(current) if generation == current.generation => {
                                    self.reconcile(current.settings, &stop).await
                                }
                                Ok(_) => Ok(()),
                                Err(error) => Err(error),
                            }
                        }
                    };
                    let _ = request.reply.send(result);
                }
                Work::Refresh(mut reply) if !reply.is_closed() => {
                    let settings = self.published.as_ref().map_or_else(
                        || Ok(self.settings.clone()),
                        |published| published().map(|current| current.settings),
                    );
                    let result = match settings {
                        Ok(settings) => {
                            let waiting = self.stop.child_token();
                            let reconcile = self.reconcile(settings, &waiting);
                            tokio::pin!(reconcile);
                            tokio::select! {
                                biased;
                                () = reply.closed() => {
                                    waiting.cancel();
                                    reconcile.await
                                }
                                result = &mut reconcile => result,
                            }
                        }
                        Err(error) => Err(error),
                    };
                    let result = result.map(|()| {
                        self.workers
                            .values()
                            .map(|worker| worker.host.probe())
                            .collect()
                    });
                    let _ = reply.send(result);
                }
                Work::Refresh(_) => (),
            }
        }
        drop(pending);
        self.hosts.write().unwrap().clear();
        join_workers(std::mem::take(&mut self.workers).into_values().collect()).await;
    }

    async fn reconcile(
        &mut self,
        settings: Option<Arc<Settings>>,
        cancel: &CancellationToken,
    ) -> boundary::Result<()> {
        let mut desired = Vec::new();
        let mut interval = Duration::ZERO;
        if let Some(settings) = settings {
            interval = settings.interval();
            let config = self.ssh_config.clone();
            desired = run_discovery(cancel, move |active| {
                discovery::discover(config.as_deref(), &settings, &active)
            })
            .await?;
        }
        if cancel.is_cancelled() {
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

async fn run_discovery(
    stop: &CancellationToken,
    discover: impl FnOnce(CancellationToken) -> io::Result<Vec<HostSpec>> + Send + 'static,
) -> boundary::Result<Vec<HostSpec>> {
    let result = crate::platform::default_executor::blocking(stop, move |active| {
        discover(active).map_err(|error| GatewayError {
            kind: ErrorKind::Unavailable,
            detail: format!("Fleet discovery failed: {error}"),
            source: Some(error.into()),
        })
    })
    .await;
    if stop.is_cancelled() {
        return Err(closing());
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
    pub http: http::ProxyClient,
}

impl Target {
    fn close(&self) {
        self.stop.cancel();
        self.http.close();
    }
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
            target.close();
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
                target.close();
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
                    http: http::ProxyClient::new(),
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
                target.close();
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
