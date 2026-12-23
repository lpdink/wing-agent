//! Session coordination over the gateway's storage, agent, and service ports.

mod bridges;
mod history;
mod live;
mod metadata;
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
    agent::{AgentSession, FeedbackAnswer},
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
    history::{History, ObservedLog},
    live::{Delivery, Filter, InputClaim, ListHub, Live, State, event},
    metadata::{
        new_id, now, object, put, str_field, template_settings, title_line, valid_id,
        validate_request_id,
    },
};

pub use bridges::{FeedbackDelivery, SessionBridges};

pub struct Sessions {
    core: Arc<Core>,
}

struct Core {
    deps: SessionDependencies,
    bridges: SessionBridges,
    live: Mutex<HashMap<String, Arc<Live>>>,
    gates: Mutex<HashMap<String, Arc<Gate>>>,
    list: Arc<ListHub>,
    stop: CancellationToken,
    jobs: TaskTracker,
    admission: Mutex<()>,
    shutdown: tokio::sync::Mutex<()>,
    requests: Arc<Semaphore>,
    controls: Arc<Semaphore>,
    projection: Arc<Semaphore>,
}

struct Gate {
    serial: Arc<tokio::sync::Mutex<()>>,
    requests: Semaphore,
    volatile_fence: Mutex<Option<StorageGeneration>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StorageGeneration {
    backend: &'static str,
    number: u64,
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

pub fn new(deps: SessionDependencies) -> Result<Arc<Sessions>> {
    new_with_bridges(deps, SessionBridges::default())
}

pub fn new_with_bridges(
    deps: SessionDependencies,
    bridges: SessionBridges,
) -> Result<Arc<Sessions>> {
    Ok(Arc::new(Sessions {
        core: Arc::new(Core {
            deps,
            bridges,
            live: Mutex::default(),
            gates: Mutex::default(),
            list: Arc::default(),
            stop: CancellationToken::new(),
            jobs: TaskTracker::new(),
            admission: Mutex::new(()),
            shutdown: Default::default(),
            requests: Arc::new(Semaphore::new(256)),
            controls: Arc::new(Semaphore::new(64)),
            projection: Arc::new(Semaphore::new(2)),
        }),
    }))
}

fn error(kind: ErrorKind, detail: impl Into<String>) -> GatewayError {
    GatewayError::new(kind, detail)
}
fn invalid(detail: impl Into<String>) -> GatewayError {
    error(ErrorKind::InvalidInput, detail)
}
fn inactive_feedback() -> GatewayError {
    let mut err = invalid("feedback_waiter_inactive: no active waiter for this tool call");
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
            core.jobs.spawn(async move {
                let _permit = permit;
                operation(worker, cancel).await
            })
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
                Arc::strong_count(gate) > 1 || gate.volatile_fence.lock().unwrap().is_some()
            });
        }
        let gate = Arc::new(Gate {
            serial: Arc::default(),
            requests: Semaphore::new(16),
            volatile_fence: Mutex::default(),
        });
        gates.insert(id.into(), gate.clone());
        gate
    }

    async fn resolve(&self, id: &str, cancel: &CancellationToken) -> Result<Option<Resolved>> {
        if !valid_id(id) {
            return Ok(None);
        }
        let mut archived = None;
        for (backend, store) in self.stores() {
            if let Some(entry) = store.resolve(id, cancel).await? {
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
        &self,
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
        let live = self.open(resolved, meta, gate, false, cancel).await?;
        Ok((live, guard))
    }

    async fn open(
        &self,
        resolved: Resolved,
        mut meta: Document,
        gate: Arc<Gate>,
        creating: bool,
        cancel: &CancellationToken,
    ) -> Result<Arc<Live>> {
        if *gate.volatile_fence.lock().unwrap() == Some(resolved.generation()) {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session recovery marker could not be saved",
            ));
        }
        let id = resolved.entry.id.clone();
        let config = self.deps.config.snapshot()?;
        let (template, settings) = template_settings(
            &*config,
            str_field(&meta, "template_name"),
            &meta,
            !creating,
        )?;
        if creating && !meta.contains_key("creation") {
            put(&mut meta, "template_name", template.clone().into());
            let mut creation = object(json!({"created_at": now(),"template_name":template,
                "workspace":meta.get("workspace"),"model_id":settings.model.model_id}));
            creation.retain(|_, value| !value.is_null());
            meta.insert("creation".into(), Value::Object(creation));
        }
        let raw_log = resolved.store.open_log(&resolved.entry, cancel).await?;
        let files = resolved.store.files(&resolved.entry, cancel).await?;
        let (history, tip) = History::load(&*raw_log, cancel.child_token()).await?;
        let mut state = State::new(meta.clone(), settings.clone(), history, tip);
        ObservedLog::recover(&*raw_log, &mut state, cancel).await?;
        if state.tip.is_some() {
            let (history, tip) = (state.history.clone(), state.tip.clone());
            state.stats = self
                .project(cancel, move || projection::cold_stats(&history, tip))
                .await?;
        }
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
        });
        let (wake_tx, wake_rx) = mpsc::channel(32);
        let bus = Live::bus(state.clone(), self.list.clone(), id.clone(), wake_tx);
        let agent = self
            .deps
            .agents
            .open(
                AgentSession {
                    session_id: id.clone(),
                    settings,
                    history: log.clone(),
                    files: files.clone(),
                    events: bus.clone(),
                    memory: self.deps.memory.clone(),
                },
                cancel,
            )
            .await?;
        let control = agent.control();
        let live = Arc::new(Live {
            stored: resolved,
            state,
            log,
            files,
            control: bus.install_control(control),
            agent: tokio::sync::Mutex::new(Some(agent)),
            gate,
            bus,
            stop: self.stop.child_token(),
            ready: Notify::new(),
            settled: watch::channel(0).0,
            worker: Mutex::default(),
            wake_worker: Mutex::default(),
            wake_stop: CancellationToken::new(),
            wake_abort: CancellationToken::new(),
            ops: self.bridges.ops.clone(),
        });
        if creating {
            if cancel.is_cancelled() || self.stop.is_cancelled() {
                live.close().await?;
                return Err(error(ErrorKind::Cancelled, "session creation cancelled"));
            }
            if let Err(err) = live.save(meta.clone()).await {
                if let Err(close) = live.close().await {
                    tracing::error!(session_id=id, %close, "failed to close uncommitted session");
                }
                return Err(err);
            }
            self.record_creation(&id, &meta).await;
        } else if let Some(ops) = &self.bridges.ops {
            ops.metrics.session_hydrated();
        }
        self.live.lock().unwrap().insert(id, live.clone());
        *live.worker.lock().unwrap() = Some(tokio::spawn(live.clone().run()));
        *live.wake_worker.lock().unwrap() = Some(tokio::spawn(
            live.clone().run_wake(self.deps.wake.clone(), wake_rx),
        ));
        live.notify_list();
        Ok(live)
    }

    async fn create(
        &self,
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
            let (live, _guard) = self.load_locked(&found.entry.id, cancel).await?;
            self.adopt(&live, request, cancel).await?;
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
            .ok_or_else(|| invalid("unknown session storage backend"))?;
        config.template(request.template_name.as_deref())?;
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
        let entry = store.claim(&id, cancel).await?;
        let gate = self.gate(&entry.id);
        let guard = gate.lock(cancel).await?;
        if let Some(found) = self.resolve(&entry.id, cancel).await? {
            drop(guard);
            if found.entry.area == StorageArea::Archived {
                return Err(archived(&found.entry.id));
            }
            let (live, _guard) = self.load_locked(&found.entry.id, cancel).await?;
            self.adopt(&live, request, cancel).await?;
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
            cancel,
        )
        .await
    }

    async fn adopt(
        &self,
        live: &Live,
        request: CreateSession,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mut meta = (*live.state.lock().unwrap().meta).clone();
        let (_, changed) = metadata::apply_tags(live.id(), &mut meta, request.tags, Vec::new())?;
        if let Some(agent) = request.agent {
            let config = self.deps.config.snapshot()?;
            metadata::overrides(&*config, &mut meta, agent, false)?;
            self.configure(live, meta, false, cancel).await?;
        } else if changed {
            live.save(meta).await?;
        }
        Ok(())
    }

    async fn configure(
        &self,
        live: &Live,
        meta: Document,
        template_switch: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        live.state.lock().unwrap().require_open()?;
        let mut agent = live
            .agent
            .try_lock()
            .map_err(|_| error(ErrorKind::Conflict, "session agent is in use"))?;
        {
            let state = live.state.lock().unwrap();
            if state.active.is_some() || state.compact.is_some() || state.aside.is_some() {
                return Err(error(ErrorKind::Conflict, "session agent is in use"));
            }
        }
        let agent = agent
            .as_mut()
            .ok_or_else(|| error(ErrorKind::Conflict, "session agent closed"))?;
        let config = self.deps.config.snapshot()?;
        let (_, settings) = template_settings(
            &*config,
            str_field(&meta, "template_name"),
            &meta,
            !template_switch,
        )?;
        let previous = live.state.lock().unwrap().settings.clone();
        agent.configure(settings.clone(), cancel).await?;
        if let Err(err) = live.save(meta).await {
            if let Err(rollback) = agent.configure(previous, &CancellationToken::new()).await {
                live.state.lock().unwrap().fenced = true;
                tracing::error!(session_id=live.id(), %rollback, "session configuration rollback failed");
            }
            return Err(err);
        }
        live.state.lock().unwrap().settings = settings;
        *live.control.lock().unwrap() = agent.control();
        live.notify_list();
        Ok(())
    }

    async fn normalize_message(&self, message: &mut InboundMessage) -> Result<()> {
        if let Some(command) = message.content.strip_prefix('/') {
            let command = command.trim_start_matches('/').trim();
            if !command.is_empty() {
                let (name, arguments) = command
                    .split_once(char::is_whitespace)
                    .unwrap_or((command, ""));
                let arguments = arguments.trim_start();
                let expanded = if let Some(config) = &self.bridges.config {
                    config.expand_prompt(name.into(), arguments.into()).await?
                } else {
                    self.deps.config.snapshot()?.expand_prompt(name, arguments)
                };
                if let Some(text) = expanded {
                    message.content = text;
                }
            }
        }
        if message.tool_call_id.is_none()
            && message.content.trim().is_empty()
            && message.media.is_empty()
        {
            return Err(invalid("empty message"));
        }
        Ok(())
    }

    async fn project<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(error(ErrorKind::Cancelled, "projection cancelled")),
            p = self.projection.clone().acquire_owned() => p.map_err(|_| error(ErrorKind::Unavailable, "projection closed"))?,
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
    ) -> Result<()> {
        validate_request_id(&message.context.request_id)?;
        if let Some(origin) = &message.origin_session_id
            && (!valid_id(origin) || origin.contains(['\u{85}', '\u{2028}', '\u{2029}']))
        {
            return Err(invalid("invalid origin_session_id"));
        }
        self.admit(
            cancel,
            message.tool_call_id.is_some(),
            move |core, cancel| async move {
                core.normalize_message(&mut message).await?;
                if message.tool_call_id.is_some() {
                    return core.answer(message, &cancel).await;
                }
                let (live, _guard) = core
                    .load_locked(&message.context.session_id, &cancel)
                    .await?;
                message.context.session_id = live.id().into();
                if message.sender.is_none() {
                    message.sender = Some(if message.origin_session_id.is_some() {
                        MessageSender::Agent
                    } else {
                        MessageSender::User
                    });
                }
                let (original, _claim) = {
                    let mut state = live.state.lock().unwrap();
                    state.preflight(&message)?;
                    let claim = InputClaim::register(&live.state,&mut state,&message.context.request_id);
                    (state.meta.clone(),claim)
                };
                let mut meta = (*original).clone();
                validate_media(&live, &message, &cancel).await?;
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
                        let queued = state.enqueue(message);
                        state.touched = std::time::Instant::now();
                        live.bus.send(
                            &Audience::Session,
                            event(live.id(), &request_id, "user_message_queued", queued, false),
                        );
                    })
                };
                if let Err(err) = admitted {
                    if let Err(rollback) = live.save((*original).clone()).await {
                        tracing::error!(session_id=live.id(), %rollback, "metadata rollback failed after admission was fenced");
                    }
                    return Err(err);
                }
                live.ready.notify_one();
                Ok(())
            },
        )
        .await
    }

    async fn interrupt_session(&self, session_id: &str, cancel: &CancellationToken) -> Result<()> {
        let id = session_id.to_owned();
        self.admit(cancel, true, move |core, cancel| async move {
            let live = core.require_live(&id, &cancel).await?;
            let mut settled = live.settled.subscribe();
            let active = {
                let mut state = live.state.lock().unwrap();
                if state.closing {
                    return Err(error(ErrorKind::Conflict, "session is closing"));
                }
                let dropped = state.drop_queue();
                if let Some(token) = &state.compact {
                    token.cancel();
                }
                if let Some(token) = &state.aside {
                    token.cancel();
                }
                if let Some(active) = &mut state.active {
                    active.dropped.extend(dropped);
                    active.interrupted = true;
                    active.cancel.cancel();
                    None
                } else {
                    state.idle_interrupts += 1;
                    Some(dropped)
                }
            };
            if let Some(dropped) = active {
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
                live.state.lock().unwrap().idle_interrupts -= 1;
                live.ready.notify_one();
                persistence?;
            } else if tokio::time::timeout(std::time::Duration::from_secs(18), settled.changed())
                .await
                .is_err()
            {
                let detail = "session worker did not stop after interruption";
                live.bus.send(
                    &Audience::Session,
                    event(
                        live.id(),
                        "",
                        "notice",
                        object(json!({"message":detail})),
                        false,
                    ),
                );
                return Err(error(ErrorKind::TimedOut, detail));
            }
            Ok(())
        })
        .await
    }

    async fn subscribe_session(
        &self,
        request: SessionSubscription,
        cancel: CancellationToken,
    ) -> Result<EventSubscription> {
        projection::validate_kinds(request.kinds.as_ref())?;
        self.job(&cancel, move |core, cancel| async move {
            let (live, _gate) = core.load_locked(&request.session_id, &cancel).await?;
            let (cut, stream) = {
                let state = live.state.lock().unwrap();
                if state.closing {
                    return Err(error(ErrorKind::Conflict, "session is closing"));
                }
                if request.replay && state.snapshot_overflow {
                    return Err(error(
                        ErrorKind::Overloaded,
                        "live session snapshot is too large",
                    ));
                }
                let stream = live.bus.subscribers.subscribe(
                    Filter {
                        client_id: request.client_id,
                        kinds: request.kinds,
                    },
                    cancel.clone(),
                )?;
                (projection::Snapshot::capture(&state), stream)
            };
            drop(_gate);
            let session_id = live.id().to_owned();
            let tools = projection::tools(&live, &cut.settings);
            let id = session_id.clone();
            let replay = request.replay;
            let events = core
                .project(&cancel, move || cut.initial(&id, tools, replay))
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
                            refresh
                                .frame
                                .get_or_try_init(|| {
                                    core.project(&cancel, move || {
                                        let id = captured
                                            .event
                                            .session_id
                                            .as_deref()
                                            .unwrap_or_default();
                                        let mut snapshot = captured
                                            .snapshot
                                            .initial(id, captured.tools.clone(), true)
                                            .remove(0);
                                        snapshot.kind.clone_from(&captured.event.kind);
                                        snapshot.request_id.clone_from(&captured.event.request_id);
                                        snapshot.created_at = captured.event.created_at;
                                        snapshot
                                    })
                                })
                                .await
                                .cloned()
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
            Ok(EventSubscription {
                session_id,
                events: Box::pin(
                    futures_util::stream::iter(events.into_iter().map(Ok)).chain(stream),
                ),
            })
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
        if !valid_id
            || !matches!(
                media.mime.as_str(),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            )
        {
            return Err(invalid("invalid media reference"));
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
            return Err(invalid("media object not found in this session"));
        }
    }
    Ok(())
}

impl Core {
    async fn answer(&self, message: InboundMessage, cancel: &CancellationToken) -> Result<()> {
        let live = if let Some(live) = self.live(&message.context.session_id) {
            live
        } else {
            let (live, _) = self
                .load_locked(&message.context.session_id, cancel)
                .await?;
            live
        };
        let tool_call_id = message.tool_call_id.clone().unwrap_or_default();
        {
            let state = live.state.lock().unwrap();
            if !state.asks.contains(&tool_call_id) {
                return Err(inactive_feedback());
            }
            state.require_open()?;
            state.check_request_id(&message.context.request_id)?;
        }
        validate_media(&live, &message, cancel).await?;
        let claim = {
            let mut state = live.state.lock().unwrap();
            if !state.asks.contains(&tool_call_id) {
                return Err(inactive_feedback());
            }
            state.require_open()?;
            state.check_request_id(&message.context.request_id)?;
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
            )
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
        let result = if let Some(feedback) = &self.bridges.feedback {
            feedback
                .answer(control, answer, &mut delivered, cancel)
                .await
        } else {
            control.answer(answer, cancel).await.map(|()| delivered())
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
        self.audit_feedback(live.id(), tool_call_id, origin, sender);
        let _gate = live.gate.serial.lock().await;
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
        fn active(live: &Live) -> WakeSessionState {
            let state = live.state.lock().unwrap();
            WakeSessionState::Live {
                will_run_again: !state.closing
                    && !state.fenced
                    && (state.active.is_some()
                        || !state.queue.is_empty()
                        || !state.asks.is_empty()),
            }
        }
        if let Some(live) = self.core.live(session_id) {
            return Ok(active(&live));
        }
        Ok(match self.core.resolve(session_id, cancel).await? {
            None => WakeSessionState::Missing,
            Some(found) if found.entry.area == StorageArea::Archived => WakeSessionState::Archived,
            Some(found) => self.core.live(&found.entry.id).map_or(
                WakeSessionState::Live {
                    will_run_again: false,
                },
                |live| active(&live),
            ),
        })
    }

    async fn deliver_wake(&self, wake: WakeDelivery, cancel: &CancellationToken) -> Result<()> {
        self.post(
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
        )
        .await
    }
}

impl Sessions {
    async fn stop_sessions(&self) -> Result<()> {
        let _guard = self.core.shutdown.lock().await;
        {
            let _admission = self.core.admission.lock().unwrap();
            self.core.stop.cancel();
            self.core.jobs.close();
        }
        self.core.list.close();
        self.core.jobs.wait().await;
        let sessions: Vec<_> = self
            .core
            .live
            .lock()
            .unwrap()
            .drain()
            .map(|(_, live)| live)
            .collect();
        use futures_util::StreamExt;
        let mut closing = futures_util::stream::iter(sessions.into_iter().map(|live| async move {
            let close = live.close().await;
            let flush = operations::flush(&live).await;
            close.and(flush)
        }))
        .buffer_unordered(16);
        let mut result = Ok(());
        while let Some(closed) = closing.next().await {
            result = result.and(closed);
        }
        result
    }
}

#[async_trait]
impl SessionPort for Sessions {
    async fn post(&self, message: InboundMessage, cancel: &CancellationToken) -> Result<()> {
        self.post_message(message, cancel).await
    }
    async fn interrupt(&self, session_id: &str, cancel: &CancellationToken) -> Result<()> {
        self.interrupt_session(session_id, cancel).await
    }
    async fn subscribe(
        &self,
        request: SessionSubscription,
        cancel: CancellationToken,
    ) -> Result<EventSubscription> {
        self.subscribe_session(request, cancel).await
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
        self.stop_sessions().await
    }
}
