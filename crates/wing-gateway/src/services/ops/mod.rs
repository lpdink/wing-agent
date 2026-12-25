//! Operational services owned and supervised by the gateway composition root.

mod agent_events;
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

pub use crate::ops_log;
pub use audit::{Audit, AuditFact, AuditReceipt};
pub use catalog::{Catalog, CatalogEntry, CatalogSource};
pub use logging::{CorrelationFormat, CorrelationLayer, LogSink, keep_correlation, session_span};
pub use maintenance::{Maintenance, TerminalReaper};
pub use metrics::{
    AsideCounts, CollectorFailure, ErrorSignal, Metrics, MetricsSource, RuntimeMetrics,
};
pub(super) use routes::gateway_routes;
pub use routes::routes;
pub(crate) use routes::setup_routes;
pub use session_usage::{SessionUsage, UsageTracker};

pub struct Ops {
    pub audit: Arc<Audit>,
    pub metrics: Arc<Metrics>,
    pub catalog: Arc<Catalog>,
    config: Arc<dyn ConfigSource>,
    main: Arc<dyn Database>,
    usage_reads: Arc<dyn Database>,
    rollup: Arc<rollup::Rollup>,
}

impl Ops {
    /// The four owners address the same WAL database and serve independent lanes.
    pub fn new(
        config: Arc<dyn ConfigSource>,
        writes: Arc<dyn Database>,
        usage_reads: Arc<dyn Database>,
        audit_writer: Arc<dyn Database>,
        audit_witness: Arc<dyn Database>,
    ) -> Result<Arc<Self>> {
        let ports = [&writes, &usage_reads, &audit_writer, &audit_witness];
        if ports.iter().enumerate().any(|(index, port)| {
            ports[..index]
                .iter()
                .any(|earlier| Arc::ptr_eq(port, earlier))
        }) {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "Main, Usage, Audit writer and Audit witness require independent database ports",
            ));
        }
        let metrics = Arc::new(Metrics::new(config.clone()));
        Ok(Arc::new(Self {
            audit: Arc::new(Audit::new(audit_writer, audit_witness, metrics.clone())),
            catalog: Arc::new(Catalog::new(writes.clone())),
            rollup: Arc::new(rollup::Rollup::new(writes.clone())),
            main: writes,
            metrics,
            config,
            usage_reads,
        }))
    }
    pub(super) async fn verify_database_ports(&self) -> Result<()> {
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        let (main, usage, writer, witness) = tokio::try_join!(
            query(self.main.as_ref(), &cancel, database_identity),
            query(self.usage_reads.as_ref(), &cancel, database_identity),
            query(self.audit.database.as_ref(), &cancel, database_identity),
            query(self.audit.reads.as_ref(), &cancel, database_identity),
        )?;
        if main.0.is_empty()
            || main.1
            || !main.2
            || [(&usage, true), (&writer, false), (&witness, true)]
                .into_iter()
                .any(|(identity, read_only)| {
                    identity.0 != main.0 || identity.1 != read_only || !identity.2
                })
        {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "Usage requires a read-only connection to the same main WAL database file; Audit requires dedicated write and read connections to that file",
            ));
        }
        Ok(())
    }

    pub(super) fn matches_dependencies(
        &self,
        config: &Arc<dyn ConfigSource>,
        database: &Arc<dyn Database>,
    ) -> bool {
        Arc::ptr_eq(&self.config, config) && Arc::ptr_eq(&self.main, database)
    }
}

fn database_identity(conn: &mut rusqlite::Connection) -> Result<(String, bool, bool)> {
    let path = conn
        .query_row(
            "SELECT file FROM pragma_database_list WHERE name = 'main'",
            [],
            |row| row.get(0),
        )
        .map_err(sql)?;
    let readonly = conn.is_readonly("main").map_err(sql)?;
    let journal: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .map_err(sql)?;
    Ok((path, readonly, journal == "wal"))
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

fn sqlite_count(value: u64) -> rusqlite::Result<i64> {
    i64::try_from(value).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn sql(error: rusqlite::Error) -> GatewayError {
    crate::storage::database::sqlite_error(error)
}

fn sqlite_busy(error: &GatewayError) -> bool {
    error.source.as_ref().is_some_and(|source| {
        source.chain().any(|cause| {
            cause
                .downcast_ref::<rusqlite::Error>()
                .is_some_and(|sqlite| {
                    matches!(
                        sqlite.sqlite_error_code(),
                        Some(
                            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                        )
                    )
                })
        })
    })
}

fn uncertain(error: rusqlite::Error) -> GatewayError {
    GatewayError {
        kind: ErrorKind::WriteUncertain,
        detail: "SQLite write outcome could not be confirmed".into(),
        source: Some(error.into()),
    }
}

fn abort_write(tx: rusqlite::Transaction<'_>, original: rusqlite::Error) -> Result<GatewayError> {
    if !tx.is_autocommit() {
        tx.rollback().map_err(|error| {
            tracing::error!(%original, %error, "SQLite transaction rollback failed");
            uncertain(error)
        })?;
    }
    Ok(sql(original))
}

fn commit_write(tx: rusqlite::Transaction<'_>) -> Result<()> {
    match tx.execute_batch("COMMIT") {
        Ok(()) => Ok(()),
        Err(error) if tx.is_autocommit() => Err(uncertain(error)),
        Err(error) => Err(abort_write(tx, error)?),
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
pub(super) mod tests;
