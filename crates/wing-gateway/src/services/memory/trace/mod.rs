//! Supervised, incremental projection of S2 history into the shared Memory database.

mod projection;
mod store;
mod worker;

use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    ops::Bound::{Excluded, Unbounded},
    sync::{Arc, RwLock},
    time::Duration,
};

use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use tokio::sync::Semaphore;

use crate::boundary::{
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Result, ResultStream,
    storage::{HistorySource, StorageArea},
};

use super::Memory;
use worker::{Issue, Outcome, Work, Worker};

const PERIOD: Duration = Duration::from_secs(5);
const PAGE: usize = 16;
const SLOTS: usize = 4;
const QUEUE: usize = 4 * PAGE;
const LAGGING: &str = "轨迹索引尚未追平";
const SCAN_FAILED: &str = "轨迹索引暂时无法扫描历史，将重试";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Counts {
    bad: i64,
    unmatched: i64,
    model_known: i64,
    model_total: i64,
    workspace_known: i64,
    workspace_total: i64,
}

impl Counts {
    fn add(&mut self, delta: Self) {
        self.bad = self.bad.saturating_add(delta.bad);
        self.unmatched = self.unmatched.saturating_add(delta.unmatched);
        self.model_known = self.model_known.saturating_add(delta.model_known);
        self.model_total = self.model_total.saturating_add(delta.model_total);
        self.workspace_known = self.workspace_known.saturating_add(delta.workspace_known);
        self.workspace_total = self.workspace_total.saturating_add(delta.workspace_total);
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Point {
    offset: u64,
    prefix: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Cursor {
    point: Point,
    version: Option<String>,
    lineage: Option<String>,
    settled: bool,
    paused: bool,
    rejected_version: Option<String>,
    pending: Point,
    counts: Counts,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TraceMetrics {
    pub bad_records: i64,
    pub unmatched_tools: i64,
    pub model_known: i64,
    pub model_total: i64,
    pub workspace_known: i64,
    pub workspace_total: i64,
    pub paused_sources: usize,
    pub retrying_sources: usize,
    pub oversized_sources: usize,
    pub damaged_archives: usize,
    pub lagging: bool,
    pub scan_failed: bool,
}

impl TraceMetrics {
    pub fn attribution_ratios(self) -> [(&'static str, Option<f64>); 2] {
        let ratio = |known, total| (total > 0).then(|| known as f64 / total as f64);
        [
            ("model_name", ratio(self.model_known, self.model_total)),
            (
                "workspace",
                ratio(self.workspace_known, self.workspace_total),
            ),
        ]
    }
}

pub(super) struct Status(RwLock<(Arc<[String]>, TraceMetrics)>);

impl Status {
    pub fn new(enabled: bool) -> Self {
        let warnings = if enabled {
            vec![LAGGING.to_owned()]
        } else {
            Vec::new()
        };
        Self(RwLock::new((
            warnings.into(),
            TraceMetrics {
                lagging: enabled,
                ..TraceMetrics::default()
            },
        )))
    }

    pub fn warnings(&self) -> Arc<[String]> {
        self.0.read().expect("trace status lock").0.clone()
    }

    fn metrics(&self) -> TraceMetrics {
        self.0.read().expect("trace status lock").1
    }

    fn mark_lagging(&self) {
        let mut status = self.0.write().expect("trace status lock");
        if !status.1.lagging {
            status.0 = std::iter::once(LAGGING.to_owned())
                .chain(status.0.iter().cloned())
                .collect();
            status.1.lagging = true;
        }
    }

    fn publish(&self, metrics: TraceMetrics, paused: &BTreeSet<Arc<str>>) {
        let mut warnings = Vec::new();
        if metrics.lagging {
            warnings.push(LAGGING.to_owned());
        }
        if metrics.damaged_archives > 0 {
            warnings.push(format!(
                "轨迹索引有 {} 个归档的末条记录损坏，归档变更后会重试",
                metrics.damaged_archives
            ));
        }
        if metrics.scan_failed {
            warnings.push(SCAN_FAILED.to_owned());
        }
        if metrics.retrying_sources > 0 {
            warnings.push(format!(
                "轨迹索引有 {} 个来源暂时不可用，将重试",
                metrics.retrying_sources
            ));
        }
        if metrics.oversized_sources > 0 {
            warnings.push(format!(
                "轨迹索引有 {} 个来源的单条记录或工具组超出读取容量，日志变更后会重试",
                metrics.oversized_sources
            ));
        }
        if !paused.is_empty() {
            let ids = paused
                .iter()
                .take(5)
                .map(AsRef::as_ref)
                .collect::<Vec<_>>()
                .join(", ");
            warnings.push(format!(
                "当前历史根的轨迹索引已暂停 {} 个历史来源（{ids}），请恢复原日志前缀或重建轨迹索引",
                paused.len()
            ));
        }
        if metrics.bad_records > 0 || metrics.unmatched_tools > 0 {
            warnings.push(format!(
                "轨迹索引已跳过 {} 条异常记录和 {} 条未配对工具记录",
                metrics.bad_records, metrics.unmatched_tools
            ));
        }
        *self.0.write().expect("trace status lock") = (warnings.into(), metrics);
    }
}

pub struct TraceIndexer {
    worker: Worker,
}

impl TraceIndexer {
    pub(super) fn new(memory: Arc<Memory>, root: Arc<str>, source: Arc<dyn HistorySource>) -> Self {
        Self {
            worker: Worker {
                store: store::Store { memory, root },
                source,
                plain: Arc::new(Semaphore::new(SLOTS)),
                gzip: Arc::new(Semaphore::new(SLOTS)),
            },
        }
    }

    pub fn metrics(&self) -> TraceMetrics {
        self.worker.store.memory.trace_status.metrics()
    }

    async fn run_every(&self, stop: CancellationToken, period: Duration) -> Result<()> {
        let memory = &self.worker.store.memory;
        let _running = memory.trace_running.try_lock().map_err(|_| {
            GatewayError::new(
                ErrorKind::Conflict,
                "Memory trace indexer is already running",
            )
        })?;
        if memory.stopping.is_cancelled() {
            return Ok(());
        }
        let token = stop.child_token();
        let drive = self.drive(&token, period);
        tokio::pin!(drive);
        tokio::select! {
            result = &mut drive => result,
            () = memory.stopping.cancelled() => {
                token.cancel();
                drive.await
            }
        }
    }

    async fn drive(&self, stop: &CancellationToken, period: Duration) -> Result<()> {
        let worker = &self.worker;
        let mut state = State::default();
        state.publish(&worker.store.memory.trace_status, false);
        let mut ticks = tokio::time::interval(period);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                _ = ticks.tick() => {}
            }
            if let Err(error) = state.step(worker, stop).await {
                if stop.is_cancelled() {
                    break;
                }
                if !state.failed {
                    tracing::warn!(kind = ?error.kind, "trace reconciliation failed");
                }
                state.failed = true;
            }
            state.publish(&worker.store.memory.trace_status, false);
        }
        let drained = state.drain(worker).await;
        state.publish(&worker.store.memory.trace_status, false);
        drained
    }
}

#[async_trait]
impl BackgroundService for TraceIndexer {
    async fn run(&self, stop: CancellationToken) -> Result<()> {
        self.run_every(stop, PERIOD).await
    }
}

#[derive(Default)]
struct Scan {
    stream: Option<ResultStream<String>>,
    started_version: Option<String>,
    covered: Option<Option<String>>,
    pending: bool,
    changed: bool,
    failed: bool,
    queue: VecDeque<Arc<str>>,
}

impl Scan {
    async fn page(
        &mut self,
        source: &dyn HistorySource,
        area: StorageArea,
        stop: &CancellationToken,
    ) {
        if self.queue.len() > QUEUE - PAGE {
            return;
        }
        if let Err(error) = self.discover(source, area, stop).await {
            if !self.failed && !stop.is_cancelled() {
                tracing::warn!(?area, kind = ?error.kind, "trace discovery failed");
            }
            self.failed = true;
            self.stream = None;
        } else {
            self.failed = false;
        }
    }

    async fn discover(
        &mut self,
        source: &dyn HistorySource,
        area: StorageArea,
        stop: &CancellationToken,
    ) -> Result<()> {
        let revision = source.directory_version(area, stop).await?;
        self.changed = self.covered.as_ref() != Some(&revision);
        self.pending = self.changed;
        if self.stream.is_none() {
            self.stream = Some(source.sessions(area, stop.clone()).await?);
            self.started_version.clone_from(&revision);
        }
        let entries = self.stream.as_mut().expect("discovery stream open");
        for _ in 0..PAGE {
            if stop.is_cancelled() {
                break;
            }
            match entries.next().await {
                Some(id) => self.queue.push_back(id?.into()),
                None => {
                    self.stream = None;
                    self.pending = self.started_version != revision;
                    self.covered = Some(self.started_version.take());
                    break;
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct State {
    live: Scan,
    archive: Scan,
    cursor_queue: VecDeque<Arc<str>>,
    cursor_after: String,
    issue_queue: VecDeque<Arc<str>>,
    issue_after: Arc<str>,
    active: Vec<(Arc<str>, Work)>,
    issues: BTreeMap<Arc<str>, Issue>,
    paused: BTreeSet<Arc<str>>,
    counts: Counts,
    ready: bool,
    failed: bool,
}

impl State {
    async fn step(&mut self, worker: &Worker, stop: &CancellationToken) -> Result<()> {
        if !self.ready {
            worker.store.memory.ensure_ready(stop).await?;
            self.load_diagnostics(&worker.store, stop).await?;
            self.ready = true;
        }
        let collect_cursors = async {
            if self.cursor_queue.len() <= QUEUE - PAGE {
                let ids = worker.store.ids(self.cursor_after.clone(), stop).await?;
                self.cursor_after = next_page(&ids);
                self.cursor_queue.extend(ids.into_iter().map(Arc::from));
            }
            Ok(())
        };
        let (_, _, cursor_result) = tokio::join!(
            self.live
                .page(worker.source.as_ref(), StorageArea::Live, stop),
            self.archive
                .page(worker.source.as_ref(), StorageArea::Archived, stop),
            collect_cursors,
        );
        if cursor_result.is_ok() {
            self.failed = false;
        }
        self.fill_issues();
        self.publish(&worker.store.memory.trace_status, true);
        self.visit(worker, stop).await;
        cursor_result
    }

    async fn load_diagnostics(
        &mut self,
        store: &store::Store,
        stop: &CancellationToken,
    ) -> Result<()> {
        let mut paused = BTreeSet::new();
        let mut counts = Counts::default();
        let mut after = String::new();
        loop {
            let rows = store.diagnostics(after, stop).await?;
            let Some((last, _, _)) = rows.last() else {
                break;
            };
            after = last.clone();
            for (id, is_paused, values) in rows {
                if is_paused {
                    paused.insert(id.into());
                }
                counts.add(values);
            }
        }
        self.paused = paused;
        self.counts = counts;
        Ok(())
    }

    fn fill_issues(&mut self) {
        if self.issue_queue.len() > QUEUE - PAGE {
            return;
        }
        let before = self.issue_queue.len();
        self.issue_queue.extend(
            self.issues
                .range((Excluded(self.issue_after.clone()), Unbounded))
                .take(PAGE)
                .map(|(id, _)| id.clone()),
        );
        self.issue_after = if self.issue_queue.len() == before + PAGE {
            self.issue_queue.back().expect("one page of issues").clone()
        } else {
            Arc::from("")
        };
    }

    async fn visit(&mut self, worker: &Worker, stop: &CancellationToken) {
        let mut scheduled = HashSet::new();
        let mut visits = Vec::new();
        for (id, work) in self.active.drain(..) {
            scheduled.insert(id.clone());
            visits.push((id, Some(work), None));
        }
        for (index, queue) in [
            &mut self.live.queue,
            &mut self.archive.queue,
            &mut self.cursor_queue,
            &mut self.issue_queue,
        ]
        .into_iter()
        .enumerate()
        {
            for _ in 0..PAGE {
                let Some(id) = queue.pop_front() else { break };
                if scheduled.insert(id.clone()) {
                    visits.push((id, None, Some(index)));
                }
            }
        }
        let budget = &store::SaveBudget::new();
        let responses = stream::iter(
            visits
                .into_iter()
                .map(|(id, work, queue)| {
                    let prior = self.issues.get(&id).cloned();
                    async move { (queue, worker.visit(id, work, prior, budget, stop).await) }
                })
                .collect::<Vec<_>>(),
        )
        .buffer_unordered(3 * SLOTS);
        tokio::pin!(responses);
        while let Some((queue, outcome)) = responses.next().await {
            if let Some(index) = queue.filter(|_| outcome.deferred) {
                [
                    &mut self.live.queue,
                    &mut self.archive.queue,
                    &mut self.cursor_queue,
                    &mut self.issue_queue,
                ][index]
                    .push_back(outcome.id.clone());
            }
            self.apply(outcome, stop);
        }
    }

    async fn drain(&mut self, worker: &Worker) -> Result<()> {
        let active = std::mem::take(&mut self.active);
        let responses = stream::iter(
            active
                .into_iter()
                .filter(|(_, work)| work.accepted())
                .map(|(id, work)| async move { worker.settle(id, work).await }),
        )
        .buffer_unordered(SLOTS);
        tokio::pin!(responses);
        let mut result = Ok(());
        while let Some(settled) = responses.next().await {
            match settled {
                Ok(outcome) => self.apply(outcome, &CancellationToken::new()),
                Err(error) => {
                    tracing::warn!(kind = ?error.kind, "admitted trace batch did not finish at shutdown");
                    self.failed = true;
                    result = result.and(Err(error));
                }
            }
        }
        result
    }

    fn apply(&mut self, outcome: Outcome, stop: &CancellationToken) {
        if outcome.recount {
            self.ready = false;
            self.failed = true;
        }
        self.counts.add(outcome.counts);
        match outcome.paused {
            Some(true) => {
                self.paused.insert(outcome.id.clone());
            }
            Some(false) => {
                self.paused.remove(&outcome.id);
            }
            None => {}
        }
        if let Some(issue) = outcome.issue {
            if !stop.is_cancelled() && self.issues.get(&outcome.id) != Some(&issue) {
                match issue {
                    Issue::Tail { damaged: false, .. } => {}
                    _ => {
                        tracing::warn!(session_id = %outcome.id, class = issue_class(&issue), "trace source will be checked again")
                    }
                }
            }
            self.issues.insert(outcome.id.clone(), issue);
        } else {
            self.issues.remove(&outcome.id);
        }
        if let Some(work) = outcome.work {
            self.active.push((outcome.id, work));
        }
    }

    fn publish(&self, status: &Status, before_visit: bool) {
        let counts = self.counts;
        let mut metrics = TraceMetrics {
            bad_records: counts.bad,
            unmatched_tools: counts.unmatched,
            model_known: counts.model_known,
            model_total: counts.model_total,
            workspace_known: counts.workspace_known,
            workspace_total: counts.workspace_total,
            paused_sources: self.paused.len(),
            lagging: !self.ready
                || self.live.covered.is_none()
                || self.archive.covered.is_none()
                || self.live.pending
                || self.archive.pending
                || !self.active.is_empty()
                || if before_visit {
                    self.live.changed || self.archive.changed
                } else {
                    !self.live.queue.is_empty()
                        || !self.archive.queue.is_empty()
                        || !self.cursor_queue.is_empty()
                        || !self.issue_queue.is_empty()
                },
            scan_failed: self.failed || self.live.failed || self.archive.failed,
            ..TraceMetrics::default()
        };
        for issue in self.issues.values() {
            match issue {
                Issue::Missing | Issue::Retry(_) => metrics.retrying_sources += 1,
                Issue::Tail { damaged: true, .. } => metrics.damaged_archives += 1,
                Issue::Tail { damaged: false, .. } => metrics.lagging = true,
                Issue::Oversized(_) => metrics.oversized_sources += 1,
            }
        }
        status.publish(metrics, &self.paused);
    }
}

fn issue_class(issue: &Issue) -> &'static str {
    match issue {
        Issue::Missing => "missing",
        Issue::Retry(_) => "unavailable",
        Issue::Tail { .. } => "tail",
        Issue::Oversized(_) => "oversized",
    }
}

fn next_page(ids: &[String]) -> String {
    if ids.len() == PAGE {
        ids[PAGE - 1].clone()
    } else {
        String::new()
    }
}

async fn blocking<T: Send + 'static>(op: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|error| GatewayError {
            kind: ErrorKind::Internal,
            detail: "trace projection worker failed".into(),
            source: Some(error.into()),
        })?
}

#[cfg(test)]
mod tests;
