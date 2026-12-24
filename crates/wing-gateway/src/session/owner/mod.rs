//! Session coordination over the gateway's storage, agent, and service ports.

mod archive;
mod bridges;
mod dream;
mod history;
mod live;
mod metadata;
mod native;
mod operations;
mod projection;
mod stream;
#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Notify, OwnedMutexGuard, Semaphore, mpsc, watch};
use tokio_util::task::TaskTracker;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result, Shutdown,
    agent::{AgentSession, AgentSettings, FeedbackAnswer},
    event::{Audience, EventSubscription},
    message::{InboundMessage, MessageSender, RequestContext},
    services::{WakeDelivery, WakeSessionState, WakeSessions},
    session::{
        SessionAccess, SessionDependencies, SessionPort, SessionResources, SessionSubscription,
    },
    storage::{SessionStore, StorageArea, StoredSession},
};
use crate::session::api::CreateSession;

use self::{
    history::{HISTORY_WORKING_SET, History, ObservedLog, StorageHistory},
    live::{CONTROL_TIMEOUT, Delivery, Filter, InputClaim, ListHub, Live, State, event},
    metadata::{
        new_id, now, object, put, str_field, template_settings, title_line, valid_id,
        validate_request_id,
    },
};

pub use bridges::{FeedbackDelivery, SessionBridges, WakeRejection};
pub use dream::{DreamBridge, DreamGuard, DreamSnapshot, DreamSnapshotSource, SessionDream};
pub use native::{IntegratedServices, new_integrated};

pub struct Sessions {
    core: Arc<Core>,
}

struct Core {
    deps: SessionDependencies,
    bridges: SessionBridges,
    native: Option<native::Native>,
    dream: std::sync::OnceLock<Arc<dyn DreamBridge>>,
    archive_wake: std::sync::OnceLock<Arc<crate::services::WakeService>>,
    wake_rejection: Arc<std::sync::OnceLock<Arc<dyn WakeRejection>>>,
    live: Mutex<HashMap<String, Arc<Live>>>,
    gates: Mutex<HashMap<String, Arc<Gate>>>,
    list: Arc<ListHub>,
    stop: CancellationToken,
    jobs: TaskTracker,
    archives: TaskTracker,
    admission: Mutex<()>,
    shutdown: tokio::sync::Mutex<Option<String>>,
    requests: Arc<Semaphore>,
    controls: Arc<Semaphore>,
    projection: Arc<Semaphore>,
    inbox_views: Arc<Semaphore>,
    projection_buffers: Arc<Semaphore>,
    read_projection: projection::ProjectionLimits,
    history_budget: Arc<Semaphore>,
    history_open_slots: Semaphore,
    fork_slots: Arc<Semaphore>,
}

struct Gate {
    serial: Arc<tokio::sync::Mutex<()>>,
    requests: Semaphore,
    volatile_fence: Mutex<Option<StorageGeneration>>,
    fork_pending: Mutex<Option<PendingFork>>,
    move_uncertain: Mutex<Option<PendingMove>>,
    archive_wake_pending: Mutex<bool>,
}

#[derive(Clone, Copy)]
struct PendingMove {
    archive: bool,
    destination: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StorageGeneration {
    backend: &'static str,
    number: u64,
}

impl Resolved {
    fn backend(&self) -> crate::storage::SessionBackend {
        match self.backend {
            "memory" => crate::storage::SessionBackend::Memory,
            _ => crate::storage::SessionBackend::File,
        }
    }
}

impl Resolved {
    fn generation(&self) -> StorageGeneration {
        StorageGeneration {
            backend: self.backend,
            number: self.entry.generation,
        }
    }
}

impl Gate {
    fn check_move(&self) -> Result<()> {
        if self.move_uncertain.lock().unwrap().is_some() {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session archive move requires recovery",
            ));
        }
        Ok(())
    }

    fn check_generation(&self, generation: StorageGeneration) -> Result<()> {
        self.check_move()?;
        if *self.volatile_fence.lock().unwrap() == Some(generation) {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session recovery marker could not be saved",
            ));
        }
        Ok(())
    }

    async fn lock(&self, cancel: &CancellationToken) -> Result<OwnedMutexGuard<()>> {
        let _permit = self
            .requests
            .try_acquire()
            .map_err(|_| error(ErrorKind::Overloaded, "too many requests for this session"))?;
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(error(ErrorKind::Cancelled, "session request cancelled")),
            guard = self.serial.clone().lock_owned() => Ok(guard),
        }
    }
}

struct Resolved {
    store: Arc<dyn SessionStore>,
    backend: &'static str,
    entry: StoredSession,
}

struct ForkOpening {
    template: String,
    settings: AgentSettings,
    stage: Option<(crate::storage::ForkStage, tokio::sync::OwnedSemaphorePermit)>,
}

struct PendingFork {
    ticket: crate::storage::ForkPublishTicket,
    meta: Document,
    _slot: tokio::sync::OwnedSemaphorePermit,
}

pub fn new(deps: SessionDependencies) -> Result<Arc<Sessions>> {
    new_with_bridges(deps, SessionBridges::default())
}

pub fn new_with_bridges(
    deps: SessionDependencies,
    bridges: SessionBridges,
) -> Result<Arc<Sessions>> {
    Ok(build(deps, bridges, None))
}

fn build(
    deps: SessionDependencies,
    bridges: SessionBridges,
    native: Option<native::Native>,
) -> Arc<Sessions> {
    Arc::new(Sessions {
        core: Arc::new(Core {
            deps,
            bridges,
            native,
            dream: Default::default(),
            archive_wake: Default::default(),
            wake_rejection: Arc::default(),
            live: Mutex::default(),
            gates: Mutex::default(),
            list: Arc::default(),
            stop: CancellationToken::new(),
            jobs: TaskTracker::new(),
            archives: TaskTracker::new(),
            admission: Mutex::new(()),
            shutdown: Default::default(),
            requests: Arc::new(Semaphore::new(256)),
            controls: Arc::new(Semaphore::new(64)),
            projection: Arc::new(Semaphore::new(2)),
            inbox_views: Arc::new(Semaphore::new(2)),
            projection_buffers: Arc::new(Semaphore::new(128 * 1024 * 1024)),
            read_projection: projection::ProjectionLimits::default(),
            history_budget: Arc::new(Semaphore::new(HISTORY_WORKING_SET)),
            history_open_slots: Semaphore::new(4),
            fork_slots: Arc::new(Semaphore::new(16)),
        }),
    })
}

fn error(kind: ErrorKind, detail: impl Into<String>) -> GatewayError {
    GatewayError::new(kind, detail)
}
fn invalid(detail: impl Into<String>) -> GatewayError {
    error(ErrorKind::InvalidInput, detail)
}
fn inactive_feedback() -> GatewayError {
    let mut err = invalid("no active feedback waiter for this tool_call_id");
    err.source = Some(crate::platform::ws::RequestErrorCode("feedback_waiter_inactive").into());
    err
}

fn missing() -> GatewayError {
    error(ErrorKind::NotFound, "session not found")
}
fn archived(id: &str) -> GatewayError {
    error(
        ErrorKind::SessionArchived,
        format!("session {id:?} is archived; restore it before use"),
    )
}

impl Sessions {
    pub(crate) fn live_counts(&self) -> ([u64; 3], u64) {
        use crate::boundary::session::SessionStatus;
        let live: Vec<_> = self.core.live.lock().unwrap().values().cloned().collect();
        let mut counts = [0; 3];
        let mut asks = 0;
        for live in live {
            let state = live.state.lock().unwrap();
            let index = match state.status() {
                SessionStatus::Idle => 0,
                SessionStatus::Working => 1,
                SessionStatus::Waiting => 2,
                SessionStatus::Inactive => continue,
            };
            counts[index] += 1;
            asks += state.asks.len() as u64;
        }
        (counts, asks)
    }

    pub(crate) async fn drain_archives(&self) {
        {
            let _admission = self.core.admission.lock().unwrap();
            self.core.archives.close();
        }
        self.core.archives.wait().await;
    }

    pub(crate) async fn refresh_resources(&self, cancel: &CancellationToken) -> Result<()> {
        let sessions: Vec<_> = self.core.live.lock().unwrap().values().cloned().collect();
        let mut result: Result<()> = Ok(());
        for live in sessions {
            if cancel.is_cancelled() {
                return Err(error(ErrorKind::Cancelled, "resource refresh cancelled"));
            }
            let control = live.control.lock().unwrap().clone();
            let refreshed = async {
                control.port.refresh_resources(cancel).await?;
                if let Ok(mut writer) = live.agent.try_lock()
                    && let Some(writer) = writer.as_mut()
                {
                    writer.apply_resource_refresh(cancel).await?;
                } else {
                    live.ready.notify_one();
                }
                Ok(())
            }
            .await;
            result = result.and(refreshed);
        }
        result.map_err(|error| {
            GatewayError::new(
                error.kind,
                "could not refresh live session prompt resources",
            )
        })
    }

    async fn job<T: Send + 'static, F: Future<Output = Result<T>> + Send + 'static>(
        &self,
        cancel: &CancellationToken,
        operation: impl FnOnce(Arc<Core>, CancellationToken) -> F + Send + 'static,
    ) -> Result<T> {
        self.admit(cancel, false, operation).await
    }

    async fn admit<T: Send + 'static, F: Future<Output = Result<T>> + Send + 'static>(
        &self,
        cancel: &CancellationToken,
        control: bool,
        operation: impl FnOnce(Arc<Core>, CancellationToken) -> F + Send + 'static,
    ) -> Result<T> {
        let core = self.core.clone();
        let cancel = cancel.clone();
        let task = {
            let _admission = core.admission.lock().unwrap();
            if core.stop.is_cancelled() {
                return Err(error(
                    ErrorKind::Unavailable,
                    "session service is shutting down",
                ));
            }
            let permits = if control {
                &core.controls
            } else {
                &core.requests
            };
            let permit = permits
                .clone()
                .try_acquire_owned()
                .map_err(|_| error(ErrorKind::Overloaded, "session requests are saturated"))?;
            let worker = core.clone();
            core.jobs.spawn(crate::config::inherit_request(async move {
                let _permit = permit;
                operation(worker, cancel).await
            }))
        };
        task.await.map_err(|e| {
            error(
                ErrorKind::Internal,
                format!("session operation failed: {e}"),
            )
        })?
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.stop.cancel();
        for live in self.live.get_mut().unwrap().values() {
            live.wake_abort.cancel();
            live.wake_stop.cancel();
            live.bus.subscribers.close();
        }
        self.list.close();
    }
}

impl Core {
    fn stores(&self) -> [(&'static str, &Arc<dyn SessionStore>); 2] {
        [
            ("file", &self.deps.file_store),
            ("memory", &self.deps.memory_store),
        ]
    }

    fn live(&self, id: &str) -> Option<Arc<Live>> {
        self.live.lock().unwrap().get(id).cloned()
    }

    fn gate(&self, id: &str) -> Arc<Gate> {
        let mut gates = self.gates.lock().unwrap();
        if let Some(gate) = gates.get(id) {
            return gate.clone();
        }
        if gates.len() >= self.live.lock().unwrap().len() + 256 {
            gates.retain(|_, gate| {
                Arc::strong_count(gate) > 1
                    || gate.volatile_fence.lock().unwrap().is_some()
                    || gate.fork_pending.lock().unwrap().is_some()
                    || *gate.archive_wake_pending.lock().unwrap()
                    || gate.check_move().is_err()
            });
        }
        let gate = Arc::new(Gate {
            serial: Arc::default(),
            requests: Semaphore::new(16),
            volatile_fence: Mutex::default(),
            fork_pending: Mutex::default(),
            move_uncertain: Default::default(),
            archive_wake_pending: Mutex::default(),
        });
        gates.insert(id.into(), gate.clone());
        gate
    }

    async fn fork_visible(
        &self,
        entry: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        let gate = self.gates.lock().unwrap().get(&entry.id).cloned();
        let Some(gate) = gate else { return Ok(true) };
        if gate.fork_pending.lock().unwrap().is_none() {
            return Ok(true);
        }
        let Ok(_guard) = gate.serial.try_lock() else {
            return Ok(false);
        };
        let ticket = gate
            .fork_pending
            .lock()
            .unwrap()
            .as_ref()
            .map(|pending| pending.ticket.clone());
        let Some(ticket) = ticket else {
            return Ok(true);
        };
        match ticket.settle(cancel).await {
            Ok(stored) => {
                let pending = gate
                    .fork_pending
                    .lock()
                    .unwrap()
                    .take()
                    .expect("fork receipt under its gate");
                if let Some(stored) = stored
                    && stored.generation == entry.generation
                    && stored.id == entry.id
                    && stored.area == entry.area
                {
                    self.record_creation(&entry.id, &pending.meta).await;
                    live::changed(&self.list, &entry.id);
                    return Ok(true);
                }
                Ok(false)
            }
            Err(err) if cancel.is_cancelled() => Err(err),
            Err(err) => {
                tracing::warn!(id = %entry.id, %err, "fork remains hidden pending publication confirmation");
                Ok(false)
            }
        }
    }

    async fn resolve(&self, id: &str, cancel: &CancellationToken) -> Result<Option<Resolved>> {
        if !valid_id(id) {
            return Ok(None);
        }
        if let Some(native) = &self.native
            && let Some(receipt) = native.storage.pending_publication(id, cancel).await?
        {
            let gate = self.gate(receipt.id());
            let _guard = gate.serial.try_lock().map_err(|_| {
                error(
                    ErrorKind::WriteUncertain,
                    "session publication is still settling",
                )
            })?;
            self.confirm_publication(&native.storage, &receipt, cancel)
                .await?;
        }
        let found = self.resolve_entries(id, cancel).await?;
        if let Some(native) = &self.native
            && self.archive_wake.get().is_some()
        {
            let canonical = found
                .as_ref()
                .map_or(id, |resolved| resolved.entry.id.as_str());
            if native
                .storage
                .pending_move(canonical, cancel)
                .await?
                .is_some()
            {
                return Err(error(
                    ErrorKind::WriteUncertain,
                    "session archive move is still settling",
                ));
            }
        }
        Ok(found)
    }

    async fn resolve_entries(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Resolved>> {
        let mut archived = None;
        for (backend, store) in self.stores() {
            if let Some(entry) = store.resolve(id, cancel).await? {
                if !self.fork_visible(&entry, cancel).await? {
                    return Ok(None);
                }
                let found = Resolved {
                    backend,
                    store: store.clone(),
                    entry,
                };
                if found.entry.area == StorageArea::Live {
                    return Ok(Some(found));
                }
                archived.get_or_insert(found);
            }
        }
        Ok(archived)
    }

    async fn resolved_live(&self, id: &str, cancel: &CancellationToken) -> Result<Resolved> {
        let resolved = self.resolve(id, cancel).await?.ok_or_else(missing)?;
        if resolved.entry.area == StorageArea::Archived {
            return Err(archived(&resolved.entry.id));
        }
        Ok(resolved)
    }

    async fn require_live(&self, id: &str, cancel: &CancellationToken) -> Result<Arc<Live>> {
        if let Some(live) = self.live(id) {
            return Ok(live);
        }
        let resolved = self.resolved_live(id, cancel).await?;
        self.live(&resolved.entry.id).ok_or_else(missing)
    }

    async fn load_locked(
        self: &Arc<Self>,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<(Arc<Live>, OwnedMutexGuard<()>)> {
        let id = if self.live(id).is_some() {
            id.into()
        } else {
            self.resolved_live(id, cancel).await?.entry.id
        };
        let gate = self.gate(&id);
        let guard = gate.lock(cancel).await?;
        if let Some(live) = self.live(&id) {
            return Ok((live, guard));
        }
        let resolved = self.resolved_live(&id, cancel).await?;
        let meta = resolved
            .store
            .metadata(&resolved.entry, cancel)
            .await?
            .unwrap_or_default();
        let live = self.open(resolved, meta, gate, false, None, cancel).await?;
        Ok((live, guard))
    }

    async fn open(
        self: &Arc<Self>,
        resolved: Resolved,
        mut meta: Document,
        gate: Arc<Gate>,
        creating: bool,
        fork: Option<ForkOpening>,
        cancel: &CancellationToken,
    ) -> Result<Arc<Live>> {
        gate.check_generation(resolved.generation())?;
        let id = resolved.entry.id.clone();
        let (inherited, stage) = match fork {
            Some(ForkOpening {
                template,
                settings,
                stage,
            }) => (Some((template, settings)), stage),
            None => (None, None),
        };
        let _history_open =
            if !creating || stage.is_some() {
                Some(self.history_open_slots.try_acquire().map_err(|_| {
                    error(ErrorKind::Overloaded, "too many histories are being opened")
                })?)
            } else {
                None
            };
        let tracked = self.native.as_ref().map(|native| {
            StorageHistory::new(
                native.storage.clone(),
                resolved.backend(),
                StoredSession {
                    id: resolved.entry.id.clone(),
                    area: resolved.entry.area,
                    generation: resolved.entry.generation,
                },
            )
        });
        let storage_fenced = if let Some(tracked) = &tracked
            && stage.is_none()
        {
            tracked.recover(cancel).await?
        } else {
            false
        };
        let (raw_log, files) = if let Some((stage, _)) = &stage {
            (stage.history.clone(), stage.files.clone())
        } else {
            (
                resolved.store.open_log(&resolved.entry, cancel).await?,
                resolved.store.files(&resolved.entry, cancel).await?,
            )
        };
        let cut = ObservedLog::recovery_cut(&*raw_log, cancel).await?;
        let metadata_fenced = match ObservedLog::check_metadata_write(&*raw_log, cancel).await {
            Ok(()) => false,
            Err(err) if err.kind == ErrorKind::WriteUncertain => true,
            Err(err) => return Err(err),
        };
        if !creating && !metadata_fenced {
            meta = operations::recover_tool_settings(
                &*resolved.store,
                &resolved.entry,
                &*raw_log,
                &*raw_log,
                meta,
                storage_fenced || cut.is_some(),
                cancel,
            )
            .await?;
        }
        let (template, settings, aligned) = if let Some((template, settings)) = inherited {
            (template, settings, None)
        } else {
            let config = self.deps.config.snapshot()?;
            let (template, mut settings) = template_settings(
                &*config,
                str_field(&meta, "template_name"),
                &meta,
                !creating,
            )?;
            if !creating && let Some(native) = &self.native {
                let provider = self
                    .deps
                    .config
                    .runtime_provider(&settings.model.provider_name)?;
                metadata::refresh_resident_model(&provider, &mut settings.model);
                let recorded = meta.get("tools").is_some_and(Value::is_array);
                let template_refs = if recorded {
                    config.template(Some(&template))?.tool_refs
                } else {
                    settings.tool_refs.clone()
                };
                settings.tool_refs = metadata::recovered_tool_refs(
                    native.tools.as_ref(),
                    recorded.then_some(settings.tool_refs.as_slice()),
                    &template_refs,
                )?;
            }
            let aligned = if !creating
                && settings.model.model_id.is_some()
                && metadata::recorded_model(&*config, &meta)?
                    .is_some_and(|model| model.model_id.is_some())
            {
                let mut aligned = meta.clone();
                metadata::record_model(&mut aligned, &settings.model);
                (aligned != meta).then_some(aligned)
            } else {
                None
            };
            (template, settings, aligned)
        };
        if creating {
            put(&mut meta, "template_name", template.clone().into());
        }
        if creating && !meta.contains_key("creation") {
            let created_at = str_field(&meta, "last_interaction").map_or_else(now, str::to_owned);
            let mut creation = object(json!({"created_at": created_at,"template_name":template,
                "workspace":meta.get("workspace"),"model_id":settings.model.model_id}));
            creation.retain(|_, value| !value.is_null());
            meta.insert("creation".into(), Value::Object(creation));
        }
        let records =
            history::records_through(&*raw_log, cut.clone(), cancel.child_token()).await?;
        let (history, tip) = History::load_bounded(records, self.history_budget.clone()).await?;
        if let Some(tracked) = &tracked
            && stage.is_none()
        {
            tracked.verify_physical(cancel).await?;
        }
        let mut effective_meta = aligned.clone().unwrap_or_else(|| meta.clone());
        put(&mut effective_meta, "template_name", template.into());
        let mut state = State::new(effective_meta, settings.clone(), history, tip);
        state.history_marker = cut.is_some() || storage_fenced;
        state.history_cut = cut;
        state.metadata_fenced = metadata_fenced;
        state.fenced = state.history_marker || metadata_fenced;
        state.dirty = metadata_fenced;
        if creating {
            state.require_open()?;
        }
        let state = Arc::new(Mutex::new(state));
        let log = Arc::new(ObservedLog {
            storage: raw_log,
            state: Arc::downgrade(&state),
            writer: Default::default(),
            cpu: self.projection.clone(),
            generation: resolved.generation(),
            gate: gate.clone(),
            tracked,
        });
        let (wake_tx, wake_rx) = mpsc::channel(32);
        let bus = Live::bus(self, state.clone(), id.clone(), wake_tx);
        let session = || AgentSession {
            session_id: id.clone(),
            settings: settings.clone(),
            history: operations::track_tool_reminders(log.clone()),
            files: files.clone(),
            events: bus.clone(),
            memory: self.deps.memory.clone(),
        };
        let mut opened = self
            .open_agent(session(), resolved.backend == "file", cancel)
            .await?;
        let retry = {
            let mut state = state.lock().unwrap();
            opened.install_projection(&mut state);
            if state
                .tip
                .as_deref()
                .is_some_and(|tip| state.history.is_rejected(tip))
            {
                state.sanitize_history = true;
                state.tip = state.history.latest_visible_tip();
                true
            } else {
                false
            }
        };
        if retry {
            opened.agent.close().await?;
            opened = self
                .open_agent(session(), resolved.backend == "file", cancel)
                .await?;
            opened.install_projection(&mut state.lock().unwrap());
        }
        let (history, tip, needs_stats) = {
            let state = state.lock().unwrap();
            (
                state.history.clone(),
                state.tip.clone(),
                state.stats.is_empty(),
            )
        };
        if history.needs_payloads(tip.as_deref()) {
            let records = log.physical_records(cancel.child_token()).await?;
            history.restore_payloads(tip.as_deref(), records).await?;
            if let Some(tracked) = &log.tracked
                && stage.is_none()
            {
                tracked.verify_physical(cancel).await?;
            }
        }
        let cold_stats = needs_stats && tip.is_some();
        if !creating || cold_stats {
            let sid = id.clone();
            let (result, stats) = self
                .project(cancel, move || {
                    let result = (!creating).then(|| history.last_result(&sid)).flatten();
                    let stats = cold_stats.then(|| projection::cold_stats(&history, tip));
                    (result, stats)
                })
                .await?;
            if let Some((subtype, at)) = result {
                let mut state = state.lock().unwrap();
                let previous = str_field(&state.meta, "last_turn_end")
                    .and_then(|at| at.parse::<chrono::NaiveDateTime>().ok());
                if previous.is_none_or(|previous| previous <= at) {
                    let meta = Arc::make_mut(&mut state.meta);
                    put(
                        meta,
                        "last_turn_end",
                        at.format("%Y-%m-%dT%H:%M:%S%.6f").to_string().into(),
                    );
                    put(meta, "last_turn_subtype", subtype.into());
                }
            }
            if let Some(stats) = stats {
                state.lock().unwrap().stats = Arc::new(stats);
            }
        }
        let live = Arc::new(Live {
            stored: resolved,
            state,
            log,
            files,
            control: bus.install_control(opened.control),
            agent: tokio::sync::Mutex::new(Some(opened.agent)),
            gate,
            bus,
            stop: self.stop.child_token(),
            ready: Notify::new(),
            worker: Mutex::default(),
            wake_worker: Mutex::default(),
            wake_stop: CancellationToken::new(),
            wake_abort: CancellationToken::new(),
            settings_changed: watch::channel(()).0,
            dream: Default::default(),
            ops: self.bridges.ops.clone(),
        });
        if creating {
            if cancel.is_cancelled() || self.stop.is_cancelled() {
                live.close(false).await?;
                return Err(error(ErrorKind::Cancelled, "session creation cancelled"));
            }
            let saved = match stage {
                Some((stage, slot)) => Self::publish_fork(stage, slot, &live, &meta, cancel).await,
                None => live.save(meta.clone()).await,
            };
            if let Err(err) = saved {
                if let Err(close) = live.close(false).await {
                    tracing::error!(session_id=id, %close, "failed to close uncommitted session");
                }
                return Err(err);
            }
            self.record_creation(&id, &meta).await;
        } else {
            if let Some(aligned) = aligned
                && live.state.lock().unwrap().require_open().is_ok()
                && let Err(err) = live.write_metadata(&aligned).await
            {
                tracing::warn!(session_id=id, %err, "could not align recorded model on recovery");
            }
            if let Some(ops) = &self.bridges.ops {
                ops.metrics.session_hydrated();
            }
        }
        let mut writer = live.agent.lock().await;
        live.attach_dream(self.dream.get());
        self.live.lock().unwrap().insert(id, live.clone());
        if let Some(writer) = writer.as_mut() {
            self.sync_installed_resources(&live, writer.as_mut()).await;
        }
        drop(writer);
        *live.worker.lock().unwrap() = Some(tokio::spawn({
            let live = live.clone();
            let core = Arc::downgrade(self);
            async move {
                tokio::join!(live.clone().run(core), live.flush_during_turns());
            }
        }));
        *live.wake_worker.lock().unwrap() = Some(tokio::spawn(
            live.clone().run_wake(self.deps.wake.clone(), wake_rx),
        ));
        live.notify_list();
        Ok(live)
    }

    async fn sync_installed_resources(
        &self,
        live: &Live,
        writer: &mut dyn crate::boundary::agent::Agent,
    ) {
        let control = live.control.lock().unwrap().clone();
        if let Some(native) = &control.native {
            let refresh = async {
                let installed = native.installed_configuration()?;
                if installed.resources.generation
                    != self.deps.config.latest_snapshot()?.generation_id()
                {
                    control.port.refresh_resources(&live.stop).await?;
                }
                Ok(())
            }
            .await;
            if let Err(error) = refresh {
                live.resource_failure(&error);
            }
        }
        live.install_prepared_resources(writer).await;
    }

    async fn publish_fork(
        stage: crate::storage::ForkStage,
        slot: tokio::sync::OwnedSemaphorePermit,
        live: &Live,
        meta: &Document,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let expected = &live.stored.entry;
        if let Err(error) = stage.save_metadata(meta.clone(), cancel).await {
            if let Err(cleanup) = stage.discard().await {
                tracing::warn!(session_id = %expected.id, %cleanup, "fork staging cleanup failed");
            }
            return Err(error);
        }
        let ticket = stage.publish_ticket();
        *live.gate.fork_pending.lock().unwrap() = Some(PendingFork {
            ticket: ticket.clone(),
            meta: meta.clone(),
            _slot: slot,
        });
        let published = match stage.publish(cancel).await {
            Ok(stored) => stored,
            Err(error) => match ticket.settle(&CancellationToken::new()).await {
                Ok(Some(stored)) => stored,
                Ok(None) => {
                    live.gate.fork_pending.lock().unwrap().take();
                    return Err(error);
                }
                Err(settle) => {
                    tracing::error!(session_id = %expected.id, %error, %settle, "could not settle fork publication");
                    return Err(settle);
                }
            },
        };
        if published.id != expected.id
            || published.generation != expected.generation
            || published.area != expected.area
        {
            return Err(error(
                ErrorKind::WriteUncertain,
                "fork published under an unexpected storage generation",
            ));
        }
        if let Some(tracked) = &live.log.tracked {
            tracked.capture(&CancellationToken::new()).await?;
        }
        live.gate.fork_pending.lock().unwrap().take();
        Ok(())
    }

    async fn create(
        self: &Arc<Self>,
        request: CreateSession,
        cancel: &CancellationToken,
    ) -> Result<Arc<Live>> {
        use metadata::{apply_tags, overrides, validate_title};
        let id = request.session_id.clone().unwrap_or_else(new_id);
        if !valid_id(&id) {
            return Err(invalid("invalid session id"));
        }
        if request
            .parent_session_id
            .as_ref()
            .is_some_and(|parent| !valid_id(parent) || parent == &id)
        {
            return Err(invalid("invalid parent session id"));
        }
        if let Some(title) = &request.title {
            validate_title(title)?;
        }
        if let Some(found) = self.resolve(&id, cancel).await? {
            if found.entry.area == StorageArea::Archived {
                return Err(archived(&found.entry.id));
            }
            let (live, guard) = self.load_locked(&found.entry.id, cancel).await?;
            self.adopt(&live, guard, request, cancel).await?;
            return Ok(live);
        }
        let config = self.deps.config.snapshot()?;
        let mut meta = Document::new();
        apply_tags(&id, &mut meta, request.tags.clone(), Vec::new())?;
        let backend = request.backend.as_deref().unwrap_or("file");
        let (backend, store) = self
            .stores()
            .into_iter()
            .find(|(name, _)| *name == backend)
            .ok_or_else(|| {
                let backend: String = backend.chars().take(128).collect();
                invalid(format!("Unknown storage backend '{backend}'"))
            })?;
        let template = config.template(request.template_name.as_deref())?;
        let tool_override = request
            .agent
            .as_ref()
            .and_then(|agent| agent.tools.as_deref());
        let explicit_tools = tool_override.is_some();
        let selected = self
            .native
            .as_ref()
            .map(|native| {
                metadata::select_template_tool_refs(
                    native.tools.as_ref(),
                    &template.tool_refs,
                    tool_override,
                )
            })
            .transpose()?;
        if let Some(agent) = request.agent.clone() {
            overrides(&*config, &mut meta, agent, true)?;
        }
        for (key, value) in [
            ("template_name", json!(request.template_name)),
            ("workspace", json!(request.workspace)),
            ("session_name", json!(request.title)),
            ("parent_session_id", json!(request.parent_session_id)),
            ("thinking", json!(request.thinking)),
        ] {
            put(&mut meta, key, value);
        }
        let (template, mut settings) =
            template_settings(&*config, Some(&template.name), &meta, false)?;
        if let Some(selected) = selected {
            settings.tool_refs = selected;
            if explicit_tools {
                put(&mut meta, "tools", json!(settings.tool_refs));
            }
            self.check_new_model(&*config, &settings)?;
        }
        let entry = store.claim(&id, cancel).await?;
        let gate = self.gate(&entry.id);
        let guard = gate.lock(cancel).await?;
        if let Some(found) = self.resolve(&entry.id, cancel).await? {
            drop(guard);
            if found.entry.area == StorageArea::Archived {
                return Err(archived(&found.entry.id));
            }
            let (live, guard) = self.load_locked(&found.entry.id, cancel).await?;
            self.adopt(&live, guard, request, cancel).await?;
            return Ok(live);
        }
        if let Err(err) = self.deps.cache.clear(&entry.id, cancel).await {
            tracing::warn!(session_id=entry.id, %err, "failed to clear old cache ledger");
        }
        self.open(
            Resolved {
                store: store.clone(),
                backend,
                entry,
            },
            meta,
            gate,
            true,
            Some(ForkOpening {
                template,
                settings,
                stage: None,
            }),
            cancel,
        )
        .await
    }

    fn check_new_model(
        &self,
        config: &dyn crate::boundary::config::ConfigSnapshot,
        settings: &AgentSettings,
    ) -> Result<()> {
        let name = &settings.model.provider_name;
        let declared = config.provider(name)?;
        let installed = self.deps.config.runtime_provider(name).map_err(|err| {
            if matches!(err.kind, ErrorKind::InvalidInput | ErrorKind::NotFound) {
                error(
                    ErrorKind::Conflict,
                    "model binding is not installed in the Provider pool",
                )
            } else {
                err
            }
        })?;
        if declared.protocol != installed.protocol
            || crate::config::public_url(&declared.base_url)
                != crate::config::public_url(&installed.base_url)
            || declared.api_key != installed.api_key
            || declared.options != installed.options
            || settings.model.model_id.as_deref().is_some_and(|id| {
                crate::config::provider_model(&installed, id)
                    .is_none_or(|model| model.model_name != settings.model.model_name)
            })
        {
            return Err(error(
                ErrorKind::Conflict,
                "model binding is not installed in the Provider pool",
            ));
        }
        Ok(())
    }

    async fn adopt(
        &self,
        live: &Arc<Live>,
        gate: OwnedMutexGuard<()>,
        request: CreateSession,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if let Some(parent) = request.parent_session_id.as_deref() {
            tracing::info!(
                session_id = live.id(),
                parent_session_id = parent,
                "create_or_adopt ignores parent session id for existing session"
            );
        }
        self.adopt_settings(
            live,
            gate,
            request.tags,
            request.agent.unwrap_or_default(),
            cancel,
        )
        .await
    }

    async fn normalize_message(&self, message: &mut InboundMessage) -> Result<()> {
        if let Some(command) = message.content.strip_prefix('/') {
            let command = command.trim_start_matches('/').trim();
            if !command.is_empty() {
                let (name, arguments) = command
                    .split_once(char::is_whitespace)
                    .unwrap_or((command, ""));
                let arguments = arguments.trim_start();
                let text = match self.deps.config.prompt_source() {
                    Some(source) => source.expand_prompt(name.into(), arguments.into()).await?,
                    None => match &self.bridges.config {
                        Some(config) => config.expand_prompt(name.into(), arguments.into()).await?,
                        None => self.deps.config.snapshot()?.expand_prompt(name, arguments),
                    },
                };
                if let Some(text) = text {
                    message.content = text;
                }
            }
        }
        if message.tool_call_id.is_none()
            && message.content.trim().is_empty()
            && message.media.is_empty()
        {
            return Err(invalid("message content or media is required"));
        }
        Ok(())
    }

    async fn project<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        Self::project_on(&self.projection, cancel, f).await
    }

    async fn project_on<T: Send + 'static>(
        slots: &Arc<Semaphore>,
        cancel: &CancellationToken,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(error(ErrorKind::Cancelled, "projection cancelled")),
            p = slots.clone().acquire_owned() => p.map_err(|_| error(ErrorKind::Unavailable, "projection closed"))?,
        };
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f()
        })
        .await
        .map_err(|e| error(ErrorKind::Internal, format!("projection failed: {e}")))
    }
}

impl Sessions {
    async fn post_message(
        &self,
        mut message: InboundMessage,
        cancel: &CancellationToken,
        confirm_done: bool,
    ) -> Result<Option<live::WakeCommit>> {
        let wake_write = crate::services::WakeService::done_write();
        validate_request_id(&message.context.request_id)?;
        static MULTILINE_ORIGIN: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| {
                regex::Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").expect("valid Unicode categories")
            });
        if let Some(origin) = &message.origin_session_id
            && (!valid_id(origin)
                || message.sender != Some(MessageSender::Wake) && MULTILINE_ORIGIN.is_match(origin))
        {
            return Err(invalid("invalid origin_session_id"));
        }
        self.admit(
            cancel,
            message.tool_call_id.is_some(),
            move |core, cancel| async move {
                core.normalize_message(&mut message).await?;
                if message.tool_call_id.is_some() {
                    return core.answer(message, &cancel).await.map(|()| None);
                }
                let (live, _guard) = core
                    .load_locked(&message.context.session_id, &cancel)
                    .await?;
                core.recover_history(&live, &cancel).await?;
                message.context.session_id = live.id().into();
                if message.sender.is_none() {
                    message.sender = Some(if message.origin_session_id.is_some() {
                        MessageSender::Agent
                    } else {
                        MessageSender::User
                    });
                }
                let (original, claim) = {
                    let mut state = live.state.lock().unwrap();
                    state.preflight(&message)?;
                    let claim = InputClaim::register(&live.state,&mut state,&message.context.request_id);
                    (state.meta.clone(),claim)
                };
                let mut meta = (*original).clone();
                validate_media(&live, &message, &cancel).await?;
                let offload = message.content.len() >= 32 * 1024 || !message.media.is_empty();
                let observed = live.bus.has_recipient(&Audience::Session, "user_message_queued");
                let prepare = move || {
                    let view = live::pending_view(&message, observed);
                    (message, view, claim)
                };
                let (message, view, _claim) = if offload {
                    Core::project_on(&core.inbox_views, &cancel, prepare).await?
                } else {
                    prepare()
                };
                if cancel.is_cancelled() || core.stop.is_cancelled() {
                    return Err(error(
                        ErrorKind::Cancelled,
                        "send cancelled before admission",
                    ));
                }
                let request_id = message.context.request_id.clone();
                if str_field(&meta, "session_name").is_none()
                    && matches!(
                        message.sender,
                        Some(MessageSender::User | MessageSender::Agent)
                    )
                {
                    put(
                        &mut meta,
                        "session_name",
                        json!(title_line(&message.content)),
                    );
                }
                meta.insert("last_interaction".into(), now().into());
                live.save(meta).await?;
                let admitted = {
                    let mut state = live.state.lock().unwrap();
                    state.require_open().map(|()| {
                        live.bus.send(&Audience::Session, event(live.id(), &request_id, "delivered", Document::new(), false));
                        if let Some(dream) = live.dream_session_at(state.dream_generation) { dream.leave_idle(); }
                        let queued = state.enqueue_prepared(message, view);
                        let receipt = confirm_done.then(|| live.wake_commit_receipt(&mut state, &request_id, cancel.clone(), wake_write));
                        state.touched = std::time::Instant::now();
                        if let Some(queued) = queued {
                            live.bus.send_prepared(&Audience::Session, queued);
                        } else {
                            live.bus.unobserved("user_message_queued");
                        }
                        receipt
                    })
                };
                let receipt = match admitted {
                    Ok(receipt) => receipt,
                    Err(err) => {
                        if let Err(rollback) = live.save((*original).clone()).await {
                            tracing::error!(session_id=live.id(), %rollback, "metadata rollback failed after admission was fenced");
                        }
                        return Err(err);
                    }
                };
                live.ready.notify_one();
                Ok(receipt)
            },
        )
        .await
    }

    async fn interrupt_session(&self, session_id: &str, cancel: &CancellationToken) -> Result<()> {
        let id = session_id.to_owned();
        self.admit(cancel, true, move |core, cancel| async move {
            let live = core.require_live(&id, &cancel).await?;
            let dream;
            let (idle, controls, turn, dream_interrupt) = {
                let mut state = live.state.lock().unwrap();
                if state.closing {
                    return Err(error(ErrorKind::Conflict, "session is closing"));
                }
                let dropped = state.drop_queue();
                state.idle_interrupts += 1;
                let controls: Vec<_> = state
                    .compact
                    .iter()
                    .chain(state.asides.values())
                    .map(|operation| {
                        operation.cancel.cancel();
                        operation.finished.clone()
                    })
                    .collect();
                let (idle, turn) = if let Some(active) = &mut state.active {
                    active.dropped.extend(dropped);
                    active.interrupted = true;
                    active.cancel.cancel();
                    (
                        None,
                        Some((active.request.clone(), active.finished.clone())),
                    )
                } else {
                    (Some(dropped), None)
                };
                dream = live.dream_session_at(state.dream_generation);
                let dream_interrupt = dream.as_ref().map(|dream| dream.interrupting());
                (idle, controls, turn, dream_interrupt)
            };
            let settled = async {
                futures_util::future::join_all(controls.iter().map(CancellationToken::cancelled))
                    .await;
                if let Some((_, turn)) = &turn {
                    turn.cancelled().await;
                }
            };
            let outcome = match tokio::time::timeout(CONTROL_TIMEOUT, settled).await {
                Err(_) => {
                    let detail =
                        "session worker or control operation did not stop after interruption";
                    live.bus.send(
                        &Audience::Session,
                        event(
                            live.id(),
                            "",
                            "notice",
                            object(json!({"message":detail,"level":"error"})),
                            false,
                        ),
                    );
                    tracing::error!(session_id = live.id(), "{detail}");
                    let report = if let Some((request, _)) = &turn {
                        let mut state = live.state.lock().unwrap();
                        state
                            .active
                            .as_mut()
                            .filter(|active| {
                                active.request == *request && !active.interrupt_reported
                            })
                            .map(|active| {
                                active.interrupt_reported = true;
                                live.interruption_event(request, active.dropped.clone(), false)
                            })
                    } else {
                        idle.map(|ids| live.interruption_event("", ids, false))
                    };
                    if let Some(report) = report {
                        live.bus.send(&Audience::Session, report);
                        if let Some(ops) = &live.ops {
                            ops.metrics.interrupted();
                        }
                    }
                    Ok(())
                }
                Ok(()) => {
                    if let Some(dropped) = idle {
                        let mut event = event(
                            live.id(),
                            "",
                            "interrupted",
                            object(json!({"dropped_request_ids":dropped})),
                            true,
                        );
                        let _gate = live.gate.serial.lock().await;
                        let persistence = live.persist_report(&mut event).await;
                        live.bus.send(&Audience::Session, event);
                        persistence
                    } else {
                        Ok(())
                    }
                }
            };
            drop(dream_interrupt);
            live.state.lock().unwrap().idle_interrupts -= 1;
            live.ready.notify_one();
            outcome
        })
        .await
    }

    async fn subscribe_session(
        &self,
        request: SessionSubscription,
        socket: Option<crate::boundary::event::ConnectionKey>,
        cancel: CancellationToken,
    ) -> Result<(EventSubscription, crate::session::api::ActivateSubscription)> {
        projection::validate_kinds(request.kinds.as_ref())?;
        self.job(&cancel, move |core, cancel| async move {
            let (live, _gate) = core.load_locked(&request.session_id, &cancel).await?;
            let socket = socket.map(live::SocketFilter::new);
            let activate: crate::session::api::ActivateSubscription = {
                let bus = live.bus.clone();
                let socket = socket.clone();
                Box::new(move || {
                    if let Some(socket) = socket {
                        bus.subscribers.activate_socket(&socket);
                    }
                })
            };
            let (cut, agent, stream, buffer, history) = {
                let state = live.state.lock().unwrap();
                if state.closing {
                    return Err(error(ErrorKind::Conflict, "session is closing"));
                }
                let agent = projection::tools(&live, &state.settings);
                let bytes = state
                    .snapshot_bytes(request.replay)
                    .saturating_add(agent.resident_bytes());
                let buffer = live::reserve_snapshot(&core.projection_buffers, bytes)?;
                let stream = live.bus.subscribers.subscribe(
                    Filter {
                        client_id: request.client_id,
                        kinds: request.kinds,
                        socket,
                    },
                    cancel.clone(),
                )?;
                let history = if request.replay {
                    state.history.pin(state.tip.as_deref())
                } else {
                    None
                };
                let cut = if request.replay {
                    projection::Snapshot::capture_replay(&state, &cancel)?
                } else {
                    projection::Snapshot::capture_read(&state)
                };
                (cut, agent, stream, buffer, history)
            };
            drop(_gate);
            let session_id = live.id().to_owned();
            let id = session_id.clone();
            let replay = request.replay;
            let (events, buffer) = core
                .read_projection
                .reserve(&cancel)?
                .run(&cancel, move |token| {
                    let _history = history;
                    let events = cut.checked_initial(&id, &agent, replay, token)?;
                    Ok((events, buffer))
                })
                .await?;
            if cancel.is_cancelled() {
                return Err(error(ErrorKind::Cancelled, "subscription cancelled"));
            }
            let projection_core = core.clone();
            let projection_cancel = cancel.clone();
            use futures_util::{StreamExt, future::ready};
            let stream = stream.then(move |item| {
                let core = projection_core.clone();
                let cancel = projection_cancel.clone();
                async move {
                    match item? {
                        Delivery::Event(event) => Ok(event),
                        Delivery::Refresh(refresh) => {
                            let captured = refresh.clone();
                            let projection = core.clone();
                            let frame = refresh
                                .frame
                                .get_or_try_init(|| async {
                                    let permit = core.read_projection.reserve(&cancel)?;
                                    permit
                                        .run(&cancel, move |token| {
                                            captured
                                                .snapshot
                                                .materialize_refresh(
                                                    &captured.event,
                                                    &captured.agent,
                                                    &projection.read_projection,
                                                    token,
                                                )
                                                .map(Arc::new)
                                        })
                                        .await
                                })
                                .await?
                                .clone();
                            core.project(&cancel, move || frame.event.clone()).await
                        }
                    }
                }
            });
            let mut replayed = events
                .iter()
                .find(|event| event.kind == "sync_session")
                .map(projection::replayed_facts)
                .unwrap_or_default();
            let stream = stream.filter_map(move |item| {
                if let Ok(event) = &item {
                    if matches!(
                        event.kind.as_str(),
                        "sync_session" | "session_history_refreshed"
                    ) {
                        replayed = projection::replayed_facts(event);
                    } else if event
                        .uuid
                        .as_ref()
                        .is_some_and(|uuid| replayed.contains(uuid))
                    {
                        return ready(None);
                    }
                }
                ready(Some(item))
            });
            Ok((
                EventSubscription {
                    session_id,
                    events: Box::pin(
                        async_stream::stream! {
                            let _buffer = buffer;
                            for event in events {
                                yield Ok(event);
                            }
                        }
                        .chain(stream),
                    ),
                },
                activate,
            ))
        })
        .await
    }
}

async fn validate_media(
    live: &Live,
    message: &InboundMessage,
    cancel: &CancellationToken,
) -> Result<()> {
    for media in &message.media {
        let valid_id = media.id.len() == 64
            && media
                .id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !valid_id {
            return Err(invalid("invalid media reference"));
        }
        const SUPPORTED_IMAGE_MIMES: [&str; 4] =
            ["image/gif", "image/jpeg", "image/png", "image/webp"];
        if !SUPPORTED_IMAGE_MIMES.contains(&media.mime.as_str()) {
            return Err(invalid(format!(
                "unsupported media reference mime {:?} for id={:?} (supported: {:?})",
                media.mime, media.id, SUPPORTED_IMAGE_MIMES,
            )));
        }
        for (field, value, maximum) in [
            ("width", media.width, i64::from(u32::MAX)),
            ("height", media.height, i64::from(u32::MAX)),
            ("bytes", media.bytes, (1_i64 << 53) - 1),
        ] {
            if !(0..=maximum).contains(&value) {
                return Err(invalid(format!(
                    "media reference {field} must be in 0..{maximum}"
                )));
            }
        }
        if !live.files.media_exists(&media.id, cancel).await? {
            return Err(invalid(format!(
                "media reference not found in session '{}': id='{}' (upload the media object before referencing it)",
                live.id(),
                media.id,
            )));
        }
    }
    Ok(())
}

impl Core {
    async fn answer(
        self: &Arc<Self>,
        message: InboundMessage,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let live = if let Some(live) = self.live(&message.context.session_id) {
            live
        } else {
            let (live, _) = self
                .load_locked(&message.context.session_id, cancel)
                .await?;
            live
        };
        let tool_call_id = message.tool_call_id.clone().unwrap_or_default();
        validate_media(&live, &message, cancel).await?;
        let claim = {
            let mut state = live.state.lock().unwrap();
            state.check_request_id(&message.context.request_id)?;
            if !state.asks.contains(&tool_call_id) {
                return Err(inactive_feedback());
            }
            state.require_open()?;
            InputClaim::register(&live.state, &mut state, &message.context.request_id)
        };
        let control = live.control.lock().unwrap().clone();
        let request_id = message.context.request_id.clone();
        let origin = message.origin_session_id.clone();
        let sender = message.sender.or(Some(if origin.is_some() {
            MessageSender::Agent
        } else {
            MessageSender::User
        }));
        let mut delivered = || {
            live.bus.send(
                &Audience::Session,
                event(live.id(), &request_id, "delivered", Document::new(), false),
            );
            self.audit_feedback(live.id(), tool_call_id.clone(), origin.clone(), sender);
        };
        let answer = FeedbackAnswer {
            context: RequestContext {
                session_id: live.id().into(),
                ..message.context
            },
            tool_call_id: tool_call_id.clone(),
            content: message.content,
            origin_session_id: message.origin_session_id,
        };
        let result = if let Some(native) = &control.native {
            native::answer(native, answer, delivered, cancel)
        } else if let Some(feedback) = &self.bridges.feedback {
            feedback
                .answer(control.port, answer, &mut delivered, cancel)
                .await
        } else {
            control
                .port
                .answer(answer, cancel)
                .await
                .map(|()| delivered())
        };
        result.map_err(|err| {
            if err.kind == ErrorKind::InvalidInput
                && err.detail.starts_with("feedback_waiter_inactive:")
            {
                inactive_feedback()
            } else {
                err
            }
        })?;
        drop(claim);
        let _gate = live.gate.serial.lock().await;
        if self
            .live(live.id())
            .is_none_or(|current| !Arc::ptr_eq(&current, &live))
            || live.state.lock().unwrap().closing
        {
            return Ok(());
        }
        let mut meta = (*live.state.lock().unwrap().meta).clone();
        meta.insert("last_interaction".into(), now().into());
        if let Err(err) = live.save(meta).await {
            tracing::error!(session_id=live.id(), %err, "feedback was delivered but metadata save failed");
        }
        Ok(())
    }
}

impl Sessions {
    async fn session_resources(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<SessionResources> {
        if let Some(live) = self.core.live(session_id) {
            let workspace = live.state.lock().unwrap().settings.workspace.clone();
            return Ok(SessionResources {
                session_id: live.id().into(),
                workspace,
                files: live.files.clone(),
            });
        }
        let found = self.core.resolved_live(session_id, cancel).await?;
        let files = found.store.files(&found.entry, cancel).await?;
        let metadata = found
            .store
            .metadata(&found.entry, cancel)
            .await?
            .unwrap_or_default();
        Ok(SessionResources {
            session_id: found.entry.id,
            workspace: str_field(&metadata, "workspace").map(Into::into),
            files,
        })
    }
}

impl Sessions {
    async fn wake_state(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<WakeSessionState> {
        if let Some(live) = self.core.live(session_id) {
            return Ok(live.wake_state());
        }
        let Some(found) = self.core.resolve(session_id, cancel).await? else {
            return Ok(WakeSessionState::Missing);
        };
        if found.entry.area == StorageArea::Archived {
            return Ok(WakeSessionState::Archived);
        }
        match self.core.live(&found.entry.id) {
            Some(live) => Ok(live.wake_state()),
            None => Ok(WakeSessionState::Live {
                will_run_again: false,
            }),
        }
    }

    async fn deliver_wake(&self, wake: WakeDelivery, cancel: &CancellationToken) -> Result<()> {
        use crate::services::WakeService;
        let receipt = self
            .post_message(
                InboundMessage {
                    context: RequestContext {
                        session_id: wake.session_id,
                        request_id: wake.request_id,
                        client_id: None,
                    },
                    content: wake.content,
                    media: Vec::new(),
                    tool_call_id: None,
                    origin_session_id: wake.origin_session_id,
                    sender: Some(MessageSender::Wake),
                },
                cancel,
                WakeService::expects_done_receipt(),
            )
            .await?;
        if let Some(receipt) = receipt {
            WakeService::install_done_receipt(receipt);
        }
        Ok(())
    }
}

impl Sessions {
    pub(crate) async fn stop_sessions(&self) -> Result<Option<crate::boundary::GatewayError>> {
        use futures_util::{FutureExt, StreamExt};
        let mut incomplete = self.core.shutdown.lock().await;
        if let Some(detail) = incomplete.as_ref() {
            return Err(error(ErrorKind::Internal, detail.clone()));
        }
        {
            let _admission = self.core.admission.lock().unwrap();
            self.core.stop.cancel();
            self.core.jobs.close();
        }
        self.core.list.close();
        self.core.jobs.wait().await;
        let sessions: Vec<_> = self.core.live.lock().unwrap().values().cloned().collect();
        let mut closing = futures_util::stream::iter(sessions.into_iter().map(|live| async move {
            let closed = std::panic::AssertUnwindSafe(live.close(true))
                .catch_unwind()
                .await;
            (live, closed)
        }))
        .buffer_unordered(16);
        let mut warning = None;
        while let Some((live, closed)) = closing.next().await {
            match closed {
                Ok(closed) => {
                    self.core.live.lock().unwrap().remove(live.id());
                    if let Err(err) = closed {
                        warning.get_or_insert(err);
                    }
                }
                Err(_) => {
                    let detail = format!(
                        "session {} shutdown panicked before confirming cleanup",
                        live.id()
                    );
                    tracing::error!(session_id = live.id(), "{detail}");
                    incomplete.get_or_insert(detail);
                }
            }
        }
        match incomplete.as_ref() {
            Some(detail) => Err(error(ErrorKind::Internal, detail.clone())),
            None => Ok(warning),
        }
    }
}

#[async_trait]
impl SessionPort for Sessions {
    async fn post(&self, message: InboundMessage, cancel: &CancellationToken) -> Result<()> {
        self.post_message(message, cancel, false).await.map(drop)
    }
    async fn interrupt(&self, session_id: &str, cancel: &CancellationToken) -> Result<()> {
        self.interrupt_session(session_id, cancel).await
    }
    async fn subscribe(
        &self,
        request: SessionSubscription,
        cancel: CancellationToken,
    ) -> Result<EventSubscription> {
        self.subscribe_session(request, None, cancel)
            .await
            .map(|(subscription, _)| subscription)
    }
}

#[async_trait]
impl SessionAccess for Sessions {
    async fn resources(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<SessionResources> {
        self.session_resources(session_id, cancel).await
    }
}

#[async_trait]
impl WakeSessions for Sessions {
    async fn state(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<WakeSessionState> {
        self.wake_state(session_id, cancel).await
    }
    async fn deliver(&self, wake: WakeDelivery, cancel: &CancellationToken) -> Result<()> {
        self.deliver_wake(wake, cancel).await
    }
}

#[async_trait]
impl Shutdown for Sessions {
    async fn shutdown(&self) -> Result<()> {
        self.stop_sessions().await?.map_or(Ok(()), Err)
    }
}
