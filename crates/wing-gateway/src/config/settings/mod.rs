//! Settings document transactions and the activation boundary for a running gateway.

mod document;
mod emit;
mod save;

use std::{
    future::Future,
    sync::{Arc, Mutex, RwLock},
};

use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;

use super::{
    BootMode, ConfigService, Disk, Problem, ReloadItem, ReloadReport, Snapshot, blocking,
    create_template, operational_warnings, reload_detail, routes, snapshot::texts, state_error,
};
use crate::boundary::{Document, ErrorKind, GatewayError, Result, Shutdown};
use save::Outcome;
pub(super) use save::{SetRequest, SetResponse};

pub use super::routes::settings_routes;

const MAX_PENDING: usize = 8;

/// Configuration being applied under the settings transaction gate.
pub struct SettingsCandidate {
    service: Arc<ConfigService>,
    effective: Arc<Document>,
    generation: u64,
    setup_mode: bool,
}

impl SettingsCandidate {
    pub fn effective(&self) -> &Document {
        &self.effective
    }

    pub fn setup_mode(&self) -> bool {
        self.setup_mode
    }

    pub fn config_path(&self) -> &std::path::Path {
        self.service.config_path()
    }

    pub async fn prepare_snapshot(&self) -> Result<PreparedSettings<'_>> {
        self.prepare(true).await
    }

    /// For a live reload whose commands step failed and cleared its registry.
    pub async fn prepare_without_commands(&self) -> Result<PreparedSettings<'_>> {
        self.prepare(false).await
    }

    async fn prepare(&self, scan_commands: bool) -> Result<PreparedSettings<'_>> {
        let service = self.service.clone();
        let effective = self.effective.clone();
        let generation = self.generation;
        let snapshot = blocking(move || {
            let commands = if scan_commands {
                super::resources::Commands::load(
                    &texts(
                        effective
                            .get("commands")
                            .and_then(|section| section.get("paths")),
                    ),
                    &service.cwd,
                    &service.home,
                )?
            } else {
                super::resources::Commands::default()
            };
            Ok(Arc::new(Snapshot::new(
                (*effective).clone(),
                commands,
                generation,
            )))
        })
        .await?;
        Ok(PreparedSettings {
            candidate: self,
            snapshot,
        })
    }
}

pub struct PreparedSettings<'a> {
    candidate: &'a SettingsCandidate,
    snapshot: Arc<Snapshot>,
}

impl PreparedSettings<'_> {
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.snapshot.clone()
    }

    pub fn publish(self) -> Result<()> {
        let old = self
            .candidate
            .service
            .current
            .write()
            .map_err(|_| state_error())?
            .replace(self.snapshot);
        drop(old);
        Ok(())
    }
}

pub struct SettingsEffect {
    pub reload: ReloadReport,
    pub warnings: Vec<String>,
}

/// Safe metadata for the global settings_changed event after activation settles.
pub struct SavedSettings {
    pub fingerprint: String,
    pub changed: Vec<String>,
    pub restart_required: Vec<String>,
    pub setup_mode_exited: bool,
}

/// Most recent post-commit failure, retained even if the saving client disconnected.
#[derive(Clone)]
pub struct SettingsFailure {
    pub fingerprint: String,
    pub activation: Vec<Problem>,
    pub notification: Option<ErrorKind>,
}

#[async_trait::async_trait]
pub trait SettingsActivation: Send + Sync {
    /// Apply this candidate and return public, value-free diagnostics. Do not re-enter a config mutation.
    /// In setup, publish only after the runtime and its background services are ready.
    /// Bound activation I/O and timeouts in the services that own them.
    async fn activate(&self, candidate: &SettingsCandidate) -> Result<SettingsEffect>;

    /// Publish once per successful disk save, including saves with a failed activation step.
    async fn settings_changed(&self, _change: &SavedSettings) -> Result<()> {
        Ok(())
    }
}

/// Bounded owner for settings operations. Register the same Arc as a platform shutdown handle.
pub struct SettingsService {
    config: Arc<ConfigService>,
    activation: Arc<dyn SettingsActivation>,
    setup: RwLock<Option<Vec<Problem>>>,
    last_failure: RwLock<Option<SettingsFailure>>,
    slots: Arc<Semaphore>,
    tasks: TaskTracker,
    admission: Mutex<()>,
}

impl SettingsService {
    pub fn new(config: Arc<ConfigService>, activation: Arc<dyn SettingsActivation>) -> Arc<Self> {
        let setup = match config.mode() {
            BootMode::Normal => None,
            BootMode::Setup { problems, .. } => Some(problems.clone()),
        };
        Arc::new(Self {
            config,
            activation,
            setup: RwLock::new(setup),
            last_failure: RwLock::new(None),
            slots: Arc::new(Semaphore::new(MAX_PENDING)),
            tasks: TaskTracker::new(),
            admission: Mutex::new(()),
        })
    }

    pub(super) fn standalone(config: Arc<ConfigService>) -> Arc<Self> {
        Self::new(config, Arc::new(ConfigOnly))
    }

    pub fn config(&self) -> &Arc<ConfigService> {
        &self.config
    }

    pub fn setup_problems(&self) -> Result<Option<Vec<Problem>>> {
        Ok(self.setup.read().map_err(|_| state_error())?.clone())
    }

    pub fn last_failure(&self) -> Result<Option<SettingsFailure>> {
        Ok(self.last_failure.read().map_err(|_| state_error())?.clone())
    }

    /// Set a named setup problem for a platform assembly failure, before serving requests.
    pub fn require_setup(&self, mut problems: Vec<Problem>) -> Result<()> {
        if problems.is_empty() {
            problems.push(Problem::document(
                "runtime: configuration is not operational",
            ));
        }
        *self.setup.write().map_err(|_| state_error())? = Some(problems);
        Ok(())
    }

    pub(super) async fn read<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let config = self.config.clone();
        self.submit(async move { config.work(job).await }).await
    }

    pub(super) async fn set(self: &Arc<Self>, request: SetRequest) -> Result<SetResponse> {
        let service = self.clone();
        self.submit(async move { service.apply(request).await })
            .await
    }

    async fn apply(&self, request: SetRequest) -> Result<SetResponse> {
        let _transaction = self
            .config
            .reload
            .acquire()
            .await
            .map_err(|_| state_error())?;
        let _worker = self
            .config
            .workers
            .acquire()
            .await
            .map_err(|_| state_error())?;
        let setup_mode = self.setup_problems()?.is_some();
        let generation = self.next_generation()?;
        let path = self.config.config_path.clone();
        let outcome = blocking(move || save::save(&path, request)).await?;
        let (effective, mut change, backup_path, mut warnings) = match outcome {
            Outcome::Rejected(receipt) => return Ok(receipt),
            Outcome::Saved {
                effective,
                change,
                backup_path,
                warnings,
            } => (effective, change, backup_path, warnings),
        };
        let mut effect = self.activate(effective, generation, setup_mode).await;
        warnings.append(&mut effect.warnings);
        let setup_mode_exited = setup_mode && effect.reload.ok;
        change.setup_mode_exited = setup_mode_exited;
        let notification = self
            .activation
            .settings_changed(&change)
            .await
            .err()
            .map(|error| error.kind);
        if let Some(kind) = notification {
            warnings.push(format!("settings_changed event failed ({kind:?})"));
        }
        let activation = activation_problems(&effect.reload);
        let failed = !activation.is_empty() || notification.is_some();
        if failed {
            let steps = effect
                .reload
                .results
                .iter()
                .filter_map(|item| (!item.ok).then_some(item.name))
                .collect::<Vec<_>>();
            tracing::error!(fingerprint = %change.fingerprint, ?steps, ?notification, "settings saved with post-commit failures");
        }
        match self.last_failure.write() {
            Ok(mut state) => {
                *state = failed.then(|| SettingsFailure {
                    fingerprint: change.fingerprint.clone(),
                    activation,
                    notification,
                })
            }
            Err(_) => warnings.push("could not retain settings activation diagnostics".into()),
        }
        Ok(SetResponse {
            ok: true,
            fingerprint: change.fingerprint,
            problems: Vec::new(),
            changed: change.changed,
            restart_required: change.restart_required,
            reload: Some(effect.reload),
            setup_mode_exited,
            backup_path,
            warnings,
        })
    }

    /// Manual reload shares the save gate and uses the same activator on current disk bytes.
    pub async fn reload(self: &Arc<Self>) -> Result<ReloadReport> {
        let service = self.clone();
        self.submit(async move {
            let _transaction = service
                .config
                .reload
                .acquire()
                .await
                .map_err(|_| state_error())?;
            if service.setup_problems()?.is_some() {
                return Err(GatewayError::new(
                    ErrorKind::Unavailable,
                    "settings must be saved to exit setup mode",
                ));
            }
            let _worker = service
                .config
                .workers
                .acquire()
                .await
                .map_err(|_| state_error())?;
            let generation = service.next_generation()?;
            let path = service.config.config_path.clone();
            let read = blocking(move || {
                let mut disk = Disk::read(&path);
                if disk.is_missing() {
                    match create_template(&path) {
                        Ok(true) => {
                            return Ok(Err(format!(
                                "Config file not found, created template: {}",
                                path.display()
                            )));
                        }
                        Ok(false) => disk = Disk::read(&path),
                        Err(error) => {
                            return Ok(Err(super::io_failure(
                                "create config.yaml template",
                                &error,
                            )
                            .detail));
                        }
                    }
                }
                Ok(disk
                    .effective
                    .map(|effective| (effective, disk.fingerprint))
                    .ok_or_else(|| reload_detail(disk.reason, disk.empty, &path, &disk.problems)))
            })
            .await?;
            match read {
                Ok((effective, fingerprint)) => {
                    let effect = service.activate(effective, generation, false).await;
                    if effect.reload.ok {
                        service.clear_activation_failure(&fingerprint)?;
                    }
                    Ok(effect.reload)
                }
                Err(detail) => Ok(ReloadReport::failed("config.yaml", detail)),
            }
        })
        .await
    }

    fn clear_activation_failure(&self, fingerprint: &str) -> Result<()> {
        let mut state = self.last_failure.write().map_err(|_| state_error())?;
        if let Some(failure) = state
            .as_mut()
            .filter(|failure| failure.fingerprint == fingerprint)
        {
            failure.activation.clear();
            if failure.notification.is_none() {
                *state = None;
            }
        }
        Ok(())
    }

    async fn activate(
        &self,
        effective: Document,
        generation: u64,
        setup_mode: bool,
    ) -> SettingsEffect {
        let candidate = SettingsCandidate {
            service: self.config.clone(),
            effective: Arc::new(effective),
            generation,
            setup_mode,
        };
        let mut effect = match self.activation.activate(&candidate).await {
            Ok(effect) => effect,
            Err(error) => SettingsEffect {
                reload: ReloadReport::failed(
                    "runtime",
                    format!("configuration activation failed ({:?})", error.kind),
                ),
                warnings: Vec::new(),
            },
        };
        if effect.reload.ok
            && !self
                .config
                .current()
                .is_ok_and(|current| current.generation() == generation)
        {
            effect.reload.ok = false;
            effect.reload.results.push(ReloadItem {
                name: "runtime",
                ok: false,
                detail: Some("configuration generation was not published".into()),
            });
        }
        if setup_mode {
            let problems = (!effect.reload.ok).then(|| activation_problems(&effect.reload));
            match self.setup.write() {
                Ok(mut setup) => *setup = problems,
                Err(_) => effect.reload = ReloadReport::failed("runtime", state_error().detail),
            }
        }
        effect
    }

    fn next_generation(&self) -> Result<u64> {
        self.config
            .current
            .read()
            .map_err(|_| state_error())?
            .as_ref()
            .map_or(Ok(1), |previous| {
                previous.generation().checked_add(1).ok_or_else(state_error)
            })
    }

    async fn submit<T: Send + 'static>(
        &self,
        job: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let task = {
            let _admission = self.admission.lock().map_err(|_| state_error())?;
            if self.tasks.is_closed() {
                return Err(GatewayError::new(
                    ErrorKind::Unavailable,
                    "settings service is closed",
                ));
            }
            let slot = self.slots.clone().try_acquire_owned().map_err(|_| {
                GatewayError::new(
                    ErrorKind::Overloaded,
                    "settings operation capacity exhausted",
                )
            })?;
            self.tasks.spawn(async move {
                let _slot = slot;
                job.await
            })
        };
        task.await.map_err(|_| state_error())?
    }
}

#[async_trait::async_trait]
impl Shutdown for SettingsService {
    async fn shutdown(&self) -> Result<()> {
        {
            let _admission = self.admission.lock().map_err(|_| state_error())?;
            self.tasks.close();
        }
        self.tasks.wait().await;
        Ok(())
    }
}

fn activation_problems(report: &ReloadReport) -> Vec<Problem> {
    if report.ok {
        return Vec::new();
    }
    let mut problems = report
        .results
        .iter()
        .filter(|item| !item.ok)
        .map(|item| {
            let mut problem = Problem::document(format!(
                "{}: {}",
                item.name,
                item.detail.as_deref().unwrap_or("activation failed")
            ));
            problem.hint = Some("配置已保存，请检查失败的生效步骤后重试");
            problem
        })
        .collect::<Vec<_>>();
    if problems.is_empty() {
        problems.push(Problem::document(
            "runtime: configuration activation failed",
        ));
    }
    problems
}

struct ConfigOnly;

#[async_trait::async_trait]
impl SettingsActivation for ConfigOnly {
    async fn activate(&self, candidate: &SettingsCandidate) -> Result<SettingsEffect> {
        let detail = operational_warnings(candidate.effective())
            .into_iter()
            .next();
        let mut results = vec![ReloadItem {
            name: "config.yaml",
            ok: true,
            detail,
        }];
        let snapshot = match candidate.prepare_snapshot().await {
            Ok(snapshot) => {
                results.push(ReloadItem {
                    name: "prompt commands",
                    ok: true,
                    detail: None,
                });
                snapshot
            }
            Err(error) => {
                results.push(ReloadItem {
                    name: "prompt commands",
                    ok: false,
                    detail: Some(error.detail),
                });
                if !candidate.setup_mode() {
                    candidate.prepare_without_commands().await?.publish()?;
                }
                return Ok(SettingsEffect {
                    reload: ReloadReport { ok: false, results },
                    warnings: Vec::new(),
                });
            }
        };
        let ok = !candidate.setup_mode();
        if ok {
            snapshot.publish()?;
        } else {
            results.push(ReloadItem {
                name: "runtime",
                ok: false,
                detail: Some("runtime activation is not configured".into()),
            });
        }
        Ok(SettingsEffect {
            reload: ReloadReport { ok, results },
            warnings: Vec::new(),
        })
    }
}

/// Mount the operational configuration routes with this settings service's live mode and activation.
pub fn operational_routes(
    settings: Arc<SettingsService>,
    tools: Arc<dyn crate::boundary::tools::ToolExecutor>,
) -> axum::Router {
    routes::operational_routes(settings, tools)
}

#[cfg(test)]
mod tests;
