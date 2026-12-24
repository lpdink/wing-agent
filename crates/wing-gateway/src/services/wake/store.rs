use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::{
    boundary::{CancellationToken, ErrorKind, GatewayError, Result, storage::Database},
    storage::database::sqlite_error,
};

use super::{LOSS_LIMIT, SignalKind, unavailable};

const BATCH: i64 = 32;
const MAX_REVERSE_NODES: usize = 4096;
const MAX_REACH_EDGES: usize = 32_768;
const GRAPH_VM_TICKS: usize = 2048;
const INDEX_VM_TICKS: usize = 32768;
const LIST_PAGE_BYTES: usize = 1024 * 1024;
const MAX_ERROR_CHARS: usize = 500;
const ARCHIVE_TABLE: &str = "wake_archive_cancellation";
const FROZEN_ARCHIVE_TABLE: &str = "wake_archive_freezes";
const COMPLETED_ARCHIVE_TABLE: &str = "wake_archive_completed";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    Session,
    Timer,
}

impl Kind {
    pub(super) fn text(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Timer => "timer",
        }
    }
}

#[derive(Debug)]
pub(super) struct Trigger {
    pub(super) id: i64,
    pub(super) kind: Kind,
    pub(super) target: String,
    pub(super) source: Option<String>,
    pub(super) events: String,
    pub(super) spec: Option<String>,
    pub(super) next: Option<i64>,
    pub(super) prompt: Option<String>,
    pub(super) state: String,
    pub(super) count: i64,
    pub(super) remaining_done: Option<i64>,
    pub(super) last_fire: Option<i64>,
    pub(super) last_error: Option<String>,
    pub(super) created: i64,
}

impl Trigger {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        let kind = match row.get_ref("kind")?.as_str()? {
            "session" => Kind::Session,
            "timer" => Kind::Timer,
            _ => return Err(rusqlite::Error::InvalidQuery),
        };
        Ok(Self {
            id: row.get("id")?,
            kind,
            target: row.get("target_session_id")?,
            source: row.get("source_session_id")?,
            events: row.get("on_events")?,
            spec: row.get("spec")?,
            next: row.get("next_fire_at_ms")?,
            prompt: row.get("prompt")?,
            state: row.get("state")?,
            count: row.get("fire_count")?,
            remaining_done: row.get("remaining_done")?,
            last_fire: row.get("last_fire_at_ms")?,
            last_error: row.get("last_error")?,
            created: row.get("created_at_ms")?,
        })
    }
}

pub(super) struct Registration {
    pub(super) kind: Kind,
    pub(super) target: String,
    pub(super) source: Option<String>,
    pub(super) events: &'static str,
    pub(super) spec: Option<String>,
    pub(super) next: Option<i64>,
    pub(super) times: Option<i64>,
    pub(super) prompt: Option<String>,
    pub(super) created: i64,
    pub(super) guard: bool,
}

pub(super) enum Created {
    Saved(Box<Trigger>, bool),
    Cycle { already_armed: bool },
}

pub(super) struct ArchiveCancellation {
    pub(super) sid: String,
    generation: String,
}

impl ArchiveCancellation {
    pub(super) fn new(sid: &str, generation: Uuid) -> Self {
        Self {
            sid: sid.to_owned(),
            generation: generation.to_string(),
        }
    }
}

pub(super) enum VerifiedArchive {
    Missing,
    Prepared,
    Pending,
    Completed(usize),
    Conflict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArchiveFreeze {
    Missing,
    Prepared(i64),
    Completed(i64),
    Released(i64),
    Conflict,
    Full,
}

#[derive(Default)]
pub(super) struct ArchiveStartup {
    pub(super) pending: HashSet<String>,
    pub(super) frozen: HashMap<String, (Uuid, i64)>,
}

pub(super) struct Store {
    pub(super) writer: Arc<dyn Database>,
    reader: OnceLock<Arc<dyn Database>>,
}

impl Store {
    pub(super) fn new(writer: Arc<dyn Database>) -> Self {
        Self {
            writer,
            reader: OnceLock::new(),
        }
    }

    pub(super) fn bind_reads(&self, reader: Arc<dyn Database>) -> Result<()> {
        self.reader
            .set(reader)
            .map_err(|_| GatewayError::new(ErrorKind::Conflict, "Wake read port already bound"))
    }

    async fn execute<T: Send + 'static>(
        database: &dyn Database,
        job: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        cancel: &CancellationToken,
    ) -> Result<T> {
        let (reply, confirmed) = oneshot::channel();
        database
            .execute(
                Box::new(move |conn| {
                    let value = job(conn)?;
                    let _ = reply.send(value);
                    Ok(())
                }),
                cancel,
            )
            .await?;
        confirmed.await.map_err(|_| {
            GatewayError::new(
                ErrorKind::WriteUncertain,
                "wing.db did not confirm the result",
            )
        })
    }

    async fn read<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
        cancel: &CancellationToken,
    ) -> Result<T> {
        let reader = self.reader.get().unwrap_or(&self.writer);
        Self::execute(
            reader.as_ref(),
            move |conn| job(conn).map_err(read_error),
            cancel,
        )
        .await
    }

    async fn owner_read<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
        cancel: &CancellationToken,
    ) -> Result<T> {
        Self::execute(
            self.writer.as_ref(),
            move |conn| job(conn).map_err(read_error),
            cancel,
        )
        .await
    }

    async fn write<T: Send + 'static>(
        &self,
        job: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T> {
        Self::execute(
            self.writer.as_ref(),
            move |conn| write_transaction(conn, job),
            &CancellationToken::new(),
        )
        .await
    }

    pub(super) async fn ready(&self, cancel: &CancellationToken) -> Result<()> {
        self.read(|conn| check_trigger_table(conn), cancel).await
    }

    pub(super) async fn create(
        &self,
        wake: Registration,
        cancel: &CancellationToken,
    ) -> Result<Created> {
        let graph_cancel = cancel.clone();
        self.write(move |tx| {
            if let Some(source) = &wake.source {
                let closes = if wake.guard {
                    let result = graph_budget(tx, graph_cancel, GRAPH_VM_TICKS, Duration::from_millis(100), || {
                        closes_cycle(tx, source, &wake.target)
                    })?;
                    let Some(closes) = result else { return Ok(None) };
                    closes
                } else {
                    false
                };
                if closes {
                    let already_armed = tx.prepare(
                        "SELECT 1 FROM wake_trigger WHERE source_session_id=?1 AND state='active'
                         AND kind='session' AND target_session_id=?2 LIMIT 1",
                    )?.exists(params![source, wake.target])?;
                    return Ok(Some(Created::Cycle { already_armed }));
                }
                let existing = tx.query_row(
                    "SELECT * FROM wake_trigger WHERE source_session_id=?1 AND state='active'
                     AND kind='session' AND target_session_id=?2 AND on_events=?3 ORDER BY id DESC LIMIT 1",
                    params![source, wake.target, wake.events], Trigger::read,
                ).optional()?;
                if let Some(previous) = existing {
                    let id = previous.id;
                    one_row(tx.execute(
                        "UPDATE wake_trigger SET remaining_done=coalesce(?1,remaining_done),
                         prompt=coalesce(?2,prompt), last_error=NULL WHERE id=?3",
                        params![wake.times, wake.prompt, id],
                    )?)?;
                    let saved = get(tx, id)?;
                    if saved.state != "active" || saved.remaining_done != wake.times.or(previous.remaining_done)
                        || saved.prompt != wake.prompt.or(previous.prompt) || saved.last_error.is_some()
                    {
                        return Err(rusqlite::Error::InvalidQuery);
                    }
                    return Ok(Some(Created::Saved(Box::new(saved), false)));
                }
            }
            let budget = wake.times.or_else(|| (wake.kind == Kind::Session).then_some(1));
            let id: i64 = tx.query_row(
                "INSERT INTO wake_trigger (kind,target_session_id,source_session_id,on_events,spec,
                 next_fire_at_ms,remaining_done,prompt,created_at_ms,created_by)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'gateway') RETURNING id",
                params![wake.kind.text(), wake.target, wake.source, wake.events, wake.spec,
                    wake.next, budget, wake.prompt, wake.created], |row| row.get(0),
            )?;
            let saved = get(tx, id)?;
            if saved.kind != wake.kind || saved.target != wake.target || saved.source != wake.source
                || saved.events != wake.events || saved.state != "active" || saved.remaining_done != budget
                || saved.spec != wake.spec || saved.next != wake.next || saved.prompt != wake.prompt
                || saved.created != wake.created || saved.count != 0 || saved.last_error.is_some()
                || saved.last_fire.is_some()
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(Some(Created::Saved(Box::new(saved), true)))
        }).await?.ok_or_else(|| graph_limit(cancel))
    }

    pub(super) async fn listed_writes(
        &self,
        ids: Vec<i64>,
        all: bool,
        cancel: &CancellationToken,
    ) -> Result<HashSet<i64>> {
        let ids = serde_json::to_string(&ids).expect("Wake IDs serialize as integers");
        self.read(
            move |conn| {
                let mut statement = conn.prepare(
                    "SELECT id FROM wake_trigger WHERE id IN (SELECT value FROM json_each(?1))
                 AND (?2 OR state='active')",
                )?;
                statement
                    .query_map(params![ids, all], |row| row.get(0))?
                    .collect()
            },
            cancel,
        )
        .await
    }

    pub(super) async fn list_page(
        &self,
        all: bool,
        upper: i64,
        cancel: &CancellationToken,
    ) -> Result<Vec<Trigger>> {
        self.read(move |conn| {
            let filter = if all { "" } else { "AND state='active'" };
            let mut statement = conn.prepare(&format!(
                "SELECT *, (length(CAST(target_session_id AS BLOB))
                    + coalesce(length(CAST(source_session_id AS BLOB)),0)
                    + length(CAST(state AS BLOB)) + length(CAST(on_events AS BLOB))
                    + coalesce(length(CAST(prompt AS BLOB)),0) + coalesce(length(CAST(spec AS BLOB)),0)
                    + coalesce(length(CAST(last_error AS BLOB)),0)) AS row_bytes
                 FROM wake_trigger WHERE id<=?1 {filter} ORDER BY id DESC LIMIT ?2",
            ))?;
            let mut rows = statement.query(params![upper, BATCH])?;
            let mut list = Vec::new();
            let mut bytes = 0;
            while let Some(row) = rows.next()? {
                let cost = row.get::<_, i64>("row_bytes")?.saturating_add(512);
                if cost > LIST_PAGE_BYTES as i64 {
                    return Ok(None);
                }
                if bytes + cost > LIST_PAGE_BYTES as i64 {
                    break;
                }
                bytes += cost;
                list.push(Trigger::read(row)?);
            }
            Ok(Some(list))
        }, cancel).await?.ok_or_else(|| GatewayError::new(ErrorKind::Overloaded, "wake list row exceeds page capacity"))
    }

    pub(super) async fn cancel(&self, id: i64, attempted: Arc<AtomicBool>) -> Result<Option<bool>> {
        self.write(move |tx| {
            let state = tx
                .query_row("SELECT state FROM wake_trigger WHERE id=?1", [id], |row| {
                    row.get::<_, String>(0)
                })
                .optional()?;
            if state.as_deref() == Some("active") {
                attempted.store(true, Ordering::Release);
                one_row(tx.execute(
                    "UPDATE wake_trigger SET state='canceled', next_fire_at_ms=NULL WHERE id=?1",
                    [id],
                )?)?;
                let saved = get(tx, id)?;
                if saved.state != "canceled" || saved.next.is_some() {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                return Ok(Some(true));
            }
            if state.as_deref().is_some_and(|state| !known_terminal(state)) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(state.map(|_| false))
        })
        .await
    }

    pub(super) async fn startup_archives(
        &self,
        cancel: &CancellationToken,
    ) -> Result<ArchiveStartup> {
        let index_cancel = cancel.clone();
        self.owner_read(
            move |conn| {
                check_trigger_table(conn)?;
                if !conn.is_readonly("main")? {
                    let _ = graph_budget(conn, index_cancel, INDEX_VM_TICKS, Duration::from_millis(250), || {
                        conn.execute_batch("CREATE INDEX IF NOT EXISTS idx_wake_done_target
                            ON wake_trigger(target_session_id) WHERE state='active' AND kind='session'
                            AND next_fire_at_ms IS NULL AND source_session_id IS NOT NULL
                            AND on_events IN ('done','done,ask')")?;
                        Ok(Some(()))
                    })?;
                }
                load_archive_startup(conn)
            },
            cancel,
        )
        .await
    }

    pub(super) async fn legacy_archive_idle(
        &self,
        sid: &str,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        let sid = sid.to_owned();
        self.read(move |conn| {
            let active = conn.prepare("SELECT 1 FROM wake_trigger WHERE state='active' AND (target_session_id=?1 OR source_session_id=?1) LIMIT 1")?.exists([&sid])?;
            let pending = archive_table_exists(conn, "wake_archive_cancellation")?
                && conn.prepare("SELECT 1 FROM wake_archive_cancellation WHERE session_id=?1 LIMIT 1")?.exists([&sid])?;
            let frozen = archive_table_exists(conn, FROZEN_ARCHIVE_TABLE)?
                && conn.prepare("SELECT 1 FROM wake_archive_freezes WHERE session_id=?1 AND released=0 LIMIT 1")?.exists([&sid])?;
            Ok(!active && !pending && !frozen)
        }, cancel).await
    }

    pub(super) async fn lookup_archive_freeze(
        &self,
        archive: &ArchiveCancellation,
        cancel: &CancellationToken,
    ) -> Result<ArchiveFreeze> {
        let sid = archive.sid.clone();
        let generation = archive.generation.clone();
        self.owner_read(move |conn| archive_freeze(conn, &sid, &generation), cancel)
            .await
    }

    pub(super) async fn archive_replay_cutoff(
        &self,
        archive: &ArchiveCancellation,
        cancel: &CancellationToken,
    ) -> Result<ArchiveFreeze> {
        let sid = archive.sid.clone();
        let operation = archive.generation.clone();
        self.read(
            move |conn| {
                if let Some((owner, through, _)) = archive_completion(conn, &operation)? {
                    return Ok(if owner == sid {
                        ArchiveFreeze::Completed(through)
                    } else {
                        ArchiveFreeze::Conflict
                    });
                }
                archive_freeze(conn, &sid, &operation)
            },
            cancel,
        )
        .await
    }

    pub(super) async fn rollback_archive_cutoff(
        &self,
        archive: &ArchiveCancellation,
        cancel: &CancellationToken,
    ) -> Result<ArchiveFreeze> {
        let sid = archive.sid.clone();
        let operation = archive.generation.clone();
        self.owner_read(move |conn| {
            if archive_completion(conn, &operation)?.is_some() || (archive_table_exists(conn, ARCHIVE_TABLE)?
                && conn.prepare("SELECT 1 FROM wake_archive_cancellation WHERE session_id=?1 OR generation=?2 LIMIT 1")?
                    .exists(params![sid, operation])?) {
                return Ok(ArchiveFreeze::Conflict);
            }
            archive_freeze(conn, &sid, &operation)
        }, cancel).await
    }

    pub(super) async fn freeze_archive(
        &self,
        archive: &ArchiveCancellation,
    ) -> Result<ArchiveFreeze> {
        let sid = archive.sid.clone();
        let generation = archive.generation.clone();
        self.write(move |tx| {
            let state = archive_freeze(tx, &sid, &generation)?;
            if state != ArchiveFreeze::Missing {
                return Ok(state);
            }
            let through = newest_trigger(tx)?;
            if !matches!(verified_archive(tx, &sid, &generation, through)?, VerifiedArchive::Missing) {
                return Ok(ArchiveFreeze::Conflict);
            }
            ensure_freeze_table(tx)?;
            let count: i64 = tx.query_row(
                "SELECT count(*) FROM (SELECT 1 FROM wake_archive_freezes WHERE released=0 LIMIT ?1)",
                [LOSS_LIMIT as i64], |row| row.get(0),
            )?;
            if count >= LOSS_LIMIT as i64 {
                return Ok(ArchiveFreeze::Full);
            }
            one_row(tx.execute(
                "INSERT INTO wake_archive_freezes (session_id, operation, through_id) VALUES (?1,?2,?3)",
                params![sid, generation, through],
            )?)?;
            if archive_freeze(tx, &sid, &generation)? != ArchiveFreeze::Prepared(through) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(ArchiveFreeze::Prepared(through))
        }).await
    }

    pub(super) async fn release_archive_freeze(
        &self,
        archive: &ArchiveCancellation,
        through: i64,
    ) -> Result<bool> {
        let sid = archive.sid.clone();
        let generation = archive.generation.clone();
        self.write(move |tx| {
            match archive_freeze(tx, &sid, &generation)? {
                ArchiveFreeze::Released(previous) => return Ok(previous == through),
                ArchiveFreeze::Prepared(previous) if previous == through => {}
                _ => return Ok(false),
            }
            if !matches!(
                verified_archive(tx, &sid, &generation, through)?,
                VerifiedArchive::Prepared
            ) {
                return Ok(false);
            }
            one_row(tx.execute(
                "UPDATE wake_archive_freezes SET released=1
                 WHERE session_id=?1 AND operation=?2 AND through_id=?3 AND released=0",
                params![sid, generation, through],
            )?)?;
            if archive_freeze(tx, &sid, &generation)? != ArchiveFreeze::Released(through) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(true)
        })
        .await
    }

    pub(super) async fn remember_archive(&self, archive: &ArchiveCancellation) -> Result<i64> {
        let sid = archive.sid.clone();
        let generation = archive.generation.clone();
        self.write(move |tx| {
            ensure_archive_table(tx)?;
            let newest = newest_trigger(tx)?;
            if let Some(previous) = archive_cutoff(tx, &sid, &generation)? {
                return check_cutoff(previous, newest);
            }
            if tx.execute(
                "INSERT INTO wake_archive_cancellation (session_id, generation, through_id) VALUES (?1, ?2, ?3)",
                params![sid, generation, newest],
            )? != 1 || archive_cutoff(tx, &sid, &generation)? != Some(newest) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(newest)
        }).await
    }

    pub(super) async fn confirm_archive(
        &self,
        archive: &ArchiveCancellation,
    ) -> Result<Option<i64>> {
        let sid = archive.sid.clone();
        let generation = archive.generation.clone();
        self.read(
            move |conn| {
                archive_cutoff(conn, &sid, &generation)?
                    .map(|through| check_cutoff(through, newest_trigger(conn)?))
                    .transpose()
            },
            &CancellationToken::new(),
        )
        .await
    }

    pub(super) async fn archive_settled(
        &self,
        archive: &ArchiveCancellation,
        through: i64,
    ) -> Result<bool> {
        let sid = archive.sid.clone();
        let generation = archive.generation.clone();
        self.read(
            move |conn| archive_settled(conn, &sid, &generation, through),
            &CancellationToken::new(),
        )
        .await
    }

    pub(super) async fn archive_wake_cutoff(&self, cancel: &CancellationToken) -> Result<i64> {
        self.read(|conn| newest_trigger(conn), cancel).await
    }

    pub(super) async fn verified_archive(
        &self,
        archive: &ArchiveCancellation,
        through: i64,
    ) -> Result<VerifiedArchive> {
        let sid = archive.sid.clone();
        let generation = archive.generation.clone();
        self.read(
            move |conn| verified_archive(conn, &sid, &generation, through),
            &CancellationToken::new(),
        )
        .await
    }

    pub(super) async fn remember_verified_archive(
        &self,
        archive: &ArchiveCancellation,
        through: i64,
    ) -> Result<VerifiedArchive> {
        let sid = archive.sid.clone();
        let generation = archive.generation.clone();
        self.write(
            move |tx| match verified_archive(tx, &sid, &generation, through)? {
                VerifiedArchive::Missing | VerifiedArchive::Prepared => {
                    ensure_archive_table(tx)?;
                    if tx.execute(
                        "INSERT INTO wake_archive_cancellation (session_id, generation, through_id)
                         VALUES (?1, ?2, ?3)",
                        params![sid, generation, through],
                    )? != 1
                        || archive_cutoff(tx, &sid, &generation)? != Some(through)
                    {
                        return Err(rusqlite::Error::InvalidQuery);
                    }
                    Ok(VerifiedArchive::Pending)
                }
                state => Ok(state),
            },
        )
        .await
    }

    pub(super) async fn settle_archive(
        &self,
        archive: &ArchiveCancellation,
        through: i64,
        keep_completion: bool,
    ) -> (Result<usize>, Option<usize>) {
        let (count, mut witnessed) = oneshot::channel();
        let sid = archive.sid.clone();
        let generation = archive.generation.clone();
        let result = self.write(move |tx| {
            if archive_cutoff(tx, &sid, &generation)? != Some(through) {
                if keep_completion
                    && let VerifiedArchive::Completed(count) = verified_archive(tx, &sid, &generation, through)?
                {
                    return Ok(count);
                }
                return Err(rusqlite::Error::InvalidQuery);
            }
            let changed = tx.execute(
                "UPDATE wake_trigger SET state='canceled', next_fire_at_ms=NULL
                 WHERE state='active' AND id<=?2 AND (source_session_id=?1 OR target_session_id=?1)",
                params![sid, through],
            )?;
            if tx.execute(
                "DELETE FROM wake_archive_cancellation WHERE session_id=?1 AND generation=?2 AND through_id=?3",
                params![sid, generation, through],
            )? != 1 {
                return Err(rusqlite::Error::InvalidQuery);
            }
            if keep_completion {
                match archive_freeze(tx, &sid, &generation)? {
                    ArchiveFreeze::Prepared(previous) if previous == through => {
                        one_row(tx.execute(
                            "DELETE FROM wake_archive_freezes WHERE session_id=?1 AND operation=?2 AND through_id=?3 AND released=0",
                            params![sid, generation, through],
                        )?)?;
                        if archive_freeze(tx, &sid, &generation)? != ArchiveFreeze::Missing {
                            return Err(rusqlite::Error::InvalidQuery);
                        }
                    }
                    ArchiveFreeze::Missing => {},
                    _ => return Err(rusqlite::Error::InvalidQuery),
                }
                save_archive_completion(tx, &sid, &generation, through, changed)?;
            }
            if !archive_settled(tx, &sid, &generation, through)? {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let _ = count.send(changed);
            Ok(changed)
        }).await;
        (result, witnessed.try_recv().ok())
    }

    pub(super) async fn fence(
        &self,
        source: String,
        kind: SignalKind,
        superseded: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<i64>> {
        self.read(
            move |conn| {
                conn.query_row(
                    "SELECT max(id) FROM wake_trigger WHERE source_session_id=?1 AND state='active'
             AND kind='session' AND on_events IN (?2,'done,ask') AND (NOT ?3 OR remaining_done IS NOT 1)",
                    params![source, kind.text(), superseded],
                    |row| row.get(0),
                )
            },
            cancel,
        )
        .await
    }

    pub(super) async fn subscribers(
        &self,
        source: String,
        kind: SignalKind,
        after: Option<i64>,
        through: i64,
        cancel: &CancellationToken,
    ) -> Result<Vec<(i64, String)>> {
        self.read(move |conn| {
            let mut statement = conn.prepare(
                "SELECT id,target_session_id FROM wake_trigger WHERE source_session_id=?1 AND state='active'
                 AND kind='session' AND on_events IN (?2,'done,ask')
                 AND (?3 IS NULL OR id>?3) AND id<=?4 ORDER BY id LIMIT ?5",
            )?;
            statement.query_map(params![source, kind.text(), after, through, BATCH], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
        }, cancel).await
    }

    pub(super) async fn reverse(
        &self,
        source: String,
        excluded: HashSet<i64>,
        blocked: HashSet<String>,
        archives: HashSet<String>,
        cancel: &CancellationToken,
    ) -> Result<Vec<(String, bool)>> {
        let graph_cancel = cancel.clone();
        self.read(
            move |conn| {
                graph_budget(
                    conn,
                    graph_cancel,
                    GRAPH_VM_TICKS,
                    Duration::from_millis(100),
                    || reverse_graph(conn, source, &excluded, &blocked, &archives),
                )
            },
            cancel,
        )
        .await?
        .ok_or_else(|| graph_limit(cancel))
    }

    pub(super) async fn timer_batch(
        &self,
        excluded: HashSet<i64>,
        archives: HashSet<String>,
        cancel: &CancellationToken,
    ) -> Result<Vec<(i64, i64, String)>> {
        self.read(move |conn| {
            let excluded = serde_json::to_string(&excluded).expect("i64 set is JSON serializable");
            let archives = serde_json::to_string(&archives).expect("string set is JSON serializable");
            let mut statement = conn.prepare(
                "SELECT id,next_fire_at_ms,target_session_id FROM wake_trigger WHERE state='active'
                 AND kind='timer' AND next_fire_at_ms IS NOT NULL
                 AND id NOT IN (SELECT value FROM json_each(?1))
                 AND target_session_id NOT IN (SELECT value FROM json_each(?2)) ORDER BY next_fire_at_ms,id LIMIT ?3",
            )?;
            statement.query_map(params![excluded, archives, BATCH], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?.collect()
        }, cancel).await
    }

    pub(super) async fn state(
        &self,
        id: i64,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        self.read(
            move |conn| {
                conn.query_row("SELECT state FROM wake_trigger WHERE id=?1", [id], |row| {
                    row.get(0)
                })
                .optional()
            },
            cancel,
        )
        .await
    }

    pub(super) async fn endpoints(
        &self,
        id: i64,
        cancel: &CancellationToken,
    ) -> Result<Option<(String, Option<String>)>> {
        self.read(
            move |conn| {
                conn.query_row(
                    "SELECT target_session_id,source_session_id FROM wake_trigger WHERE id=?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
            },
            cancel,
        )
        .await
    }

    pub(super) async fn active(
        &self,
        id: i64,
        cancel: &CancellationToken,
    ) -> Result<Option<Trigger>> {
        self.read(
            move |conn| {
                conn.query_row(
                    "SELECT * FROM wake_trigger WHERE id=?1 AND state='active'",
                    [id],
                    Trigger::read,
                )
                .optional()
            },
            cancel,
        )
        .await
    }

    pub(super) async fn fired(
        &self,
        id: i64,
        ms: i64,
        charge: i64,
        next: Option<i64>,
    ) -> Result<()> {
        self.write(move |tx| {
            let previous = get(tx, id)?;
            if previous.state != "active" && !known_terminal(&previous.state) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let remaining = match previous.remaining_done {
                Some(quota) => Some(quota.checked_sub(charge).ok_or(rusqlite::Error::InvalidQuery)?),
                None => None,
            };
            let active = previous.state == "active";
            let exhausted = remaining.is_some_and(|quota| quota <= 0);
            one_row(tx.execute(
                "UPDATE wake_trigger SET fire_count=fire_count+1, last_fire_at_ms=?2,
                 remaining_done=remaining_done-?3,
                 state=CASE WHEN state='active' AND remaining_done-?3<=0 THEN 'done' ELSE state END,
                 next_fire_at_ms=CASE WHEN state='active' AND (remaining_done IS NULL OR remaining_done-?3>0)
                    THEN ?4 ELSE NULL END WHERE id=?1", params![id, ms, charge, next],
            )?)?;
            let saved = get(tx, id)?;
            if Some(saved.count) != previous.count.checked_add(1) || saved.last_fire != Some(ms)
                || saved.remaining_done != remaining || saved.next != if active && !exhausted { next } else { None }
                || saved.state != if active && exhausted { "done" } else { &previous.state }
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(())
        }).await
    }

    pub(super) async fn confirmed_fire(&self, id: i64, count: i64, at: i64) -> Result<bool> {
        self.read(move |conn| {
            let Some(expected) = count.checked_add(1) else { return Err(rusqlite::Error::InvalidQuery) };
            conn.prepare("SELECT 1 FROM wake_trigger WHERE id=?1 AND fire_count=?2 AND last_fire_at_ms=?3")?
                .exists(params![id, expected, at])
        }, &CancellationToken::new()).await
    }

    pub(super) async fn failed(&self, id: i64, reason: String) -> Result<()> {
        let reason: String = reason.chars().take(MAX_ERROR_CHARS).collect();
        self.write(move |tx| {
            let state = get(tx, id)?.state;
            if known_terminal(&state) {
                return Ok(());
            }
            if state != "active" {
                return Err(rusqlite::Error::InvalidQuery);
            }
            one_row(tx.execute(
                "UPDATE wake_trigger SET state='failed', last_error=?2, next_fire_at_ms=NULL WHERE id=?1",
                params![id, reason],
            )?)?;
            let saved = get(tx, id)?;
            if saved.state != "failed" || saved.next.is_some() || saved.last_error.as_deref() != Some(&reason) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(())
        }).await
    }

    pub(super) async fn reschedule(&self, id: i64, previous: i64, next: i64) -> Result<()> {
        self.write(move |tx| {
            let state = get(tx, id)?.state;
            if known_terminal(&state) {
                return Ok(());
            }
            if state != "active" || next <= previous {
                return Err(rusqlite::Error::InvalidQuery);
            }
            one_row(tx.execute(
                "UPDATE wake_trigger SET next_fire_at_ms=?3 WHERE id=?1 AND next_fire_at_ms=?2",
                params![id, previous, next],
            )?)?;
            let saved = get(tx, id)?;
            if saved.state != "active" || saved.next != Some(next) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(())
        })
        .await
    }

    pub(super) async fn confirmed_realign(&self, id: i64, next: i64) -> Result<bool> {
        self.read(move |conn| {
            conn.prepare("SELECT 1 FROM wake_trigger WHERE id=?1 AND kind='timer'
                AND (state IN ('done','failed','canceled') OR (state='active' AND next_fire_at_ms=?2))")?
                .exists(params![id, next])
        }, &CancellationToken::new()).await
    }

    pub(super) async fn lost(
        &self,
        source: String,
        kind: SignalKind,
        reason: &'static str,
        excluded: HashSet<i64>,
    ) -> Result<usize> {
        self.write(move |tx| {
            let excluded = serde_json::to_string(&excluded).expect("i64 set is JSON serializable");
            let changed = tx.execute(
                "UPDATE wake_trigger SET state='failed', last_error=?3, next_fire_at_ms=NULL
                 WHERE source_session_id=?1 AND kind='session' AND state='active' AND on_events IN (?2,'done,ask')
                   AND id NOT IN (SELECT value FROM json_each(?4))",
                params![source, kind.text(), reason, excluded],
            )?;
            if tx.prepare(
                "SELECT 1 FROM wake_trigger WHERE source_session_id=?1 AND kind='session' AND state='active'
                 AND on_events IN (?2,'done,ask') AND id NOT IN (SELECT value FROM json_each(?3))",
            )?.exists(params![source, kind.text(), excluded])? {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(changed)
        }).await
    }
}

fn read_error(error: rusqlite::Error) -> GatewayError {
    GatewayError {
        source: Some(error.into()),
        ..unavailable("wing.db read or write failed")
    }
}

fn write_transaction<T>(
    conn: &Connection,
    job: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> Result<T> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(sqlite_error)?;
    let result = match job(conn) {
        Ok(value) => match conn.execute_batch("COMMIT") {
            Ok(()) => return Ok(value),
            Err(error) if conn.is_autocommit() => {
                return Err(GatewayError {
                    kind: ErrorKind::WriteUncertain,
                    detail: "wing.db commit could not be confirmed".into(),
                    source: Some(error.into()),
                });
            }
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    if !conn.is_autocommit() {
        conn.execute_batch("ROLLBACK")
            .map_err(|error| GatewayError {
                kind: ErrorKind::WriteUncertain,
                detail: "wing.db rollback could not be confirmed".into(),
                source: Some(error.into()),
            })?;
    }
    result.map_err(sqlite_error)
}

fn known_terminal(state: &str) -> bool {
    matches!(state, "done" | "failed" | "canceled")
}

fn one_row(changed: usize) -> rusqlite::Result<()> {
    if changed != 1 {
        return Err(rusqlite::Error::StatementChangedRows(changed));
    }
    Ok(())
}

fn check_trigger_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.prepare("SELECT id FROM wake_trigger LIMIT 1")?
        .exists([])?;
    Ok(())
}

fn newest_trigger(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT coalesce(max(id), 0) FROM wake_trigger", [], |row| {
        row.get(0)
    })
}

fn check_cutoff(through: i64, newest: i64) -> rusqlite::Result<i64> {
    if (0..=newest).contains(&through) {
        return Ok(through);
    }
    Err(rusqlite::Error::InvalidQuery)
}

fn archive_table_exists(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    conn.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1")?
        .exists([table])
}

fn ensure_archive_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS wake_archive_cancellation (
            session_id TEXT NOT NULL, generation TEXT NOT NULL,
            through_id INTEGER NOT NULL CHECK (through_id >= 0),
            PRIMARY KEY (session_id, generation)
        ) WITHOUT ROWID",
    )
}

fn ensure_freeze_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS wake_archive_freezes (
            operation TEXT PRIMARY KEY, session_id TEXT NOT NULL,
            through_id INTEGER NOT NULL CHECK (through_id >= 0),
            released INTEGER NOT NULL DEFAULT 0 CHECK (released IN (0,1))
         ) WITHOUT ROWID;
         CREATE UNIQUE INDEX IF NOT EXISTS idx_wake_archive_frozen_sid
            ON wake_archive_freezes(session_id) WHERE released=0",
    )
}

fn archive_freeze(
    conn: &Connection,
    sid: &str,
    generation: &str,
) -> rusqlite::Result<ArchiveFreeze> {
    if !archive_table_exists(conn, FROZEN_ARCHIVE_TABLE)? {
        return Ok(ArchiveFreeze::Missing);
    }
    let exact = conn
        .query_row(
            "SELECT session_id, through_id, released FROM wake_archive_freezes WHERE operation=?1",
            [generation],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?;
    if let Some((owner, through, released)) = exact {
        if owner != sid {
            return Ok(ArchiveFreeze::Conflict);
        }
        check_cutoff(through, newest_trigger(conn)?)?;
        return Ok(if released {
            ArchiveFreeze::Released(through)
        } else {
            ArchiveFreeze::Prepared(through)
        });
    }
    let occupied = conn
        .prepare("SELECT 1 FROM wake_archive_freezes WHERE session_id=?1 AND released=0")?
        .exists([sid])?;
    Ok(if occupied {
        ArchiveFreeze::Conflict
    } else {
        ArchiveFreeze::Missing
    })
}

fn load_archive_startup(conn: &Connection) -> rusqlite::Result<ArchiveStartup> {
    let mut result = ArchiveStartup::default();
    let newest = newest_trigger(conn)?;
    if archive_table_exists(conn, ARCHIVE_TABLE)? {
        let mut query = conn.prepare(
            "SELECT session_id, generation, through_id FROM wake_archive_cancellation
             ORDER BY session_id, generation LIMIT ?1",
        )?;
        let mut rows = query.query([LOSS_LIMIT as i64 + 1])?;
        let mut receipts = 0;
        while let Some(row) = rows.next()? {
            let sid: String = row.get(0)?;
            let generation: String = row.get(1)?;
            check_cutoff(row.get(2)?, newest)?;
            if sid.is_empty() || Uuid::parse_str(&generation).is_err() {
                return Err(rusqlite::Error::InvalidQuery);
            }
            receipts += 1;
            if receipts > LOSS_LIMIT {
                return Err(rusqlite::Error::StatementChangedRows(receipts));
            }
            result.pending.insert(sid);
        }
    }
    if archive_table_exists(conn, FROZEN_ARCHIVE_TABLE)? {
        let mut query = conn.prepare(
            "SELECT session_id, operation, through_id FROM wake_archive_freezes WHERE released=0 LIMIT ?1",
        )?;
        let mut rows = query.query([LOSS_LIMIT as i64 + 1])?;
        while let Some(row) = rows.next()? {
            let sid: String = row.get(0)?;
            let operation = Uuid::parse_str(&row.get::<_, String>(1)?)
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let through = check_cutoff(row.get(2)?, newest)?;
            if sid.is_empty() || result.frozen.insert(sid, (operation, through)).is_some() {
                return Err(rusqlite::Error::InvalidQuery);
            }
            if result.frozen.len() > LOSS_LIMIT {
                return Err(rusqlite::Error::StatementChangedRows(result.frozen.len()));
            }
        }
    }
    Ok(result)
}

fn verified_archive(
    conn: &Connection,
    sid: &str,
    generation: &str,
    through: i64,
) -> rusqlite::Result<VerifiedArchive> {
    if let Some((owner, cutoff, count)) = archive_completion(conn, generation)? {
        return Ok(if owner == sid && cutoff == through {
            VerifiedArchive::Completed(usize::try_from(count).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Integer,
                    Box::new(error),
                )
            })?)
        } else {
            VerifiedArchive::Conflict
        });
    }
    let prepared = match archive_freeze(conn, sid, generation)? {
        ArchiveFreeze::Prepared(previous) if previous == through => true,
        ArchiveFreeze::Missing => false,
        _ => return Ok(VerifiedArchive::Conflict),
    };
    if archive_table_exists(conn, ARCHIVE_TABLE)? {
        let conflict = conn
            .prepare(
                "SELECT 1 FROM wake_archive_cancellation
             WHERE (session_id=?1 OR generation=?2)
               AND NOT (session_id=?1 AND generation=?2 AND through_id=?3)",
            )?
            .exists(params![sid, generation, through])?;
        if conflict {
            return Ok(VerifiedArchive::Conflict);
        }
        if archive_cutoff(conn, sid, generation)?.is_some() {
            check_cutoff(through, newest_trigger(conn)?)?;
            return Ok(VerifiedArchive::Pending);
        }
    }
    check_cutoff(through, newest_trigger(conn)?)?;
    Ok(if prepared {
        VerifiedArchive::Prepared
    } else {
        VerifiedArchive::Missing
    })
}

fn archive_completion(
    conn: &Connection,
    operation: &str,
) -> rusqlite::Result<Option<(String, i64, i64)>> {
    if !archive_table_exists(conn, COMPLETED_ARCHIVE_TABLE)? {
        return Ok(None);
    }
    conn.query_row(
        "SELECT session_id, through_id, canceled FROM wake_archive_completed WHERE operation=?1",
        [operation],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
}

fn save_archive_completion(
    conn: &Connection,
    sid: &str,
    generation: &str,
    through: i64,
    changed: usize,
) -> rusqlite::Result<()> {
    let changed = i64::try_from(changed)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS wake_archive_completed (
            operation TEXT PRIMARY KEY, session_id TEXT NOT NULL,
            through_id INTEGER NOT NULL CHECK (through_id >= 0),
            canceled INTEGER NOT NULL CHECK (canceled >= 0)
        ) WITHOUT ROWID",
    )?;
    if conn.execute(
        "INSERT INTO wake_archive_completed (operation, session_id, through_id, canceled)
         VALUES (?1, ?2, ?3, ?4)",
        params![generation, sid, through, changed],
    )? != 1
        || !conn
            .prepare(
                "SELECT 1 FROM wake_archive_completed
         WHERE operation=?1 AND session_id=?2 AND through_id=?3 AND canceled=?4",
            )?
            .exists(params![generation, sid, through, changed])?
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(())
}

fn archive_cutoff(conn: &Connection, sid: &str, generation: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT through_id FROM wake_archive_cancellation WHERE session_id=?1 AND generation=?2",
        params![sid, generation],
        |row| row.get(0),
    )
    .optional()
}

fn archive_settled(
    conn: &Connection,
    sid: &str,
    generation: &str,
    through: i64,
) -> rusqlite::Result<bool> {
    Ok(archive_cutoff(conn, sid, generation)?.is_none()
        && !conn
            .prepare(
                "SELECT 1 FROM wake_trigger WHERE state='active' AND id<=?2
         AND (source_session_id=?1 OR target_session_id=?1)",
            )?
            .exists(params![sid, through])?)
}

fn get(conn: &Connection, id: i64) -> rusqlite::Result<Trigger> {
    conn.query_row(
        "SELECT * FROM wake_trigger WHERE id=?1",
        [id],
        Trigger::read,
    )
}

fn graph_limit(cancel: &CancellationToken) -> GatewayError {
    if cancel.is_cancelled() {
        GatewayError::new(ErrorKind::Cancelled, "wake graph inspection cancelled")
    } else {
        GatewayError::new(
            ErrorKind::Overloaded,
            "wake graph exceeds inspection capacity",
        )
    }
}

fn graph_budget<T>(
    conn: &Connection,
    cancel: CancellationToken,
    limit: usize,
    elapsed: Duration,
    job: impl FnOnce() -> rusqlite::Result<Option<T>>,
) -> rusqlite::Result<Option<T>> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let started = Instant::now();
    let mut ticks = 0;
    conn.progress_handler(
        512,
        Some(move || {
            ticks += 1;
            ticks >= limit || cancel.is_cancelled() || started.elapsed() >= elapsed
        }),
    )?;
    let result = job();
    conn.progress_handler(0, None::<fn() -> bool>)?;
    match result {
        Err(error)
            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) =>
        {
            Ok(None)
        }
        result => result,
    }
}

fn closes_cycle(conn: &Connection, source: &str, target: &str) -> rusqlite::Result<Option<bool>> {
    let mut query = conn.prepare(
        "SELECT target_session_id FROM wake_trigger
         WHERE source_session_id=?1 AND state='active' AND kind='session'",
    )?;
    let mut seen = HashSet::from([target.to_owned()]);
    let mut pending = vec![target.to_owned()];
    let mut edges = 0;
    while let Some(sid) = pending.pop() {
        if sid == source {
            return Ok(Some(true));
        }
        let mut rows = query.query([sid])?;
        while let Some(row) = rows.next()? {
            edges += 1;
            let next: String = row.get(0)?;
            if seen.insert(next.clone()) {
                pending.push(next);
            }
            if edges > MAX_REACH_EDGES || seen.len() > MAX_REVERSE_NODES + 1 {
                return Ok(None);
            }
        }
    }
    Ok(Some(false))
}

fn reverse_graph(
    conn: &Connection,
    source: String,
    excluded: &HashSet<i64>,
    blocked: &HashSet<String>,
    archives: &HashSet<String>,
) -> rusqlite::Result<Option<Vec<(String, bool)>>> {
    let mut query = conn.prepare(
        "SELECT id,source_session_id FROM wake_trigger WHERE target_session_id=?1 AND state='active'
         AND kind='session' AND next_fire_at_ms IS NULL AND source_session_id IS NOT NULL
         AND on_events IN ('done','done,ask')",
    )?;
    let mut reachable = HashSet::from([source.clone()]);
    let mut pending = vec![source.clone()];
    let mut forward = HashMap::<String, Vec<String>>::new();
    let mut edges = 0;
    while let Some(target) = pending.pop() {
        if archives.contains(&target) {
            continue;
        }
        let mut rows = query.query([&target])?;
        while let Some(row) = rows.next()? {
            edges += 1;
            if edges > MAX_REACH_EDGES {
                return Ok(None);
            }
            let from: String = row.get(1)?;
            if excluded.contains(&row.get::<_, i64>(0)?)
                || blocked.contains(&from)
                || archives.contains(&from)
            {
                continue;
            }
            if reachable.insert(from.clone()) {
                if reachable.len() > MAX_REVERSE_NODES + 1 {
                    return Ok(None);
                }
                pending.push(from.clone());
            }
            forward.entry(from).or_default().push(target.clone());
        }
    }
    let mut cyclic = HashSet::from([source.clone()]);
    let mut pending = forward.remove(&source).unwrap_or_default();
    while let Some(sid) = pending.pop() {
        if cyclic.insert(sid.clone()) {
            pending.extend(forward.remove(&sid).unwrap_or_default());
        }
    }
    reachable.remove(&source);
    Ok(Some(
        reachable
            .into_iter()
            .map(|sid| {
                let in_cycle = cyclic.contains(&sid);
                (sid, in_cycle)
            })
            .collect(),
    ))
}
