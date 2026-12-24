pub(super) mod configuration;
mod fork;
mod rewind;

pub(super) use configuration::{
    Change as SettingsChange, recover_tool_settings, track_tool_reminders,
};

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use crate::provider::token_count::valid_receipt;
use crate::storage::MoveDirection;
use async_trait::async_trait;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::Instrument;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    agent::{Agent, AgentSession, AgentSettings, AsideRequest},
    config::{ConfigSnapshot, ProviderConfig},
    event::{Audience, ConnectionKey, ConnectionRegistry, EventSubscription},
    message::RequestContext,
    services::SessionMaintenance,
    session::{SessionStatus, SessionSubscription},
    storage::{ArchiveBudget, HistoryLog, MediaRef, StorageArea, StoredSession, StoredSummary},
};
use crate::session::api::{
    ActivateSubscription, CreateSession, SessionHttp, SessionIdentity, SessionListChange,
    SessionListFilter, SessionListRow, SessionListWatch, SessionStatusView, SessionUpdate,
};
use crate::session::http::budget::{JsonBudget, MAX_SNAPSHOT_BYTES};

use super::{
    Core, ForkOpening, Gate, Live, PendingMove, Resolved, Sessions, error,
    history::{self, ObservedLog},
    invalid,
    live::{ControlOperation, State, changed, event},
    metadata::{self, new_id, now, object, put, str_field},
    missing,
    projection::{self, Snapshot},
};

#[async_trait]
impl SessionHttp for Sessions {
    async fn subscribe_socket(
        &self,
        request: SessionSubscription,
        key: ConnectionKey,
        cancel: CancellationToken,
    ) -> Result<(EventSubscription, ActivateSubscription)> {
        self.subscribe_session(request, Some(key), cancel).await
    }

    async fn aside_socket(
        &self,
        context: RequestContext,
        content: String,
        cancel: CancellationToken,
        connections: Arc<dyn ConnectionRegistry>,
    ) -> Result<Document> {
        self.job(&cancel, move |core, cancel| async move {
            core.aside(context, content, &cancel, Some(connections))
                .await
        })
        .await
    }

    async fn create(
        &self,
        request: CreateSession,
        cancel: &CancellationToken,
    ) -> Result<SessionIdentity> {
        self.job(cancel, move |core, cancel| async move {
            let backend = request.backend.clone();
            let live = core.create(request, &cancel).await.map_err(|mut err| {
                if directory_unavailable(&err) {
                    err.kind = ErrorKind::Internal;
                } else if err.kind == ErrorKind::InvalidInput
                    && err.detail == "unknown session storage backend"
                    && let Some(backend) = backend
                {
                    err.detail = format!(
                        "Unknown storage backend '{backend}'. Available: ['file', 'memory']"
                    );
                }
                err
            })?;
            Ok(projection::identity(&live))
        })
        .await
    }

    async fn resume(
        &self,
        session_id: &str,
        agent: Option<crate::boundary::config::AgentOverrides>,
        cancel: &CancellationToken,
    ) -> Result<SessionIdentity> {
        let id = session_id.to_owned();
        self.job(cancel, move |core, cancel| async move {
            let (live, gate) = core.load_locked(&id, &cancel).await?;
            if let Some(agent) = agent {
                core.adopt_settings(&live, gate, Vec::new(), agent, &cancel)
                    .await?;
            }
            Ok(projection::identity(&live))
        })
        .await
    }

    async fn fork(
        &self,
        source: &str,
        target: &str,
        cancel: &CancellationToken,
    ) -> Result<(String, Option<String>)> {
        let (source, target) = (source.to_owned(), target.to_owned());
        self.job(cancel, move |core, cancel| async move {
            core.fork(&source, &target, &cancel)
                .await
                .map_err(|mut err| {
                    if err.kind == ErrorKind::HistoryTooLarge {
                        err.kind = ErrorKind::Overloaded;
                    }
                    err
                })
        })
        .await
    }

    async fn canonical_session_id(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        self.canonical_live_id(session_id, cancel).await
    }

    async fn get(&self, id: &str, cancel: &CancellationToken) -> Result<Document> {
        self.session_history(id, cancel).await
    }

    async fn info(&self, id: &str, cancel: &CancellationToken) -> Result<Document> {
        self.session_info(id, cancel).await
    }

    async fn status(&self, id: &str, cancel: &CancellationToken) -> Result<SessionStatusView> {
        self.session_status(id, cancel).await
    }

    async fn branches(&self, id: &str, cancel: &CancellationToken) -> Result<Document> {
        self.session_branches(id, cancel).await
    }

    async fn cache(&self, id: &str, limit: usize, cancel: &CancellationToken) -> Result<Document> {
        self.cache_report(id, limit, cancel).await
    }

    async fn list(
        &self,
        filter: SessionListFilter,
        cancel: &CancellationToken,
    ) -> Result<Vec<SessionListRow>> {
        self.core.list(filter, cancel).await
    }

    fn list_configuration_current(&self) -> Result<bool> {
        let config = &self.core.deps.config;
        Ok(config.snapshot()?.generation_id() == config.latest_snapshot()?.generation_id())
    }

    async fn watch_list(&self, cancel: CancellationToken) -> Result<SessionListWatch> {
        self.start_list_watch(cancel).await
    }

    async fn list_row(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<SessionListRow>> {
        self.read_list_row(id, cancel).await
    }

    async fn list_archived(&self, cancel: &CancellationToken) -> Result<Vec<Document>> {
        self.archive_rows(cancel).await
    }

    async fn update(
        &self,
        context: RequestContext,
        update: SessionUpdate,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.job(cancel, move |core, cancel| async move {
            let live = core.require_live(&context.session_id, &cancel).await?;
            let gate = live.gate.lock(&cancel).await?;
            core.update(&live, gate, context, update, &cancel).await
        })
        .await
    }

    async fn tag(
        &self,
        id: &str,
        add: Vec<String>,
        remove: Vec<String>,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        let id = id.to_owned();
        self.job(cancel, move |core, cancel| async move {
            let found = core.lifecycle_live(&id, &cancel).await?;
            let gate = core.gate(&found.entry.id);
            let guard = gate.lock(&cancel).await?;
            let found = core.lifecycle_live(&found.entry.id, &cancel).await?;
            if let Some(live) = core.live(&found.entry.id) {
                let tags_reserved = live.state.lock().unwrap().settings_change_tags;
                let _guard = if tags_reserved {
                    core.wait_for_settings_slot(&live, guard, &cancel).await?
                } else {
                    guard
                };
                let mut meta = {
                    let state = live.state.lock().unwrap();
                    state.require_open()?;
                    (*state.meta).clone()
                };
                let (result, changed) = metadata::apply_tags(live.id(), &mut meta, add, remove)?;
                if changed {
                    check_cancel(&cancel)?;
                    live.save(meta).await?;
                }
                Ok(result)
            } else {
                let mut meta = found
                    .store
                    .metadata(&found.entry, &cancel)
                    .await?
                    .unwrap_or_default();
                let (result, mutated) =
                    metadata::apply_tags(&found.entry.id, &mut meta, add, remove)?;
                if mutated {
                    check_cancel(&cancel)?;
                    found.save_cold(&gate, meta, &cancel).await?;
                    changed(&core.list, &found.entry.id);
                }
                Ok(result)
            }
        })
        .await
    }

    async fn release(&self, id: &str, cancel: &CancellationToken) -> Result<(bool, String)> {
        let id = id.to_owned();
        self.job(cancel, move |core, cancel| async move {
            let found = core.lifecycle_live(&id, &cancel).await?;
            let gate = core.gate(&found.entry.id);
            let mut guard = gate.lock(&cancel).await?;
            if let Some(live) = core.live(&found.entry.id) {
                let finishing = {
                    let state = live.state.lock().unwrap();
                    state.active.as_ref().filter(|active| active.finishing
                        && state.queue.is_empty() && state.asks.is_empty()
                        && state.asides.is_empty() && !live.bus.subscribers.has_subscribers())
                        .map(|active| active.finished.clone())
                };
                if let Some(finished) = finishing {
                    drop(guard);
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => check_cancel(&cancel)?,
                        result = tokio::time::timeout(super::CONTROL_TIMEOUT, finished.cancelled()) => {
                            result.map_err(|_| error(ErrorKind::TimedOut, "session turn did not settle before release"))?;
                        }
                    }
                    guard = gate.lock(&cancel).await?;
                    if core.live(live.id()).is_none() {
                        return Ok((false, "not loaded".into()));
                    }
                }
                check_cancel(&cancel)?;
                core.evict(live, "released").await?;
                drop(guard);
                let span = crate::services::ops::session_span(&found.entry.id, None);
                span.in_scope(|| crate::ops_log!(session_evicted, found.entry.id, "released"));
                return Ok((true, "released".into()));
            }
            core.lifecycle_live(&found.entry.id, &cancel).await?;
            Ok((false, "not loaded".into()))
        })
        .await
    }

    async fn rewind(
        &self,
        context: RequestContext,
        target: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        let target = target.to_owned();
        self.job(cancel, move |core, cancel| async move {
            let live = core.require_live(&context.session_id, &cancel).await?;
            let _gate = live.gate.lock(&cancel).await?;
            core.rewind(&live, context, target, &cancel).await
        })
        .await
    }

    async fn set_archived(
        &self,
        id: &str,
        desired: bool,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        self.change_archive_state(id, desired, cancel).await
    }

    async fn compact(
        &self,
        context: RequestContext,
        instruction: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        self.job(cancel, move |core, cancel| async move {
            core.compact(context, instruction, &cancel).await
        })
        .await
    }

    async fn aside(
        &self,
        context: RequestContext,
        content: String,
        cancel: CancellationToken,
    ) -> Result<Document> {
        self.job(&cancel, move |core, cancel| async move {
            core.aside(context, content, &cancel, None).await
        })
        .await
    }
}

impl Sessions {
    async fn canonical_live_id(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        if let Some(live) = self.core.live(session_id) {
            return Ok(Some(live.id().into()));
        }
        Ok(self
            .core
            .resolve(session_id, cancel)
            .await?
            .filter(|found| found.entry.area == StorageArea::Live)
            .map(|found| found.entry.id))
    }

    async fn session_history(&self, id: &str, cancel: &CancellationToken) -> Result<Document> {
        let SessionRead {
            id,
            permit,
            snapshot,
            tools,
            buffer,
            history,
            ..
        } = self.read_snapshot(id, true, cancel).await?;
        permit
            .run(cancel, move |token| {
                let _buffer = buffer;
                let _history = history;
                snapshot.checked_get(&id, &tools, token)
            })
            .await
    }

    async fn session_info(&self, id: &str, cancel: &CancellationToken) -> Result<Document> {
        let SessionRead {
            permit,
            snapshot,
            tools,
            buffer,
            provider,
            ..
        } = self.read_snapshot(id, false, cancel).await?;
        let provider = provider?;
        let (thinking, effort) = effective_options(&snapshot.settings, &provider);
        permit
            .run(cancel, move |_| {
                let _buffer = buffer;
                Ok(snapshot.info(&tools, &provider.base_url, thinking, effort.as_deref()))
            })
            .await
    }

    async fn read_snapshot(
        &self,
        id: &str,
        replay: bool,
        cancel: &CancellationToken,
    ) -> Result<SessionRead> {
        let live = self
            .core
            .require_live(id, cancel)
            .await
            .map_err(read_owner_error)?;
        let gate = live.gate.lock(cancel).await?;
        let (mut snapshot, tools, buffer, history) = {
            let state = live.state.lock().unwrap();
            let tools = projection::tools(&live, &state.settings);
            let bytes = tools.resident_bytes().saturating_add(if replay {
                state.history.replay_bytes(state.tip.as_deref())
            } else {
                0
            });
            let buffer = super::live::reserve_snapshot(
                &self.core.projection_buffers,
                bytes.saturating_add(1024),
            )?;
            let history = replay
                .then(|| state.history.pin(state.tip.as_deref()))
                .flatten();
            (Snapshot::capture_read(&state), tools, buffer, history)
        };
        let provider = self
            .core
            .deps
            .config
            .runtime_provider(&snapshot.settings.model.provider_name);
        if self.core.native.is_some() {
            if let Ok(provider) = &provider {
                metadata::refresh_resident_model(provider, &mut snapshot.settings.model);
            }
        } else {
            let config = self.core.deps.config.snapshot()?;
            metadata::refresh_display_name(&*config, &mut snapshot.settings.model)?;
        }
        let id = live.id().to_owned();
        drop(gate);
        let permit = self.core.read_projection.reserve(cancel)?;
        Ok(SessionRead {
            id,
            permit,
            snapshot,
            tools,
            buffer,
            history,
            provider,
        })
    }

    async fn session_status(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<SessionStatusView> {
        let live = self
            .core
            .require_live(id, cancel)
            .await
            .map_err(read_owner_error)?;
        let state = live.state.lock().unwrap();
        Ok(SessionStatusView {
            session_id: live.id().into(),
            status: state.status(),
            last_turn_end: str_field(&state.meta, "last_turn_end").map(str::to_owned),
            last_turn_subtype: str_field(&state.meta, "last_turn_subtype").map(str::to_owned),
        })
    }

    async fn session_branches(&self, id: &str, cancel: &CancellationToken) -> Result<Document> {
        let live = self
            .core
            .require_live(id, cancel)
            .await
            .map_err(read_owner_error)?;
        let gate = live.gate.lock(cancel).await?;
        let snapshot = Snapshot::capture_read(&live.state.lock().unwrap());
        drop(gate);
        self.core
            .read_projection
            .reserve(cancel)?
            .run(cancel, move |token| snapshot.checked_branches(token))
            .await
    }

    async fn cache_report(
        &self,
        id: &str,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        let canonical = self.canonical_session_id(id, cancel).await?;
        let mut report = if let Some(canonical) = canonical {
            self.core
                .deps
                .cache
                .report(&canonical, limit, cancel)
                .await?
        } else {
            Document::new()
        };
        let mut summary = object(
            json!({"calls":0,"prompt_tokens":0,"cached_tokens":0,"expected_tokens":0,
            "theory_rate":null,"actual_rate":null,"provider_debt_rate":null}),
        );
        if let Some(value) = report.shift_remove("summary") {
            let Value::Object(fields) = value else {
                return Err(error(
                    ErrorKind::Internal,
                    "cache ledger returned an invalid summary",
                ));
            };
            summary.extend(fields);
        }
        report.insert("summary".into(), Value::Object(summary));
        for key in ["calls", "forks"] {
            report.entry(key.to_owned()).or_insert_with(|| json!([]));
        }
        report.insert("session_id".into(), id.into());
        Ok(report)
    }

    async fn start_list_watch(&self, cancel: CancellationToken) -> Result<SessionListWatch> {
        let changes = self.core.list.subscribe((), cancel.clone())?;
        let rows = self
            .core
            .list(SessionListFilter::default(), &cancel)
            .await?;
        Ok(SessionListWatch { rows, changes })
    }

    async fn read_list_row(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<SessionListRow>> {
        let config = self.core.deps.config.snapshot()?;
        if let Some(live) = self.core.live(id) {
            return LiveRow::capture(live)
                .read(&self.core, &*config, cancel)
                .await;
        }
        let found = match self.core.resolve(id, cancel).await {
            Ok(found) => found,
            Err(err) if directory_unavailable(&err) => return Ok(None),
            Err(err) => return Err(list_read_error(err)),
        };
        let Some(stored) = found.filter(|found| found.entry.area == StorageArea::Live) else {
            return Ok(None);
        };
        if let Some(live) = self.core.live(&stored.entry.id) {
            return LiveRow::capture(live)
                .read(&self.core, &*config, cancel)
                .await;
        }
        let summary = self.core.read_list_summary(&stored, cancel).await?;
        summary
            .map(|summary| cold_row(&*config, summary))
            .transpose()
            .map(Option::flatten)
    }

    async fn archive_rows(&self, cancel: &CancellationToken) -> Result<Vec<Document>> {
        let config = self.core.deps.config.snapshot()?;
        let buffer =
            super::live::reserve_snapshot(&self.core.projection_buffers, MAX_SNAPSHOT_BYTES)?;
        let mut budget = JsonBudget::new(MAX_SNAPSHOT_BYTES);
        let mut rows = Vec::new();
        let mut entries = Vec::new();
        if let Some(native) = &self.core.native {
            entries = native.storage.archive_entries(cancel).await?;
        } else {
            let mut summaries = self
                .core
                .deps
                .file_store
                .summaries(StorageArea::Archived, cancel.child_token())
                .await?;
            while let Some(summary) = summaries.next().await {
                let summary = summary?;
                let meta = &summary.metadata;
                let text = |key| str_field(meta, key).map(str::to_owned);
                entries.push(crate::storage::ArchiveEntry {
                    id: summary.session.id,
                    name: text("session_name")
                        .filter(|name| !name.is_empty())
                        .or(summary.first_user_message),
                    workspace: text("workspace"),
                    template_name: text("template_name"),
                    last_interaction: text("last_interaction"),
                    archived_at: text("archived_at"),
                    tags: metadata::tags(meta),
                    model_id: text("model_id"),
                    model_name: text("model_name"),
                    provider_name: text("provider_name"),
                });
            }
        }
        for entry in entries {
            let meta = object(
                json!({"model_id":entry.model_id,"model_name":entry.model_name,"provider_name":entry.provider_name}),
            );
            let (_, settings) =
                metadata::template_settings(&*config, entry.template_name.as_deref(), &meta, true)?;
            let archived_time =
                object(json!({"last_interaction": entry.last_interaction.as_ref()}));
            let row = object(json!({
                "id":entry.id, "name":entry.name, "workspace":entry.workspace, "template_name":entry.template_name,
                "last_interaction":entry.last_interaction, "archived_at":entry.archived_at, "tags":entry.tags,
                "model_id":settings.model.model_id, "model_name":settings.model.model_name,
                "provider_name":settings.model.provider_name, "model_display_name":settings.model.display_name,
            }));
            budget
                .charge(&row)
                .and_then(|()| budget.spend(1))
                .map_err(|_| list_projection_full())?;
            rows.push((metadata::sort_time(&entry.id, &archived_time), row));
        }
        self.core
            .read_projection
            .reserve(cancel)?
            .run(cancel, move |_| {
                let _buffer = buffer;
                rows.sort_by(|a, b| {
                    b.0.total_cmp(&a.0)
                        .then_with(|| str_field(&a.1, "id").cmp(&str_field(&b.1, "id")))
                });
                Ok(rows.into_iter().map(|(_, row)| row).collect())
            })
            .await
    }

    async fn change_archive_state(
        &self,
        id: &str,
        desired: bool,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        let id = id.to_owned();
        let accepted = {
            let _admission = self.core.admission.lock().unwrap();
            if self.core.archives.is_closed() {
                return Err(error(
                    ErrorKind::Unavailable,
                    "session archive service is shutting down",
                ));
            }
            self.core.archives.token()
        };
        self.job(cancel, move |core, cancel| async move {
            let _accepted = accepted;
            if !super::valid_id(&id) {
                return Err(missing());
            }
            let canonical = if core.live(&id).is_some() {
                id
            } else if let Some(entry) = core.resolve_entries(&id, &cancel).await? {
                entry.entry.id
            } else if let Some(native) = &core.native
                && let Some(receipt) = native.storage.pending_publication(&id, &cancel).await?
            {
                receipt.id().to_owned()
            } else {
                id
            };
            let gate = core.gate(&canonical);
            let _guard = gate.lock(&cancel).await?;
            core.confirm_publication_locked(&canonical, &cancel).await?;
            core.archive(&canonical, desired, None, &cancel).await
        })
        .await
    }

    pub fn invalidate_session_list(&self) {
        self.reset_list_watchers();
    }
}

struct SessionRead {
    id: String,
    permit: projection::ProjectionPermit,
    snapshot: Snapshot,
    tools: projection::AgentView,
    buffer: tokio::sync::OwnedSemaphorePermit,
    history: Option<history::HistoryPin>,
    provider: Result<Arc<ProviderConfig>>,
}

struct ConfigurationChange<'a>(&'a Live);

impl Drop for ConfigurationChange<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.compact_tool_update = false;
        state.compact_invalidated = false;
        state.replacing = false;
        state.settings_change_tags = false;
        self.0.ready.notify_one();
        self.0.settings_changed.send_replace(());
    }
}

struct LiveRow {
    live: Arc<Live>,
    settings: AgentSettings,
    status: SessionStatus,
}

impl LiveRow {
    fn capture(live: Arc<Live>) -> Self {
        let state = live.state.lock().unwrap();
        Self {
            live: live.clone(),
            settings: state.settings.clone(),
            status: state.status(),
        }
    }

    async fn read(
        self,
        core: &Core,
        config: &dyn ConfigSnapshot,
        cancel: &CancellationToken,
    ) -> Result<Option<SessionListRow>> {
        let summary = core.read_list_summary(&self.live.stored, cancel).await?;
        summary
            .map(|summary| self.project(config, summary))
            .transpose()
            .map(Option::flatten)
    }

    fn project(
        mut self,
        config: &dyn ConfigSnapshot,
        summary: StoredSummary,
    ) -> Result<Option<SessionListRow>> {
        let expected = &self.live.stored.entry;
        if expected.id != summary.session.id
            || expected.area != summary.session.area
            || expected.generation != summary.session.generation
        {
            return Err(error(
                ErrorKind::Unavailable,
                "the listed session changed storage generation",
            ));
        }
        metadata::refresh_display_name(config, &mut self.settings.model)?;
        Ok(projection::row(
            summary.session.id,
            &summary.metadata,
            &self.settings,
            self.status,
            summary.first_user_message.as_deref(),
        ))
    }
}

fn cold_row(config: &dyn ConfigSnapshot, summary: StoredSummary) -> Result<Option<SessionListRow>> {
    let meta = &summary.metadata;
    let (_, settings) =
        metadata::template_settings(config, str_field(meta, "template_name"), meta, true)?;
    Ok(projection::row(
        summary.session.id,
        meta,
        &settings,
        SessionStatus::Inactive,
        summary.first_user_message.as_deref(),
    ))
}

fn directory_unavailable(err: &GatewayError) -> bool {
    err.kind == ErrorKind::Conflict
        && matches!(
            err.detail.as_str(),
            "storage directory is occupied by a non-directory entry"
                | "storage directory is occupied by a symbolic link"
        )
}

fn read_owner_error(err: GatewayError) -> GatewayError {
    if directory_unavailable(&err) {
        missing()
    } else {
        err
    }
}

fn list_read_error(mut err: GatewayError) -> GatewayError {
    if matches!(
        err.kind,
        ErrorKind::Conflict | ErrorKind::HistoryChanged | ErrorKind::HistoryShrank
    ) {
        err.kind = ErrorKind::Unavailable;
    }
    err
}

async fn read_list_cut<T, F>(cancel: &CancellationToken, mut read: impl FnMut() -> F) -> Result<T>
where
    F: Future<Output = Result<T>> + Send,
{
    let first = read().await;
    // A concurrent metadata install can invalidate the cut while the owner remains live.
    if let Err(err) = &first
        && matches!(err.kind, ErrorKind::Conflict | ErrorKind::HistoryChanged)
        && !directory_unavailable(err)
    {
        check_cancel(cancel)?;
        tracing::debug!(%err, "Session list cut changed during projection");
        return read().await;
    }
    first
}

impl Core {
    async fn lifecycle_resolve(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Resolved>> {
        fn owner_entry(live: Arc<Live>) -> Resolved {
            let stored = &live.stored;
            Resolved {
                store: stored.store.clone(),
                backend: stored.backend,
                entry: StoredSession {
                    id: stored.entry.id.clone(),
                    area: stored.entry.area,
                    generation: stored.entry.generation,
                },
            }
        }
        if let Some(live) = self.live(id) {
            return Ok(Some(owner_entry(live)));
        }
        let found = self.resolve(id, cancel).await?;
        Ok(found.map(|stored| self.live(&stored.entry.id).map_or(stored, owner_entry)))
    }

    async fn lifecycle_live(&self, id: &str, cancel: &CancellationToken) -> Result<Resolved> {
        let found = self
            .lifecycle_resolve(id, cancel)
            .await?
            .ok_or_else(missing)?;
        if found.entry.area == StorageArea::Archived {
            return Err(super::archived(&found.entry.id));
        }
        Ok(found)
    }

    async fn read_list_summary(
        &self,
        stored: &Resolved,
        cancel: &CancellationToken,
    ) -> Result<Option<StoredSummary>> {
        if let Some(native) = &self.native {
            return match read_list_cut(cancel, || {
                native
                    .storage
                    .summary(stored.backend(), &stored.entry, cancel)
            })
            .await
            {
                Ok(summary) => Ok(summary.map(|entry| entry.stored)),
                Err(err) if stored.backend == "file" && directory_unavailable(&err) => {
                    tracing::warn!(session_id=stored.entry.id, %err, "file session directory unavailable for listing");
                    Ok(None)
                }
                Err(err) => Err(list_read_error(err)),
            };
        }
        let metadata = match stored.store.metadata(&stored.entry, cancel).await {
            Ok(meta) => meta.unwrap_or_default(),
            Err(err) if stored.backend == "file" && directory_unavailable(&err) => return Ok(None),
            Err(err) => return Err(list_read_error(err)),
        };
        let first_user_message = first_title(stored, &metadata, cancel)
            .await
            .map_err(list_read_error)?;
        Ok(Some(StoredSummary {
            session: StoredSession {
                id: stored.entry.id.clone(),
                area: stored.entry.area,
                generation: stored.entry.generation,
            },
            metadata,
            first_user_message,
        }))
    }

    async fn list(
        &self,
        filter: SessionListFilter,
        cancel: &CancellationToken,
    ) -> Result<Vec<SessionListRow>> {
        check_cancel(cancel)?;
        if filter.statuses.as_ref().is_some_and(Vec::is_empty) {
            return Ok(Vec::new());
        }
        let include_cold = filter
            .statuses
            .as_ref()
            .is_none_or(|statuses| statuses.contains(&SessionStatus::Inactive));
        let config = self.deps.config.snapshot()?;
        let buffer = super::live::reserve_snapshot(&self.projection_buffers, MAX_SNAPSHOT_BYTES)?;
        let mut rows = Vec::new();
        let mut budget = JsonBudget::new(MAX_SNAPSHOT_BYTES);
        let mut keep = |row: Option<SessionListRow>| -> Result<()> {
            let Some(row) = row else { return Ok(()) };
            let matches = {
                let status = str_field(&row.fields, "status");
                filter.statuses.as_ref().is_none_or(|states| {
                    states
                        .iter()
                        .any(|s| status == Some(metadata::status_name(*s)))
                }) && filter
                    .parent
                    .as_deref()
                    .is_none_or(|p| str_field(&row.fields, "parent_session_id") == Some(p))
                    && filter.tags.iter().all(|tag| {
                        row.fields
                            .get("tags")
                            .and_then(Value::as_array)
                            .is_some_and(|tags| tags.iter().any(|v| v.as_str() == Some(tag)))
                    })
            };
            if matches {
                budget
                    .charge(&(&row.id, &row.fields))
                    .and_then(|()| budget.spend(48))
                    .map_err(|_| list_projection_full())?;
                rows.push(row);
            }
            Ok(())
        };
        let live: Vec<_> = self.live.lock().unwrap().values().cloned().collect();
        let live = live.into_iter().map(LiveRow::capture);
        if include_cold {
            let mut live: HashMap<_, _> = live.map(|row| (row.live.id().to_owned(), row)).collect();
            let mut seen = HashSet::new();
            let mut scan_budget = JsonBudget::new(MAX_SNAPSHOT_BYTES);
            for (backend, store) in self.stores() {
                let mut summaries = match store
                    .summaries(StorageArea::Live, cancel.child_token())
                    .await
                {
                    Ok(summaries) => summaries,
                    Err(err) if backend == "file" && directory_unavailable(&err) => {
                        tracing::warn!(%err, "file session root unavailable for listing");
                        continue;
                    }
                    Err(err) => return Err(list_read_error(err)),
                };
                while let Some(summary) = summaries.next().await {
                    let summary = summary.map_err(list_read_error)?;
                    let id = &summary.session.id;
                    if live
                        .get(id)
                        .is_some_and(|row| row.live.stored.backend != backend)
                        || seen.contains(id)
                        || !self.fork_visible(&summary.session, cancel).await?
                    {
                        continue;
                    }
                    scan_budget
                        .spend(id.len().saturating_add(64))
                        .map_err(|_| list_projection_full())?;
                    seen.insert(id.clone());
                    let row = if let Some(loaded) = live.remove(id) {
                        loaded.project(&*config, summary)?
                    } else {
                        cold_row(&*config, summary)?
                    };
                    keep(row)?;
                }
            }
        } else {
            for live in live {
                keep(live.read(self, &*config, cancel).await?)?;
            }
        }
        self.read_projection
            .reserve(cancel)?
            .run(cancel, move |_| {
                let _buffer = buffer;
                rows.sort_by(|a, b| {
                    let inactive =
                        |row: &SessionListRow| str_field(&row.fields, "status") == Some("inactive");
                    inactive(a)
                        .cmp(&inactive(b))
                        .then_with(|| b.sort_time.total_cmp(&a.sort_time))
                        .then_with(|| a.id.cmp(&b.id))
                });
                Ok(rows)
            })
            .await
    }

    async fn wait_for_settings_slot(
        &self,
        live: &Live,
        mut gate: tokio::sync::OwnedMutexGuard<()>,
        cancel: &CancellationToken,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        let mut changed = live.settings_changed.subscribe();
        if !live.state.lock().unwrap().compact_tool_update {
            return Ok(gate);
        }
        let _waiter = live.gate.requests.try_acquire().map_err(|_| {
            error(
                ErrorKind::Overloaded,
                "too many settings updates for this session",
            )
        })?;
        while live.state.lock().unwrap().compact_tool_update {
            drop(gate);
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(error(ErrorKind::Cancelled, "configuration update cancelled")),
                result = changed.changed() => result.map_err(|_| error(ErrorKind::Unavailable, "configuration writer closed"))?,
            }
            gate = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(error(ErrorKind::Cancelled, "configuration update cancelled")),
                gate = live.gate.serial.clone().lock_owned() => gate,
            };
        }
        Ok(gate)
    }

    pub(super) async fn adopt_settings(
        &self,
        live: &Arc<Live>,
        gate: tokio::sync::OwnedMutexGuard<()>,
        tags: Vec<String>,
        overrides: crate::boundary::config::AgentOverrides,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let gate = self.wait_for_settings_slot(live, gate, cancel).await?;
        self.recover_history(live, cancel).await?;
        let (before, mut settings) = {
            let state = live.state.lock().unwrap();
            state.require_open()?;
            (state.meta.clone(), state.settings.clone())
        };
        let mut meta = (*before).clone();
        let (_, tagged) = metadata::apply_tags(live.id(), &mut meta, tags, Vec::new())?;
        if overrides.model_id.is_none() && overrides.effort.is_none() && overrides.tools.is_none() {
            return if tagged {
                live.save(meta).await
            } else {
                Ok(())
            };
        }
        let restriction_only = !tagged
            && overrides.tools.is_some()
            && overrides.model_id.is_none()
            && overrides.effort.is_none()
            && overrides.system_prompt.is_none()
            && overrides.append_system_prompt.is_none()
            && overrides.max_turns.is_none()
            && overrides.yolo.is_none();
        if let Some(id) = overrides.model_id {
            settings.model = self.deps.config.snapshot()?.model(&id)?;
            metadata::record_model(&mut meta, &settings.model);
        }
        if let Some(effort) = overrides.effort {
            put(&mut meta, "reasoning_effort", json!(effort));
            settings.reasoning_effort = Some(effort);
        }
        if let Some(tools) = overrides.tools {
            put(&mut meta, "tools", json!(tools));
            settings.tool_refs = if let Some(native) = &self.native {
                metadata::select_template_tool_refs(native.tools.as_ref(), &[], Some(&tools))?
            } else {
                tools
            };
        }
        let replacing = self.native.is_none()
            && settings.tool_refs != live.state.lock().unwrap().settings.tool_refs;
        let change = SettingsChange {
            context: RequestContext {
                session_id: live.id().into(),
                request_id: uuid::Uuid::new_v4().simple().to_string(),
                client_id: None,
            },
            before,
            meta,
            settings,
            replacing,
            restriction_only,
            yolo_changed: false,
            changed_fields: None,
        };
        self.apply_settings(live, gate, change, cancel).await
    }

    async fn update(
        &self,
        live: &Arc<Live>,
        gate: tokio::sync::OwnedMutexGuard<()>,
        mut context: RequestContext,
        update: SessionUpdate,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let gate = self.wait_for_settings_slot(live, gate, cancel).await?;
        let (before, previous) = {
            let state = live.state.lock().unwrap();
            state.require_open()?;
            (state.meta.clone(), state.settings.clone())
        };
        let config = self.deps.config.snapshot()?;
        let (meta, mut settings, fields, settings_changed) =
            prepare_update(&*config, (*before).clone(), previous.clone(), &update).await?;
        let replacing = update.agent.is_some();
        if let Some(native) = &self.native {
            if let Some(template) = &update.agent {
                let template = config.template(Some(template))?;
                settings.tool_refs = metadata::select_template_tool_refs(
                    native.tools.as_ref(),
                    &template.tool_refs,
                    update.tools.as_deref(),
                )?;
            } else if let Some(refs) = update.tools.as_deref() {
                settings.tool_refs =
                    metadata::select_template_tool_refs(native.tools.as_ref(), &[], Some(refs))?;
            }
        }
        check_cancel(cancel)?;
        context.session_id = live.id().to_owned();
        if settings_changed {
            let restriction_only = update.agent.is_none()
                && update.model_id.is_none()
                && update.title.is_none()
                && update.workspace.is_none()
                && update.thinking.is_none()
                && update.reasoning_effort.is_none();
            let change = SettingsChange {
                context,
                before,
                meta,
                settings,
                replacing,
                restriction_only,
                yolo_changed: update.yolo.is_some(),
                changed_fields: Some(fields),
            };
            return self.apply_settings(live, gate, change, cancel).await;
        }
        live.save(meta).await?;
        live.bus.send(
            &Audience::Session,
            event(
                live.id(),
                &context.request_id,
                "session_state_changed",
                fields,
                false,
            ),
        );
        Ok(())
    }

    pub(super) async fn apply_settings(
        &self,
        live: &Arc<Live>,
        mut gate: tokio::sync::OwnedMutexGuard<()>,
        change: SettingsChange,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let SettingsChange {
            context,
            before,
            meta,
            mut settings,
            replacing,
            restriction_only,
            yolo_changed,
            changed_fields,
        } = change;
        if restriction_only && self.native.is_some() {
            let restriction = {
                let state = live.state.lock().unwrap();
                let old = &state.settings;
                let live_turn = state
                    .active
                    .as_ref()
                    .is_some_and(|turn| !turn.finishing && !turn.cancel.is_cancelled());
                if live_turn && !state.replacing && state.idle_interrupts == 0 {
                    let new_tools: HashSet<_> = settings
                        .tool_refs
                        .iter()
                        .map(|name| super::native::tool_key(name))
                        .collect();
                    let old_tools: HashSet<_> = old
                        .tool_refs
                        .iter()
                        .map(|name| super::native::tool_key(name))
                        .collect();
                    let removing = new_tools.len() < old_tools.len();
                    let restrict_yolo = yolo_changed && old.yolo && !settings.yolo;
                    let allows_policy = !yolo_changed || !settings.yolo || old.yolo;
                    (allows_policy
                        && new_tools.is_subset(&old_tools)
                        && (removing || restrict_yolo))
                        .then(|| {
                            let refs = (removing || before.get("tools") != meta.get("tools"))
                                .then(|| settings.tool_refs.clone());
                            (refs, yolo_changed.then_some(settings.yolo))
                        })
                } else {
                    None
                }
            };
            if let Some((refs, yolo)) = restriction {
                match live
                    .commit_active_restriction(&context, refs, yolo, cancel)
                    .await
                {
                    Ok(()) => {
                        publish_settings_change(live, &context, changed_fields);
                        return Ok(());
                    }
                    Err(err)
                        if err.source.as_ref().is_some_and(|cause| {
                            cause.is::<super::native::ActiveRestrictionEnded>()
                        }) => {}
                    Err(err) => return Err(err),
                }
            }
        }
        let (previous, active, compact, asides, _reservation) = {
            let mut state = live.state.lock().unwrap();
            state.require_open()?;
            live.gate.check_generation(live.stored.generation())?;
            if state.idle_interrupts != 0 || state.compact_tool_update {
                return Err(error(
                    ErrorKind::Conflict,
                    "session configuration cannot be reserved",
                ));
            }
            let tools_changed = settings.tool_refs != state.settings.tool_refs;
            if self.native.is_none() && state.active.is_some() && !replacing {
                return Err(error(ErrorKind::Conflict, "session agent is in use"));
            }
            if state.compact.is_some() && !tools_changed && !replacing {
                return Err(error(ErrorKind::Conflict, "session is compacting"));
            }
            state.compact_tool_update = true;
            state.compact_invalidated = tools_changed || replacing;
            state.replacing = replacing;
            state.settings_change_tags = before.get("tags") != meta.get("tags");
            let active = state
                .active
                .as_ref()
                .map(|active| (active.finished.clone(), active.finishing));
            let asides = state.asides.values().cloned().collect::<Vec<_>>();
            (
                state.settings.clone(),
                active,
                state.compact.clone(),
                asides,
                ConfigurationChange(live),
            )
        };
        if replacing {
            let dropped = {
                let mut state = live.state.lock().unwrap();
                let dropped = state.drop_queue();
                if let Some(active) = &mut state.active {
                    active.dropped.extend(dropped);
                    active.interrupted = true;
                    active.cancel.cancel();
                    Vec::new()
                } else {
                    dropped
                }
            };
            if !dropped.is_empty() {
                live.bus.send(
                    &Audience::Session,
                    event(
                        live.id(),
                        &context.request_id,
                        "user_messages_dropped",
                        object(json!({"origin_request_ids":dropped})),
                        false,
                    ),
                );
            }
            for aside in &asides {
                aside.cancel.cancel();
            }
            if let Some(compact) = &compact {
                compact.cancel.cancel();
            }
        }
        let native = live.control.lock().unwrap().native.clone();
        if !replacing
            && active.is_some()
            && let (Some(factory), Some(control)) = (&self.native, native.as_ref())
        {
            let prepared = factory
                .agents
                .prepare_owner_settings(&previous, settings.clone(), cancel)
                .await?;
            let _serial = control.lock_owner_settings(cancel).await?;
            let meta =
                configuration::merge_metadata(&live.state.lock().unwrap().meta, &before, &meta);
            let intent = configuration::ToolSettingsIntent::prepare(
                live, &before, &meta, &previous, &settings, cancel,
            )
            .await?;
            let policy = live.begin_settings_restriction(&settings, restriction_only);
            let stored = configuration::persist_owner_settings(live, intent, &meta, cancel).await;
            live.finish_active_settings(
                policy,
                stored.is_ok().then_some((meta, settings)),
                yolo_changed,
            );
            stored?;
            control.commit_owner_settings(context.clone(), prepared);
            publish_settings_change(live, &context, changed_fields);
            live.notify_list();
            return Ok(());
        }
        let mut intent = if !replacing && native.is_some() {
            Some(
                configuration::ToolSettingsIntent::prepare(
                    live, &before, &meta, &previous, &settings, cancel,
                )
                .await?,
            )
        } else {
            None
        };
        if active.is_some() || compact.is_some() || replacing && !asides.is_empty() {
            drop(gate);
            let settle = async {
                if let Some((finished, _)) = active {
                    finished.cancelled().await;
                }
                if let Some(compact) = compact {
                    compact.finished.cancelled().await;
                }
                if replacing {
                    for aside in asides {
                        aside.finished.cancelled().await;
                    }
                }
            };
            // A requested replacement owns cancellation once the old generation was interrupted.
            let result = if replacing {
                tokio::time::timeout(super::CONTROL_TIMEOUT, settle)
                    .await
                    .map_err(|_| error(ErrorKind::TimedOut, "old session agent did not settle"))
            } else {
                tokio::select! {
                    () = cancel.cancelled() => Err(error(ErrorKind::Cancelled, "configuration update cancelled")),
                    result = tokio::time::timeout(super::CONTROL_TIMEOUT, settle) => result.map_err(|_| error(ErrorKind::TimedOut, "session agent did not settle for update")),
                }
            };
            gate = live.gate.serial.clone().lock_owned().await;
            if let Err(err) = result {
                configuration::clear_unstarted(live, intent.take()).await?;
                return Err(err);
            }
        }
        let _gate = gate;
        let open = live
            .gate
            .check_generation(live.stored.generation())
            .and_then(|()| live.state.lock().unwrap().require_open());
        if let Err(err) = open {
            configuration::clear_unstarted(live, intent.take()).await?;
            return Err(err);
        }
        let meta = {
            let state = live.state.lock().unwrap();
            if !replacing && !yolo_changed {
                settings.yolo = state.settings.yolo;
            }
            configuration::merge_metadata(&state.meta, &before, &meta)
        };
        let mut configured_control = None;
        let settled = if replacing {
            let mut owner = live.agent.lock().await;
            let dream = live.native_dream();
            let transition = dream
                .as_ref()
                .map(|dream| dream.begin_rewind())
                .transpose()?;
            let replacement = self
                .open_replacement(live, settings.clone(), live.log.clone(), cancel)
                .await?;
            if let Some(transition) = &transition {
                transition.drain_writes().await;
            }
            if let Err(err) = commit_settings(live, &meta, cancel).await {
                if err.kind == ErrorKind::WriteUncertain
                    && let Some(transition) = transition
                {
                    transition.fence();
                }
                close_replaced(live, replacement.agent).await;
                return Err(err);
            }
            if let Some(transition) = transition {
                transition.commit();
            }
            live.close_dream().await;
            if let Some(retired) = owner.take() {
                close_replaced(live, retired).await;
            }
            self.install_agent(live, &mut owner, replacement).await;
            Ok(())
        } else {
            let mut owner = live.agent.lock().await;
            let agent = owner.as_mut().ok_or_else(missing)?;
            let applied =
                super::native::with_owner(live, agent.configure(settings.clone(), cancel)).await;
            let settled = configuration::settle(
                live,
                intent,
                applied,
                &meta,
                &settings,
                Some((agent.as_mut(), previous)),
            )
            .await;
            configured_control = Some(agent.control());
            settled
        };
        let resource_error = match settled {
            Ok(()) => None,
            Err(error)
                if error
                    .source
                    .as_ref()
                    .is_some_and(|source| source.is::<crate::agent::ConfigurationCommitted>()) =>
            {
                Some(error)
            }
            Err(error) => return Err(error),
        };
        if let Some(control) = native {
            control.discard_owner_settings();
        }
        {
            let mut state = live.state.lock().unwrap();
            if !replacing && let Some(dream) = live.dream_session_at(state.dream_generation) {
                dream.leave_idle();
            }
            if let Some(control) = configured_control {
                live.control.lock().unwrap().port = control;
            }
            if replacing || yolo_changed {
                state.apply_permission = false;
            }
            state.meta = Arc::new(meta);
            state.settings = settings;
            state.dream_source = None;
        }
        if replacing {
            live.attach_dream(self.dream.get());
        }
        publish_settings_change(live, &context, changed_fields);
        live.notify_list();
        resource_error.map_or(Ok(()), Err)
    }

    pub(super) async fn recover_history(
        &self,
        live: &Arc<Live>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let Some(tracked) = &live.log.tracked else {
            return Ok(());
        };
        let settings = {
            let state = live.state.lock().unwrap();
            if !state.history_marker
                || state.history_cut.is_some()
                || state.metadata_fenced
                || state.closing
                || state.active.is_some()
                || state.compact.is_some()
                || state.compact_tool_update
            {
                return Ok(());
            }
            state.settings.clone()
        };
        let mut owner = live
            .agent
            .try_lock()
            .map_err(|_| error(ErrorKind::Conflict, "session agent is in use"))?;
        if tracked.recover(cancel).await? {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session history requires recovery",
            ));
        }
        live.state.lock().unwrap().fenced = false;
        match self
            .open_replacement(live, settings, live.log.clone(), cancel)
            .await
        {
            Ok(replacement) => {
                live.state.lock().unwrap().history_marker = false;
                live.close_dream().await;
                if let Some(previous) = self.install_agent(live, &mut owner, replacement).await {
                    close_replaced(live, previous).await;
                }
                live.attach_dream(self.dream.get());
                Ok(())
            }
            Err(err) => {
                live.state.lock().unwrap().fenced = true;
                Err(err)
            }
        }
    }

    pub(super) async fn renew_after_rejected_steer(&self, live: &Arc<Live>) -> Result<()> {
        let cancel = live.stop.child_token();
        let tracked = live.log.tracked.as_ref().ok_or_else(|| {
            error(
                ErrorKind::Unavailable,
                "tracked history is required to renew the agent",
            )
        })?;
        live.gate.check_generation(live.stored.generation())?;
        tracked.verify_physical(&cancel).await?;
        let settings = live.state.lock().unwrap().settings.clone();
        let mut agent = live.agent.lock().await;
        let replacement = self
            .open_replacement(live, settings, live.log.clone(), &cancel)
            .await?;
        live.close_dream().await;
        if let Some(retired) = self.install_agent(live, &mut agent, replacement).await {
            close_replaced(live, retired).await;
        }
        live.attach_dream(self.dream.get());
        Ok(())
    }

    pub(super) async fn open_replacement(
        &self,
        live: &Live,
        settings: AgentSettings,
        history: Arc<dyn HistoryLog>,
        cancel: &CancellationToken,
    ) -> Result<super::native::OpenedAgent> {
        self.open_agent(
            AgentSession {
                session_id: live.id().into(),
                settings,
                history: track_tool_reminders(history),
                files: live.files.clone(),
                events: live.bus.clone(),
                memory: self.deps.memory.clone(),
            },
            live.stored.backend == "file",
            cancel,
        )
        .await
    }

    async fn evict(&self, live: Arc<Live>, reason: &'static str) -> Result<()> {
        if self
            .live(live.id())
            .is_none_or(|current| !Arc::ptr_eq(&current, &live))
        {
            return Err(error(
                ErrorKind::Conflict,
                "session owner changed before release",
            ));
        }
        live.gate.check_generation(live.stored.generation())?;
        configuration::recover_before_release(&live).await?;
        check_evictable(&live, &live.state.lock().unwrap())?;
        let dream = live.dream_session();
        let guard = dream
            .as_ref()
            .map(|dream| dream.try_release())
            .transpose()?;
        let fenced = {
            let mut state = live.state.lock().unwrap();
            check_evictable(&live, &state)?;
            state.closing = true;
            state.fenced
        };
        if !fenced && let Err(err) = flush(&live).await {
            live.state.lock().unwrap().closing = false;
            if err.kind == ErrorKind::WriteUncertain {
                if let Some(guard) = guard {
                    guard.fence();
                }
                live.close_dream().await;
            }
            live.ready.notify_one();
            return Err(err);
        }
        if fenced && live.state.lock().unwrap().dirty {
            tracing::warn!(
                session_id = live.id(),
                "usage flush skipped while releasing a fenced session"
            );
        }
        if let Some(guard) = guard {
            guard.commit();
        }
        let closed = live.close(!fenced).await;
        self.live.lock().unwrap().remove(live.id());
        if let Some(ops) = &self.bridges.ops {
            ops.metrics.session_evicted(reason);
        }
        live.notify_list();
        closed
    }

    async fn archive(
        &self,
        id: &str,
        desired: bool,
        auto_cutoff: Option<f64>,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        let direction = if desired {
            MoveDirection::Archive
        } else {
            MoveDirection::Restore
        };
        if let Some(native) = &self.native
            && self.archive_wake.get().is_some()
            && let Some(receipt) = native.storage.pending_move(id, cancel).await?
        {
            let commit = CancellationToken::new();
            let applied = self
                .recover_move(&native.storage, &receipt, Some(direction), &commit)
                .await?;
            if applied && receipt.direction() == direction {
                return Ok(object(
                    json!({"session_id":id,"archived":desired,"changed":true,
                    "detail":if desired { "archived" } else { "restored" }}),
                ));
            }
        }
        let found = self
            .lifecycle_resolve(id, cancel)
            .await?
            .ok_or_else(missing)?;
        let id = &found.entry.id;
        let gate = self.gate(id);
        let already = found.entry.area == StorageArea::Archived;
        let outcome = |archived, changed, detail| {
            Ok(object(
                json!({"session_id":id,"archived":archived,"changed":changed,"detail":detail}),
            ))
        };
        let pending = *gate.move_uncertain.lock().unwrap();
        if let Some(pending) = pending {
            let native = self.native.as_ref().ok_or_else(|| {
                error(
                    ErrorKind::WriteUncertain,
                    "session archive move requires recovery",
                )
            })?;
            let presence = native.storage.presence(found.backend(), id, cancel).await?;
            let generation = move_destination(&presence, pending.archive);
            if pending.archive != desired
                || generation.is_none()
                || generation != pending.destination
            {
                return Err(error(
                    ErrorKind::WriteUncertain,
                    "session archive move requires recovery",
                ));
            }
            let commit = CancellationToken::new();
            self.move_archive(&found, &gate, desired, &commit).await?;
            return Err(error(
                ErrorKind::WriteUncertain,
                "session archive move requires a confirmed storage receipt",
            ));
        }
        if auto_cutoff.is_some() && self.live(id).is_some() {
            return outcome(false, false, "session is loaded");
        }
        let presence = if let Some(native) = &self.native
            && found.backend == "file"
        {
            Some(native.storage.presence(found.backend(), id, cancel).await?)
        } else {
            None
        };
        if presence
            .as_ref()
            .is_some_and(|presence| presence.live.is_some() && presence.archived.is_some())
        {
            return Err(error(
                ErrorKind::Conflict,
                "session exists in both live and archive",
            ));
        }
        if presence.is_none() && !already && found.backend == "file" && auto_cutoff.is_none() {
            let mut summaries = found
                .store
                .summaries(StorageArea::Archived, cancel.child_token())
                .await?;
            while let Some(summary) = summaries.next().await {
                if summary?.session.id == *id {
                    return Err(error(
                        ErrorKind::Conflict,
                        "session exists in both live and archive",
                    ));
                }
            }
        }
        let wake_pending = *gate.archive_wake_pending.lock().unwrap();
        if wake_pending {
            if !already {
                return Err(error(
                    ErrorKind::Conflict,
                    "archive identity changed before Wake cleanup",
                ));
            }
            self.finish_archive_wakes(id, &gate, &CancellationToken::new())
                .await?;
        }
        if already == desired {
            return outcome(
                already,
                false,
                if already {
                    "already archived"
                } else {
                    "not archived"
                },
            );
        }
        if found.backend != "file" {
            return Err(error(
                ErrorKind::Conflict,
                "memory session backend does not support archiving",
            ));
        }
        found.writable_log(&gate, cancel).await?;
        let commit = CancellationToken::new();
        let mut wake_reservation = None;
        if desired {
            let meta = found
                .store
                .metadata(&found.entry, cancel)
                .await?
                .unwrap_or_default();
            if let Some(cutoff) = auto_cutoff
                && (metadata::activity_time(id, &meta).is_none_or(|activity| activity >= cutoff)
                    || metadata::tags(&meta).iter().any(|tag| tag == "pin"))
            {
                return outcome(false, false, "not stale");
            }
            if presence
                .as_ref()
                .is_some_and(|presence| !presence.archivable)
            {
                return outcome(false, false, "nothing to archive");
            }
            if presence.is_none()
                && str_field(&meta, "session_name").is_none_or(str::is_empty)
                && metadata::tags(&meta).is_empty()
            {
                let log = found.store.open_log(&found.entry, cancel).await?;
                if log
                    .records(cancel.child_token())
                    .await?
                    .next()
                    .await
                    .transpose()?
                    .is_none()
                {
                    return outcome(false, false, "nothing to archive");
                }
            }
            check_cancel(cancel)?;
            if let Some(wake) = self.archive_wake.get() {
                wake_reservation = Some(wake.reserve_archive_preparation(id, cancel).await?);
                wake.archive_wake_cutoff(cancel).await?;
            }
            if let Some(live) = self.live(id) {
                self.evict(live, "archived").await?;
            }
        } else {
            check_cancel(cancel)?;
        }
        if let Some(native) = &self.native
            && self.archive_wake.get().is_some()
        {
            let receipt = match wake_reservation {
                Some(reservation) => {
                    let result = native
                        .storage
                        .begin_move_with_operation(
                            &found.entry,
                            direction,
                            reservation.operation(),
                            auto_cutoff.is_some(),
                            &commit,
                        )
                        .await;
                    if result.as_ref().is_ok_and(Option::is_some)
                        || (result
                            .as_ref()
                            .is_err_and(|err| err.kind == ErrorKind::WriteUncertain)
                            && !native
                                .storage
                                .pending_move(id, &commit)
                                .await
                                .is_ok_and(|ticket| ticket.is_none()))
                    {
                        reservation.retain();
                    }
                    result
                }
                None => {
                    native
                        .storage
                        .begin_move(&found.entry, direction, &commit)
                        .await
                }
            }
            .map_err(archive_move_error)?
            .ok_or_else(|| {
                error(
                    ErrorKind::WriteUncertain,
                    "session move produced no receipt",
                )
            })?;
            self.recover_move(&native.storage, &receipt, Some(direction), &commit)
                .await
                .map_err(archive_move_error)?;
        } else {
            self.move_archive(&found, &gate, desired, &commit).await?;
            self.finish_archive(id, &gate, desired, &commit).await?;
            if desired && let Some(ops) = &self.bridges.ops {
                ops.metrics.session_archived(auto_cutoff.is_some());
            }
        }
        outcome(desired, true, if desired { "archived" } else { "restored" })
    }

    async fn finish_archive(
        &self,
        id: &str,
        gate: &Gate,
        archived: bool,
        commit: &CancellationToken,
    ) -> Result<()> {
        if archived {
            *gate.archive_wake_pending.lock().unwrap() = true;
            self.notify_archive(id);
            self.finish_archive_wakes(id, gate, commit).await?;
        } else {
            let refresh = async {
                let found = self.resolved_live(id, commit).await?;
                let mut meta = found
                    .store
                    .metadata(&found.entry, commit)
                    .await?
                    .unwrap_or_default();
                meta.insert("last_interaction".into(), now().into());
                found.save_cold(gate, meta, commit).await
            };
            if let Err(err) = refresh.await {
                tracing::warn!(session_id=id,%err,"restored session activity save failed");
            }
            self.notify_archive(id);
        }
        Ok(())
    }

    async fn finish_archive_wakes(
        &self,
        id: &str,
        gate: &Gate,
        commit: &CancellationToken,
    ) -> Result<()> {
        if let Err(err) = self.deps.wake.cancel_for_session(id, commit).await {
            tracing::error!(session_id=id,%err,"archive committed but wake cleanup failed");
            return Err(error(
                err.kind,
                "archive committed but Wake cleanup failed; retry archive",
            ));
        }
        *gate.archive_wake_pending.lock().unwrap() = false;
        if let Err(err) = self.deps.cache.clear(id, commit).await {
            tracing::warn!(session_id=id,%err,"archive cache cleanup failed");
        }
        Ok(())
    }

    async fn move_archive(
        &self,
        found: &Resolved,
        gate: &Gate,
        archive: bool,
        commit: &CancellationToken,
    ) -> Result<()> {
        let id = &found.entry.id;
        let call = || async {
            if archive {
                found.store.archive(id, commit).await
            } else {
                found.store.restore(id, commit).await
            }
        };
        let Err(failure) = call().await else {
            return Ok(());
        };
        if failure.kind == ErrorKind::WriteUncertain {
            let mut destination = None;
            if let Some(native) = &self.native {
                match native.storage.presence(found.backend(), id, commit).await {
                    Ok(presence) => {
                        destination = move_destination(&presence, archive);
                        if destination.is_some() {
                            let _ = call().await;
                        }
                    }
                    Err(err) => {
                        tracing::warn!(session_id = %id, %err, "could not check archive move after uncertain result")
                    }
                }
            }
            let mut pending = gate.move_uncertain.lock().unwrap();
            if pending.is_none() {
                *pending = Some(PendingMove {
                    archive,
                    destination,
                });
            }
        }
        Err(archive_move_error(failure))
    }

    pub(super) fn notify_archive(&self, id: &str) {
        changed(&self.list, id);
        self.list
            .publish(SessionListChange::ArchiveChanged, |_| 16, |_| true);
    }

    async fn fork(
        self: &Arc<Self>,
        id: &str,
        target: &str,
        cancel: &CancellationToken,
    ) -> Result<(String, Option<String>)> {
        let live = self.require_live(id, cancel).await?;
        let _gate = live.gate.lock(cancel).await?;
        let slot = self
            .fork_slots
            .clone()
            .try_acquire_many_owned(fork::PERMITS)
            .map_err(|_| error(ErrorKind::Overloaded, "too many forks awaiting publication"))?;
        let (tip, parent, mut settings, visibility, guard, source, copying) = {
            let _writer = live.log.writer.lock().await;
            let (tip, parent, settings, visibility) = {
                let state = live.state.lock().unwrap();
                state.require_open()?;
                if state.compact_tool_update {
                    return Err(error(ErrorKind::Conflict, "session settings are changing"));
                }
                (
                    state.tip.clone(),
                    state.meta.clone(),
                    state.settings.clone(),
                    state.history.fork_visibility(fork::MAX_SOURCE_ROWS)?,
                )
            };
            if let Some(tracked) = &live.log.tracked {
                tracked.verify_physical(cancel).await?;
            }
            let guard = live.log.read_aux("pending_compact_apply", cancel).await?;
            let source = live.log.physical_records(cancel.child_token()).await?;
            let copying = live.log.physical_records(cancel.child_token()).await?;
            (tip, parent, settings, visibility, guard, source, copying)
        };
        let indexed = fork::index_source(source, target, Some(&visibility)).await?;
        let target = target.to_owned();
        let plan = self
            .project(cancel, move || {
                fork::plan(
                    indexed,
                    tip.as_deref(),
                    &target,
                    guard.as_ref(),
                    &HashSet::new(),
                )
            })
            .await??;
        if let Some(native) = &self.native {
            settings.tool_refs =
                metadata::recovered_tool_refs(native.tools.as_ref(), None, &settings.tool_refs)?;
        }
        let config = self.deps.config.snapshot()?;
        let template = str_field(&parent, "template_name")
            .ok_or_else(|| error(ErrorKind::Internal, "active session has no template name"))?
            .to_owned();
        let mut meta = object(
            json!({"forked_from":live.id(),"last_interaction":now(),"workspace":settings.workspace,"template_name":template,
            "system_prompt":settings.system_prompt,"append_system_prompt":settings.append_system_prompt,"tools":settings.tool_refs,"max_turns":settings.max_turns,
            "yolo":settings.yolo,"thinking":settings.thinking,"reasoning_effort":settings.reasoning_effort}),
        );
        meta.retain(|_, value| !value.is_null());
        metadata::record_model(&mut meta, &settings.model);
        if let Some(model) = metadata::recorded_model(&*config, &meta)? {
            settings.model = model;
            metadata::record_model(&mut meta, &settings.model);
        }
        let child = new_id();
        let gate = self.gate(&child);
        let _child = gate.lock(cancel).await?;
        if self.resolve(&child, cancel).await?.is_some() {
            return Err(error(
                ErrorKind::Conflict,
                "fork session id is already in use",
            ));
        }
        if let Some(native) = &self.native {
            let stage = native
                .storage
                .begin_fork(live.stored.backend(), &child, cancel)
                .await?;
            let staged = async {
                let (_, media) = fork::copy(copying, &plan, Some(&*stage.history), cancel).await?;
                for id in media {
                    check_cancel(cancel)?;
                    let copied = async {
                        let bytes =
                            live.files.read(&id, cancel).await?.ok_or_else(|| {
                                error(ErrorKind::NotFound, "fork media is missing")
                            })?;
                        stage.files.write_media(&id, bytes, cancel).await
                    }
                    .await;
                    if let Err(err) = copied {
                        check_cancel(cancel)?;
                        if matches!(
                            err.kind,
                            ErrorKind::Cancelled
                                | ErrorKind::Conflict
                                | ErrorKind::SessionArchived
                                | ErrorKind::WriteUncertain
                        ) {
                            return Err(err);
                        }
                        tracing::warn!(media_id = id, %err, "fork could not copy media object");
                    }
                }
                if let Some(tracked) = &live.log.tracked {
                    let _writer = live.log.writer.lock().await;
                    tracked.verify_physical(cancel).await?;
                }
                live.state.lock().unwrap().require_open()
            }
            .await;
            if let Err(err) = staged {
                if let Err(cleanup) = stage.discard().await {
                    tracing::warn!(session_id = %child, %cleanup, "fork staging cleanup failed");
                }
                return Err(err);
            }
            let entry = crate::boundary::storage::StoredSession {
                id: child,
                area: StorageArea::Live,
                generation: stage.generation(),
            };
            let resolved = Resolved {
                store: live.stored.store.clone(),
                backend: live.stored.backend,
                entry,
            };
            let live = self
                .open(
                    resolved,
                    meta,
                    gate,
                    true,
                    Some(ForkOpening {
                        template,
                        settings,
                        stage: Some((stage, slot)),
                    }),
                    cancel,
                )
                .await?;
            return Ok((live.id().into(), plan.draft));
        }
        let (records, media) = fork::copy(copying, &plan, None, cancel).await?;
        let entry = live.stored.store.claim(&child, cancel).await?;
        if entry.id != child || self.resolve(&child, cancel).await?.is_some() {
            return Err(error(
                ErrorKind::Conflict,
                "fork session id is already in use",
            ));
        }
        check_cancel(cancel)?;
        let commit = CancellationToken::new();
        let child = Resolved {
            store: live.stored.store.clone(),
            backend: live.stored.backend,
            entry,
        };
        let child_log = child.writable_log(&gate, &commit).await?;
        let files = child.store.files(&child.entry, &commit).await?;
        for media in media {
            match live.files.read(&media, &commit).await {
                Ok(Some(bytes)) => {
                    if let Err(err) = files.write_media(&media, bytes, &commit).await {
                        tracing::warn!(%err,"fork media copy failed");
                    }
                }
                Ok(None) => tracing::warn!(media_id = media, "fork media missing"),
                Err(err) => tracing::warn!(%err,"fork media read failed"),
            }
        }
        live.state.lock().unwrap().require_open()?;
        let ids = records
            .iter()
            .filter_map(|row| str_field(row, "uuid").map(str::to_owned))
            .collect();
        if let Err(err) = child_log.append(records, &commit).await {
            if err.kind == ErrorKind::WriteUncertain {
                ObservedLog::write_fence(
                    &*child_log,
                    &gate,
                    child.generation(),
                    history::HISTORY_FENCE,
                    ids,
                    None,
                )
                .await;
            }
            return Err(err);
        }
        let live = self
            .open(
                child,
                meta,
                gate,
                true,
                Some(ForkOpening {
                    template,
                    settings,
                    stage: None,
                }),
                &commit,
            )
            .await?;
        Ok((live.id().into(), plan.draft))
    }

    async fn rewind(
        &self,
        live: &Arc<Live>,
        context: RequestContext,
        target: String,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        {
            let state = live.state.lock().unwrap();
            state.require_open()?;
            if state.compact.is_some() {
                return Err(error(
                    ErrorKind::Conflict,
                    "session is compacting; wait for it to finish before rewinding",
                ));
            }
            if target != "current" {
                if state.compact_tool_update {
                    return Err(error(ErrorKind::Conflict, "session settings are changing"));
                }
                if !state.preparing.is_empty() {
                    return Err(error(
                        ErrorKind::Conflict,
                        "session is preparing user input; wait or interrupt before rewinding",
                    ));
                }
                if state.active.is_some() || state.idle_interrupts != 0 {
                    return Err(error(
                        ErrorKind::Conflict,
                        "session has a running turn; wait or interrupt before rewinding",
                    ));
                }
                if !state.queue.is_empty() {
                    return Err(error(
                        ErrorKind::Conflict,
                        "session has queued input; wait or interrupt before rewinding",
                    ));
                }
            }
        }
        if target != "current" {
            live.log
                .load_rewind_payloads(&target, cancel)
                .await
                .map_err(|err| {
                    if err.kind == ErrorKind::NotFound {
                        invalid(format!("uuid {target:?} not found"))
                    } else {
                        err
                    }
                })?;
        }
        let snapshot = Snapshot::capture_read(&live.state.lock().unwrap());
        let mut aux_failure = None;
        let draft = if target == "current" {
            None
        } else {
            let (mut node, draft) = self
                .project(cancel, move || rewind_node(&snapshot.history, &target))
                .await??;
            let uuid = uuid::Uuid::new_v4().to_string();
            node.insert("uuid".into(), uuid.clone().into());
            node.insert("usage_boundary_uuid".into(), uuid.into());
            node.insert("ts".into(), now().into());
            let mut agent = live
                .agent
                .try_lock()
                .map_err(|_| error(ErrorKind::Conflict, "session agent is in use"))?;
            if agent.is_none() {
                return Err(missing());
            }
            check_cancel(cancel)?;
            let prepared = Arc::new(rewind::PreparedRewind::new(live.log.clone(), node));
            let settings = live.state.lock().unwrap().settings.clone();
            // Validate the prospective chain with the actual agent before writing its new tip.
            let replacement = self
                .open_replacement(live, settings, prepared.clone(), cancel)
                .await?;
            let dream = live.dream_session();
            let mut guard = match dream.as_ref().map(|dream| dream.begin_rewind()).transpose() {
                Ok(guard) => guard,
                Err(err) => {
                    close_replaced(live, replacement.agent).await;
                    return Err(err);
                }
            };
            let committed = async {
                if let Some(guard) = &mut guard {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => check_cancel(cancel)?,
                        () = guard.drain_writes() => {}
                    }
                }
                check_cancel(cancel)?;
                prepared.commit().await
            }
            .await;
            let cleanup = match committed {
                Ok(cleanup) => {
                    if let Some(guard) = guard {
                        guard.commit();
                    }
                    live.close_dream().await;
                    cleanup
                }
                Err(err) => {
                    if err.kind == ErrorKind::WriteUncertain {
                        if let Some(guard) = guard {
                            guard.fence();
                        }
                        live.close_dream().await;
                    }
                    if let Err(close) = replacement.agent.close().await {
                        tracing::error!(session_id=live.id(), %close, "uncommitted rewind agent did not close cleanly");
                    }
                    return Err(err);
                }
            };
            if let Err(err) = cleanup.finish().await {
                live.state.lock().unwrap().fenced = true;
                let detail =
                    format!("rewind was committed but compaction state cleanup failed: {err}");
                tracing::warn!(session_id=live.id(), %err, "rewind cleanup needs recovery");
                live.bus.send(
                    &Audience::Session,
                    event(
                        live.id(),
                        &context.request_id,
                        "notice",
                        object(json!({"message":detail})),
                        false,
                    ),
                );
                aux_failure = Some(error(ErrorKind::Unavailable, detail));
            }
            if let Some(previous) = self.install_agent(live, &mut agent, replacement).await {
                close_replaced(live, previous).await;
            }
            live.attach_dream(self.dream.get());
            Some(draft)
        };
        let durable = CancellationToken::new();
        let cancel = if draft.is_some() { &durable } else { cancel };
        // The caller holds the SID gate, so a new subscriber will take its own cut later.
        if !live.bus.subscribers.has_subscribers() {
            if draft.is_some() {
                let (history, tip) = {
                    let state = live.state.lock().unwrap();
                    (state.history.clone(), state.tip.clone())
                };
                if let Ok(stats) = self
                    .project(cancel, move || projection::cold_stats(&history, tip))
                    .await
                {
                    live.state.lock().unwrap().stats = Arc::new(stats);
                }
            }
            return aux_failure.map_or(Ok(draft), Err);
        }
        for _ in 0..4 {
            let projected = async {
                let permit = self.read_projection.reserve(cancel)?;
                let (snapshot, revision, buffer, history) = {
                    let state = live.state.lock().unwrap();
                    let buffer = super::live::reserve_snapshot(
                        &self.projection_buffers,
                        state.snapshot_bytes(true),
                    )?;
                    let history = state.history.pin(state.tip.as_deref());
                    (
                        Snapshot::capture_replay(&state, cancel)?,
                        state.revision,
                        buffer,
                        history,
                    )
                };
                let id = live.id().to_owned();
                let request = context.request_id.clone();
                let captured = draft.clone();
                permit
                    .run(cancel, move |token| {
                        let _buffer = buffer;
                        let _history = history;
                        let mut snapshot = snapshot;
                        let stats = captured.as_ref().map(|_| snapshot.recompute_stats());
                        Ok((
                            snapshot
                                .rewind(&id, &request, captured, token)?
                                .map(super::live::Publication::measure),
                            stats,
                            revision,
                        ))
                    })
                    .await
            }
            .await;
            let (events, stats, revision) = match projected {
                Ok(projected) => projected,
                Err(err) if draft.is_some() => {
                    tracing::warn!(session_id=live.id(), %err, "rewind committed but its refresh exceeded projection limits");
                    live.bus.subscribers.retire_lagged();
                    return aux_failure.map_or(Ok(draft), Err);
                }
                Err(err) => return Err(err),
            };
            let mut state = live.state.lock().unwrap();
            if state.revision != revision && draft.is_none() {
                continue;
            }
            if let Some(stats) = stats {
                state.stats = Arc::new(stats);
            }
            for event in events {
                live.bus.send_prepared(&Audience::Session, event);
            }
            return aux_failure.map_or(Ok(draft), Err);
        }
        Err(error(
            ErrorKind::Conflict,
            "session changed while preparing refresh",
        ))
    }

    async fn compact(
        &self,
        mut context: RequestContext,
        instruction: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        let live = self.require_live(&context.session_id, cancel).await?;
        let gate = live.gate.lock(cancel).await?;
        if live.state.lock().unwrap().compact.is_some() {
            return Err(error(ErrorKind::Conflict, "compaction already in progress"));
        }
        let mut agent = live.agent.try_lock().map_err(|_| {
            error(
                ErrorKind::Conflict,
                "session is not idle; interrupt the running turn before compacting",
            )
        })?;
        let agent = agent.as_mut().ok_or_else(missing)?;
        let operation = ControlOperation::new(&live.stop);
        let token = operation.cancel.clone();
        check_cancel(cancel)?;
        let dream = {
            let mut state = live.state.lock().unwrap();
            state.require_open()?;
            if state.compact.is_some()
                || state.compact_tool_update
                || state.active.is_some()
                || !state.preparing.is_empty()
                || !state.queue.is_empty()
                || state.idle_interrupts != 0
            {
                return Err(error(
                    ErrorKind::Conflict,
                    "session is not idle; interrupt the running turn before compacting",
                ));
            }
            let dream = live.dream_session_at(state.dream_generation);
            if let Some(dream) = &dream {
                dream.pause_idle_for_compaction();
            }
            state.compact = Some(operation.clone());
            state.compact_invalidated = false;
            dream
        };
        drop(gate);
        context.session_id = live.id().into();
        let outcome = forward_cancel(
            cancel,
            &token,
            super::native::with_owner(
                &live,
                agent.compact(context.clone(), instruction, token.clone()),
            )
            .instrument(crate::services::ops::session_span(live.id(), None)),
        )
        .await;
        let response = outcome.and_then(|fields| {
            if valid_receipt(&fields) {
                Ok(fields)
            } else {
                Err(error(ErrorKind::Internal, "missing compact token counts"))
            }
        });
        let _gate = live.gate.serial.lock().await;
        if let Ok(counts) = response.as_ref() {
            let model = live.state.lock().unwrap().settings.model.model_name.clone();
            let mut fields = counts.clone();
            fields.insert("model".into(), model.into());
            let mut notice = event(live.id(), &context.request_id, "compact_done", fields, true);
            if let Err(err) = live.persist_report(&mut notice).await {
                let message =
                    format!("compaction completed but its report could not be saved: {err}");
                live.bus.send(
                    &Audience::Session,
                    event(
                        live.id(),
                        &context.request_id,
                        "notice",
                        object(json!({"message":message})),
                        false,
                    ),
                );
            }
            let stats = {
                let state = live.state.lock().unwrap();
                (state.history.clone(), state.tip.clone())
            };
            let stats = self
                .project(&CancellationToken::new(), move || {
                    projection::cold_stats(&stats.0, stats.1)
                })
                .await;
            live.bus.send(&Audience::Session, notice);
            if let Ok(mut stats) = stats {
                let window = live
                    .state
                    .lock()
                    .unwrap()
                    .settings
                    .model
                    .context_window_tokens;
                stats.insert("context_window_tokens".into(), window.into());
                let outbound = super::live::Publication::measure(event(
                    live.id(),
                    &context.request_id,
                    "context_stats",
                    stats.clone(),
                    false,
                ));
                let mut state = live.state.lock().unwrap();
                state.stats = Arc::new(stats);
                live.bus.send_prepared(&Audience::Session, outbound);
            }
        }
        {
            let mut state = live.state.lock().unwrap();
            state.compact = None;
            state.compact_invalidated = false;
        }
        if let Some(dream) = dream {
            if response.is_ok() {
                live.refresh_dream_source();
            }
            dream.resume_idle_after_compaction();
        }
        operation.finished.cancel();
        live.ready.notify_one();
        response
    }

    async fn aside(
        self: &Arc<Self>,
        mut context: RequestContext,
        content: String,
        cancel: &CancellationToken,
        connections: Option<Arc<dyn ConnectionRegistry>>,
    ) -> Result<Document> {
        if content.trim().is_empty() {
            return Err(invalid("empty aside question"));
        }
        super::metadata::validate_request_id(&context.request_id)?;
        let (live, gate) = if self.native.is_some() {
            self.load_locked(&context.session_id, cancel).await?
        } else {
            let live = self.require_live(&context.session_id, cancel).await?;
            let gate = live.gate.lock(cancel).await?;
            (live, gate)
        };
        let operation = ControlOperation::new(&live.stop);
        let token = operation.cancel.clone();
        check_cancel(cancel)?;
        {
            let state = live.state.lock().unwrap();
            state.require_open()?;
            if state.compact_tool_update {
                return Err(error(ErrorKind::Conflict, "session settings are changing"));
            }
            if state.asides.contains_key(&context.request_id) {
                return Err(invalid("aside request_id already in use"));
            }
            if state.asides.len() >= 8 {
                return Err(error(ErrorKind::Overloaded, "too many concurrent asides"));
            }
            if state.idle_interrupts != 0 {
                return Err(error(
                    ErrorKind::Conflict,
                    "session interruption is settling",
                ));
            }
        }
        let snapshot = live.control.lock().unwrap().port.request_snapshot()?;
        {
            let mut state = live.state.lock().unwrap();
            state.require_open()?;
            if state.idle_interrupts != 0 {
                return Err(error(
                    ErrorKind::Conflict,
                    "session interruption is settling",
                ));
            }
            state
                .asides
                .insert(context.request_id.clone(), operation.clone());
        }
        drop(gate);
        context.session_id = live.id().into();
        let request_id = context.request_id.clone();
        let delivery = connections.map(|connections| {
            Arc::new(super::live::AsideEvents::new(live.bus.clone(), connections))
        });
        let events: Arc<dyn crate::boundary::event::EventSink> = match &delivery {
            Some(delivery) => delivery.clone(),
            None => live.bus.clone(),
        };
        let request = AsideRequest {
            context,
            question: content,
            purpose: Some("btw".into()),
            snapshot,
            files: live.files.clone(),
            events,
        };
        if let Some(ops) = &self.bridges.ops {
            ops.metrics.aside_started("btw");
        }
        let mut result = forward_cancel(
            cancel,
            &token,
            self.deps.agents.aside(request, token.clone()).instrument(
                crate::services::ops::session_span(live.id(), Some(&request_id)),
            ),
        )
        .await;
        if result.is_ok()
            && let Some(delivery) = delivery
            && let Some(fence) = delivery.take_fence()
        {
            let written = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(error(ErrorKind::Cancelled, "aside request cancelled")),
                () = token.cancelled() => Err(error(ErrorKind::Cancelled, "aside interrupted")),
                written = fence => written,
            };
            if let Err(err) = written {
                result = Err(err);
            }
        }
        if let Some(ops) = &self.bridges.ops {
            let outcome = match &result {
                Ok(_) => "success",
                Err(err) if err.kind == ErrorKind::Cancelled => "cancelled",
                Err(_) => "error",
            };
            ops.metrics.aside_finished("btw", outcome);
        }
        let mut state = live.state.lock().unwrap();
        state.asides.shift_remove(&request_id);
        operation.finished.cancel();
        result.map(|mut fields| {
            fields.insert("request_id".into(), request_id.into());
            fields
        })
    }
}

impl Resolved {
    async fn writable_log(
        &self,
        gate: &Gate,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn HistoryLog>> {
        gate.check_generation(self.generation())?;
        let log = self.store.open_log(&self.entry, cancel).await?;
        ObservedLog::check_write(&*log, cancel).await?;
        Ok(log)
    }

    async fn save_cold(
        &self,
        gate: &Gate,
        meta: Document,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let log = self.writable_log(gate, cancel).await?;
        check_cancel(cancel)?;
        let outcome = self
            .store
            .save_metadata(&self.entry, meta, &CancellationToken::new())
            .await;
        if outcome
            .as_ref()
            .is_err_and(|err| err.kind == ErrorKind::WriteUncertain)
        {
            ObservedLog::write_fence(
                &*log,
                gate,
                self.generation(),
                history::METADATA_FENCE,
                Vec::new(),
                None,
            )
            .await;
        }
        outcome
    }
}

fn list_projection_full() -> GatewayError {
    error(
        ErrorKind::Overloaded,
        "session list exceeds its byte budget",
    )
}

fn check_cancel(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(error(
            ErrorKind::Cancelled,
            "session operation cancelled before commit",
        ))
    } else {
        Ok(())
    }
}

fn move_destination(presence: &crate::storage::SessionPresence, archive: bool) -> Option<u64> {
    match (&presence.live, &presence.archived, archive) {
        (None, Some(entry), true) | (Some(entry), None, false) => Some(entry.generation),
        _ => None,
    }
}

fn archive_move_error(mut err: GatewayError) -> GatewayError {
    if err.kind == ErrorKind::Unavailable
        && err
            .source
            .as_ref()
            .is_some_and(|source| source.is::<std::io::Error>())
    {
        err.kind = ErrorKind::Conflict;
    }
    err
}

fn effective_options(
    settings: &AgentSettings,
    provider: &ProviderConfig,
) -> (bool, Option<String>) {
    (
        settings
            .thinking
            .unwrap_or_else(|| crate::config::configured_thinking(provider)),
        settings
            .reasoning_effort
            .clone()
            .or_else(|| str_field(&provider.options, "reasoning_effort").map(str::to_owned)),
    )
}

async fn prepare_update(
    config: &dyn ConfigSnapshot,
    mut meta: Document,
    mut settings: AgentSettings,
    update: &SessionUpdate,
) -> Result<(Document, AgentSettings, Document, bool)> {
    let switching = update.agent.is_some();
    let mut fields = Document::new();
    if let Some(title) = &update.title {
        meta.insert("session_name".into(), title.as_str().into());
        fields.insert("title".into(), title.as_str().into());
    }
    if let Some(template) = &update.agent {
        let template = config.template(Some(template))?;
        for key in [
            "system_prompt",
            "tools",
            "thinking",
            "reasoning_effort",
            "yolo",
            "max_turns",
        ] {
            meta.shift_remove(key);
        }
        meta.insert("template_name".into(), template.name.as_str().into());
        fields.insert("agent".into(), template.name.into());
        settings.model = template.model;
        settings.system_prompt = template.system_prompt;
        settings.tool_refs = template.tool_refs;
        settings.skill_patterns = template.skill_patterns;
        settings.rule_patterns = template.rule_patterns;
        settings.max_turns = template.max_turns;
        settings.yolo = template.yolo.unwrap_or_default();
        settings.thinking = None;
        settings.reasoning_effort = None;
    }
    if let Some(id) = &update.model_id {
        settings.model = config.model(id)?;
    }
    if switching || update.model_id.is_some() {
        let model = &settings.model;
        metadata::record_model(&mut meta, model);
        fields.extend(object(
            json!({"model":model.model_name,"model_id":model.model_id,
            "provider_name":model.provider_name,"model_display_name":model.display_name}),
        ));
    }
    if let Some(workspace) = &update.workspace {
        let workspace = metadata::canonical_workspace(workspace).await?;
        settings.workspace = Some(PathBuf::from(&workspace));
        meta.insert("workspace".into(), workspace.into());
    }
    if let Some(tools) = &update.tools {
        settings.tool_refs = tools.clone();
        meta.insert("tools".into(), json!(tools));
    }
    if let Some(thinking) = update.thinking {
        settings.thinking = Some(thinking);
        meta.insert("thinking".into(), thinking.into());
        fields.insert("thinking".into(), thinking.into());
    }
    if let Some(effort) = &update.reasoning_effort {
        settings.reasoning_effort = Some(effort.clone());
        meta.insert("reasoning_effort".into(), effort.as_str().into());
        fields.insert("reasoning_effort".into(), effort.as_str().into());
    }
    if switching {
        let provider = config.provider(&settings.model.provider_name)?;
        let (thinking, effort) = effective_options(&settings, &provider);
        fields.insert("thinking".into(), thinking.into());
        if let Some(effort) = effort {
            fields.insert("reasoning_effort".into(), effort.into());
        }
    }
    if let Some(yolo) = update.yolo {
        settings.yolo = yolo;
        meta.insert("yolo".into(), yolo.into());
    }
    if switching || update.yolo.is_some() {
        fields.insert("yolo".into(), settings.yolo.into());
    }
    let settings_changed = switching
        || update.model_id.is_some()
        || update.workspace.is_some()
        || update.tools.is_some()
        || update.thinking.is_some()
        || update.reasoning_effort.is_some()
        || update.yolo.is_some();
    if !settings_changed && update.title.is_none() {
        return Err(invalid("at least one update field is required"));
    }
    Ok((meta, settings, fields, settings_changed))
}

fn publish_settings_change(live: &Live, context: &RequestContext, fields: Option<Document>) {
    if let Some(fields) = fields {
        live.bus.send(
            &Audience::Session,
            event(
                live.id(),
                &context.request_id,
                "session_state_changed",
                fields,
                false,
            ),
        );
    }
}

fn check_evictable(live: &Live, state: &State) -> Result<()> {
    if state.metadata_fenced {
        return Err(error(
            ErrorKind::WriteUncertain,
            "session metadata requires recovery",
        ));
    }
    if state.compact.is_some() || state.compact_tool_update {
        return Err(error(
            ErrorKind::Conflict,
            "session cannot be released: compacting",
        ));
    }
    if !state.asides.is_empty() {
        return Err(error(
            ErrorKind::Conflict,
            "session cannot be released while an aside is running",
        ));
    }
    if live.bus.subscribers.has_subscribers() {
        return Err(error(
            ErrorKind::Conflict,
            "session cannot be released while subscribed",
        ));
    }
    if live.stored.backend != "file" {
        return Err(error(
            ErrorKind::Conflict,
            format!(
                "session cannot be released: non-durable store '{}'",
                live.stored.backend
            ),
        ));
    }
    if state.active.is_some() || !state.queue.is_empty() || state.idle_interrupts != 0 {
        return Err(error(
            ErrorKind::Conflict,
            "session cannot be released while pinned",
        ));
    }
    Ok(())
}

async fn commit_settings(live: &Live, meta: &Document, cancel: &CancellationToken) -> Result<()> {
    check_cancel(cancel)?;
    live.write_metadata(meta).await
}

impl Core {
    async fn install_agent(
        &self,
        live: &Live,
        owner: &mut Option<Box<dyn Agent>>,
        replacement: super::native::OpenedAgent,
    ) -> Option<Box<dyn Agent>> {
        {
            let mut state = live.state.lock().unwrap();
            replacement.install_projection(&mut state);
            *live.control.lock().unwrap() = replacement.control;
        }
        let mut writer = replacement.agent;
        self.sync_installed_resources(live, writer.as_mut()).await;
        owner.replace(writer)
    }
}

pub(super) async fn close_replaced(live: &Live, agent: Box<dyn Agent>) {
    if let Err(err) = agent.close().await {
        live.state.lock().unwrap().fenced = true;
        tracing::error!(session_id=live.id(), %err, "replaced agent did not close cleanly");
        let message = "Session writes are suspended because the former agent could not close cleanly. Release and resume the session to recover.";
        live.bus.send(
            &Audience::Session,
            event(
                live.id(),
                "",
                "notice",
                object(json!({"message":message})),
                false,
            ),
        );
    }
}

async fn forward_cancel<T>(
    cancel: &CancellationToken,
    operation: &CancellationToken,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::pin!(work);
    tokio::select! {
        biased;
        result = &mut work => result,
        () = cancel.cancelled() => { operation.cancel(); work.await }
    }
}

async fn first_title(
    stored: &Resolved,
    meta: &Document,
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    if str_field(meta, "session_name").is_some_and(|name| !name.is_empty()) {
        return Ok(None);
    }
    let log = stored.store.open_log(&stored.entry, cancel).await?;
    let mut records = log.records(cancel.child_token()).await?;
    let mut image_only = false;
    while let Some(record) = records.next().await {
        let record = record?;
        if str_field(&record, "role") == Some("user")
            && !matches!(
                str_field(&record, "sender"),
                Some("wake" | "system" | "compaction" | "mixed")
            )
        {
            if let Some(title) = str_field(&record, "content").and_then(metadata::title_line) {
                return Ok(Some(title));
            }
            image_only |= record
                .get("media")
                .and_then(Value::as_array)
                .is_some_and(|media| !media.is_empty());
        }
    }
    Ok(image_only.then(|| "[image message]".into()))
}

fn canonical_record(record: &mut Document) {
    record.retain(|_, value| !value.is_null());
    if str_field(record, "role") == Some("assistant") {
        for key in ["content", "reasoning_content", "tool_calls"] {
            record.shift_remove(key);
        }
    }
}

fn fork_readable(record: &Document) -> bool {
    let optional = |key, predicate: fn(&Value) -> bool| {
        record
            .get(key)
            .is_none_or(|value| value.is_null() || predicate(value))
    };
    if ![
        "uuid",
        "parent_uuid",
        "unzip_last_uuid",
        "usage_boundary_uuid",
    ]
    .iter()
    .all(|key| optional(*key, Value::is_string))
    {
        return false;
    }
    match str_field(record, "role") {
        Some("assistant") => {
            !["content", "reasoning_content", "tool_calls"]
                .iter()
                .any(|key| record.contains_key(*key))
                && optional("content_blocks", |blocks| {
                    blocks.as_array().is_some_and(|blocks| {
                        blocks
                            .iter()
                            .all(|block| match block.get("type").and_then(Value::as_str) {
                                Some("text") => block.get("text").is_some_and(Value::is_string),
                                Some("thinking") => {
                                    block.get("thinking").is_none_or(Value::is_string)
                                        && block.get("signature").is_none_or(|value| {
                                            value.is_null() || value.is_string()
                                        })
                                        && block.get("redacted").is_none_or(Value::is_boolean)
                                }
                                Some("tool_use") => {
                                    block.get("id").is_some_and(Value::is_string)
                                        && block.get("name").is_some_and(Value::is_string)
                                        && block.get("input").is_none_or(Value::is_object)
                                }
                                _ => false,
                            })
                    })
                })
        }
        Some("user" | "tool" | "system") => {
            record.get("content_blocks").is_none_or(Value::is_null)
                && optional("media", |value| Vec::<MediaRef>::deserialize(value).is_ok())
        }
        Some("event") => {
            let kind = match str_field(record, "type") {
                Some(kind) => kind,
                None => return false,
            };
            if !optional("session_id", Value::is_string)
                || !optional("request_id", Value::is_string)
            {
                return false;
            }
            match kind {
                "compact_done" => valid_receipt(record),
                "interrupted" => record
                    .get("dropped_request_ids")
                    .and_then(Value::as_array)
                    .is_some_and(|ids| ids.iter().all(Value::is_string)),
                "ask" | "ask_settled" => record
                    .get("questions")
                    .and_then(Value::as_array)
                    .is_some_and(|questions| questions.iter().all(Value::is_object)),
                _ => projection::validate_kinds(Some(&[kind.to_owned()].into())).is_ok(),
            }
        }
        _ => false,
    }
}

#[cfg(test)]
fn remap(mut records: Vec<Document>) -> (Vec<Document>, HashSet<String>) {
    let mut bad_calls = HashSet::new();
    records.retain(|record| fork::readable_record(record, &mut bad_calls));
    let ids: HashMap<_, _> = records
        .iter()
        .filter_map(|record| {
            str_field(record, "uuid").map(|id| (id.to_owned(), uuid::Uuid::new_v4().to_string()))
        })
        .collect();
    let head = records
        .iter()
        .rev()
        .find_map(|record| ids.get(str_field(record, "uuid")?));
    let mut media = HashSet::new();
    for row in &mut records {
        fork::remap_row(row, &ids, head, &mut media);
    }
    (records, media)
}

fn rewind_node(history: &history::History, target: &str) -> Result<(Document, String)> {
    let target = history
        .get(target)
        .ok_or_else(|| invalid(format!("rewind target {target:?} not found")))?;
    if str_field(&target, "role") == Some("event") {
        return Err(invalid(format!(
            "uuid {:?} is not a message node",
            str_field(&target, "uuid").unwrap_or_default()
        )));
    }
    let draft = history::message(&target)
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut parent_id = str_field(&target, "parent_uuid").map(str::to_owned);
    let mut seen = HashSet::new();
    let parent = loop {
        let Some(id) = parent_id.take() else {
            break object(json!({"role":"system","content":"[rewind_to_root]"}));
        };
        if !seen.insert(id.clone()) {
            return Err(invalid("rewind target has a parent cycle"));
        }
        let parent = history
            .get(&id)
            .ok_or_else(|| invalid(format!("parent uuid {id} not found")))?;
        if str_field(&parent, "role") != Some("event") {
            let mut copied = Document::new();
            for key in [
                "role",
                "content",
                "reasoning_content",
                "content_blocks",
                "tool_calls",
                "tool_call_id",
                "tool_success",
                "media",
                "origin_session_id",
                "sender",
                "workspace",
                "model_name",
                "parent_uuid",
                "unzip_last_uuid",
            ] {
                if let Some(value) = parent.get(key) {
                    copied.insert(key.into(), value.clone());
                }
            }
            if let Some(model) = parent
                .get("usage")
                .and_then(|usage| usage.get("model"))
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
            {
                copied.insert("model_name".into(), model.into());
            }
            canonical_record(&mut copied);
            break copied;
        }
        parent_id = str_field(&parent, "parent_uuid").map(str::to_owned);
    };
    Ok((parent, draft))
}

pub(super) async fn flush(live: &Live) -> Result<()> {
    let (meta, revision) = {
        let state = live.state.lock().unwrap();
        if !state.dirty {
            return Ok(());
        }
        if state.fenced {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session usage requires authoritative metadata recovery",
            ));
        }
        let mut meta = (*state.meta).clone();
        meta.insert("usage".into(), Value::Object(state.usage.clone()));
        (meta, state.usage_revision)
    };
    live.save(meta).await?;
    let mut state = live.state.lock().unwrap();
    if state.usage_revision == revision {
        state.dirty = false;
    }
    Ok(())
}

#[async_trait]
impl SessionMaintenance for Sessions {
    async fn evict_idle(&self, cancel: &CancellationToken) -> Result<Vec<String>> {
        self.job(cancel, |core, cancel| async move {
            let config = core.deps.config.snapshot()?;
            let policy = config
                .effective()
                .get("sessions")
                .and_then(|v| v.get("eviction"));
            if policy
                .and_then(|v| v.get("enabled"))
                .and_then(Value::as_bool)
                == Some(false)
            {
                return Ok(Vec::new());
            }
            let ttl = policy
                .and_then(|v| v.get("idle_ttl_seconds"))
                .and_then(Value::as_f64)
                .unwrap_or(1800.0);
            let sessions: Vec<_> = core.live.lock().unwrap().values().cloned().collect();
            let mut result = Vec::new();
            for live in sessions {
                if cancel.is_cancelled() {
                    return Err(error(ErrorKind::Cancelled, "eviction cancelled"));
                }
                let Ok(_guard) = live.gate.serial.clone().try_lock_owned() else {
                    continue;
                };
                if live.state.lock().unwrap().touched.elapsed().as_secs_f64() < ttl {
                    continue;
                }
                let id = live.id().to_owned();
                match core.evict(live, "idle").await {
                    Ok(()) => result.push(id),
                    Err(err) if err.kind == ErrorKind::Conflict => {}
                    Err(err) => tracing::error!(session_id=id,%err,"session eviction failed"),
                }
            }
            Ok(result)
        })
        .await
    }

    async fn archive_stale(&self, cancel: &CancellationToken) -> Result<Vec<String>> {
        self.job(cancel, |core, cancel| async move {
            let config = core.deps.config.snapshot()?;
            let days = config
                .effective()
                .get("sessions")
                .and_then(|v| v.get("archive"))
                .and_then(|v| v.get("idle_days"))
                .and_then(Value::as_f64)
                .unwrap_or(90.0);
            if days <= 0.0 {
                return Ok(Vec::new());
            }
            let cutoff = chrono::Local::now().timestamp() as f64 - days * 86_400.0;
            if let Some(native) = &core.native {
                core.recover_pending_moves(&native.storage, false, &cancel)
                    .await?;
            }
            let mut source = core
                .deps
                .file_store
                .summaries(StorageArea::Live, cancel.child_token())
                .await?;
            let mut result = Vec::new();
            while let Some(summary) = source.next().await {
                let summary = summary?;
                let id = summary.session.id;
                check_cancel(&cancel)?;
                if metadata::activity_time(&id, &summary.metadata)
                    .is_none_or(|activity| activity >= cutoff)
                    || metadata::tags(&summary.metadata)
                        .iter()
                        .any(|tag| tag == "pin")
                {
                    continue;
                }
                let gate = core.gate(&id);
                let Ok(_guard) = gate.serial.clone().try_lock_owned() else {
                    continue;
                };
                match core.archive(&id, true, Some(cutoff), &cancel).await {
                    Ok(report) if report.get("changed").and_then(Value::as_bool) == Some(true) => {
                        result.push(id)
                    }
                    Ok(_) => {}
                    Err(err) if err.kind == ErrorKind::Cancelled => return Err(err),
                    Err(err) if matches!(err.kind, ErrorKind::Conflict | ErrorKind::NotFound) => {
                        tracing::warn!(session_id=id,%err,"Archive sweep: skipping candidate");
                    }
                    Err(err) => tracing::error!(session_id=id,%err,"session archival failed"),
                }
            }
            Ok(result)
        })
        .await
    }

    async fn compress_archived(&self, cancel: &CancellationToken) -> Result<usize> {
        self.job(cancel, |core, cancel| async move {
            core.deps
                .file_store
                .compress_archived(ArchiveBudget::default(), &cancel)
                .await
        })
        .await
    }

    async fn flush_usage(&self, cancel: &CancellationToken) -> Result<()> {
        self.job(cancel, |core, cancel| async move {
            let sessions: Vec<_> = core.live.lock().unwrap().values().cloned().collect();
            let mut result = Ok(());
            for live in sessions {
                let _guard = live.gate.lock(&cancel).await?;
                if core
                    .live(live.id())
                    .is_some_and(|current| Arc::ptr_eq(&current, &live))
                {
                    result = result.and(flush(&live).await);
                }
            }
            result
        })
        .await
    }
}

#[cfg(test)]
mod tests;
