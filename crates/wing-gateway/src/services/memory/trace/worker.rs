use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result,
    storage::{HistoryBatch, HistoryCheckpoint, HistoryReader, HistorySource, HistoryVersion},
};

use super::{
    Counts, Cursor, Point, blocking,
    projection::{Output, Projection},
    store,
};
use crate::services::memory::{cancelled, request};

const READ_BYTES: usize = 128 * 1024;
const READ_STEPS: usize = 4;
const READ_LINES: usize = 32;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Issue {
    Missing,
    Retry(ErrorKind),
    Tail { version: String, damaged: bool },
    Oversized(String),
}

impl Issue {
    fn matches(&self, version: &str) -> bool {
        match self {
            Self::Tail { version: key, .. } | Self::Oversized(key) => key == version,
            _ => false,
        }
    }
}

struct Batch {
    point: Point,
    output: Output,
    eof: bool,
    partial: bool,
    damaged: bool,
    started: bool,
    uncertain: bool,
    prepared: Option<Arc<[store::Segment]>>,
}

pub(super) struct Work {
    reader: Box<dyn HistoryReader>,
    cursor: Cursor,
    projection: Option<Projection>,
    batch: Option<Batch>,
    verify_pending: bool,
    slot: Option<OwnedSemaphorePermit>,
}

impl Work {
    pub fn accepted(&self) -> bool {
        self.batch
            .as_ref()
            .is_some_and(|batch| batch.started || batch.uncertain)
    }

    pub(super) fn uncertain(&self) -> bool {
        self.batch.as_ref().is_some_and(|batch| batch.uncertain)
    }
}

struct Attempt {
    active: Option<Work>,
    loaded: Option<Cursor>,
    rejected: String,
    outcome: Outcome,
}

pub(super) struct Outcome {
    pub id: Arc<str>,
    pub work: Option<Work>,
    pub issue: Option<Issue>,
    pub deferred: bool,
    pub paused: Option<(bool, bool)>,
    pub reload_diagnostics: bool,
    pub counts: Counts,
}

#[derive(Clone)]
pub(super) struct Worker {
    pub source: Arc<dyn HistorySource>,
    pub store: store::Store,
    pub plain: Arc<Semaphore>,
    pub gzip: Arc<Semaphore>,
}

impl Worker {
    pub async fn visit(
        &self,
        id: Arc<str>,
        work: Option<Work>,
        prior: Option<Issue>,
        budget: Arc<store::SaveBudget>,
        cancel: &CancellationToken,
    ) -> Outcome {
        let outcome = Outcome {
            id: id.clone(),
            work: None,
            issue: None,
            deferred: false,
            paused: None,
            reload_diagnostics: false,
            counts: Counts::default(),
        };
        let mut attempt = Attempt {
            active: work,
            loaded: None,
            rejected: String::new(),
            outcome,
        };
        let result = self
            .advance(&id, &mut attempt, prior.as_ref(), budget, cancel)
            .await;
        let Attempt {
            active: mut work,
            loaded: cursor,
            rejected,
            mut outcome,
        } = attempt;
        if let Err(error) = result {
            let cursor = work.as_ref().map(|work| &work.cursor).or(cursor.as_ref());
            if let Some(cursor) = cursor {
                outcome.paused.get_or_insert((cursor.paused, cursor.paused));
            }
            match error.kind {
                ErrorKind::Cancelled if cancel.is_cancelled() => {}
                ErrorKind::HistoryChanged | ErrorKind::HistoryShrank | ErrorKind::Conflict
                    if cursor.is_some_and(|cursor| *cursor != Cursor::default()) =>
                {
                    let before = cursor.expect("known checkpoint").clone();
                    let mut paused = before.clone();
                    paused.paused = true;
                    paused.rejected_version = Some(rejected);
                    let committed = self
                        .store
                        .commit(id.clone(), Some(paused.clone()), Arc::from([]), cancel)
                        .await;
                    let uncertain = committed
                        .as_ref()
                        .is_err_and(|error| error.kind == ErrorKind::WriteUncertain);
                    let confirmed = match committed {
                        Ok(()) => Ok(true),
                        Err(error) if error.kind == ErrorKind::WriteUncertain => {
                            self.store
                                .confirm(
                                    id.clone(),
                                    before.clone(),
                                    Some(paused),
                                    Arc::from([]),
                                    &CancellationToken::new(),
                                )
                                .await
                        }
                        Err(error) => Err(error),
                    };
                    match confirmed {
                        Ok(true) => {
                            outcome.paused = Some((before.paused, true));
                            tracing::warn!(session_id = %id, kind = ?error.kind, "trace source paused");
                        }
                        Ok(false) => {
                            outcome.issue = Some(Issue::Retry(ErrorKind::Unavailable));
                            retain_accepted(&mut work, &mut outcome);
                        }
                        Err(error) => {
                            outcome.reload_diagnostics = uncertain;
                            retry(&mut outcome, error);
                            retain_accepted(&mut work, &mut outcome);
                        }
                    }
                }
                ErrorKind::HistoryTooLarge
                    if !rejected.is_empty() && !work.as_ref().is_some_and(Work::uncertain) =>
                {
                    // A confirmed partial batch is protected by its on-disk pending prefix.
                    outcome.issue = Some(Issue::Oversized(rejected));
                }
                _ => {
                    retry(&mut outcome, error);
                    retain_accepted(&mut work, &mut outcome);
                }
            }
        }
        outcome
    }

    async fn advance(
        &self,
        id: &Arc<str>,
        attempt: &mut Attempt,
        prior: Option<&Issue>,
        budget: Arc<store::SaveBudget>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let Attempt {
            active,
            loaded,
            rejected,
            outcome,
        } = attempt;
        if cancel.is_cancelled() {
            if active.as_ref().is_some_and(Work::accepted) {
                outcome.work = active.take();
                return Ok(());
            }
            return Err(cancelled());
        }
        if active.is_none() {
            if !request::session_id(id) {
                return Err(request::invalid("Invalid trace session id."));
            }
            let cursor = self.store.load(id.clone(), cancel).await?;
            outcome.paused = Some((cursor.paused, cursor.paused));
            *loaded = Some(cursor.clone());
            let Some(mut reader) = self.source.open_reader(id, cancel).await? else {
                if (cursor.point.offset > 0 || cursor.pending.offset > 0)
                    && !(cursor.paused
                        && cursor.rejected_version.as_deref().is_none_or(str::is_empty))
                {
                    if prior == Some(&Issue::Missing) {
                        return Err(GatewayError::new(
                            ErrorKind::HistoryShrank,
                            "Trace history is missing.",
                        ));
                    }
                    outcome.issue = Some(Issue::Missing);
                }
                return Ok(());
            };
            let version = reader.version();
            rejected.clone_from(&version.key);
            if unchanged(&cursor, version) || prior.is_some_and(|issue| issue.matches(&version.key))
            {
                outcome.issue = prior.filter(|issue| issue.matches(&version.key)).cloned();
                return Ok(());
            }
            let slots = if version.compressed {
                &self.gzip
            } else {
                &self.plain
            };
            let slot = slots.clone().try_acquire_owned().ok();
            let verify_pending = cursor.pending.offset > 0;
            let checkpoint = if verify_pending {
                checkpoint(&cursor.pending, None, None)
            } else {
                checkpoint(
                    &cursor.point,
                    cursor.version.clone(),
                    cursor.lineage.clone(),
                )
            };
            reader.resume(checkpoint);
            *active = Some(Work {
                projection: Some(Projection::new(cursor.point.clone())),
                reader,
                cursor,
                batch: None,
                verify_pending,
                slot,
            });
        }
        let work = active.as_mut().expect("active work installed");
        rejected.clone_from(&work.reader.version().key);
        outcome.paused = Some((work.cursor.paused, work.cursor.paused));
        if work.verify_pending && !self.verify(id, work, cancel).await? {
            retain(active, outcome);
            return Ok(());
        }
        rejected.clone_from(&work.reader.version().key);
        if work.batch.is_none() {
            let lines = read(&mut *work.reader, cancel).await?;
            let version = work.reader.version();
            let frozen = version.compressed || version.key.starts_with("0:1:");
            let mut projection = work
                .projection
                .take()
                .expect("projection available until read");
            let token = cancel.clone();
            let (projection, batch) = blocking(move || {
                let mut output = Output::default();
                for line in lines.lines {
                    if token.is_cancelled() {
                        return Err(cancelled());
                    }
                    projection.consume(line, &mut output)?;
                }
                let partial = lines.partial || (lines.eof && !frozen && projection.pending());
                if lines.eof && !partial {
                    projection.finish(&mut output, false, lines.damaged_tail);
                }
                let batch = Batch {
                    point: projection.point.clone(),
                    output,
                    eof: lines.eof,
                    partial,
                    damaged: lines.damaged_tail,
                    started: false,
                    uncertain: false,
                    prepared: None,
                };
                Ok((projection, batch))
            })
            .await?;
            work.batch = Some(batch);
            work.projection = Some(projection);
        }
        let previous_offset = work.cursor.point.offset;
        self.save(id, work, outcome, Some(budget), cancel).await?;
        let batch = work.batch.as_ref().expect("batch remains until saved");
        if batch.prepared.is_some() || !batch.output.evidence.is_empty() {
            retain(active, outcome);
        } else if batch.eof {
            if batch.partial || batch.damaged {
                outcome.issue = Some(Issue::Tail {
                    version: work.reader.version().key.clone(),
                    damaged: batch.damaged,
                });
            }
        } else if !work.reader.version().compressed
            && work.cursor.pending.offset == 0
            && work.reader.at_offset(work.cursor.point.offset)
            && work.cursor.point.offset > previous_offset
        {
            outcome.deferred = true;
        } else {
            work.batch = None;
            retain(active, outcome);
        }
        Ok(())
    }

    async fn verify(&self, id: &str, work: &mut Work, cancel: &CancellationToken) -> Result<bool> {
        for _ in 0..READ_STEPS {
            work.reader.read(READ_BYTES, 0, cancel).await?;
            if work.reader.at_offset(work.cursor.pending.offset) {
                break;
            }
        }
        if !work.reader.at_offset(work.cursor.pending.offset) {
            return Ok(false);
        }
        let mut replay = self.source.open_reader(id, cancel).await?.ok_or_else(|| {
            GatewayError::new(
                ErrorKind::Unavailable,
                "Trace history disappeared after pending verification.",
            )
        })?;
        let checked = work.reader.version();
        let new = replay.version();
        if new.key != checked.key && !(checked.lineage.is_some() && checked.lineage == new.lineage)
        {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "Trace history changed after pending verification.",
            ));
        }
        replay.resume(checkpoint(
            &work.cursor.point,
            Some(checked.key.clone()),
            checked.lineage.clone(),
        ));
        work.reader = replay;
        work.verify_pending = false;
        Ok(true)
    }

    pub async fn settle(&self, id: Arc<str>, mut work: Work) -> Result<Outcome> {
        let mut outcome = Outcome {
            id: id.clone(),
            work: None,
            issue: None,
            deferred: false,
            paused: Some((work.cursor.paused, work.cursor.paused)),
            reload_diagnostics: false,
            counts: Counts::default(),
        };
        let cancel = CancellationToken::new();
        while work.accepted() {
            if let Err(error) = self.save(&id, &mut work, &mut outcome, None, &cancel).await {
                if error.kind != ErrorKind::HistoryTooLarge || work.uncertain() {
                    return Err(error);
                }
                outcome.issue = Some(Issue::Oversized(work.reader.version().key.clone()));
                break;
            }
        }
        Ok(outcome)
    }

    async fn save(
        &self,
        id: &Arc<str>,
        work: &mut Work,
        outcome: &mut Outcome,
        budget: Option<Arc<store::SaveBudget>>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let token = if work.accepted() {
            CancellationToken::new()
        } else {
            cancel.clone()
        };
        let batch = work.batch.as_ref().expect("projection produced a batch");
        let already_prepared = batch.prepared.is_some();
        if batch.prepared.is_none() && !batch.output.evidence.is_empty() {
            let mut batch = work.batch.take().expect("unprepared trace batch");
            let token = token.clone();
            let scope_bytes = id.len() + self.store.root.len();
            let budget = budget.clone();
            let (batch, result) = blocking(move || {
                let result =
                    store::prepare(&mut batch.output, &token, budget.as_deref(), scope_bytes);
                Ok((batch, result))
            })
            .await?;
            work.batch = Some(batch);
            let segments = result?;
            if segments.is_empty() {
                return Ok(());
            }
            work.batch.as_mut().expect("projection restored").prepared = Some(segments.into());
        }
        let batch = work.batch.as_mut().expect("prepared trace batch");
        let complete = batch.output.evidence.is_empty();
        if !complete && work.slot.is_none() {
            return Ok(());
        }
        let segments = batch.prepared.clone().unwrap_or_else(|| Arc::from([]));
        if already_prepared
            && !batch.uncertain
            && budget.as_ref().is_some_and(|budget| {
                !budget.take(segments.iter().map(|segment| segment.bytes).sum())
            })
        {
            return Ok(());
        }
        let next = next_cursor(
            &work.cursor,
            batch,
            work.reader.version(),
            complete,
            !segments.is_empty(),
        );
        let changed = next != work.cursor
            && (next.point.offset > 0
                || next.pending.offset > 0
                || next.settled
                || work.cursor.paused);
        if changed || !segments.is_empty() {
            if !complete || !batch.eof || batch.partial {
                self.store.memory.trace_status.mark_lagging();
            }
            self.commit(
                id,
                &work.cursor,
                changed.then(|| next.clone()),
                segments,
                batch,
                &token,
            )
            .await?;
            batch.started = !complete;
            batch.prepared = None;
            if complete {
                outcome.counts = batch.output.counts;
            }
            work.cursor = next;
        }
        if let Some((_, after)) = &mut outcome.paused {
            *after = work.cursor.paused;
        }
        Ok(())
    }

    async fn commit(
        &self,
        id: &Arc<str>,
        previous: &Cursor,
        next: Option<Cursor>,
        segments: Arc<[store::Segment]>,
        batch: &mut Batch,
        token: &CancellationToken,
    ) -> Result<()> {
        if !batch.uncertain {
            match self
                .store
                .commit(id.clone(), next.clone(), segments.clone(), token)
                .await
            {
                Ok(()) => return Ok(()),
                Err(error) if error.kind == ErrorKind::WriteUncertain => batch.uncertain = true,
                Err(error) => return Err(error),
            }
        }
        // A lost write reply can follow COMMIT. Read the cursor and immutable coordinates together.
        let recovery = CancellationToken::new();
        match self
            .store
            .confirm(id.clone(), previous.clone(), next, segments, &recovery)
            .await
        {
            Ok(true) => {
                batch.uncertain = false;
                Ok(())
            }
            Ok(false) => {
                batch.uncertain = false;
                Err(GatewayError::new(
                    ErrorKind::Unavailable,
                    "Trace write did not commit; retry from its confirmed cursor.",
                ))
            }
            Err(error) => Err(GatewayError {
                kind: error.kind,
                detail: "Cannot confirm an accepted trace write.".into(),
                source: Some(error.into()),
            }),
        }
    }
}

fn next_cursor(
    previous: &Cursor,
    batch: &Batch,
    version: &HistoryVersion,
    complete: bool,
    inserts: bool,
) -> Cursor {
    let mut cursor = previous.clone();
    let advanced = batch.point.offset > cursor.point.offset;
    if complete && (advanced || batch.eof) {
        if cursor.pending.offset <= batch.point.offset {
            cursor.pending = Point::default();
        }
        cursor.point = batch.point.clone();
        cursor.version = Some(version.key.clone());
        cursor.lineage = version.lineage.clone();
        cursor.settled =
            batch.eof && !batch.partial && !batch.damaged && cursor.pending.offset == 0;
        cursor.paused = false;
        cursor.rejected_version = None;
        cursor.counts.add(batch.output.counts);
    } else if inserts && batch.point.offset > cursor.pending.offset {
        cursor.pending = batch.point.clone();
        cursor.version = Some(version.key.clone());
        cursor.lineage = version.lineage.clone();
        cursor.settled = false;
    }
    cursor
}

fn retain_accepted(active: &mut Option<Work>, outcome: &mut Outcome) {
    if active.as_ref().is_some_and(Work::accepted) {
        outcome.work = active.take();
    }
}

fn retain(active: &mut Option<Work>, outcome: &mut Outcome) {
    if active.as_ref().is_some_and(|work| work.slot.is_some()) {
        outcome.work = active.take();
    } else {
        outcome.deferred = true;
    }
}

async fn read(reader: &mut dyn HistoryReader, cancel: &CancellationToken) -> Result<HistoryBatch> {
    let mut batch = reader.read(READ_BYTES, READ_LINES, cancel).await?;
    for _ in 1..READ_STEPS {
        if batch.eof || batch.partial || batch.damaged_tail || !batch.lines.is_empty() {
            break;
        }
        batch = reader.read(READ_BYTES, READ_LINES, cancel).await?;
    }
    Ok(batch)
}

fn retry(outcome: &mut Outcome, error: GatewayError) {
    outcome.issue = Some(Issue::Retry(error.kind));
}

fn unchanged(cursor: &Cursor, version: &HistoryVersion) -> bool {
    let key = Some(version.key.as_str());
    if cursor.paused {
        return cursor.rejected_version.as_deref() == key;
    }
    cursor.settled
        && cursor.version.as_deref() == key
        && (version.compressed || version.upper == Some(cursor.point.offset))
}

fn checkpoint(
    point: &Point,
    version: Option<String>,
    lineage: Option<String>,
) -> HistoryCheckpoint {
    HistoryCheckpoint {
        offset: point.offset,
        prefix: point.prefix.clone(),
        version,
        lineage,
    }
}
