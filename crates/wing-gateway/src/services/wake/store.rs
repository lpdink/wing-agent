use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result, storage::Database};

use super::{LOSS_LIMIT, SignalKind, unavailable};

const BATCH: i64 = 32;
const MAX_REVERSE_NODES: usize = 4096;
const MAX_REACH_EDGES: i64 = 32_768;
const LIST_PAGE_BYTES: usize = 1024 * 1024;
const MAX_ERROR_CHARS: usize = 500;
const ARCHIVE_TABLE: &str = "wake_archive_cancellation";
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
    Pending,
    Completed(usize),
    Conflict,
}

pub(super) struct Store(pub(super) Arc<dyn Database>);

impl Store {
    async fn execute<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
        cancel: &CancellationToken,
    ) -> Result<T> {
        let (reply, confirmed) = oneshot::channel();
        self.0
            .execute(
                Box::new(move |conn| {
                    let value = job(conn).map_err(|error| GatewayError {
                        source: Some(error.into()),
                        ..unavailable("wing.db read or write failed")
                    })?;
                    let _ = reply.send(value);
                    Ok(())
                }),
                cancel,
            )
            .await?;
        confirmed
            .await
            .map_err(|_| unavailable("wing.db did not confirm the result"))
    }

    async fn write<T: Send + 'static>(
        &self,
        job: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T> {
        self.execute(
            move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let value = job(&tx)?;
                tx.commit()?;
                Ok(value)
            },
            &CancellationToken::new(),
        )
        .await
    }

    pub(super) async fn ready(&self, cancel: &CancellationToken) -> Result<()> {
        self.execute(|conn| check_trigger_table(conn), cancel).await
    }

    pub(super) async fn create(&self, wake: Registration) -> Result<Created> {
        self.write(move |tx| {
            if let Some(source) = &wake.source {
                if wake.guard && closes_cycle(tx, source, &wake.target)? {
                    let already_armed = tx.prepare(
                        "SELECT 1 FROM wake_trigger WHERE source_session_id=?1 AND state='active'
                         AND kind='session' AND target_session_id=?2 LIMIT 1",
                    )?.exists(params![source, wake.target])?;
                    return Ok(Created::Cycle { already_armed });
                }
                let existing = tx.query_row(
                    "SELECT id FROM wake_trigger WHERE source_session_id=?1 AND state='active'
                     AND kind='session' AND target_session_id=?2 AND on_events=?3 ORDER BY id DESC LIMIT 1",
                    params![source, wake.target, wake.events], |row| row.get::<_, i64>(0),
                ).optional()?;
                if let Some(id) = existing {
                    tx.execute(
                        "UPDATE wake_trigger SET remaining_done=coalesce(?1,remaining_done),
                         prompt=coalesce(?2,prompt), last_error=NULL WHERE id=?3",
                        params![wake.times, wake.prompt, id],
                    )?;
                    return get(tx, id).map(|trigger| Created::Saved(Box::new(trigger), false));
                }
            }
            let budget = wake.times.or_else(|| (wake.kind == Kind::Session).then_some(1));
            tx.execute(
                "INSERT INTO wake_trigger (kind,target_session_id,source_session_id,on_events,spec,
                 next_fire_at_ms,remaining_done,prompt,created_at_ms,created_by)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'gateway')",
                params![wake.kind.text(), wake.target, wake.source, wake.events, wake.spec,
                    wake.next, budget, wake.prompt, wake.created],
            )?;
            get(tx, tx.last_insert_rowid()).map(|trigger| Created::Saved(Box::new(trigger), true))
        }).await
    }

    pub(super) async fn list_page(
        &self,
        all: bool,
        upper: i64,
        cancel: &CancellationToken,
    ) -> Result<Vec<Trigger>> {
        self.execute(move |conn| {
            let sql = if all {
                "SELECT * FROM wake_trigger WHERE id<=?1 ORDER BY id DESC LIMIT ?2"
            } else {
                "SELECT * FROM wake_trigger WHERE id<=?1 AND state='active' ORDER BY id DESC LIMIT ?2"
            };
            let mut statement = conn.prepare(sql)?;
            let mut rows = statement.query(params![upper, BATCH])?;
            let mut list = Vec::new();
            let mut bytes = 0;
            while let Some(row) = rows.next()? {
                let trigger = Trigger::read(row)?;
                let cost = 512 + trigger.target.len() + trigger.events.len() + trigger.state.len()
                    + [&trigger.prompt, &trigger.spec, &trigger.source, &trigger.last_error]
                        .into_iter().flatten().map(String::len).sum::<usize>();
                if !list.is_empty() && bytes + cost > LIST_PAGE_BYTES {
                    break;
                }
                bytes += cost;
                list.push(trigger);
            }
            Ok(list)
        }, cancel).await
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
                tx.execute(
                    "UPDATE wake_trigger SET state='canceled', next_fire_at_ms=NULL WHERE id=?1",
                    [id],
                )?;
                return Ok(Some(true));
            }
            Ok(state.map(|_| false))
        })
        .await
    }

    pub(super) async fn startup_archives(
        &self,
        cancel: &CancellationToken,
    ) -> Result<HashSet<String>> {
        self.execute(
            |conn| {
                check_trigger_table(conn)?;
                if !archive_table_exists(conn, ARCHIVE_TABLE)? {
                    return Ok(HashSet::new());
                }
                let newest = newest_trigger(conn)?;
                let mut query = conn.prepare(
                    "SELECT session_id, generation, through_id FROM wake_archive_cancellation
                 ORDER BY session_id, generation LIMIT ?1",
                )?;
                let mut rows = query.query([LOSS_LIMIT as i64 + 1])?;
                let mut pending = HashSet::new();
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
                    pending.insert(sid);
                }
                Ok(pending)
            },
            cancel,
        )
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
        self.execute(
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
        self.execute(
            move |conn| archive_settled(conn, &sid, &generation, through),
            &CancellationToken::new(),
        )
        .await
    }

    pub(super) async fn archive_wake_cutoff(&self, cancel: &CancellationToken) -> Result<i64> {
        self.execute(|conn| newest_trigger(conn), cancel).await
    }

    pub(super) async fn verified_archive(
        &self,
        archive: &ArchiveCancellation,
        through: i64,
    ) -> Result<VerifiedArchive> {
        let sid = archive.sid.clone();
        let generation = archive.generation.clone();
        self.execute(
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
                VerifiedArchive::Missing => {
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
        self.execute(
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
        self.execute(move |conn| {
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
        self.execute(move |conn| {
            let excluded = serde_json::to_string(&excluded).expect("i64 set is JSON serializable");
            let blocked = serde_json::to_string(&blocked).expect("string set is JSON serializable");
            let archives = serde_json::to_string(&archives).expect("string set is JSON serializable");
            let mut statement = conn.prepare(
                "WITH RECURSIVE edges(src,dst) AS MATERIALIZED (
                    SELECT source_session_id,target_session_id FROM wake_trigger WHERE state='active'
                      AND kind='session' AND next_fire_at_ms IS NULL AND source_session_id IS NOT NULL
                      AND on_events IN ('done','done,ask') AND id NOT IN (SELECT value FROM json_each(?2))
                      AND source_session_id NOT IN (SELECT value FROM json_each(?3))
                      AND source_session_id NOT IN (SELECT value FROM json_each(?4))
                      AND target_session_id NOT IN (SELECT value FROM json_each(?4))
                 ), reach(sid) AS MATERIALIZED (
                    VALUES (?1) UNION SELECT e.src FROM reach r JOIN edges e ON e.dst=r.sid LIMIT ?5
                 ) SELECT r.sid,e.src FROM reach r LEFT JOIN edges e ON e.dst=r.sid LIMIT ?6",
            )?;
            let mut rows = statement.query(params![source, excluded, blocked, archives,
                MAX_REVERSE_NODES as i64 + 2, MAX_REACH_EDGES + 1])?;
            let mut reachable = HashSet::new();
            let mut forward = HashMap::<String, Vec<String>>::new();
            for count in 0..=MAX_REACH_EDGES {
                let Some(row) = rows.next()? else { break };
                let target: String = row.get(0)?;
                reachable.insert(target.clone());
                if count == MAX_REACH_EDGES || reachable.len() > MAX_REVERSE_NODES + 1 {
                    return Ok(None);
                }
                if let Some(node) = row.get::<_, Option<String>>(1)? {
                    forward.entry(node).or_default().push(target);
                }
            }
            let mut cyclic = HashSet::from([source.clone()]);
            let mut stack = forward.remove(&source).unwrap_or_default();
            while let Some(sid) = stack.pop() {
                if cyclic.insert(sid.clone()) {
                    stack.extend(forward.remove(&sid).unwrap_or_default());
                }
            }
            reachable.remove(&source);
            Ok(Some(reachable.into_iter().map(|sid| {
                let in_cycle = cyclic.contains(&sid);
                (sid, in_cycle)
            }).collect()))
        }, cancel).await?.ok_or_else(|| GatewayError::new(ErrorKind::Overloaded, "wake done graph exceeds capacity"))
    }

    pub(super) async fn timer_batch(
        &self,
        excluded: HashSet<i64>,
        archives: HashSet<String>,
        cancel: &CancellationToken,
    ) -> Result<Vec<(i64, i64, String)>> {
        self.execute(move |conn| {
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
        self.execute(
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

    pub(super) async fn active(
        &self,
        id: i64,
        cancel: &CancellationToken,
    ) -> Result<Option<Trigger>> {
        self.execute(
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
            let written = tx.execute(
                "UPDATE wake_trigger SET fire_count=fire_count+1, last_fire_at_ms=?2,
                 remaining_done=remaining_done-?3,
                 state=CASE WHEN state='active' AND remaining_done-?3<=0 THEN 'done' ELSE state END,
                 next_fire_at_ms=CASE WHEN state='active' AND (remaining_done IS NULL OR remaining_done-?3>0)
                    THEN ?4 ELSE NULL END WHERE id=?1", params![id, ms, charge, next],
            )?;
            if written != 1 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            Ok(())
        }).await
    }

    pub(super) async fn failed(&self, id: i64, reason: String) -> Result<()> {
        let reason: String = reason.chars().take(MAX_ERROR_CHARS).collect();
        self.write(move |tx| {
            tx.execute(
                "UPDATE wake_trigger SET state='failed', last_error=?2, next_fire_at_ms=NULL
                WHERE id=?1 AND state='active'",
                params![id, reason],
            )?;
            Ok(())
        })
        .await
    }

    pub(super) async fn reschedule(&self, id: i64, next: i64) -> Result<()> {
        self.write(move |tx| {
            tx.execute(
                "UPDATE wake_trigger SET next_fire_at_ms=?2 WHERE id=?1 AND state='active'",
                params![id, next],
            )?;
            Ok(())
        })
        .await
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
            tx.execute(
                "UPDATE wake_trigger SET state='failed', last_error=?3, next_fire_at_ms=NULL
                 WHERE source_session_id=?1 AND kind='session' AND state='active' AND on_events IN (?2,'done,ask')
                   AND id NOT IN (SELECT value FROM json_each(?4))",
                params![source, kind.text(), reason, excluded],
            )
        }).await
    }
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

fn verified_archive(
    conn: &Connection,
    sid: &str,
    generation: &str,
    through: i64,
) -> rusqlite::Result<VerifiedArchive> {
    if archive_table_exists(conn, COMPLETED_ARCHIVE_TABLE)? {
        let completed = conn.query_row(
            "SELECT session_id, through_id, canceled FROM wake_archive_completed WHERE operation=?1",
            [generation],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
        ).optional()?;
        if let Some((owner, cutoff, count)) = completed {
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
    }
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
    Ok(VerifiedArchive::Missing)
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

fn closes_cycle(conn: &Connection, source: &str, target: &str) -> rusqlite::Result<bool> {
    conn.prepare(
        "WITH RECURSIVE reach(sid) AS (
           VALUES (?1)
           UNION
           SELECT w.target_session_id FROM reach r CROSS JOIN wake_trigger w ON w.source_session_id=r.sid
           WHERE w.state='active' AND w.kind='session'
         ) SELECT 1 FROM reach WHERE sid=?2 LIMIT 1",
    )?.exists(params![target, source])
}
