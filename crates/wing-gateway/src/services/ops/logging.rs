use std::{
    fmt,
    sync::atomic::{AtomicU64, Ordering},
};

use tracing::{
    Event, Id, Span, Subscriber,
    field::{Field, Visit},
    span::Attributes,
};
use tracing_subscriber::{
    Layer,
    fmt::{FmtContext, FormatEvent, FormatFields, format::Writer},
    layer::Context,
    registry::LookupSpan,
};

/// Emit operational milestones at the producer's Rust file and line.
#[macro_export]
macro_rules! ops_log {
    (openai_stream_headers) => {
        ::tracing::info!("[DONE] openai_compat response header received")
    };
    (openai_sync_completed) => {
        ::tracing::info!("[DONE] openai_compat sync call")
    };
    (session_evicted, $session_id:expr, $reason:expr) => {
        ::tracing::info!("Session evicted: {} ({})", $session_id, $reason)
    };
}

/// Process-wide counts also include log drops before the operational runtime starts.
#[derive(Clone, Copy)]
pub enum LogSink {
    ConfigWarnings,
    DailyFile,
    Stderr,
}

static CONFIG_LOG_DROPS: AtomicU64 = AtomicU64::new(0);
static FILE_LOG_DROPS: AtomicU64 = AtomicU64::new(0);
static STDERR_LOG_DROPS: AtomicU64 = AtomicU64::new(0);

impl LogSink {
    pub fn record_drop(self) {
        let counter = match self {
            Self::ConfigWarnings => &CONFIG_LOG_DROPS,
            Self::DailyFile => &FILE_LOG_DROPS,
            Self::Stderr => &STDERR_LOG_DROPS,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn drops() -> [u64; 3] {
        [
            CONFIG_LOG_DROPS.load(Ordering::Relaxed),
            FILE_LOG_DROPS.load(Ordering::Relaxed),
            STDERR_LOG_DROPS.load(Ordering::Relaxed),
        ]
    }
}

const CORRELATION: &str = "wing_session";

pub fn session_span(session_id: &str, request_id: Option<&str>) -> Span {
    tracing::info_span!(
        CORRELATION,
        session_id,
        request_id = request_id.unwrap_or_default()
    )
}

/// Apply this at an output layer so session spans survive a stricter event threshold.
pub fn keep_correlation(metadata: &tracing::Metadata<'_>, level: tracing::Level) -> bool {
    (metadata.is_span() && metadata.name() == CORRELATION) || *metadata.level() <= level
}

#[derive(Clone, Default)]
struct Correlation {
    session: String,
    request: String,
}

impl Visit for Correlation {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "session_id" => self.session = display_id(value),
            "request_id" => self.request = display_id(value),
            _ => {}
        }
    }
    fn record_debug(&mut self, _: &Field, _: &dyn fmt::Debug) {}
}

fn display_id(value: &str) -> String {
    let mut display = String::new();
    for ch in value.chars().take(256) {
        if ch.is_control() {
            display.extend(ch.escape_default());
        } else {
            display.push(ch);
        }
    }
    display
}

pub struct CorrelationLayer;

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for CorrelationLayer {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if attrs.metadata().name() == CORRELATION
            && let Some(span) = ctx.span(id)
        {
            let mut correlation = Correlation::default();
            attrs.record(&mut correlation);
            span.extensions_mut().insert(correlation);
        }
    }
}

pub struct CorrelationFormat;

impl<S, N> FormatEvent<S, N> for CorrelationFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let meta = event.metadata();
        write!(
            writer,
            "{} - {} - ",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            meta.level()
        )?;
        if let Some(mut scope) = ctx.event_scope() {
            let identity = scope.find_map(|span| span.extensions().get::<Correlation>().cloned());
            if let Some(identity) = identity {
                write!(writer, "[{}", identity.session)?;
                if !identity.request.is_empty() {
                    write!(writer, " {}", identity.request)?;
                }
                write!(writer, "] - ")?;
            }
        }
        if let Some(file) = meta.file() {
            let file = file
                .rsplit_once("crates/wing-gateway/src/")
                .map(|(_, path)| path)
                .unwrap_or_else(|| file.rsplit('/').next().unwrap_or(file));
            write!(writer, "wing/{file}:{} - ", meta.line().unwrap_or_default())?;
        }
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}
