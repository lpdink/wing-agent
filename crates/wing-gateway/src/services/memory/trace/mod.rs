//! Supervised, incremental projection of S2 history into the shared Memory database.

mod projection;
mod store;
mod worker;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::Bound::{Excluded, Unbounded},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_util::{
    FutureExt, StreamExt,
    future::BoxFuture,
    stream::{self, FuturesUnordered},
};
use indexmap::IndexMap;
use tokio::sync::Semaphore;

use crate::boundary::{
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Result, ResultStream,
    storage::{HistorySource, StorageArea},
};

use super::Memory;
use crate::services::ops::Metrics;
use worker::{Issue, Outcome, Work, Worker};

const PERIOD: Duration = Duration::from_secs(5);
const PAGE: usize = 16;
const SLOTS: usize = 4;
const QUEUE: usize = 8 * PAGE;
const VISITS: usize = 3 * SLOTS;
const ISSUE_LIMIT: usize = 16 * PAGE;
const PAUSED_SAMPLE: usize = 5;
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

    fn publish(&self, metrics: TraceMetrics, paused: &Paused, truncated: bool) {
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
        if truncated {
            warnings.push("轨迹索引诊断已达容量，部分来源仅按历史和游标分页重试。".to_owned());
        }
        if paused.total > 0 {
            let ids = paused
                .sample
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>()
                .join(", ");
            let sample = if ids.is_empty() {
                String::new()
            } else {
                format!("（{ids}）")
            };
            warnings.push(format!(
                "当前历史根的轨迹索引已暂停 {} 个历史来源{sample}，请恢复原日志前缀或重建轨迹索引",
                paused.total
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
    started: CancellationToken,
    running: AtomicBool,
    metrics: Option<Arc<Metrics>>,
}

impl TraceIndexer {
    pub(super) fn new(
        memory: Arc<Memory>,
        root: Arc<str>,
        source: Arc<dyn HistorySource>,
        metrics: Option<Arc<Metrics>>,
    ) -> Self {
        Self {
            started: CancellationToken::new(),
            running: AtomicBool::new(false),
            metrics,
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

    pub(in crate::services) fn check_running(&self) -> Result<()> {
        if self.started.is_cancelled()
            && self.running.load(Ordering::Acquire)
            && !self.worker.store.memory.stopping.is_cancelled()
        {
            return Ok(());
        }
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "Trace worker stopped",
        ))
    }

    pub(in crate::services) async fn wait_started(&self, stop: &CancellationToken) -> Result<()> {
        let closing = &self.worker.store.memory.stopping;
        tokio::select! {
            biased;
            () = stop.cancelled() => Err(GatewayError::new(ErrorKind::Cancelled, "Trace startup cancelled")),
            () = closing.cancelled() => Err(GatewayError::new(ErrorKind::Unavailable, "Memory has stopped")),
            () = self.started.cancelled() => self.check_running(),
        }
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
        struct Running<'a>(&'a AtomicBool);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        self.running.store(true, Ordering::Release);
        let _running_state = Running(&self.running);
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
        let mut jobs = Jobs::new();
        let mut sample = None;
        state.publish(&worker.store.memory.trace_status);
        self.started.cancel();
        let mut ticks = tokio::time::interval(period);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                _ = ticks.tick() => {
                    sample = self.metrics.as_ref().map(|metrics| Arc::new(JobSample {
                        metrics: metrics.clone(),
                        stop: stop.clone(),
                        started: Instant::now(),
                        finished: AtomicBool::new(false),
                        failed: AtomicBool::new(false),
                    }));
                    if let Err(error) = state.tick(worker, stop, &mut jobs, &sample).await {
                        if let Some(sample) = &sample {
                            sample.complete(true);
                        }
                        state.failed(error, stop);
                    }
                }
                Some(result) = jobs.next(), if !jobs.is_empty() => {
                    state.receive(result, stop);
                    state.dispatch(worker, stop, &mut jobs, &sample);
                }
            }
            state.publish(&worker.store.memory.trace_status);
            if jobs.is_empty() {
                sample = None;
            }
        }
        while let Some(result) = jobs.next().await {
            state.receive(result, stop);
        }
        let drained = state.drain(worker).await;
        state.publish(&worker.store.memory.trace_status);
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
    started: Option<String>,
    covered: Option<Option<String>>,
    status: ScanStatus,
}

#[derive(Clone, Copy, Default)]
struct ScanStatus {
    pending: bool,
    failed: bool,
}

impl Scan {
    async fn page(
        &mut self,
        source: &dyn HistorySource,
        area: StorageArea,
        stop: &CancellationToken,
    ) -> (Vec<String>, bool) {
        let mut ids = Vec::new();
        let mut changed = false;
        if let Err(error) = self
            .discover(source, area, stop, &mut ids, &mut changed)
            .await
        {
            if !self.status.failed && !stop.is_cancelled() {
                tracing::warn!(?area, kind = ?error.kind, "trace discovery failed");
            }
            self.status.failed = true;
            self.stream = None;
        } else {
            self.status.failed = false;
        }
        (ids, changed)
    }

    async fn discover(
        &mut self,
        source: &dyn HistorySource,
        area: StorageArea,
        stop: &CancellationToken,
        ids: &mut Vec<String>,
        changed: &mut bool,
    ) -> Result<()> {
        let revision = source.directory_version(area, stop).await?;
        *changed = self.covered.as_ref() != Some(&revision);
        self.status.pending = *changed;
        if self.stream.is_none() {
            self.stream = Some(source.sessions(area, stop.clone()).await?);
            self.started.clone_from(&revision);
        }
        let entries = self.stream.as_mut().expect("discovery stream open");
        for _ in 0..PAGE {
            if stop.is_cancelled() {
                break;
            }
            match entries.next().await {
                Some(id) => ids.push(id?),
                None => {
                    self.stream = None;
                    self.status.pending = self.started != revision;
                    self.covered = Some(self.started.take());
                    break;
                }
            }
        }
        Ok(())
    }
}

type Jobs<'a> = FuturesUnordered<BoxFuture<'a, Completion>>;

struct JobSample {
    metrics: Arc<Metrics>,
    stop: CancellationToken,
    started: Instant,
    finished: AtomicBool,
    failed: AtomicBool,
}

impl JobSample {
    fn complete(&self, failed: bool) {
        self.finished.store(true, Ordering::Relaxed);
        if failed {
            self.failed.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for JobSample {
    fn drop(&mut self) {
        if self.finished.load(Ordering::Relaxed) && !self.stop.is_cancelled() {
            self.metrics.job_finished(
                "memory-trace",
                self.started.elapsed(),
                !self.failed.load(Ordering::Relaxed),
            );
        }
    }
}

fn submit<'a>(
    jobs: &Jobs<'a>,
    sample: &Option<Arc<JobSample>>,
    work: impl Future<Output = Completion> + Send + 'a,
) {
    let sample = sample.clone();
    jobs.push(
        async move {
            let result = work.await;
            if let Some(sample) = sample {
                sample.complete(match &result {
                    Completion::Directory(_, scan, _, _) => scan.status.failed,
                    Completion::Cursors(result, _) => result.is_err(),
                    Completion::Visit(outcome) => matches!(outcome.issue, Some(Issue::Retry(_))),
                });
            }
            result
        }
        .boxed(),
    );
}

enum Completion {
    Directory(usize, Scan, Vec<String>, bool),
    Cursors(Result<Vec<String>>, String),
    Visit(Box<Outcome>),
}

#[derive(Default)]
struct Paused {
    total: usize,
    sample: BTreeSet<Arc<str>>,
}

impl Paused {
    fn update(&mut self, id: Arc<str>, before: bool, after: bool) {
        self.total = self.total.saturating_sub(usize::from(before)) + usize::from(after);
        if after {
            self.sample.insert(id);
            if self.sample.len() > PAUSED_SAMPLE {
                self.sample.pop_last();
            }
        } else {
            self.sample.remove(&id);
        }
    }
}

#[derive(Default)]
struct Issues {
    missing: BTreeSet<Arc<str>>,
    sampled: BTreeMap<Arc<str>, Issue>,
    after: Arc<str>,
    retrying: usize,
    oversized: usize,
    damaged: usize,
    unfinished: usize,
    truncated: bool,
}

impl Issues {
    fn get(&self, id: &str) -> Option<Issue> {
        if self.missing.contains(id) {
            Some(Issue::Missing)
        } else {
            self.sampled.get(id).cloned()
        }
    }

    fn tracked_count(&mut self, issue: &Issue) -> &mut usize {
        match issue {
            Issue::Retry(_) => &mut self.retrying,
            Issue::Oversized(_) => &mut self.oversized,
            Issue::Tail { damaged: true, .. } => &mut self.damaged,
            Issue::Tail { damaged: false, .. } => &mut self.unfinished,
            Issue::Missing => unreachable!("missing has its own retry queue"),
        }
    }

    fn update(&mut self, id: Arc<str>, issue: Option<Issue>) {
        if let Some(previous) = self.sampled.remove(&id) {
            *self.tracked_count(&previous) -= 1;
        }
        self.missing.remove(&id);
        match issue {
            None => {}
            Some(Issue::Missing) if self.missing.len() < ISSUE_LIMIT => {
                self.missing.insert(id);
            }
            Some(issue) if issue != Issue::Missing && self.sampled.len() < ISSUE_LIMIT => {
                *self.tracked_count(&issue) += 1;
                self.sampled.insert(id, issue);
            }
            Some(_) => self.truncated = true,
        }
    }

    fn retry_page(&mut self) -> Vec<Arc<str>> {
        let mut ids: Vec<_> = self.missing.iter().take(PAGE / 2).cloned().collect();
        let remaining = PAGE - ids.len();
        let first_sample = ids.len();
        ids.extend(
            self.sampled
                .range((Excluded(self.after.clone()), Unbounded))
                .take(remaining)
                .map(|(id, _)| id.clone()),
        );
        self.after = if ids.len() - first_sample == remaining {
            ids.last().expect("nonempty issue page").clone()
        } else {
            Arc::from("")
        };
        ids
    }
}

struct State {
    scans: [Option<Scan>; 2],
    scanning: [ScanStatus; 2],
    cursor_after: Option<String>,
    active: IndexMap<Arc<str>, Work>,
    waiting: IndexMap<Arc<str>, bool>,
    running: HashMap<Arc<str>, bool>,
    seen: HashSet<Arc<str>>,
    issues: Issues,
    paused: Paused,
    reload_diagnostics: bool,
    counts: Counts,
    budget: Arc<store::SaveBudget>,
    ready: bool,
    failed: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            scans: std::array::from_fn(|_| {
                Some(Scan {
                    status: ScanStatus {
                        pending: true,
                        failed: false,
                    },
                    ..Scan::default()
                })
            }),
            scanning: [ScanStatus {
                pending: true,
                failed: false,
            }; 2],
            cursor_after: Some(String::new()),
            active: IndexMap::new(),
            waiting: IndexMap::new(),
            running: HashMap::new(),
            seen: HashSet::new(),
            issues: Issues::default(),
            paused: Paused::default(),
            reload_diagnostics: false,
            counts: Counts::default(),
            budget: Arc::new(store::SaveBudget::new()),
            ready: false,
            failed: false,
        }
    }
}

impl State {
    #[cfg(test)]
    async fn step(&mut self, worker: &Worker, stop: &CancellationToken) -> Result<()> {
        let mut jobs = Jobs::new();
        self.tick(worker, stop, &mut jobs, &None).await?;
        while let Some(result) = jobs.next().await {
            self.receive(result, stop);
            self.dispatch(worker, stop, &mut jobs, &None);
        }
        Ok(())
    }

    async fn tick<'a>(
        &mut self,
        worker: &'a Worker,
        stop: &'a CancellationToken,
        jobs: &mut Jobs<'a>,
        sample: &Option<Arc<JobSample>>,
    ) -> Result<()> {
        if stop.is_cancelled() {
            return Err(super::cancelled());
        }
        if !self.ready
            || (self.reload_diagnostics
                && self.running.is_empty()
                && !self.active.values().any(Work::uncertain))
        {
            worker.store.memory.ensure_ready(stop).await?;
            self.load_diagnostics(&worker.store, stop).await?;
            self.ready = true;
            self.reload_diagnostics = false;
            self.failed = false;
        }
        self.seen.clear();
        self.budget = Arc::new(store::SaveBudget::new());
        // Reserve enough queue space for the two discovery pages, cursor page, and issue retries.
        if self.waiting.len() <= QUEUE - 4 * PAGE {
            for (index, area) in [StorageArea::Live, StorageArea::Archived]
                .into_iter()
                .enumerate()
            {
                if let Some(mut scan) = self.scans[index].take() {
                    submit(jobs, sample, async move {
                        let (ids, changed) = scan.page(worker.source.as_ref(), area, stop).await;
                        Completion::Directory(index, scan, ids, changed)
                    });
                }
            }
            if let Some(after) = self.cursor_after.take() {
                submit(jobs, sample, async move {
                    let ids = worker.store.ids(after.clone(), stop).await;
                    Completion::Cursors(ids, after)
                });
            }
            self.fill_issues();
        }
        self.dispatch(worker, stop, jobs, sample);
        Ok(())
    }

    fn receive(&mut self, result: Completion, stop: &CancellationToken) {
        match result {
            Completion::Directory(index, scan, ids, changed) => {
                self.scanning[index] = scan.status;
                self.scans[index] = Some(scan);
                for id in ids {
                    self.enqueue(id.into(), changed);
                }
            }
            Completion::Cursors(Ok(ids), _) => {
                self.cursor_after = Some(next_page(&ids));
                self.failed = false;
                for id in ids {
                    self.enqueue(id.into(), false);
                }
            }
            Completion::Cursors(Err(error), after) => {
                self.cursor_after = Some(after);
                self.failed(error, stop);
            }
            Completion::Visit(outcome) => {
                self.running.remove(&outcome.id);
                if outcome.deferred {
                    self.waiting.insert(outcome.id.clone(), true);
                }
                self.apply(*outcome, stop);
            }
        }
    }

    fn failed(&mut self, error: GatewayError, stop: &CancellationToken) {
        if !stop.is_cancelled() {
            if !self.failed {
                tracing::warn!(kind = ?error.kind, "trace reconciliation failed");
            }
            self.failed = true;
        }
    }

    fn enqueue(&mut self, id: Arc<str>, lagging: bool) {
        if let Some(current) = self.running.get_mut(&id) {
            *current |= lagging;
        } else if let Some(current) = self.waiting.get_mut(&id) {
            *current |= lagging;
        } else if !self.seen.contains(&id) && !self.active.contains_key(&id) {
            self.waiting.insert(id, lagging);
        }
    }

    fn dispatch<'a>(
        &mut self,
        worker: &'a Worker,
        stop: &'a CancellationToken,
        jobs: &mut Jobs<'a>,
        sample: &Option<Arc<JobSample>>,
    ) {
        while !stop.is_cancelled() && self.running.len() < VISITS {
            let parked = self.active.keys().position(|id| !self.seen.contains(id));
            let (id, work, lagging) = if let Some((id, work)) =
                parked.and_then(|i| self.active.shift_remove_index(i))
            {
                (id, Some(work), true)
            } else {
                let Some(index) = self.waiting.keys().position(|id| !self.seen.contains(id)) else {
                    break;
                };
                let (id, lagging) = self
                    .waiting
                    .shift_remove_index(index)
                    .expect("queued trace source");
                (id, None, lagging)
            };
            self.seen.insert(id.clone());
            self.running.insert(id.clone(), lagging);
            let prior = self.issues.get(&id);
            let budget = self.budget.clone();
            submit(jobs, sample, async move {
                Completion::Visit(Box::new(worker.visit(id, work, prior, budget, stop).await))
            });
        }
    }

    async fn load_diagnostics(
        &mut self,
        store: &store::Store,
        stop: &CancellationToken,
    ) -> Result<()> {
        let mut paused = Paused::default();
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
                    paused.update(id.into(), false, true);
                }
                counts.add(values);
            }
        }
        self.paused = paused;
        if !self.ready {
            self.counts = counts;
        }
        Ok(())
    }

    fn fill_issues(&mut self) {
        let ids = self.issues.retry_page();
        for id in ids {
            self.enqueue(id, false);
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
        self.counts.add(outcome.counts);
        if let Some((before, after)) = outcome.paused {
            self.paused.update(outcome.id.clone(), before, after);
        }
        self.reload_diagnostics |= outcome.reload_diagnostics;
        if let Some(issue) = &outcome.issue
            && !stop.is_cancelled()
            && self.issues.get(&outcome.id).as_ref() != Some(issue)
            && !matches!(issue, Issue::Tail { damaged: false, .. })
        {
            tracing::warn!(session_id = %outcome.id, class = issue_class(issue), "trace source will be checked again")
        }
        self.issues.update(outcome.id.clone(), outcome.issue);
        if let Some(work) = outcome.work {
            self.active.insert(outcome.id, work);
        }
    }

    fn publish(&self, status: &Status) {
        let counts = self.counts;
        let metrics = TraceMetrics {
            bad_records: counts.bad,
            unmatched_tools: counts.unmatched,
            model_known: counts.model_known,
            model_total: counts.model_total,
            workspace_known: counts.workspace_known,
            workspace_total: counts.workspace_total,
            paused_sources: self.paused.total,
            retrying_sources: self.issues.missing.len() + self.issues.retrying,
            oversized_sources: self.issues.oversized,
            damaged_archives: self.issues.damaged,
            lagging: !self.ready
                || self.reload_diagnostics
                || self.issues.truncated
                || self.issues.unfinished > 0
                || self.scanning.iter().any(|scan| scan.pending)
                || !self.active.is_empty()
                || self.waiting.values().any(|&dirty| dirty)
                || self.running.values().any(|&dirty| dirty),
            scan_failed: self.failed
                || self.reload_diagnostics
                || self.scanning.iter().any(|scan| scan.failed),
        };
        status.publish(metrics, &self.paused, self.issues.truncated);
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
