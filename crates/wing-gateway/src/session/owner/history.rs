use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, Weak},
};

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::agent::compact::TailUpdate;
use crate::boundary::{
    CancellationToken, Document, ErrorKind, Result, ResultStream,
    event::Event,
    storage::{HistoryLog, StoredSession},
};
use crate::storage::{AppendOutcome, AppendRecovery, SessionBackend, Storage, TrackedHistory};

use super::{
    State, error,
    metadata::{now, object, str_field},
};

#[derive(Default)]
pub(super) struct History(Mutex<HistoryIndex>);

#[derive(Default)]
struct HistoryIndex {
    by_id: HashMap<String, Arc<Document>>,
    rows: usize,
    tail: VecDeque<Arc<Document>>,
}

const TAIL_ROWS: usize = 17;

impl History {
    pub(super) async fn load(
        mut records: ResultStream<Document>,
    ) -> Result<(Arc<Self>, Option<String>)> {
        let history = Arc::new(Self::default());
        let mut tip = None;
        while let Some(record) = records.next().await {
            let record = record?;
            if let (Some(id), Some(_)) = (str_field(&record, "uuid"), str_field(&record, "role")) {
                tip = Some(id.to_owned());
            }
            history.insert(record);
        }
        Ok((history, tip))
    }

    fn insert(&self, record: Document) {
        let record = Arc::new(record);
        let mut index = self.0.lock().unwrap();
        index.rows += 1;
        if let (Some(id), Some(_)) = (str_field(&record, "uuid"), str_field(&record, "role")) {
            index.by_id.insert(id.to_owned(), record.clone());
        }
        if index.tail.len() == TAIL_ROWS {
            index.tail.pop_front();
        }
        index.tail.push_back(record);
    }

    pub(super) fn get(&self, id: &str) -> Option<Arc<Document>> {
        self.0.lock().unwrap().by_id.get(id).cloned()
    }

    pub(super) fn confirmed_tail(
        &self,
        rows: usize,
        tip: Option<&str>,
        current: Option<&str>,
    ) -> TailUpdate {
        let tail = {
            let index = self.0.lock().unwrap();
            if rows == index.rows {
                return if tip == current {
                    TailUpdate::Events(Vec::new())
                } else {
                    TailUpdate::Reopen
                };
            }
            let start = index.rows - index.tail.len();
            if rows > index.rows || (rows == 0 && start != 0) || (rows != 0 && rows <= start) {
                return TailUpdate::Reopen;
            }
            let offset = rows - start;
            if offset
                .checked_sub(1)
                .and_then(|i| index.tail.get(i))
                .and_then(|row| str_field(row, "uuid"))
                != tip
            {
                return TailUpdate::Reopen;
            }
            index.tail.iter().skip(offset).cloned().collect::<Vec<_>>()
        };
        let mut previous = tip;
        for row in &tail {
            if str_field(row, "parent_uuid") != previous
                || str_field(row, "role") != Some("event")
                || !matches!(
                    str_field(row, "type"),
                    Some("done" | "error" | "interrupted" | "compact_done" | "turn_result")
                )
            {
                return TailUpdate::Reopen;
            }
            previous = str_field(row, "uuid");
        }
        if previous != current {
            return TailUpdate::Reopen;
        }
        TailUpdate::Events(tail.iter().map(|row| (**row).clone()).collect())
    }

    pub(super) fn chain(&self, tip: Option<String>, across_compaction: bool) -> Vec<Arc<Document>> {
        let mut records = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor = tip;
        while let Some(id) = cursor.take() {
            if !seen.insert(id.clone()) {
                break;
            }
            let Some(record) = self.get(&id) else {
                break;
            };
            cursor = if across_compaction {
                str_field(&record, "unzip_last_uuid")
            } else {
                None
            }
            .or_else(|| str_field(&record, "parent_uuid"))
            .map(str::to_owned);
            records.push(record);
        }
        records.reverse();
        records
    }
}

pub(super) struct ObservedLog {
    pub(super) storage: Arc<dyn HistoryLog>,
    pub(super) state: Weak<Mutex<State>>,
    pub(super) writer: tokio::sync::Mutex<()>,
    pub(super) cpu: Arc<tokio::sync::Semaphore>,
    pub(super) generation: super::StorageGeneration,
    pub(super) gate: Arc<super::Gate>,
    pub(super) tracked: Option<StorageHistory>,
}

pub(super) struct StorageHistory {
    storage: Arc<Storage>,
    backend: SessionBackend,
    entry: StoredSession,
    log: tokio::sync::OnceCell<TrackedHistory>,
    physical: Mutex<Option<PhysicalHistory>>,
}

#[derive(Clone, PartialEq, Eq)]
struct PhysicalHistory {
    version: String,
    lineage: Option<String>,
    upper: Option<u64>,
}

fn physical_content_version(key: &str) -> &str {
    // S2's Unix key ends in ctime, which also changes on mode-only write outages.
    #[cfg(unix)]
    if key.split(':').count() == 7
        && key.split(':').all(|field| field.parse::<i128>().is_ok())
        && let Some((content, _)) = key.rsplit_once(':')
    {
        return content;
    }
    key
}

impl StorageHistory {
    pub(super) fn new(
        storage: Arc<Storage>,
        backend: SessionBackend,
        entry: StoredSession,
    ) -> Self {
        Self {
            storage,
            backend,
            entry,
            log: Default::default(),
            physical: Mutex::new(None),
        }
    }

    async fn physical(&self, cancel: &CancellationToken) -> Result<Option<PhysicalHistory>> {
        if self.backend == SessionBackend::Memory {
            return Ok(None);
        }
        Ok(self
            .storage
            .history
            .open_reader(&self.entry.id, cancel)
            .await?
            .map(|reader| {
                let version = reader.version();
                PhysicalHistory {
                    version: physical_content_version(&version.key).to_owned(),
                    lineage: version.lineage.clone(),
                    upper: version.upper,
                }
            }))
    }

    pub(super) async fn capture(&self, cancel: &CancellationToken) -> Result<()> {
        let physical = self.physical(cancel).await?;
        *self.physical.lock().unwrap() = physical;
        Ok(())
    }

    pub(super) async fn verify_physical(&self, cancel: &CancellationToken) -> Result<()> {
        let current = self.physical(cancel).await?;
        let mut confirmed = self.physical.lock().unwrap();
        let unchanged = match (&*confirmed, &current) {
            (Some(prior), Some(current)) => {
                prior.version == current.version && prior.upper == current.upper
            }
            (None, None) => true,
            _ => false,
        };
        if !unchanged {
            return Err(error(
                ErrorKind::WriteUncertain,
                "physical session history changed outside the owner",
            ));
        }
        *confirmed = current;
        Ok(())
    }

    async fn confirm_physical(&self, written: bool) -> Result<()> {
        let current = self
            .physical(&CancellationToken::new())
            .await
            .map_err(unsettled)?;
        let mut prior = self.physical.lock().unwrap();
        let matches = match (&*prior, &current) {
            (Some(prior), Some(current)) if written => {
                prior.lineage.is_some() && prior.lineage == current.lineage
            }
            (Some(prior), Some(current)) => prior.upper == current.upper,
            (Some(_), None) => false,
            (None, Some(current)) if !written => current.upper == Some(0),
            _ => true,
        };
        if !matches {
            return Err(error(
                ErrorKind::WriteUncertain,
                "physical session history changed while settling an append",
            ));
        }
        *prior = current;
        Ok(())
    }

    pub(super) async fn recover(&self, cancel: &CancellationToken) -> Result<bool> {
        let pending = self
            .storage
            .pending_append(self.backend, &self.entry, cancel)
            .await?;
        let fenced = if let Some(pending) = pending {
            match self
                .storage
                .recover_append(
                    self.backend,
                    &self.entry,
                    &pending,
                    AppendRecovery::RollBack,
                    cancel,
                )
                .await
            {
                Ok(AppendOutcome::RolledBack) => false,
                Ok(_) => true,
                Err(err) if err.kind == ErrorKind::WriteUncertain => true,
                Err(err) => return Err(err),
            }
        } else {
            false
        };
        self.capture(cancel).await?;
        Ok(fenced)
    }

    async fn append(
        &self,
        records: Vec<Document>,
        cancel: &CancellationToken,
    ) -> (Result<()>, bool) {
        let result = self
            .log
            .get_or_try_init(|| {
                self.storage
                    .tracked_history(self.backend, &self.entry, cancel)
            })
            .await;
        let log = match result {
            Ok(log) => log,
            Err(err) => return (Err(err), false),
        };
        let settle = CancellationToken::new();
        // S2 caps ticket UUIDs at 4096. Its ordinary append still records an atomic physical proof.
        if records.len() > 4096 {
            match self
                .storage
                .pending_append(self.backend, &self.entry, &settle)
                .await
            {
                Ok(None) => {}
                Ok(Some(_)) => {
                    return (
                        Err(error(
                            ErrorKind::WriteUncertain,
                            "earlier history write requires recovery",
                        )),
                        true,
                    );
                }
                Err(err) => return (Err(err), false),
            }
            if let Err(err) = log.history.append(records, cancel).await {
                if err.kind == ErrorKind::WriteUncertain {
                    return self.settle_pending(err, None, &settle).await;
                }
                return (Err(err), false);
            }
            return (Ok(()), false);
        }
        let attempt = match log.prepare(records) {
            Ok(attempt) => attempt,
            Err(err) => return (Err(err), false),
        };
        let ticket = attempt.ticket();
        let Err(failure) = attempt.commit(cancel).await else {
            return (Ok(()), false);
        };
        let outcome = self
            .storage
            .verify_append(self.backend, &self.entry, &ticket, &settle)
            .await;
        match outcome {
            Ok(AppendOutcome::Committed) => return (Ok(()), false),
            Ok(AppendOutcome::RolledBack) if failure.kind != ErrorKind::WriteUncertain => {
                return (Err(failure), false);
            }
            Ok(AppendOutcome::RolledBack) => {
                // The ticket can be rolled back while an earlier intent still blocks the file.
                if matches!(
                    self.storage
                        .pending_append(self.backend, &self.entry, &settle)
                        .await,
                    Ok(None)
                ) {
                    return (Err(rolled_back(failure)), false);
                }
            }
            _ => {}
        }
        self.settle_pending(failure, Some(ticket.candidate()), &settle)
            .await
    }

    async fn settle_pending(
        &self,
        failure: crate::boundary::GatewayError,
        ticket: Option<&crate::storage::PendingAppend>,
        settle: &CancellationToken,
    ) -> (Result<()>, bool) {
        // Storage confirms the original inode and candidate bytes before rolling back a tail.
        if let Ok(Some(pending)) = self
            .storage
            .pending_append(self.backend, &self.entry, settle)
            .await
        {
            if ticket.map_or_else(|| pending.uuids().is_empty(), |ticket| &pending == ticket)
                && matches!(
                    self.storage
                        .recover_append(
                            self.backend,
                            &self.entry,
                            &pending,
                            AppendRecovery::RollBack,
                            settle
                        )
                        .await,
                    Ok(AppendOutcome::RolledBack)
                )
            {
                return (Err(rolled_back(failure)), false);
            }
            return (Err(unsettled(failure)), true);
        }
        (Err(unsettled(failure)), false)
    }
}

fn rolled_back(failure: crate::boundary::GatewayError) -> crate::boundary::GatewayError {
    let mut result = error(
        ErrorKind::Internal,
        "session history append failed and was rolled back",
    );
    result.source = Some(failure.into());
    result
}

fn unsettled(failure: crate::boundary::GatewayError) -> crate::boundary::GatewayError {
    let mut result = error(
        ErrorKind::WriteUncertain,
        "session history write outcome unknown; append recovery is required",
    );
    result.source = Some(failure.into());
    result
}

pub(super) const HISTORY_FENCE: &str = "owner_history_uncertain";
pub(super) const METADATA_FENCE: &str = "owner_metadata_uncertain";

impl ObservedLog {
    pub(super) async fn recovery_cut(
        log: &dyn HistoryLog,
        cancel: &CancellationToken,
    ) -> Result<Option<Option<String>>> {
        let Some(marker) = log.read_aux(HISTORY_FENCE, cancel).await? else {
            return Ok(None);
        };
        match marker.get("confirmed_tip") {
            Some(Value::Null) => Ok(Some(None)),
            Some(Value::String(id)) if !id.is_empty() => Ok(Some(Some(id.clone()))),
            _ => Err(error(
                ErrorKind::WriteUncertain,
                "invalid session history recovery marker",
            )),
        }
    }

    pub(super) async fn check_metadata_write(
        log: &dyn HistoryLog,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if log.read_aux(METADATA_FENCE, cancel).await?.is_some() {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session metadata requires recovery",
            ));
        }
        Ok(())
    }

    pub(super) async fn fence_metadata(&self) {
        self.record_fence(METADATA_FENCE, Vec::new()).await;
    }

    pub(super) async fn fence_unproven(&self) {
        let _writer = self.writer.lock().await;
        let Ok(state) = self.state() else {
            return;
        };
        let needed = {
            let state = state.lock().unwrap();
            state.fenced && !state.history_marker && !state.metadata_fenced
        };
        if needed {
            self.record_fence(HISTORY_FENCE, Vec::new()).await;
        }
    }

    async fn record_fence(&self, key: &str, records: Vec<String>) {
        let confirmed = if let Ok(state) = self.state()
            && key == HISTORY_FENCE
        {
            let mut state = state.lock().unwrap();
            state.history_marker = true;
            let confirmed = state.tip.clone();
            state.history_cut = Some(confirmed.clone());
            confirmed
        } else {
            None
        };
        Self::write_fence(
            &*self.storage,
            &self.gate,
            self.generation,
            key,
            records,
            confirmed,
        )
        .await;
    }

    pub(super) async fn check_write(
        log: &dyn HistoryLog,
        cancel: &CancellationToken,
    ) -> Result<()> {
        Self::check_metadata_write(log, cancel).await?;
        if log.read_aux(HISTORY_FENCE, cancel).await?.is_some() {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session history requires recovery",
            ));
        }
        Ok(())
    }

    pub(super) async fn write_fence(
        log: &dyn HistoryLog,
        gate: &super::Gate,
        generation: super::StorageGeneration,
        key: &str,
        records: Vec<String>,
        confirmed: Option<String>,
    ) {
        if let Err(err) = log
            .write_aux(
                key,
                object(json!({"records":records,"generation":generation.number,"confirmed_tip":confirmed})),
                &CancellationToken::new(),
            )
            .await
        {
            *gate.volatile_fence.lock().unwrap() = Some(generation);
            tracing::error!(%err, key, "could not persist session recovery marker; owner remains pinned");
        }
    }

    pub(super) async fn append_event(&self, event: &Event) -> Result<()> {
        let _writer = self.writer.lock().await;
        let state = self.state()?;
        let parent = state.lock().unwrap().tip.clone();
        self.append_locked(
            &state,
            vec![event_record(event, parent.as_deref())],
            &CancellationToken::new(),
        )
        .await
    }

    fn state(&self) -> Result<Arc<Mutex<State>>> {
        self.state
            .upgrade()
            .ok_or_else(|| error(ErrorKind::Cancelled, "session history is closed"))
    }

    async fn append_locked(
        &self,
        state: &Mutex<State>,
        records: Vec<Document>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if state.lock().unwrap().fenced {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session history requires recovery",
            ));
        }
        if records
            .iter()
            .any(|record| str_field(record, "uuid").is_none_or(str::is_empty))
        {
            return Err(error(
                ErrorKind::Internal,
                "history append needs a UUID per record",
            ));
        }
        if records.is_empty() {
            return Ok(());
        }
        let cpu = self
            .cpu
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| error(ErrorKind::Unavailable, "history processing closed"))?;
        let (storage, mirror) = tokio::task::spawn_blocking(move || {
            let _cpu = cpu;
            let mirror = records.clone();
            (records, mirror)
        })
        .await
        .map_err(|err| {
            error(
                ErrorKind::Internal,
                format!("history batch preparation failed: {err}"),
            )
        })?;
        if mirror
            .iter()
            .any(|row| str_field(row, "sender") == Some("compaction"))
            && state.lock().unwrap().compact_invalidated
        {
            return Err(error(
                ErrorKind::Conflict,
                "session chain changed during compaction; retry",
            ));
        }
        // The reader can see a terminal assistant row before its append returns to the worker.
        if let [reply] = mirror.as_slice()
            && is_terminal_reply(reply)
            && let Some(active) = &mut state.lock().unwrap().active
        {
            active.finishing = true;
        }
        let (outcome, storage_fenced) = if let Some(tracked) = &self.tracked {
            match tracked.verify_physical(cancel).await {
                Ok(()) => {
                    let (outcome, storage_fenced) = tracked.append(storage, cancel).await;
                    if outcome
                        .as_ref()
                        .is_err_and(|err| err.kind == ErrorKind::WriteUncertain)
                    {
                        (outcome, storage_fenced)
                    } else {
                        match tracked.confirm_physical(outcome.is_ok()).await {
                            Ok(()) => (outcome, false),
                            Err(err) => (Err(err), false),
                        }
                    }
                }
                Err(err) => (Err(err), false),
            }
        } else {
            (self.storage.append(storage, cancel).await, false)
        };
        if let Err(err) = outcome {
            if err.kind == ErrorKind::WriteUncertain {
                {
                    let mut state = state.lock().unwrap();
                    state.fenced = true;
                    state.history_marker |= storage_fenced;
                }
                if storage_fenced {
                    return Err(err);
                }
                let ids = mirror
                    .iter()
                    .filter_map(|row| str_field(row, "uuid").map(str::to_owned))
                    .collect();
                self.record_fence(HISTORY_FENCE, ids).await;
            }
            return Err(err);
        }
        let mut state = state.lock().unwrap();
        let mut tip = None;
        let mut stream_committed = false;
        let mut input_committed = false;
        let mut input_ids = Vec::new();
        for record in mirror {
            if self.tracked.is_some()
                && str_field(&record, "type") == Some("user_message_accepted")
                && let Some(id) = str_field(&record, "origin_request_id")
            {
                input_ids.push(id.to_owned());
            }
            tip = str_field(&record, "uuid").map(str::to_owned);
            match str_field(&record, "role") {
                Some("assistant" | "tool") => stream_committed = true,
                _ if is_input(&record) => input_committed = true,
                _ => {}
            }
            if str_field(&record, "type") == Some("ask_settled")
                && let Some(id) = str_field(&record, "tool_call_id")
            {
                state.asks.shift_remove(id);
            }
            state.history.insert(record);
        }
        state.tip = tip;
        state.revision = state.revision.wrapping_add(1);
        if stream_committed {
            state.clear_stream();
        }
        if self.tracked.is_some() {
            state.commit_confirmed_inputs(input_ids);
        } else if input_committed {
            state.commit_preparing();
        }
        Ok(())
    }
}

fn is_terminal_reply(record: &Document) -> bool {
    str_field(record, "role") == Some("assistant")
        && matches!(
            str_field(record, "stop_reason"),
            Some("stop" | "end_turn" | "stop_sequence")
        )
        && record
            .get("content_blocks")
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                !blocks
                    .iter()
                    .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
            })
}

fn is_input(record: &Document) -> bool {
    str_field(record, "role") == Some("user")
        && !matches!(str_field(record, "sender"), Some("compaction" | "system"))
}

impl ObservedLog {
    async fn confirmed_records(&self, cancel: CancellationToken) -> Result<ResultStream<Document>> {
        let cutoff = self.state()?.lock().unwrap().history_cut.clone();
        records_through(&*self.storage, cutoff, cancel).await
    }

    fn validate_aux_write(&self, key: &str) -> Result<()> {
        if self.state()?.lock().unwrap().fenced {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session history requires recovery",
            ));
        }
        if matches!(key, HISTORY_FENCE | METADATA_FENCE) {
            return Err(error(
                ErrorKind::InvalidInput,
                "reserved session recovery key",
            ));
        }
        Ok(())
    }
}

pub(super) async fn records_through(
    storage: &dyn HistoryLog,
    cutoff: Option<Option<String>>,
    cancel: CancellationToken,
) -> Result<ResultStream<Document>> {
    let Some(cutoff) = cutoff else {
        return storage.records(cancel).await;
    };
    let Some(tip) = cutoff else {
        return Ok(Box::pin(futures_util::stream::empty()));
    };
    let mut source = storage.records(cancel).await?;
    Ok(Box::pin(async_stream::try_stream! {
        while let Some(record) = source.next().await {
            let record = record?;
            let last = str_field(&record,"uuid") == Some(&tip);
            yield record;
            if last { return; }
        }
        Err(error(ErrorKind::WriteUncertain,"confirmed history prefix is no longer readable"))?;
    }))
}

#[async_trait]
impl HistoryLog for ObservedLog {
    async fn records(&self, cancel: CancellationToken) -> Result<ResultStream<Document>> {
        self.confirmed_records(cancel).await
    }
    async fn append(&self, records: Vec<Document>, cancel: &CancellationToken) -> Result<()> {
        let _writer = self.writer.lock().await;
        self.append_locked(&*self.state()?, records, cancel).await
    }
    async fn read_aux(&self, key: &str, cancel: &CancellationToken) -> Result<Option<Document>> {
        self.storage.read_aux(key, cancel).await
    }
    async fn write_aux(&self, key: &str, data: Document, cancel: &CancellationToken) -> Result<()> {
        let _writer = self.writer.lock().await;
        self.validate_aux_write(key)?;
        self.storage.write_aux(key, data, cancel).await
    }
    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        let _writer = self.writer.lock().await;
        self.validate_aux_write(key)?;
        self.storage.delete_aux(key, cancel).await
    }
    async fn seal(&self) -> Result<()> {
        let _writer = self.writer.lock().await;
        if let Some(log) = self.tracked.as_ref().and_then(|tracked| tracked.log.get()) {
            log.history.seal().await?;
        }
        self.storage.seal().await
    }
}

pub(super) fn event_record(event: &Event, parent: Option<&str>) -> Document {
    let mut record = wire_event(event);
    if event.kind == "turn_result" {
        record.shift_remove("result");
    }
    record.insert("role".into(), "event".into());
    record.insert("ts".into(), now().into());
    if let Some(parent) = parent {
        record.insert("parent_uuid".into(), parent.into());
    }
    record
}

fn wire_event(event: &Event) -> Document {
    let mut result = event.fields.clone();
    result.insert("type".into(), event.kind.clone().into());
    result.insert("request_id".into(), event.request_id.clone().into());
    result.insert(
        "created_at".into(),
        event
            .created_at
            .format("%Y-%m-%dT%H:%M:%S%.6f")
            .to_string()
            .into(),
    );
    if let Some(id) = &event.session_id {
        result.insert("session_id".into(), id.clone().into());
    }
    if let Some(id) = &event.uuid {
        result.insert("uuid".into(), id.clone().into());
    }
    result.retain(|key, value| {
        !value.is_null()
            && !matches!(
                key.as_str(),
                "target" | "role" | "parent_uuid" | "unzip_last_uuid"
            )
    });
    result
}

pub(super) fn message(record: &Document) -> Document {
    let role = str_field(record, "role").unwrap_or_default();
    let mut result = object(
        json!({"role":role,"content":str_field(record,"content").unwrap_or_default(),"uuid":record.get("uuid")}),
    );
    for key in ["ts", "tool_call_id", "media", "origin_session_id", "sender"] {
        if let Some(v) = record.get(key).filter(|v| {
            !v.is_null() && v.as_str() != Some("") && !v.as_array().is_some_and(Vec::is_empty)
        }) {
            result.insert(key.into(), v.clone());
        }
    }
    if role == "tool"
        && let Some(success) = record.get("tool_success").and_then(Value::as_bool)
    {
        result.insert("tool_success".into(), success.into());
    }
    if role == "assistant"
        && let Some(blocks) = record.get("content_blocks").and_then(Value::as_array)
    {
        let mut content = String::new();
        let mut thinking = String::new();
        let mut tools = Vec::new();
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => content.push_str(block.get("text").and_then(Value::as_str).unwrap_or_default()),
                Some("thinking") if block.get("redacted").and_then(Value::as_bool) != Some(true) => thinking.push_str(block.get("thinking").and_then(Value::as_str).unwrap_or_default()),
                Some("tool_use") => tools.push(json!({"id":block.get("id"),"name":block.get("name"),"arguments":block.get("input")})),
                _ => {}
            }
        }
        result.insert("content".into(), content.into());
        if !thinking.is_empty() {
            result.insert("reasoning_content".into(), thinking.into());
        }
        if !tools.is_empty() {
            result.insert("tool_calls".into(), tools.into());
        }
    } else {
        for key in ["reasoning_content", "tool_calls"] {
            if let Some(value) = record.get(key).filter(|v| {
                !v.is_null() && v.as_str() != Some("") && !v.as_array().is_some_and(Vec::is_empty)
            }) {
                result.insert(key.into(), value.clone());
            }
        }
    }
    result
}

pub(super) fn messages(chain: &[Arc<Document>]) -> Vec<Document> {
    let mut result: Vec<Document> = Vec::new();
    let mut anchor = None::<usize>;
    for record in chain {
        match (str_field(record, "role"), str_field(record, "type")) {
            (Some("event"), Some("turn_result")) => {
                if let Some(index) = anchor.take() {
                    result[index].insert("turn_result".into(), json!({"is_error":record.get("is_error").and_then(Value::as_bool).unwrap_or(false),"duration_ms":record.get("duration_ms").and_then(Value::as_u64).unwrap_or_default()}));
                }
            }
            (Some("event"), Some("interrupted")) => anchor = None,
            (Some("event") | None, _) => {}
            (Some(role), _) => {
                if matches!(role, "user" | "assistant") {
                    anchor = Some(result.len());
                }
                result.push(message(record));
            }
        }
    }
    result
}

pub(super) fn facts(chain: &[Arc<Document>], asks: &[String]) -> Vec<Document> {
    let mut seen = HashSet::new();
    let mut result: Vec<_> = chain
        .iter()
        .rev()
        .filter_map(|record| {
            match str_field(record, "type")? {
                "ask" => {
                    let id = str_field(record, "tool_call_id")?;
                    if !asks.iter().any(|ask| ask == id) || !seen.insert(id.to_owned()) {
                        return None;
                    }
                }
                "ask_settled" => {
                    if let Some(id) = str_field(record, "tool_call_id") {
                        seen.insert(id.to_owned());
                    }
                }
                "error" | "interrupted" | "diff_content" | "compact_done" => {}
                _ => return None,
            }
            let mut wire = (**record).clone();
            wire.retain(|key, value| {
                !value.is_null()
                    && !matches!(
                        key.as_str(),
                        "ts" | "target"
                            | "role"
                            | "parent_uuid"
                            | "unzip_last_uuid"
                            | "usage_boundary_uuid"
                    )
            });
            Some(wire)
        })
        .collect();
    result.reverse();
    result
}

#[cfg(test)]
mod tests;
