use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, Result,
    agent::AsideRequest,
    event::Audience,
    message::RequestContext,
    services::SessionMaintenance,
    session::SessionStatus,
    storage::{ArchiveBudget, HistoryLog, StorageArea},
};
use crate::session::api::{
    CreateSession, SessionHttp, SessionIdentity, SessionListChange, SessionListFilter,
    SessionListRow, SessionListWatch, SessionStatusView, SessionUpdate,
};

use super::{
    Core, Live, Resolved, Sessions, error, history, invalid,
    live::{changed, event},
    metadata::{self, new_id, now, object, put, str_field},
    missing,
    projection::{self, Snapshot},
};

#[async_trait]
impl SessionHttp for Sessions {
    async fn create(
        &self,
        request: CreateSession,
        cancel: &CancellationToken,
    ) -> Result<SessionIdentity> {
        self.job(cancel, move |core, cancel| async move {
            let live = core.create(request, &cancel).await?;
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
            let (live, _gate) = core.load_locked(&id, &cancel).await?;
            if let Some(agent) = agent {
                core.adopt(
                    &live,
                    CreateSession {
                        agent: Some(agent),
                        ..CreateSession::default()
                    },
                    &cancel,
                )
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
            core.fork(&source, &target, &cancel).await
        })
        .await
    }

    async fn canonical_session_id(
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

    async fn get(&self, id: &str, cancel: &CancellationToken) -> Result<Document> {
        let live = self.core.require_live(id, cancel).await?;
        let snapshot = Snapshot::capture(&live.state.lock().unwrap());
        let tools = projection::tools(&live, &snapshot.settings);
        self.core
            .project(cancel, move || snapshot.get(live.id(), &tools))
            .await
    }

    async fn info(&self, id: &str, cancel: &CancellationToken) -> Result<Document> {
        let live = self.core.require_live(id, cancel).await?;
        let snapshot = Snapshot::capture(&live.state.lock().unwrap());
        let tools = projection::tools(&live, &snapshot.settings);
        let provider = self
            .core
            .deps
            .config
            .snapshot()?
            .provider(&snapshot.settings.model.provider_name)?;
        let thinking = snapshot
            .settings
            .thinking
            .or_else(|| provider.options.get("thinking").and_then(Value::as_bool))
            .unwrap_or(false);
        let effort = snapshot
            .settings
            .reasoning_effort
            .clone()
            .or_else(|| str_field(&provider.options, "reasoning_effort").map(str::to_owned));
        self.core
            .project(cancel, move || {
                snapshot.info(&tools, &provider.base_url, thinking, effort.as_deref())
            })
            .await
    }

    async fn status(&self, id: &str, cancel: &CancellationToken) -> Result<SessionStatusView> {
        let live = self.core.require_live(id, cancel).await?;
        let state = live.state.lock().unwrap();
        Ok(SessionStatusView {
            session_id: live.id().into(),
            status: state.status(),
            last_turn_end: str_field(&state.meta, "last_turn_end").map(str::to_owned),
            last_turn_subtype: str_field(&state.meta, "last_turn_subtype").map(str::to_owned),
        })
    }

    async fn branches(&self, id: &str, cancel: &CancellationToken) -> Result<Document> {
        let live = self.core.require_live(id, cancel).await?;
        let snapshot = Snapshot::capture(&live.state.lock().unwrap());
        self.core.project(cancel, move || snapshot.branches()).await
    }

    async fn cache(&self, id: &str, limit: usize, cancel: &CancellationToken) -> Result<Document> {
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

    async fn list(
        &self,
        filter: SessionListFilter,
        cancel: &CancellationToken,
    ) -> Result<Vec<SessionListRow>> {
        self.core.list(filter, cancel).await
    }

    async fn watch_list(&self, cancel: CancellationToken) -> Result<SessionListWatch> {
        let changes = self.core.list.subscribe((), cancel.clone())?;
        let rows = self
            .core
            .list(SessionListFilter::default(), &cancel)
            .await?;
        Ok(SessionListWatch { rows, changes })
    }

    async fn list_row(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<SessionListRow>> {
        let config = self.core.deps.config.snapshot()?;
        if let Some(live) = self.core.live(id) {
            return self.core.live_row(live, cancel).await;
        }
        let Some(stored) = self
            .core
            .resolve(id, cancel)
            .await?
            .filter(|found| found.entry.area == StorageArea::Live)
        else {
            return Ok(None);
        };
        let meta = stored
            .store
            .metadata(&stored.entry, cancel)
            .await?
            .unwrap_or_default();
        let (_, settings) =
            metadata::template_settings(&*config, str_field(&meta, "template_name"), &meta, true)?;
        let first = first_title(&stored, &meta, cancel).await?;
        Ok(projection::row(
            stored.entry.id,
            &meta,
            &settings,
            SessionStatus::Inactive,
            first.as_deref(),
        ))
    }

    async fn list_archived(&self, cancel: &CancellationToken) -> Result<Vec<Document>> {
        let config = self.core.deps.config.snapshot()?;
        let mut rows = Vec::new();
        let mut summaries = self
            .core
            .deps
            .file_store
            .summaries(StorageArea::Archived, cancel.child_token())
            .await?;
        while let Some(summary) = summaries.next().await {
            let summary = summary?;
            let meta = &summary.metadata;
            let tags = metadata::tags(meta);
            let (_, settings) = metadata::template_settings(
                &*config,
                str_field(meta, "template_name"),
                meta,
                true,
            )?;
            let id = summary.session.id;
            rows.push((metadata::sort_time(&id,meta), object(json!({"id":id,"name":str_field(meta,"session_name").or(summary.first_user_message.as_deref()),
                "workspace":meta.get("workspace"),"template_name":meta.get("template_name"),"last_interaction":meta.get("last_interaction"),"archived_at":meta.get("archived_at"),"tags":tags,
                "model_id":settings.model.model_id,"model_name":settings.model.model_name,"provider_name":settings.model.provider_name,"model_display_name":settings.model.display_name}))));
        }
        rows.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| str_field(&a.1, "id").cmp(&str_field(&b.1, "id")))
        });
        Ok(rows.into_iter().map(|(_, row)| row).collect())
    }

    async fn update(
        &self,
        context: RequestContext,
        update: SessionUpdate,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.job(cancel, move |core, cancel| async move {
            let live = core.require_live(&context.session_id, &cancel).await?;
            let _gate = live.gate.lock(&cancel).await?;
            core.update(&live, context, update, &cancel).await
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
            let found = core.resolved_live(&id, &cancel).await?;
            let gate = core.gate(&found.entry.id);
            let _guard = gate.lock(&cancel).await?;
            let found = core.resolved_live(&found.entry.id, &cancel).await?;
            if let Some(live) = core.live(&found.entry.id) {
                let mut meta = (*live.state.lock().unwrap().meta).clone();
                let (result, changed) = metadata::apply_tags(live.id(), &mut meta, add, remove)?;
                if changed {
                    live.state.lock().unwrap().require_open()?;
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
                    found
                        .store
                        .save_metadata(&found.entry, meta, &CancellationToken::new())
                        .await?;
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
            let found = core.resolved_live(&id, &cancel).await?;
            let gate = core.gate(&found.entry.id);
            let _guard = gate.lock(&cancel).await?;
            if let Some(live) = core.live(&found.entry.id) {
                core.evict(live).await?;
                return Ok((true, "released".into()));
            }
            core.resolved_live(&found.entry.id, &cancel).await?;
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
            let found = core.resolve(&id, &cancel).await?.ok_or_else(missing)?;
            let gate = core.gate(&found.entry.id);
            let _guard = gate.lock(&cancel).await?;
            core.archive(&found.entry.id, desired, None, &cancel).await
        })
        .await
    }

    async fn compact(
        &self,
        context: RequestContext,
        instruction: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<(i64, i64)> {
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
            core.aside(context, content, &cancel).await
        })
        .await
    }
}

impl Core {
    async fn live_row(
        &self,
        live: Arc<Live>,
        cancel: &CancellationToken,
    ) -> Result<Option<SessionListRow>> {
        let (meta, settings, status) = {
            let state = live.state.lock().unwrap();
            (state.meta.clone(), state.settings.clone(), state.status())
        };
        let first = first_title(&live.stored, &meta, cancel).await?;
        Ok(projection::row(
            live.id().into(),
            &meta,
            &settings,
            status,
            first.as_deref(),
        ))
    }

    async fn list(
        &self,
        filter: SessionListFilter,
        cancel: &CancellationToken,
    ) -> Result<Vec<SessionListRow>> {
        let config = self.deps.config.snapshot()?;
        let mut rows = Vec::new();
        let live: Vec<_> = self.live.lock().unwrap().values().cloned().collect();
        let mut seen: HashSet<String> = live.iter().map(|live| live.id().to_owned()).collect();
        for live in live {
            if let Some(row) = self.live_row(live, cancel).await? {
                rows.push(row);
            }
        }
        if filter
            .statuses
            .as_ref()
            .is_none_or(|statuses| statuses.contains(&SessionStatus::Inactive))
        {
            for (_, store) in self.stores() {
                let mut summaries = store
                    .summaries(StorageArea::Live, cancel.child_token())
                    .await?;
                while let Some(summary) = summaries.next().await {
                    let summary = summary?;
                    if !seen.insert(summary.session.id.clone()) {
                        continue;
                    }
                    let (_, settings) = metadata::template_settings(
                        &*config,
                        str_field(&summary.metadata, "template_name"),
                        &summary.metadata,
                        true,
                    )?;
                    if let Some(row) = projection::row(
                        summary.session.id,
                        &summary.metadata,
                        &settings,
                        SessionStatus::Inactive,
                        summary.first_user_message.as_deref(),
                    ) {
                        rows.push(row);
                    }
                }
            }
        }
        self.project(cancel, move || {
            rows.retain(|row| {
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
            });
            rows.sort_by(|a, b| {
                let inactive =
                    |row: &SessionListRow| str_field(&row.fields, "status") == Some("inactive");
                inactive(a)
                    .cmp(&inactive(b))
                    .then_with(|| b.sort_time.total_cmp(&a.sort_time))
                    .then_with(|| a.id.cmp(&b.id))
            });
            rows
        })
        .await
    }

    async fn update(
        &self,
        live: &Live,
        context: RequestContext,
        update: SessionUpdate,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let config = self.deps.config.snapshot()?;
        let mut meta = (*live.state.lock().unwrap().meta).clone();
        let template_switch = update.agent.is_some();
        let has_settings = template_switch
            || update.model_id.is_some()
            || update.thinking.is_some()
            || update.reasoning_effort.is_some()
            || update.yolo.is_some()
            || update.workspace.is_some()
            || update.tools.is_some();
        if let Some(title) = &update.title {
            metadata::validate_title(title)?;
        }
        if let Some(agent) = &update.agent {
            let template = config.template(Some(agent))?;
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
            put(&mut meta, "template_name", template.name.into());
            metadata::record_model(&mut meta, &template.model);
        }
        if let Some(id) = &update.model_id {
            metadata::record_model(&mut meta, &config.model(id)?);
        }
        let workspace = match update.workspace.as_deref() {
            Some(workspace) => Some(metadata::canonical_workspace(workspace).await?),
            None => None,
        };
        for (key, value) in [
            ("session_name", json!(update.title)),
            ("thinking", json!(update.thinking)),
            ("reasoning_effort", json!(update.reasoning_effort)),
            ("yolo", json!(update.yolo)),
            ("workspace", json!(workspace)),
            ("tools", json!(update.tools)),
        ] {
            if !value.is_null() {
                put(&mut meta, key, value);
            }
        }
        if has_settings {
            self.configure(live, meta, template_switch, cancel).await?;
        } else {
            live.state.lock().unwrap().require_open()?;
            live.save(meta).await?;
        }
        let state = live.state.lock().unwrap();
        let mut fields = Document::new();
        if update.model_id.is_some() || template_switch {
            let model = &state.settings.model;
            fields.extend(object(json!({"model":model.model_name,"model_id":model.model_id,"provider_name":model.provider_name,"model_display_name":model.display_name})));
        }
        for (key, value) in [
            ("agent", json!(update.agent)),
            ("title", json!(update.title)),
            ("thinking", json!(update.thinking)),
            ("reasoning_effort", json!(update.reasoning_effort)),
            ("yolo", json!(update.yolo)),
        ] {
            if !value.is_null() {
                fields.insert(key.into(), value);
            }
        }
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

    async fn evict(&self, live: Arc<Live>) -> Result<()> {
        if self
            .live(live.id())
            .is_none_or(|current| !Arc::ptr_eq(&current, &live))
        {
            return Err(error(
                ErrorKind::Conflict,
                "session owner changed before release",
            ));
        }
        {
            let mut state = live.state.lock().unwrap();
            if live.stored.backend != "file"
                || state.active.is_some()
                || state.compact.is_some()
                || state.aside.is_some()
                || !state.queue.is_empty()
                || state.idle_interrupts != 0
                || live.bus.subscribers.has_subscribers()
            {
                return Err(error(
                    ErrorKind::Conflict,
                    "session cannot be released while pinned",
                ));
            }
            state.closing = true;
        }
        if let Err(err) = flush(&live).await {
            live.state.lock().unwrap().closing = false;
            live.ready.notify_one();
            return Err(err);
        }
        let closed = live.close().await;
        self.live.lock().unwrap().remove(live.id());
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
        let found = self.resolve(id, cancel).await?.ok_or_else(missing)?;
        let id = &found.entry.id;
        let already = found.entry.area == StorageArea::Archived;
        let outcome = |archived, changed, detail| {
            Ok(object(
                json!({"session_id":id,"archived":archived,"changed":changed,"detail":detail}),
            ))
        };
        if auto_cutoff.is_some() && self.live(id).is_some() {
            return outcome(false, false, "session is loaded");
        }
        if !already && found.backend == "file" && auto_cutoff.is_none() {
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
                "memory sessions cannot be archived",
            ));
        }
        let commit = CancellationToken::new();
        if desired {
            let meta = found
                .store
                .metadata(&found.entry, cancel)
                .await?
                .unwrap_or_default();
            if let Some(cutoff) = auto_cutoff {
                let activity = metadata::sort_time(id, &meta);
                if activity == 0.0
                    || activity >= cutoff
                    || metadata::tags(&meta).iter().any(|tag| tag == "pin")
                {
                    return outcome(false, false, "not stale");
                }
            }
            if str_field(&meta, "session_name").is_none() && metadata::tags(&meta).is_empty() {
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
            if let Some(live) = self.live(id) {
                self.evict(live).await?;
            }
            found.store.archive(id, &commit).await?;
            if let Err(err) = self.deps.wake.cancel_for_session(id, &commit).await {
                tracing::error!(session_id=id,%err,"archive committed but wake cleanup failed");
            }
            if let Err(err) = self.deps.cache.clear(id, &commit).await {
                tracing::warn!(session_id=id,%err,"archive cache cleanup failed");
            }
        } else {
            found.store.restore(id, &commit).await?;
            let refresh = async {
                let found = self.resolved_live(id, &commit).await?;
                let mut meta = found
                    .store
                    .metadata(&found.entry, &commit)
                    .await?
                    .unwrap_or_default();
                meta.insert("last_interaction".into(), now().into());
                found.store.save_metadata(&found.entry, meta, &commit).await
            };
            if let Err(err) = refresh.await {
                tracing::warn!(session_id=id,%err,"restored session activity save failed");
            }
        }
        changed(&self.list, id);
        self.list
            .publish(SessionListChange::ArchiveChanged, |_| 16, |_| true);
        outcome(desired, true, if desired { "archived" } else { "restored" })
    }

    async fn fork(
        &self,
        id: &str,
        target: &str,
        cancel: &CancellationToken,
    ) -> Result<(String, Option<String>)> {
        let live = self.require_live(id, cancel).await?;
        let _gate = live.gate.lock(cancel).await?;
        live.state.lock().unwrap().require_open()?;
        let mut source = live.log.records(cancel.child_token()).await?;
        let mut records = Vec::new();
        let mut draft = (target == "current").then(String::new);
        while let Some(record) = source.next().await {
            let record = record?;
            if str_field(&record, "uuid") == Some(target) {
                if str_field(&record, "role") == Some("event") {
                    return Err(missing());
                }
                let message = history::message(&record);
                draft = Some(str_field(&message, "content").unwrap_or_default().into());
                break;
            }
            records.push(record);
        }
        if draft.is_none() {
            return Err(missing());
        }
        let (parent, settings) = {
            let state = live.state.lock().unwrap();
            (state.meta.clone(), state.settings.clone())
        };
        let child = new_id();
        let gate = self.gate(&child);
        let _child = gate.lock(cancel).await?;
        let entry = live.stored.store.claim(&child, cancel).await?;
        let (records, media) = self.project(cancel, move || remap(records)).await?;
        let commit = CancellationToken::new();
        let files = live.stored.store.files(&entry, &commit).await?;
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
        let child_log = live.stored.store.open_log(&entry, &commit).await?;
        child_log.append(records, &commit).await?;
        let mut meta = object(
            json!({"forked_from":live.id(),"last_interaction":now(),"workspace":settings.workspace,"template_name":parent.get("template_name"),
            "system_prompt":settings.system_prompt,"append_system_prompt":settings.append_system_prompt,"tools":settings.tool_refs,"max_turns":settings.max_turns,
            "yolo":settings.yolo,"thinking":settings.thinking,"reasoning_effort":settings.reasoning_effort}),
        );
        meta.retain(|_, value| !value.is_null());
        metadata::record_model(&mut meta, &settings.model);
        let live = self
            .open(
                Resolved {
                    store: live.stored.store.clone(),
                    backend: live.stored.backend,
                    entry,
                },
                meta,
                gate,
                true,
                &commit,
            )
            .await?;
        Ok((live.id().into(), draft))
    }

    async fn rewind(
        &self,
        live: &Live,
        context: RequestContext,
        target: String,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        let snapshot = {
            let state = live.state.lock().unwrap();
            state.require_open()?;
            if state.compact.is_some()
                || (target != "current" && (state.active.is_some() || !state.queue.is_empty()))
            {
                return Err(error(ErrorKind::Conflict, "session must be idle to rewind"));
            }
            Snapshot::capture(&state)
        };
        let mut configure_error = None;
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
            if cancel.is_cancelled() {
                return Err(error(
                    ErrorKind::Cancelled,
                    "rewind cancelled before commit",
                ));
            }
            live.log
                .append(vec![node], &CancellationToken::new())
                .await?;
            let settings = live.state.lock().unwrap().settings.clone();
            let result = agent
                .as_mut()
                .ok_or_else(missing)?
                .configure(settings, &CancellationToken::new())
                .await;
            if let Err(err) = result {
                live.state.lock().unwrap().fenced = true;
                configure_error = Some(err);
            }
            Some(draft)
        };
        let durable = CancellationToken::new();
        let cancel = if draft.is_some() { &durable } else { cancel };
        for _ in 0..4 {
            let (snapshot, revision) = {
                let state = live.state.lock().unwrap();
                if state.snapshot_overflow {
                    return Err(error(
                        ErrorKind::Overloaded,
                        "live session snapshot is too large",
                    ));
                }
                (Snapshot::capture(&state), state.revision)
            };
            let id = live.id().to_owned();
            let request = context.request_id.clone();
            let captured = draft.clone();
            let (events, stats) = self
                .project(cancel, move || {
                    let mut snapshot = snapshot;
                    let stats = captured.as_ref().map(|_| snapshot.recompute_stats());
                    (snapshot.rewind(&id, &request, captured), stats)
                })
                .await?;
            let mut state = live.state.lock().unwrap();
            if state.revision != revision && draft.is_none() {
                continue;
            }
            if let Some(stats) = stats {
                state.stats = stats;
            }
            for event in events {
                live.bus.send(&Audience::Session, event);
            }
            return configure_error.map_or(Ok(draft), Err);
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
    ) -> Result<(i64, i64)> {
        let live = self.require_live(&context.session_id, cancel).await?;
        let gate = live.gate.lock(cancel).await?;
        let mut agent = live
            .agent
            .try_lock()
            .map_err(|_| error(ErrorKind::Conflict, "session agent is in use"))?;
        let token = live.stop.child_token();
        {
            let mut state = live.state.lock().unwrap();
            state.require_open()?;
            if state.active.is_some() || !state.queue.is_empty() {
                return Err(error(ErrorKind::Conflict, "session is busy"));
            }
            state.compact = Some(token.clone());
        }
        drop(gate);
        context.session_id = live.id().into();
        let outcome = forward_cancel(
            cancel,
            &token,
            agent.as_mut().ok_or_else(missing)?.compact(
                context.clone(),
                instruction,
                token.clone(),
            ),
        )
        .await;
        let response = outcome.and_then(|fields| {
            let count = |key| {
                fields.get(key).and_then(Value::as_i64).ok_or_else(|| {
                    error(ErrorKind::Internal, format!("missing compact count {key}"))
                })
            };
            Ok((count("original_tokens")?, count("compressed_tokens")?))
        });
        let _gate = live.gate.serial.lock().await;
        live.state.lock().unwrap().compact = None;
        if let Ok((original, compressed)) = response.as_ref() {
            let model = live.state.lock().unwrap().settings.model.model_name.clone();
            let notice = event(
                live.id(),
                &context.request_id,
                "compact_done",
                object(
                    json!({"original_tokens":original,"compressed_tokens":compressed,"model":model}),
                ),
                true,
            );
            if let Err(err) = live.persist_event(&notice).await {
                tracing::error!(%err,"compact report persistence failed");
            }
            live.bus.send(&Audience::Session, notice);
        }
        live.ready.notify_one();
        response
    }

    async fn aside(
        &self,
        mut context: RequestContext,
        content: String,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        if content.trim().is_empty() {
            return Err(invalid("empty aside question"));
        }
        super::metadata::validate_request_id(&context.request_id)?;
        let (live, gate) = self.load_locked(&context.session_id, cancel).await?;
        let snapshot = live.control.lock().unwrap().request_snapshot()?;
        let token = live.stop.child_token();
        {
            let mut state = live.state.lock().unwrap();
            state.require_open()?;
            if state.aside.is_some() {
                return Err(error(
                    ErrorKind::Conflict,
                    "session already has an aside in progress",
                ));
            }
            state.aside = Some(token.clone());
        }
        drop(gate);
        context.session_id = live.id().into();
        let request_id = context.request_id.clone();
        let request = AsideRequest {
            context,
            question: content,
            purpose: Some("aside".into()),
            snapshot,
            files: live.files.clone(),
            events: live.bus.clone(),
        };
        let result = forward_cancel(
            cancel,
            &token,
            self.deps.agents.aside(request, token.clone()),
        )
        .await;
        live.state.lock().unwrap().aside = None;
        result.map(|mut fields| {
            fields.insert("request_id".into(), request_id.into());
            fields
        })
    }
}

async fn forward_cancel<T>(
    cancel: &CancellationToken,
    operation: &CancellationToken,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::pin!(work);
    tokio::select! {
        result = &mut work => result,
        () = cancel.cancelled() => { operation.cancel(); work.await }
    }
}

async fn first_title(
    stored: &Resolved,
    meta: &Document,
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    if str_field(meta, "session_name").is_some() {
        return Ok(None);
    }
    let log = stored.store.open_log(&stored.entry, cancel).await?;
    let mut records = log.records(cancel.child_token()).await?;
    while let Some(record) = records.next().await {
        let record = record?;
        if str_field(&record, "role") == Some("user")
            && !matches!(
                str_field(&record, "sender"),
                Some("wake" | "system" | "compaction")
            )
        {
            if let Some(title) = str_field(&record, "content").and_then(metadata::title_line) {
                return Ok(Some(title));
            }
            if record
                .get("media")
                .and_then(Value::as_array)
                .is_some_and(|media| !media.is_empty())
            {
                return Ok(Some("[image message]".into()));
            }
        }
    }
    Ok(None)
}

fn remap(mut records: Vec<Document>) -> (Vec<Document>, HashSet<String>) {
    let ids: HashMap<_, _> = records
        .iter()
        .filter_map(|record| {
            str_field(record, "uuid").map(|id| (id.to_owned(), uuid::Uuid::new_v4().to_string()))
        })
        .collect();
    let head = records
        .iter()
        .rev()
        .find_map(|record| ids.get(str_field(record, "uuid")?))
        .cloned();
    let mut media = HashSet::new();
    for record in &mut records {
        for key in [
            "uuid",
            "parent_uuid",
            "unzip_last_uuid",
            "usage_boundary_uuid",
        ] {
            if let Some(uuid) = str_field(record, key) {
                let value = ids.get(uuid).or(if key == "usage_boundary_uuid" {
                    head.as_ref()
                } else {
                    None
                });
                put(record, key, json!(value));
            }
        }
        if let Some(refs) = record.get("media").and_then(Value::as_array) {
            media.extend(
                refs.iter()
                    .filter_map(|v| v.get("id").and_then(Value::as_str))
                    .map(str::to_owned),
            );
        }
    }
    (records, media)
}

fn rewind_node(history: &history::History, target: &str) -> Result<(Document, String)> {
    let target = history
        .get(target)
        .ok_or_else(|| invalid("rewind target not found"))?;
    if str_field(&target, "role") == Some("event") {
        return Err(invalid("rewind target is not a message"));
    }
    let draft = history::message(&target)
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let parent = history
        .chain(str_field(&target, "parent_uuid").map(str::to_owned), false)
        .pop();
    let mut parent = if let Some(node) = parent {
        if str_field(&node, "role") == Some("event") {
            let chain = history.chain(str_field(&node, "uuid").map(str::to_owned), false);
            chain
                .into_iter()
                .rev()
                .find(|doc| str_field(doc, "role") != Some("event"))
        } else {
            Some(node)
        }
    } else {
        None
    }
    .map_or_else(
        || object(json!({"role":"system","content":"[rewind_to_root]"})),
        |node| (*node).clone(),
    );
    for key in ["usage", "stop_reason", "ts"] {
        parent.shift_remove(key);
    }
    Ok((parent, draft))
}

pub(super) async fn flush(live: &Live) -> Result<()> {
    let (meta, revision) = {
        let state = live.state.lock().unwrap();
        if !state.dirty {
            return Ok(());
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
                match core.evict(live).await {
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
            let mut source = core
                .deps
                .file_store
                .summaries(StorageArea::Live, cancel.child_token())
                .await?;
            let mut result = Vec::new();
            while let Some(summary) = source.next().await {
                let summary = summary?;
                let id = summary.session.id;
                let activity = metadata::sort_time(&id, &summary.metadata);
                if activity == 0.0 || activity >= cutoff {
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
                    Err(err) if matches!(err.kind, ErrorKind::Conflict | ErrorKind::NotFound) => {}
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
