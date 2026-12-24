use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{
    boundary::{Document, config::ConfigSource, provider::Usage},
    services::{MemoryMetrics, Services},
};

use super::{
    logging::LogSink,
    usage::{model_spec, provider_spec},
};

const SERIES_LIMIT: usize = 512;
const LABEL_LIMIT: usize = 256;
const MAX_EXACT_TOKEN_SAMPLE: u64 = 1 << 53;
const DEFAULT_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1., 2.5, 5., 10., 30., 60.,
];
const COMPACT_FORMATS: &[&str] = &[
    "missing_tags",
    "empty_summary",
    "tool_attempted",
    "noncanonical",
    "valid",
];
const ASIDE_PURPOSES: &[&str] = &["btw", "dream", "other"];
const ASIDE_OUTCOMES: &[&str] = &["success", "error", "cancelled"];

#[derive(Clone, Copy)]
enum Kind {
    Counter,
    Gauge,
    Histogram(&'static [f64]),
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram(_) => "histogram",
        }
    }
}

struct Spec {
    name: &'static str,
    help: &'static str,
    labels: &'static [&'static str],
    kind: Kind,
}

macro_rules! families {
    ($($id:ident: $name:literal, $help:literal, [$($label:literal),*], $kind:expr;)+) => {
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Family { $($id,)+ }
        const SPECS: &[Spec] = &[$(Spec { name: $name, help: $help, labels: &[$($label),*], kind: $kind },)+];
    };
}

use Kind::{Counter, Gauge, Histogram};

families! {
    SeriesDropped: "wing_metrics_series_dropped_total", "Series dropped because the metric family reached its limit", ["family"], Counter;
    CollectorErrors: "wing_metrics_collector_errors_total", "Errors while collecting metric samples", ["collector"], Counter;
    LogDrops: "wing_log_dropped_total", "Log records dropped by the output owner", ["sink"], Counter;
    Build: "wing_build_info", "Gateway build information", ["version", "commit"], Gauge;
    Uptime: "wing_gateway_uptime_seconds", "Gateway uptime in seconds", [], Gauge;
    Setup: "wing_gateway_setup_mode", "Whether the gateway is in setup mode", [], Gauge;
    Started: "wing_process_start_time_seconds", "Gateway start time in Unix seconds", [], Gauge;
    WsClients: "wing_gateway_ws_clients", "Connected event WebSocket clients", [], Gauge;
    WsBacklog: "wing_ws_send_backlog_bytes", "Total bytes pending on event WebSockets", [], Gauge;
    WsBacklogMax: "wing_ws_send_backlog_max_bytes", "Largest per-client event WebSocket backlog in bytes", [], Gauge;
    Hosts: "wing_remote_tool_hosts", "Connected remote tool hosts", [], Gauge;
    Terminals: "wing_terminals", "Registered terminals", [], Gauge;
    DbReady: "wing_db_ready", "Whether the process database is ready", [], Gauge;
    DbSize: "wing_db_size_bytes", "Database file and WAL size in bytes", [], Gauge;
    Sessions: "wing_sessions_live", "In-memory sessions by status", ["status"], Gauge;
    Asks: "wing_asks_open", "Pending asks in live sessions", [], Gauge;
    Inflight: "wing_provider_inflight", "In-flight LLM calls including retries", ["provider"], Gauge;
    Subscribers: "wing_event_bus_subscribers", "Current subscribers of the process event bus", [], Gauge;
    Cpu: "wing_process_cpu_seconds_total", "Process CPU time in seconds", [], Counter;
    PeakRss: "wing_process_resident_memory_peak_bytes", "Peak process resident memory in bytes", [], Gauge;
    OpenFds: "wing_process_open_fds", "Open process file descriptors", [], Gauge;
    MaxFds: "wing_process_max_fds", "Process file descriptor soft limit", [], Gauge;
    Threads: "wing_process_threads", "Active process threads", [], Gauge;
    Load: "wing_host_loadavg", "Host load average", ["period"], Gauge;
    MemoryTotal: "wing_host_memory_total_bytes", "Total host memory in bytes", [], Gauge;
    MemoryAvailable: "wing_host_memory_available_bytes", "Available host memory in bytes", [], Gauge;
    SwapTotal: "wing_host_swap_total_bytes", "Total host swap in bytes", [], Gauge;
    SwapUsed: "wing_host_swap_used_bytes", "Used host swap in bytes", [], Gauge;
    DiskTotal: "wing_home_disk_total_bytes", "Total capacity of the Wing home filesystem in bytes", [], Gauge;
    DiskFree: "wing_home_disk_free_bytes", "Bytes available to Wing on its home filesystem", [], Gauge;
    LoopLag: "wing_event_loop_lag_seconds", "Latest event loop heartbeat delay in seconds", [], Gauge;
    LoopLagMax: "wing_event_loop_lag_max_seconds", "Maximum event loop heartbeat delay since the last scrape", [], Gauge;
    Scrape: "wing_metrics_scrape_duration_seconds", "Time to render the previous scrape in seconds", [], Gauge;
    Http: "wing_http_requests_total", "HTTP requests by method, route and status", ["method", "route", "status"], Counter;
    HttpDuration: "wing_http_request_duration_seconds", "HTTP request duration in seconds by route", ["route"], Histogram(&[0.005, 0.025, 0.1, 0.5, 2., 10., 60.]);
    Events: "wing_event_bus_events_total", "Events emitted through the event bus", ["type"], Counter;
    Fanout: "wing_event_bus_fanout_seconds", "Time spent invoking event bus subscribers for one event", [], Histogram(&[0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.]);
    SubscriberErrors: "wing_event_bus_subscriber_errors_total", "Exceptions raised by event bus subscribers", [], Counter;
    Evicted: "wing_sessions_evicted_total", "Sessions evicted from memory", ["reason"], Counter;
    Archived: "wing_sessions_archived_total", "Sessions moved into the archive", ["trigger"], Counter;
    Hydrated: "wing_session_hydrations_total", "Sessions loaded into memory by resume", [], Counter;
    Turns: "wing_turns_total", "Completed turns by result", ["subtype"], Counter;
    TurnDuration: "wing_turn_duration_seconds", "Turn duration from input commit to completion", [], Histogram(&[1., 5., 15., 60., 300., 900., 3600.]);
    Rounds: "wing_llm_rounds_per_turn", "Number of ReAct rounds per completed turn", [], Histogram(&[1., 2., 3., 5., 8., 13., 21.]);
    Interrupts: "wing_interrupts_total", "Session interrupts", [], Counter;
    Messages: "wing_user_messages_total", "Accepted user inputs", [], Counter;
    Llm: "wing_llm_calls_total", "LLM attempts reporting usage", ["provider", "model"], Counter;
    Tokens: "wing_llm_tokens_total", "LLM tokens by kind (cached tokens are a subset of prompt tokens)", ["provider", "model", "kind"], Counter;
    LlmDuration: "wing_llm_duration_seconds", "LLM call duration through the usage frame, including transport retries", ["provider", "model"], Histogram(&[0.1, 0.5, 1., 2., 5., 10., 30., 60., 180., 600.]);
    FirstChunk: "wing_llm_first_chunk_seconds", "Time to the first LLM chunk (response headers if the stream is empty)", ["provider", "model"], Histogram(&[0.2, 0.5, 1., 2., 5., 10., 30., 60.]);
    StopReasons: "wing_llm_stop_reasons_total", "Final stop reasons of completed LLM calls reporting usage", ["reason"], Counter;
    CacheVerdicts: "wing_cache_verdicts_total", "LLM prompt cache verdicts", ["verdict"], Counter;
    CacheExpected: "wing_llm_cache_expected_tokens_total", "LLM prompt tokens expected to hit the cache", [], Counter;
    Tools: "wing_tool_calls_total", "Tool calls by outcome", ["tool", "outcome"], Counter;
    ToolDuration: "wing_tool_duration_seconds", "Duration of executed tool calls", ["tool"], Histogram(&[0.05, 0.2, 1., 5., 15., 60., 300.]);
    AsksSettled: "wing_asks_settled_total", "Ask rounds settled by state", ["state"], Counter;
    LlmErrors: "wing_llm_errors_total", "Final LLM failures by class", ["class"], Counter;
    LlmRetries: "wing_llm_retries_total", "LLM failures followed by retry backoff", ["stage"], Counter;
    Errors: "wing_errors_total", "Errors by component and kind", ["component", "kind"], Counter;
    JobFailures: "wing_background_job_failures_total", "Background job executions that failed", ["job"], Counter;
    JobDuration: "wing_background_job_duration_seconds", "Duration of the latest job execution", ["job"], Gauge;
    JobSuccess: "wing_background_job_last_success_timestamp_seconds", "Unix timestamp of the latest successful job execution", ["job"], Gauge;
    StallDump: "wing_event_loop_stall_dumps_total", "Event loop stall stack dumps", [], Counter;
    CompactStarted: "wing_compaction_started_total", "Compaction generations started", ["mode"], Counter;
    CompactGeneration: "wing_compaction_generation_total", "Compaction generation outcomes", ["mode", "outcome"], Counter;
    CompactOutput: "wing_compaction_output_total", "Compaction response formats", ["mode", "format"], Counter;
    CompactEnd: "wing_compactions_total", "Compaction outcomes", ["mode", "outcome"], Counter;
    CompactDuration: "wing_compaction_duration_seconds", "Time spent in compaction calls", ["mode"], Histogram(DEFAULT_BUCKETS);
    CompactTokens: "wing_compaction_tokens_total", "Tokens used by compaction calls", ["mode", "kind"], Counter;
    AsideStarted: "wing_aside_started_total", "Aside generations started", ["purpose"], Counter;
    AsideFinished: "wing_aside_finished_total", "Aside generation outcomes", ["purpose", "outcome"], Counter;
    MemoryHits: "wing_memory_hits_total", "Memory summaries returned by lists and searches", ["source"], Counter;
    MemoryReads: "wing_memory_reads_total", "Memory details returned by ID", ["source"], Counter;
    TraceAttribution: "wing_memory_trace_attribution_ratio", "Fraction of trace actions with recorded attribution", ["field"], Gauge;
    Recycled: "wing_ws_clients_recycled_total", "Event WS connections recycled", ["reason"], Counter;
    WsBytes: "wing_ws_outbound_bytes_total", "UTF-8 bytes sent by the event WS sender", [], Counter;
    WsFrames: "wing_ws_outbound_frames_total", "Frames sent by the event WS sender", [], Counter;
    WsChunked: "wing_ws_events_chunked_total", "Event WS payloads split into multiple frames", [], Counter;
    WsDelivery: "wing_ws_delivery_seconds", "Time from scheduling an event to sending all its frames", [], Histogram(DEFAULT_BUCKETS);
    HydrationDuration: "wing_session_hydration_seconds", "Time to load and register a resumed session", [], Histogram(DEFAULT_BUCKETS);
    StoreAppend: "wing_store_append_seconds", "Time to serialize and write a history append batch", [], Histogram(DEFAULT_BUCKETS);
    StoreBytes: "wing_store_written_bytes_total", "UTF-8 bytes committed to history logs", [], Counter;
    MediaUploads: "wing_media_uploads_total", "Successful media uploads", [], Counter;
    MediaBytes: "wing_media_upload_bytes_total", "Bytes accepted in successful media uploads", [], Counter;
    TerminalsReaped: "wing_terminals_reaped_total", "Unwatched terminals reaped, by reason", ["reason"], Counter;
    AuthRejected: "wing_auth_rejections_total", "HTTP requests rejected by gateway auth", ["reason"], Counter;
}

#[derive(Clone)]
enum Sample {
    Integer(u128),
    Gauge(f64),
    Histogram {
        counts: Vec<u64>,
        count: u64,
        sum: f64,
    },
}

type Series = BTreeMap<Vec<String>, Sample>;

#[derive(Clone, Copy)]
pub enum CollectorFailure {
    WsClients,
    WsBacklog,
    RemoteToolHosts,
    Terminals,
    DatabaseReady,
    LiveSessions,
    OpenAsks,
    ProviderInflight,
    EventSubscribers,
}

impl CollectorFailure {
    fn families(self) -> &'static [Family] {
        match self {
            Self::WsClients => &[Family::WsClients],
            Self::WsBacklog => &[Family::WsBacklog, Family::WsBacklogMax],
            Self::RemoteToolHosts => &[Family::Hosts],
            Self::Terminals => &[Family::Terminals],
            Self::DatabaseReady => &[Family::DbReady],
            Self::LiveSessions => &[Family::Sessions],
            Self::OpenAsks => &[Family::Asks],
            Self::ProviderInflight => &[Family::Inflight],
            Self::EventSubscribers => &[Family::Subscribers],
        }
    }
}

#[derive(Default)]
pub struct RuntimeMetrics {
    pub setup_mode: bool,
    pub ws_clients: Option<u64>,
    pub ws_backlog: Option<(u64, u64)>,
    pub ws_recycled: Option<[u64; 3]>,
    pub remote_tool_hosts: Option<u64>,
    pub terminals: Option<u64>,
    pub terminals_reaped: Option<[u64; 2]>,
    pub media_uploads: Option<(u64, u64)>,

    pub core_path: Option<PathBuf>,
    pub live_sessions: Option<[u64; 3]>,
    pub open_asks: Option<u64>,
    pub provider_inflight: Vec<(String, u64)>,
    pub event_subscribers: Option<u64>,
    pub collector_failures: Vec<CollectorFailure>,
}

#[derive(Clone, Copy, Default)]
pub struct AsideCounts {
    pub started: u64,
    pub success: u64,
    pub error: u64,
    pub cancelled: u64,
}

/// Snapshot comes from the owners' live state. Called under a bounded, blocking scrape worker.
pub trait MetricsSource: Send + Sync {
    fn snapshot(&self) -> RuntimeMetrics;

    /// Read directly from the S0 mode latch, including when config snapshots are unavailable.
    fn in_setup_mode(&self) -> bool;
    fn database_ready(&self) -> Option<bool>;

    /// Snapshot of the S4 owner, ordered by `btw`, then `other`. Dream belongs to S8.
    fn aside_counts(&self) -> Option<[AsideCounts; 2]> {
        None
    }
}

pub enum ErrorSignal {
    AuditDropped,
    AuditUnavailable,
    AuditWriteFailed,
    DatabaseDegraded,
    DatabaseBusy,
    DatabaseReclaimFailed,
    UsageRollupFailed,
    InvalidWsFrame,
    OversizedWsFrame,
    WakeWriteLost,
    WakeDispatchFailed,
    Tool(&'static str),
    Store(&'static str),
    Worker(&'static str),
}

pub struct Metrics {
    config: Arc<dyn ConfigSource>,
    series: Box<[Mutex<Series>]>,
    started: Instant,
    epoch: f64,
    loop_lag: Mutex<Option<(f64, f64)>>,
}

impl Metrics {
    pub(super) fn new(config: Arc<dyn ConfigSource>) -> Self {
        let metrics = Self {
            config,
            series: SPECS.iter().map(|_| Mutex::default()).collect(),
            started: Instant::now(),
            epoch: epoch_now(),
            loop_lag: Mutex::new(Some((0., 0.))),
        };
        for mode in ["manual", "auto"] {
            for format in COMPACT_FORMATS {
                metrics.increment(Family::CompactOutput, &[mode, format], 0);
            }
        }
        for purpose in ASIDE_PURPOSES {
            metrics.increment(Family::AsideStarted, &[purpose], 0);
            for outcome in ASIDE_OUTCOMES {
                metrics.increment(Family::AsideFinished, &[purpose, outcome], 0);
            }
        }
        metrics
    }

    fn update(&self, family: Family, labels: &[&str], update: impl FnOnce(&mut Sample)) {
        let spec = &SPECS[family as usize];
        debug_assert_eq!(labels.len(), spec.labels.len());
        let mut series = self.series[family as usize].lock().unwrap();
        if labels.iter().any(|label| label.len() > LABEL_LIMIT) {
            drop(series);
            self.series_dropped(family, 1);
            return;
        }
        let labels = labels
            .iter()
            .map(|label| (*label).to_owned())
            .collect::<Vec<_>>();
        if series.len() >= SERIES_LIMIT && !series.contains_key(&labels) {
            drop(series);
            self.series_dropped(family, 1);
            return;
        }
        let sample = series.entry(labels).or_insert_with(|| match spec.kind {
            Counter => Sample::Integer(0),
            Gauge => Sample::Gauge(0.),
            Histogram(edges) => Sample::Histogram {
                counts: vec![0; edges.len()],
                count: 0,
                sum: 0.,
            },
        });
        update(sample);
    }

    fn series_dropped(&self, family: Family, count: u64) {
        if family != Family::SeriesDropped && count != 0 {
            self.increment(Family::SeriesDropped, &[SPECS[family as usize].name], count);
        }
    }

    fn increment(&self, family: Family, labels: &[&str], amount: u64) {
        self.update(family, labels, |sample| {
            if let Sample::Integer(total) = sample {
                *total = total.saturating_add(u128::from(amount));
            }
        });
    }

    fn observe(&self, family: Family, labels: &[&str], value: f64) {
        let Histogram(edges) = SPECS[family as usize].kind else {
            return;
        };
        if !value.is_finite() || value < 0. {
            return;
        }
        self.update(family, labels, |sample| {
            if let Sample::Histogram { counts, count, sum } = sample {
                let first = edges.partition_point(|edge| *edge < value);
                if let Some(bucket) = counts.get_mut(first) {
                    *bucket += 1;
                }
                *count += 1;
                *sum += value;
            }
        });
    }

    fn set(&self, family: Family, labels: &[&str], value: f64) {
        self.update(family, labels, |sample| *sample = Sample::Gauge(value));
    }

    pub fn http_completed(
        &self,
        method: &str,
        matched_route: Option<&str>,
        status: u16,
        elapsed: Duration,
    ) {
        let route = matched_route.unwrap_or("unmatched");
        if route == "/metrics" {
            return;
        }
        let method = bounded(
            method,
            &[
                "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
            ],
        );
        self.increment(Family::Http, &[method, route, &status.to_string()], 1);
        if route != "/api/health" {
            self.observe(Family::HttpDuration, &[route], elapsed.as_secs_f64());
        }
    }

    /// Use the actual event kind after publication, once per event across all subscribers.
    pub fn event_published(&self, kind: &str) {
        self.increment(Family::Events, &[kind], 1);
    }

    pub fn event_fanout(&self, elapsed: Duration, subscriber_errors: u64) {
        self.observe(Family::Fanout, &[], elapsed.as_secs_f64());
        if subscriber_errors > 0 {
            self.increment(Family::SubscriberErrors, &[], subscriber_errors);
        }
    }

    pub fn session_evicted(&self, reason: &str) {
        self.increment(
            Family::Evicted,
            &[bounded(reason, &["idle", "released", "archived", "other"])],
            1,
        );
    }

    pub fn session_archived(&self, automatic: bool) {
        self.increment(
            Family::Archived,
            &[if automatic { "auto" } else { "manual" }],
            1,
        );
    }

    pub fn session_hydrated(&self) {
        self.increment(Family::Hydrated, &[], 1);
    }

    /// Use this instead of `session_hydrated` when the resume duration is available.
    pub fn session_hydrated_with_duration(&self, elapsed: Duration) {
        self.session_hydrated();
        self.observe(Family::HydrationDuration, &[], elapsed.as_secs_f64());
    }

    /// Record an actual committed append to a file-backed history log.
    pub fn history_appended(&self, bytes: u64, elapsed: Duration) {
        self.increment(Family::StoreBytes, &[], bytes);
        self.observe(Family::StoreAppend, &[], elapsed.as_secs_f64());
    }

    pub fn media_uploaded(&self, bytes: u64) {
        self.increment(Family::MediaUploads, &[], 1);
        self.increment(Family::MediaBytes, &[], bytes);
    }

    pub fn terminal_reaped(&self, exited: bool) {
        self.increment(
            Family::TerminalsReaped,
            &[if exited { "exited" } else { "idle" }],
            1,
        );
    }

    pub fn turn_completed(&self, subtype: &str, elapsed: Option<Duration>, rounds: u64) {
        if !["success", "error_during_execution", "error_max_turns"].contains(&subtype) {
            return;
        }
        self.increment(Family::Turns, &[subtype], 1);
        self.observe(Family::Rounds, &[], rounds as f64);
        if let Some(elapsed) = elapsed {
            self.observe(Family::TurnDuration, &[], elapsed.as_secs_f64());
        }
    }

    pub fn interrupted(&self) {
        self.increment(Family::Interrupts, &[], 1);
    }
    pub fn user_message_accepted(&self) {
        self.increment(Family::Messages, &[], 1);
    }
    pub fn ask_settled(&self, state: &str) {
        self.increment(
            Family::AsksSettled,
            &[bounded(
                state,
                &["answered", "cancelled", "expired", "interrupted"],
            )],
            1,
        );
    }

    /// Record usage and the stop reason from the Provider's authoritative completion.
    pub fn llm_usage(&self, provider: &str, model: &str, usage: &Usage, elapsed: Duration) {
        self.llm_finished(usage.stop_reason.as_deref().unwrap_or_default());
        let config = self.config.snapshot();
        let (provider, model) = config.as_ref().map_or(("other", "other"), |cfg| {
            let config = cfg.effective();
            if provider_spec(config, provider).is_none() {
                return ("other", "other");
            }
            (
                provider,
                if model_spec(config, provider, model, true).is_some() {
                    model
                } else {
                    "other"
                },
            )
        });
        self.increment(Family::Llm, &[provider, model], 1);
        self.tokens(Family::Tokens, &[provider, model], usage);
        if !elapsed.is_zero() {
            self.observe(
                Family::LlmDuration,
                &[provider, model],
                elapsed.as_secs_f64(),
            );
        }
        self.observe(
            Family::FirstChunk,
            &[provider, model],
            usage.first_chunk_rt_ms / 1000.,
        );
    }

    pub fn llm_finished(&self, reason: &str) {
        self.increment(
            Family::StopReasons,
            &[bounded(
                reason,
                &[
                    "stop",
                    "length",
                    "tool_calls",
                    "content_filter",
                    "function_call",
                    "end_turn",
                    "max_tokens",
                    "stop_sequence",
                    "tool_use",
                    "pause_turn",
                    "refusal",
                    "interrupted",
                ],
            )],
            1,
        );
    }

    pub fn cache_observed(&self, verdict: &str, expected_tokens: Option<u64>) {
        if [
            "block_granularity",
            "cold",
            "cold_expired",
            "hit",
            "prefix_broken",
            "provider_underdelivered",
        ]
        .contains(&verdict)
        {
            self.increment(Family::CacheVerdicts, &[verdict], 1);
        }
        if let Some(tokens) = expected_tokens {
            if tokens <= MAX_EXACT_TOKEN_SAMPLE {
                self.increment(Family::CacheExpected, &[], tokens);
            } else {
                tracing::warn!("expected cache token count outside [0, 2^53]");
            }
        }
    }

    pub fn llm_retry(&self, stage: &str) {
        self.increment(
            Family::LlmRetries,
            &[bounded(stage, &["transport", "generation"])],
            1,
        );
    }

    pub fn llm_failed(&self, class: &str) {
        self.increment(
            Family::LlmErrors,
            &[bounded(
                class,
                &[
                    "closed",
                    "header_timeout",
                    "invalid_generation",
                    "stream_error",
                    "stream_idle",
                    "total_timeout",
                    "http_429",
                    "http_5xx",
                    "http_4xx",
                    "timeout",
                    "connect",
                ],
            )],
            1,
        );
    }

    pub fn tool_finished(&self, name: &str, success: bool, elapsed: Option<Duration>) {
        let tool = bounded(
            name,
            &[
                "Bash",
                "Read",
                "Write",
                "Edit",
                "Glob",
                "Grep",
                "ReadImage",
                "AskUserQuestion",
                "TodoWrite",
                "MemoryWrite",
                "MemoryQuery",
            ],
        );
        let outcome = match elapsed {
            None => "not_executed",
            Some(_) if success => "ok",
            Some(_) => "error",
        };
        self.increment(Family::Tools, &[tool, outcome], 1);
        if let Some(elapsed) = elapsed {
            self.observe(Family::ToolDuration, &[tool], elapsed.as_secs_f64());
        }
    }

    pub fn compaction_started(&self, automatic: bool) {
        self.increment(Family::CompactStarted, &[compact_mode(automatic)], 1);
    }

    pub fn compaction_generation(
        &self,
        automatic: bool,
        outcome: &str,
        elapsed: Duration,
        usage: Option<&Usage>,
    ) {
        let mode = compact_mode(automatic);
        let outcome = bounded(
            outcome,
            &[
                "generated",
                "cancelled",
                "no_response",
                "missing_tags",
                "provider_error",
                "internal_error",
            ],
        );
        self.increment(Family::CompactGeneration, &[mode, outcome], 1);
        self.observe(Family::CompactDuration, &[mode], elapsed.as_secs_f64());
        if let Some(usage) = usage {
            for (index, kind) in ["prompt", "completion"].into_iter().enumerate() {
                match usage.token_count(index).as_u64() {
                    Some(0) => (),
                    Some(value @ 1..=9_007_199_254_740_992) => {
                        self.increment(Family::CompactTokens, &[mode, kind], value);
                    }
                    _ => tracing::warn!(kind, "provider token count outside (0, 2^53]"),
                }
            }
        }
    }

    pub fn compaction_output(&self, automatic: bool, format: &str) {
        self.increment(
            Family::CompactOutput,
            &[compact_mode(automatic), bounded(format, COMPACT_FORMATS)],
            1,
        );
    }

    pub fn compaction_finished(&self, automatic: bool, outcome: &str) {
        let outcome = bounded(outcome, &["applied", "discarded", "failed", "cancelled"]);
        self.increment(Family::CompactEnd, &[compact_mode(automatic), outcome], 1);
    }

    pub fn aside_started(&self, purpose: &str) {
        self.increment(Family::AsideStarted, &[bounded(purpose, ASIDE_PURPOSES)], 1);
    }
    pub fn aside_finished(&self, purpose: &str, outcome: &str) {
        self.increment(
            Family::AsideFinished,
            &[
                bounded(purpose, ASIDE_PURPOSES),
                bounded(outcome, ASIDE_OUTCOMES),
            ],
            1,
        );
    }
    /// Count each successfully sent application text frame, including chunk envelopes.
    pub fn ws_frame_sent(&self, utf8_bytes: u64) {
        self.increment(Family::WsBytes, &[], utf8_bytes);
        self.increment(Family::WsFrames, &[], 1);
    }
    pub fn ws_event_chunked(&self) {
        self.increment(Family::WsChunked, &[], 1);
    }
    /// Observe scheduling through the last successfully sent frame of the event.
    pub fn ws_event_delivered(&self, elapsed: Duration) {
        self.observe(Family::WsDelivery, &[], elapsed.as_secs_f64());
    }
    pub fn ws_recycled(&self, reason: &str) {
        self.increment(
            Family::Recycled,
            &[bounded(
                reason,
                &["backlog_exceeded", "write_timeout", "send_failed"],
            )],
            1,
        );
    }
    pub fn auth_rejected(&self, reason: &str) {
        let reason = bounded(
            reason,
            &[
                "setup_non_loopback",
                "setup_non_loopback_bind",
                "missing_key",
                "invalid_key",
                "role_forbidden",
            ],
        );
        self.increment(Family::AuthRejected, &[reason], 1);
    }
    pub fn stall_dumped(&self) {
        self.increment(Family::StallDump, &[], 1);
    }

    fn tokens(&self, family: Family, labels: &[&str], usage: &Usage) {
        for (kind, value) in [
            ("prompt", usage.prompt_tokens),
            ("completion", usage.completion_tokens),
            ("cached", usage.cached_tokens),
        ] {
            if (1..=MAX_EXACT_TOKEN_SAMPLE).contains(&value) {
                let mut all = labels.to_vec();
                all.push(kind);
                self.increment(family, &all, value);
            } else if value != 0 {
                tracing::warn!(kind, "provider token count outside (0, 2^53]");
            }
        }
    }

    pub fn error(&self, signal: ErrorSignal) {
        use ErrorSignal::*;
        let (component, kind) = match signal {
            AuditDropped => ("db", "audit_dropped"),
            AuditUnavailable => ("db", "audit_unavailable"),
            AuditWriteFailed => ("db", "write_failed"),
            DatabaseDegraded => ("db", "degraded"),
            DatabaseBusy => ("db", "busy"),
            DatabaseReclaimFailed => ("db", "reclaim_failed"),
            UsageRollupFailed => ("db", "usage_rollup_build_failed"),
            InvalidWsFrame => ("ws", "invalid_frame"),
            OversizedWsFrame => ("ws", "frame_oversized"),
            WakeWriteLost => ("wake", "write_lost"),
            WakeDispatchFailed => ("wake", "dispatch_failed"),
            Tool(kind) => ("tool", kind),
            Store(kind) => ("store", kind),
            Worker(kind) => ("worker", kind),
        };
        self.increment(Family::Errors, &[component, kind], 1);
    }

    pub fn job_finished(&self, name: &'static str, elapsed: Duration, success: bool) {
        self.set(Family::JobDuration, &[name], elapsed.as_secs_f64());
        if success {
            self.set(Family::JobSuccess, &[name], epoch_now());
        } else {
            self.increment(Family::JobFailures, &[name], 1);
        }
    }

    /// Record the owning event loop sampler's scheduling delay.
    pub fn heartbeat(&self, delay: Duration) {
        let delay = delay.as_secs_f64();
        let mut lag = self.loop_lag.lock().unwrap();
        *lag = Some((delay, lag.map_or(delay, |(_, max)| max.max(delay))));
    }

    pub(super) fn render(&self, source: &dyn MetricsSource) -> String {
        self.render_metrics(source, None)
    }

    pub(super) fn render_gateway(
        &self,
        source: &dyn MetricsSource,
        services: Option<&Services>,
    ) -> String {
        self.render_metrics(source, services)
    }

    fn render_metrics(&self, source: &dyn MetricsSource, services: Option<&Services>) -> String {
        let began = Instant::now();
        let now = source.snapshot();
        let mut live = BTreeMap::<usize, Series>::new();
        let mut gauge = |family: Family, labels: &[&str], value: f64| {
            live.entry(family as usize).or_default().insert(
                labels.iter().map(|label| (*label).into()).collect(),
                Sample::Gauge(value),
            );
        };
        let version = option_env!("WING_BUILD_VERSION")
            .filter(|s| !s.is_empty())
            .unwrap_or(match env!("CARGO_PKG_VERSION") {
                "0.0.0" => "dev",
                version => version,
            });
        let commit = option_env!("WING_COMMIT_HASH")
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        gauge(Family::Build, &[version, commit], 1.);
        gauge(Family::Uptime, &[], self.started.elapsed().as_secs_f64());
        gauge(Family::Setup, &[], u8::from(now.setup_mode).into());
        gauge(Family::Started, &[], self.epoch);
        for (family, value) in [
            (Family::WsClients, now.ws_clients),
            (Family::WsBacklog, now.ws_backlog.map(|x| x.0)),
            (Family::WsBacklogMax, now.ws_backlog.map(|x| x.1)),
            (Family::Hosts, now.remote_tool_hosts),
            (Family::Terminals, now.terminals),
            (Family::DbReady, source.database_ready().map(u64::from)),
            (Family::Subscribers, now.event_subscribers),
        ] {
            if let Some(value) = value {
                gauge(family, &[], value as f64);
            }
        }
        if !now.setup_mode {
            if let Some(sessions) = now.live_sessions {
                for (status, count) in ["idle", "working", "waiting"].into_iter().zip(sessions) {
                    gauge(Family::Sessions, &[status], count as f64);
                }
            }
            if let Some(count) = now.open_asks {
                gauge(Family::Asks, &[], count as f64);
            }
        }
        let config = self.config.snapshot().ok();
        let config = config.as_ref().map(|config| config.effective());
        let (providers, dropped) = provider_counts(now.provider_inflight, config);
        self.series_dropped(Family::Inflight, dropped);
        for (provider, count) in providers {
            gauge(Family::Inflight, &[&provider], count as f64);
        }
        if let Some((last, max)) = self.take_lag() {
            gauge(Family::LoopLag, &[], last);
            gauge(Family::LoopLagMax, &[], max);
        }
        let process = process_metrics(now.core_path);
        for (family, labels, value) in process.samples {
            gauge(family, &labels, value);
        }
        let mut failures = process.failures;
        failures.extend(
            now.collector_failures
                .into_iter()
                .flat_map(|failure| failure.families()),
        );
        for family in failures {
            live.remove(&(family as usize));
            self.increment(Family::CollectorErrors, &[SPECS[family as usize].name], 1);
        }
        let mut log_drops = counter_samples(
            ["config_warnings", "daily_file", "stderr"],
            LogSink::drops(),
        );
        log_drops.retain(|_, sample| !matches!(sample, Sample::Integer(0)));
        live.insert(Family::LogDrops as usize, log_drops);
        if let Some(counts) = now.ws_recycled {
            let labels = ["backlog_exceeded", "write_timeout", "send_failed"];
            live.insert(Family::Recycled as usize, counter_samples(labels, counts));
        }
        if let Some(counts) = now.terminals_reaped {
            live.insert(
                Family::TerminalsReaped as usize,
                counter_samples(["exited", "idle"], counts),
            );
        }
        if let Some((uploads, bytes)) = now.media_uploads {
            for (family, count) in [(Family::MediaUploads, uploads), (Family::MediaBytes, bytes)] {
                live.insert(
                    family as usize,
                    BTreeMap::from([(vec![], Sample::Integer(count.into()))]),
                );
            }
        }
        let memory = services
            .and_then(Services::memory_workers)
            .map(|memory| memory.snapshot());
        let wake_errors = services.map(|services| services.wake().error_counts());
        let reads = services.map(Services::memory_read_metrics);
        let aside = source.aside_counts();
        let mut output = String::new();
        for (index, spec) in SPECS.iter().enumerate() {
            let _ = writeln!(
                output,
                "# HELP {} {}\n# TYPE {} {}",
                spec.name,
                spec.help,
                spec.name,
                spec.kind.name()
            );
            let mut dynamic = live
                .remove(&index)
                .unwrap_or_else(|| self.series[index].lock().unwrap().clone());
            if let Some(memory) = &memory {
                add_memory_samples(index, memory, &mut dynamic);
            }
            if let Some(aside) = aside {
                add_aside_samples(index, aside, &mut dynamic);
            }
            if let Some(reads) = reads
                && (index == Family::MemoryReads as usize || index == Family::MemoryHits as usize)
            {
                for (source, read, hits) in reads {
                    let count = if index == Family::MemoryReads as usize {
                        read
                    } else {
                        hits
                    };
                    dynamic.insert(vec![source.into()], Sample::Integer(count.into()));
                }
            }
            if index == Family::Errors as usize
                && let Some(counts) = wake_errors
            {
                for (kind, count) in counts {
                    if count != 0 {
                        let labels = vec!["wake".into(), kind.into()];
                        let sample = dynamic.entry(labels).or_insert(Sample::Integer(0));
                        if let Sample::Integer(total) = sample {
                            *total += u128::from(count);
                        }
                    }
                }
            }
            for (labels, sample) in dynamic {
                render_sample(&mut output, spec, &labels, sample);
            }
        }
        if let Some(services) = services {
            services.wake().write_metrics(&mut output);
        }
        if let Some(memory) = memory {
            let _ = memory.dream.write_prometheus(&mut output);
        }
        self.set(Family::Scrape, &[], began.elapsed().as_secs_f64());
        output
    }

    fn take_lag(&self) -> Option<(f64, f64)> {
        let mut sample = self.loop_lag.lock().unwrap();
        let lag = *sample;
        if let Some((_, max)) = sample.as_mut() {
            *max = 0.;
        }
        lag
    }
}

fn counter_samples<const N: usize>(labels: [&str; N], counts: [u64; N]) -> Series {
    labels
        .into_iter()
        .zip(counts)
        .map(|(label, count)| (vec![label.into()], Sample::Integer(count.into())))
        .collect()
}

fn add_aside_samples(index: usize, counts: [AsideCounts; 2], series: &mut Series) {
    for (purpose, count) in ["btw", "other"].into_iter().zip(counts) {
        if index == Family::AsideStarted as usize {
            series.insert(vec![purpose.into()], Sample::Integer(count.started.into()));
        } else if index == Family::AsideFinished as usize {
            let outcomes = [count.success, count.error, count.cancelled];
            for (&outcome, count) in ASIDE_OUTCOMES.iter().zip(outcomes) {
                series.insert(
                    vec![purpose.into(), outcome.into()],
                    Sample::Integer(count.into()),
                );
            }
        }
    }
}

fn add_memory_samples(index: usize, memory: &MemoryMetrics, series: &mut Series) {
    let mut counter = |labels: Vec<String>, count: u64| {
        series.insert(labels, Sample::Integer(count.into()));
    };
    if index == Family::AsideStarted as usize {
        counter(vec!["dream".into()], memory.dream.aside_started());
    } else if index == Family::AsideFinished as usize {
        for (outcome, count) in memory.dream.aside_finished() {
            counter(vec!["dream".into(), outcome.into()], count);
        }
    } else if index == Family::TraceAttribution as usize
        && let Some(trace) = memory.trace
    {
        for (field, ratio) in trace.attribution_ratios() {
            if let Some(ratio) = ratio {
                series.insert(vec![field.into()], Sample::Gauge(ratio));
            }
        }
    }
}

fn provider_counts(
    counts: Vec<(String, u64)>,
    config: Option<&Document>,
) -> (BTreeMap<String, u64>, u64) {
    let mut result = BTreeMap::<String, u64>::new();
    let mut dropped = 0;
    for (name, count) in counts {
        let name = if config.is_some_and(|config| provider_spec(config, &name).is_some()) {
            name
        } else {
            "other".into()
        };
        if name.len() > LABEL_LIMIT || (result.len() >= SERIES_LIMIT && !result.contains_key(&name))
        {
            dropped += 1;
            continue;
        }
        let sample = result.entry(name).or_default();
        *sample = sample.saturating_add(count);
    }
    (result, dropped)
}

fn epoch_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn bounded<'a>(value: &'a str, allowed: &[&str]) -> &'a str {
    if allowed.contains(&value) {
        value
    } else {
        "other"
    }
}

fn compact_mode(automatic: bool) -> &'static str {
    if automatic { "auto" } else { "manual" }
}

fn render_sample(output: &mut String, spec: &Spec, labels: &[String], sample: Sample) {
    let mut label_pairs = spec
        .labels
        .iter()
        .copied()
        .zip(labels.iter().map(String::as_str))
        .collect::<Vec<_>>();
    match sample {
        Sample::Integer(value) => line(output, spec.name, "", &label_pairs, value),
        Sample::Gauge(value) => line(output, spec.name, "", &label_pairs, value),
        Sample::Histogram { counts, count, sum } => {
            let Histogram(edges) = spec.kind else {
                unreachable!()
            };
            let mut cumulative = 0;
            for (edge, count) in edges.iter().zip(counts) {
                cumulative += count;
                let edge = edge.to_string();
                let mut bucket_labels = label_pairs.clone();
                bucket_labels.push(("le", &edge));
                line(output, spec.name, "_bucket", &bucket_labels, cumulative);
            }
            label_pairs.push(("le", "+Inf"));
            line(output, spec.name, "_bucket", &label_pairs, count);
            label_pairs.pop();
            line(output, spec.name, "_sum", &label_pairs, sum);
            line(output, spec.name, "_count", &label_pairs, count);
        }
    }
}

fn line(
    output: &mut String,
    name: &str,
    suffix: &str,
    labels: &[(&str, &str)],
    value: impl std::fmt::Display,
) {
    let _ = write!(output, "{name}{suffix}");
    if !labels.is_empty() {
        output.push('{');
        for (index, (key, value)) in labels.iter().enumerate() {
            if index > 0 {
                output.push(',');
            }
            let _ = write!(output, "{key}=\"");
            for ch in value.chars() {
                match ch {
                    '\n' => output.push_str("\\n"),
                    '\\' => output.push_str("\\\\"),
                    '"' => output.push_str("\\\""),
                    ch => output.push(ch),
                }
            }
            output.push('"');
        }
        output.push('}');
    }
    let _ = writeln!(output, " {value}");
}

#[derive(Default)]
struct ProcessMetrics {
    samples: Vec<(Family, Vec<&'static str>, f64)>,
    failures: BTreeSet<Family>,
}

fn db_size(core: &Path) -> std::io::Result<Option<u64>> {
    fn file_size(path: &Path) -> std::io::Result<Option<u64>> {
        match std::fs::metadata(path) {
            Ok(meta) => Ok(meta.is_file().then_some(meta.len())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
    let Some(main) = file_size(&core.join("wing.db"))? else {
        return Ok(None);
    };
    Ok(Some(main.saturating_add(
        file_size(&core.join("wing.db-wal"))?.unwrap_or(0),
    )))
}

fn process_metrics(core_path: Option<PathBuf>) -> ProcessMetrics {
    let mut process = ProcessMetrics::default();
    let mut sample = |family, value| process.samples.push((family, Vec::new(), value));
    #[cfg(unix)]
    {
        let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        // getrlimit initializes the output on success.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) } == 0 {
            let limit = unsafe { limit.assume_init() }.rlim_cur;
            if limit != libc::RLIM_INFINITY {
                sample(Family::MaxFds, limit as f64);
            }
        } else {
            process.failures.insert(Family::MaxFds);
        }
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // getrusage initializes the output on success.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } == 0 {
            let usage = unsafe { usage.assume_init() };
            let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
            sample(
                Family::Cpu,
                seconds(usage.ru_utime) + seconds(usage.ru_stime),
            );
            let multiplier = if cfg!(target_os = "macos") { 1. } else { 1024. };
            sample(Family::PeakRss, usage.ru_maxrss as f64 * multiplier);
        } else {
            process.failures.extend([Family::Cpu, Family::PeakRss]);
        }
    }
    #[cfg(target_os = "linux")]
    {
        for (family, path) in [
            (Family::OpenFds, "/proc/self/fd"),
            (Family::Threads, "/proc/self/task"),
        ] {
            match std::fs::read_dir(path).and_then(|mut entries| {
                entries.try_fold(0u64, |count, entry| entry.map(|_| count + 1))
            }) {
                Ok(count) => sample(family, count as f64),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    process.failures.insert(family);
                }
            }
        }
        match std::fs::read_to_string("/proc/meminfo") {
            Ok(info) => {
                let metric = |key: &str| {
                    info.lines()
                        .find_map(|line| line.strip_prefix(key))
                        .and_then(|value| value.split_whitespace().next()?.parse::<u64>().ok())
                        .map(|kb| kb as f64 * 1024.)
                };
                for (family, key) in [
                    (Family::MemoryTotal, "MemTotal:"),
                    (Family::MemoryAvailable, "MemAvailable:"),
                    (Family::SwapTotal, "SwapTotal:"),
                ] {
                    if let Some(value) = metric(key) {
                        sample(family, value);
                    }
                }
                if let (Some(total), Some(free)) = (metric("SwapTotal:"), metric("SwapFree:")) {
                    sample(Family::SwapUsed, total - free);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => process.failures.extend([
                Family::MemoryTotal,
                Family::MemoryAvailable,
                Family::SwapTotal,
                Family::SwapUsed,
            ]),
        }
    }
    if let Some(core) = core_path {
        match db_size(&core) {
            Ok(Some(total)) => sample(Family::DbSize, total as f64),
            Ok(None) => {}
            Err(_) => {
                process.failures.insert(Family::DbSize);
            }
        }
        #[cfg(unix)]
        match nix::sys::statvfs::statvfs(&core) {
            Ok(stat) => {
                let unit = stat.fragment_size() as f64;
                sample(Family::DiskTotal, stat.blocks() as f64 * unit);
                sample(Family::DiskFree, stat.blocks_available() as f64 * unit);
            }
            Err(nix::errno::Errno::ENOENT | nix::errno::Errno::ENOTDIR) => {}
            Err(_) => process
                .failures
                .extend([Family::DiskTotal, Family::DiskFree]),
        }
    }
    #[cfg(unix)]
    {
        let mut averages = [0.; 3];
        // getloadavg writes at most the requested array. Platforms can offer no reading.
        if unsafe { libc::getloadavg(averages.as_mut_ptr(), 3) } == 3 {
            for (name, value) in ["1m", "5m", "15m"].into_iter().zip(averages) {
                process.samples.push((Family::Load, vec![name], value));
            }
        }
    }
    process
}
