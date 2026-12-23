//! Operational services owned and supervised by the gateway composition root.

mod audit;
mod catalog;
mod logging;
mod maintenance;
mod metrics;
mod rollup;
mod routes;
mod session_usage;
mod usage;

use std::sync::Arc;

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result,
    config::ConfigSource,
    storage::{Database, SqliteJob},
};

pub use audit::{Audit, AuditFact, AuditReceipt};
pub use catalog::{Catalog, CatalogEntry};
pub use logging::{CorrelationFormat, CorrelationLayer, session_span};
pub use maintenance::Maintenance;
pub use metrics::{ErrorSignal, Metrics, MetricsSource, RuntimeMetrics};
pub use routes::routes;
pub use session_usage::{SessionUsage, UsageTracker};

pub struct Ops {
    pub audit: Arc<Audit>,
    pub metrics: Arc<Metrics>,
    pub catalog: Arc<Catalog>,
    config: Arc<dyn ConfigSource>,
    database: Arc<dyn Database>,
    rollup: Arc<rollup::Rollup>,
}

impl Ops {
    pub fn new(config: Arc<dyn ConfigSource>, database: Arc<dyn Database>) -> Arc<Self> {
        let metrics = Arc::new(Metrics::new(config.clone()));
        Arc::new(Self {
            audit: Arc::new(Audit::new(database.clone(), metrics.clone())),
            catalog: Arc::new(Catalog::new(database.clone())),
            rollup: Arc::new(rollup::Rollup::new(database.clone())),
            metrics,
            config,
            database,
        })
    }
}

async fn query<T: Send + 'static>(
    database: &dyn Database,
    cancel: &CancellationToken,
    read: impl FnOnce(&mut rusqlite::Connection) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (send, receive) = tokio::sync::oneshot::channel();
    let job: SqliteJob = Box::new(move |conn| {
        let value = read(conn)?;
        let _ = send.send(value);
        Ok(())
    });
    database.execute(job, cancel).await?;
    receive.await.map_err(|_| {
        GatewayError::new(ErrorKind::Internal, "SQLite job completed without a result")
    })
}

fn sql(error: rusqlite::Error) -> GatewayError {
    GatewayError {
        kind: ErrorKind::Unavailable,
        detail: "operational database query or write failed".into(),
        source: Some(error.into()),
    }
}

fn cancelled(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(GatewayError::new(
            ErrorKind::Cancelled,
            "operation cancelled",
        ));
    }
    Ok(())
}

fn sender_name(sender: crate::boundary::message::MessageSender) -> &'static str {
    use crate::boundary::message::MessageSender::*;
    match sender {
        User => "user",
        Agent => "agent",
        Wake => "wake",
        System => "system",
        Compaction => "compaction",
        Mixed => "mixed",
    }
}

fn stamp(time: chrono::NaiveDateTime) -> (i64, String) {
    use chrono::{Local, TimeZone, Timelike};
    let epoch = Local
        .from_local_datetime(&time)
        .earliest()
        .map(|time| time.timestamp_micros() / 1000)
        .or_else(|| {
            let prior = time.checked_sub_signed(chrono::TimeDelta::hours(3))?;
            let offset = Local.offset_from_local_datetime(&prior).earliest()?;
            offset
                .from_local_datetime(&time)
                .single()
                .map(|time| time.timestamp_micros() / 1000)
        })
        .unwrap_or_else(|| time.and_utc().timestamp_micros() / 1000);
    let format = if time.nanosecond() / 1000 == 0 {
        "%Y-%m-%dT%H:%M:%S"
    } else {
        "%Y-%m-%dT%H:%M:%S%.6f"
    };
    (epoch, time.format(format).to_string())
}

#[cfg(test)]
mod tests;
