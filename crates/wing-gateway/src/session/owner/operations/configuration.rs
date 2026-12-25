use crate::boundary::storage::HistoryRecord;
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result, ResultStream,
    agent::{Agent, AgentSettings},
    message::RequestContext,
    storage::{HistoryLog, SessionStore, StoredSession},
};

use super::{Live, error, metadata, str_field};

const TOOL_SETTINGS_INTENT: &str = "owner_tool_settings";

pub(in crate::session::owner) struct Change {
    pub context: RequestContext,
    pub before: Arc<Document>,
    pub meta: Document,
    pub settings: AgentSettings,
    pub replacing: bool,
    pub restriction_only: bool,
    pub yolo_changed: bool,
    pub changed_fields: Option<Document>,
}

#[derive(Deserialize, Serialize)]
pub(in crate::session::owner) struct ToolSettingsIntent {
    old_tools: Vec<String>,
    new_tools: Vec<String>,
    change: Document,
    previous_tip: Option<String>,
    reminder_uuid: Option<String>,
}

fn patch(before: &Document, after: &Document) -> Document {
    before
        .keys()
        .chain(after.keys())
        .filter(|key| before.get(*key) != after.get(*key))
        .map(|key| (key.clone(), after.get(key).cloned().unwrap_or(Value::Null)))
        .collect()
}

fn apply_patch(current: &Document, change: Document) -> Document {
    let mut merged = current.clone();
    for (key, value) in change {
        metadata::put(&mut merged, &key, value);
    }
    merged
}

pub(super) fn merge_metadata(current: &Document, before: &Document, after: &Document) -> Document {
    apply_patch(current, patch(before, after))
}

impl ToolSettingsIntent {
    pub(in crate::session::owner) async fn prepare(
        live: &Live,
        before: &Document,
        after: &Document,
        old: &AgentSettings,
        new: &AgentSettings,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        if read(&*live.log, cancel).await?.is_some() {
            return Err(error(
                ErrorKind::WriteUncertain,
                "tool settings need recovery before updating",
            ));
        }
        let intent = Self {
            old_tools: old.tool_refs.clone(),
            new_tools: new.tool_refs.clone(),
            change: patch(before, after),
            previous_tip: live.state.lock().unwrap().tip.clone(),
            reminder_uuid: None,
        };
        intent.write(&*live.log, cancel).await?;
        Ok(intent)
    }

    async fn write(&self, log: &dyn HistoryLog, cancel: &CancellationToken) -> Result<()> {
        let Value::Object(data) =
            serde_json::to_value(self).expect("tool settings intent serializes")
        else {
            unreachable!()
        };
        log.write_aux(TOOL_SETTINGS_INTENT, data, cancel).await
    }
}

async fn read(
    log: &dyn HistoryLog,
    cancel: &CancellationToken,
) -> Result<Option<ToolSettingsIntent>> {
    let Some(data) = log.read_aux(TOOL_SETTINGS_INTENT, cancel).await? else {
        return Ok(None);
    };
    let decode = || {
        let tools = |key| Vec::<String>::deserialize(data.get(key)?).ok();
        let optional =
            |key| Option::<String>::deserialize(data.get(key).unwrap_or(&Value::Null)).ok();
        let change = data.get("change")?;
        if crate::boundary::json::history_literal(change).is_some() {
            return None;
        }
        Some(ToolSettingsIntent {
            old_tools: tools("old_tools")?,
            new_tools: tools("new_tools")?,
            change: crate::storage::metadata_fields(change.as_object()?)?,
            previous_tip: optional("previous_tip")?,
            reminder_uuid: optional("reminder_uuid")?,
        })
    };
    decode().map(Some).ok_or_else(|| {
        error(
            ErrorKind::WriteUncertain,
            "invalid tool settings recovery intent",
        )
    })
}

pub(super) async fn clear_unstarted(live: &Live, intent: Option<ToolSettingsIntent>) -> Result<()> {
    if intent.is_some() {
        live.log
            .storage
            .delete_aux(TOOL_SETTINGS_INTENT, &CancellationToken::new())
            .await?;
    }
    Ok(())
}

pub(in crate::session::owner) async fn persist_owner_settings(
    live: &Live,
    intent: ToolSettingsIntent,
    meta: &Document,
    cancel: &CancellationToken,
) -> Result<()> {
    let result = if cancel.is_cancelled() {
        Err(error(
            ErrorKind::Cancelled,
            "configuration update cancelled",
        ))
    } else {
        live.stored
            .store
            .save_metadata(&live.stored.entry, meta.clone(), &CancellationToken::new())
            .await
    };
    if let Err(cause) = &result
        && cause.kind == ErrorKind::WriteUncertain
    {
        fence(live, cause, true);
        return result;
    }
    if let Err(cause) = clear_unstarted(live, Some(intent)).await {
        fence(live, &cause, true);
        return Err(cause);
    }
    result
}

pub(super) async fn recover_before_release(live: &Live) -> Result<()> {
    let unsettled = {
        let state = live.state.lock().unwrap();
        if !state.metadata_fenced
            || state.active.is_some()
            || state.compact.is_some()
            || !state.asides.is_empty()
        {
            return Ok(());
        }
        state.history_marker || state.history_cut.is_some()
    };
    let cancel = CancellationToken::new();
    let raw = &*live.log.storage;
    if read(raw, &cancel).await?.is_none() {
        return Ok(());
    }
    super::history::ObservedLog::check_metadata_write(raw, &cancel).await?;
    let store = &*live.stored.store;
    let entry = &live.stored.entry;
    let meta = store.metadata(entry, &cancel).await?.unwrap_or_default();
    let recovered =
        recover_tool_settings(store, entry, &*live.log, raw, meta, unsettled, &cancel).await?;
    let mut state = live.state.lock().unwrap();
    state.meta = Arc::new(recovered);
    state.metadata_fenced = false;
    Ok(())
}

pub(in crate::session::owner) async fn recover_tool_settings(
    store: &dyn SessionStore,
    entry: &StoredSession,
    confirmed: &dyn HistoryLog,
    raw: &dyn HistoryLog,
    mut meta: Document,
    unsettled_history: bool,
    cancel: &CancellationToken,
) -> Result<Document> {
    let Some(intent) = read(raw, cancel).await? else {
        return Ok(meta);
    };
    if unsettled_history {
        return Err(error(
            ErrorKind::WriteUncertain,
            "tool settings require confirmed session history",
        ));
    }
    if confirmed_reminder(confirmed, &intent, cancel).await? {
        let merged = apply_patch(&meta, intent.change);
        if merged != meta {
            store
                .save_metadata(entry, merged.clone(), &CancellationToken::new())
                .await?;
            meta = merged;
        }
    }
    raw.delete_aux(TOOL_SETTINGS_INTENT, &CancellationToken::new())
        .await?;
    Ok(meta)
}

async fn confirmed_reminder(
    log: &dyn HistoryLog,
    intent: &ToolSettingsIntent,
    cancel: &CancellationToken,
) -> Result<bool> {
    if intent.old_tools == intent.new_tools {
        return Ok(false);
    }
    let mut past_basis = intent.previous_tip.is_none();
    let mut rows = log.records(cancel.child_token()).await?;
    while let Some(row) = rows.next().await {
        let row = row?;
        let id = str_field(&row, "uuid");
        if let Some(bound) = intent.reminder_uuid.as_deref() {
            if id == Some(bound) {
                if past_basis && reminder_id(&row) == Some(bound) {
                    return Ok(true);
                }
                return Err(error(
                    ErrorKind::WriteUncertain,
                    "bound tool reminder does not match confirmed history",
                ));
            }
        } else if past_basis && reminder_id(&row).is_some() {
            return Err(error(
                ErrorKind::WriteUncertain,
                "confirmed tool reminder has no settings binding",
            ));
        }
        past_basis |= id.is_some() && id == intent.previous_tip.as_deref();
    }
    if !past_basis {
        return Err(error(
            ErrorKind::WriteUncertain,
            "tool settings history cut is unavailable",
        ));
    }
    Ok(false)
}

pub(super) async fn settle(
    live: &Live,
    intent: Option<ToolSettingsIntent>,
    applied: Result<()>,
    meta: &Document,
    settings: &AgentSettings,
    rollback: Option<(&mut dyn Agent, AgentSettings)>,
) -> Result<()> {
    let refresh_error = match applied {
        Ok(()) => None,
        Err(err)
            if err
                .source
                .as_ref()
                .is_some_and(|src| src.is::<crate::agent::ConfigurationCommitted>()) =>
        {
            Some(err)
        }
        Err(err) if err.kind == ErrorKind::WriteUncertain => {
            if intent.is_some() {
                fence(live, &err, true);
            }
            return Err(err);
        }
        Err(err) => {
            clear_unstarted(live, intent).await?;
            return Err(err);
        }
    };
    let committed = if intent.is_some() {
        // A bound reminder UUID lets cold recovery merge the intended settings independently of this receipt.
        let cancel = CancellationToken::new();
        let store = &live.stored.store;
        let entry = &live.stored.entry;
        match store.save_metadata(entry, meta.clone(), &cancel).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind == ErrorKind::WriteUncertain => Err(err),
            Err(err) => {
                tracing::warn!(session_id = live.id(), %err, "retrying tool settings metadata");
                store.save_metadata(entry, meta.clone(), &cancel).await
            }
        }
    } else {
        live.write_metadata(meta).await
    };
    if let Err(err) = committed {
        if intent.is_some() || rollback.is_none() || err.kind == ErrorKind::WriteUncertain {
            fence(live, &err, intent.is_some());
        } else if let Some((agent, previous)) = rollback
            && let Err(rollback) = super::super::native::with_owner(
                live,
                agent.configure(previous, &CancellationToken::new()),
            )
            .await
        {
            fence(live, &rollback, false);
        }
        return Err(err);
    }
    let tracked = intent.is_some();
    if let Err(error) = clear_unstarted(live, intent).await {
        fence(live, &error, tracked);
        return Err(error);
    }
    if let Some(err) = refresh_error {
        let mut state = live.state.lock().unwrap();
        if let Some(dream) = live.dream_session_at(state.dream_generation) {
            dream.leave_idle();
        }
        state.dream_source = None;
        state.settings = settings.clone();
        state.meta = Arc::new(meta.clone());
        drop(state);
        live.notify_list();
        return Err(err);
    }
    Ok(())
}

fn fence(live: &Live, cause: &GatewayError, metadata_fenced: bool) {
    {
        let mut state = live.state.lock().unwrap();
        state.fenced = true;
        state.metadata_fenced |= metadata_fenced;
    }
    let detail = format!("session settings need recovery: {cause}");
    tracing::warn!(session_id = live.id(), %cause, "session settings settlement failed");
    live.bus.send(
        &crate::boundary::event::Audience::Session,
        super::event(
            live.id(),
            "",
            "notice",
            metadata::object(serde_json::json!({"message": detail})),
            false,
        ),
    );
}

pub(in crate::session::owner) fn track_tool_reminders(
    log: Arc<dyn HistoryLog>,
) -> Arc<dyn HistoryLog> {
    Arc::new(ToolReminderLog(log))
}

struct ToolReminderLog(Arc<dyn HistoryLog>);

fn reminder_id(record: &Document) -> Option<&str> {
    // S4 appends the reminder as one synthetic system-authored user record, separate from admitted inputs.
    if str_field(record, "role") != Some("user")
        || str_field(record, "sender") != Some("system")
        || record.keys().any(|key| {
            !matches!(
                key.as_str(),
                "role" | "sender" | "content" | "uuid" | "ts" | "parent_uuid"
            )
        })
    {
        return None;
    }
    let content = str_field(record, "content")?;
    if !content.starts_with("[System Reminder] Your available tools have changed.\n\n")
        || !content.ends_with("If you attempt to call a removed tool, you will receive an error.")
    {
        return None;
    }
    str_field(record, "uuid")
}

impl ToolReminderLog {
    async fn bind_reminder(
        &self,
        records: &[HistoryRecord],
        cancel: &CancellationToken,
    ) -> Result<()> {
        if let [record] = records
            && let Some(id) = reminder_id(record)
            && let Some(mut intent) = read(&*self.0, cancel).await?
        {
            if intent
                .reminder_uuid
                .as_deref()
                .is_some_and(|bound| id != bound)
            {
                return Err(error(
                    ErrorKind::WriteUncertain,
                    "tool settings already refer to another reminder",
                ));
            }
            intent.reminder_uuid = Some(id.to_owned());
            intent.write(&*self.0, cancel).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl HistoryLog for ToolReminderLog {
    async fn records(&self, cancel: CancellationToken) -> Result<ResultStream<HistoryRecord>> {
        self.0.records(cancel).await
    }

    async fn append_records(
        &self,
        records: Vec<HistoryRecord>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.bind_reminder(&records, cancel).await?;
        self.0.append_records(records, cancel).await
    }

    async fn read_aux(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<crate::boundary::json::OwnedDocument>> {
        self.0.read_aux(key, cancel).await
    }

    async fn write_aux_owned(
        &self,
        key: &str,
        data: crate::boundary::json::OwnedDocument,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.0.write_aux_owned(key, data, cancel).await
    }

    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        self.0.delete_aux(key, cancel).await
    }

    async fn seal(&self) -> Result<()> {
        self.0.seal().await
    }
}
