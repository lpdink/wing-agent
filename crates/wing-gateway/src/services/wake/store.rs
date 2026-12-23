use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result, storage::Database};

use super::{SignalKind, unavailable};

const BATCH: i64 = 32;
const MAX_REVERSE_NODES: usize = 4096;
const MAX_DONE_EDGES: usize = 16_384;
const MAX_LIST_ROWS: usize = 4096;
const MAX_LIST_BYTES: usize = 8 * 1024 * 1024;
const MAX_ERROR_CHARS: usize = 500;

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
        self.execute(
            |conn| {
                conn.prepare("SELECT id FROM wake_trigger LIMIT 1")?
                    .exists([])?;
                Ok(())
            },
            cancel,
        )
        .await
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

    pub(super) async fn list(&self, all: bool, cancel: &CancellationToken) -> Result<Vec<Trigger>> {
        self.execute(
            move |conn| {
                let sql = if all {
                    "SELECT * FROM wake_trigger ORDER BY id DESC LIMIT ?1"
                } else {
                    "SELECT * FROM wake_trigger WHERE state='active' ORDER BY id DESC LIMIT ?1"
                };
                let mut statement = conn.prepare(sql)?;
                let mut rows = statement.query([MAX_LIST_ROWS as i64 + 1])?;
                let mut list = Vec::new();
                let mut bytes = 0;
                while let Some(row) = rows.next()? {
                    let trigger = Trigger::read(row)?;
                    bytes += 512
                        + trigger.target.len()
                        + trigger.events.len()
                        + trigger.state.len()
                        + [
                            &trigger.prompt,
                            &trigger.spec,
                            &trigger.source,
                            &trigger.last_error,
                        ]
                        .into_iter()
                        .flatten()
                        .map(String::len)
                        .sum::<usize>();
                    if bytes > MAX_LIST_BYTES || list.len() == MAX_LIST_ROWS {
                        return Ok(None);
                    }
                    list.push(trigger);
                }
                Ok(Some(list))
            },
            cancel,
        )
        .await?
        .ok_or_else(|| GatewayError::new(ErrorKind::Overloaded, "wake list exceeds capacity"))
    }

    pub(super) async fn cancel(&self, id: i64) -> Result<Option<bool>> {
        self.write(move |tx| {
            let state = tx
                .query_row("SELECT state FROM wake_trigger WHERE id=?1", [id], |row| {
                    row.get::<_, String>(0)
                })
                .optional()?;
            if state.as_deref() == Some("active") {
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

    pub(super) async fn archive(&self, sid: String) -> Result<usize> {
        self.write(move |tx| {
            tx.execute(
            "UPDATE wake_trigger SET state='canceled', next_fire_at_ms=NULL WHERE state='active'
             AND (source_session_id=?1 OR target_session_id=?1)", [sid],
        )
        })
        .await
    }

    pub(super) async fn fence(
        &self,
        source: String,
        kind: SignalKind,
        cancel: &CancellationToken,
    ) -> Result<Option<i64>> {
        self.execute(
            move |conn| {
                conn.query_row(
                    "SELECT max(id) FROM wake_trigger WHERE source_session_id=?1 AND state='active'
             AND kind='session' AND on_events IN (?2,'done,ask')",
                    params![source, kind.text()],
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
    ) -> Result<Vec<String>> {
        self.execute(move |conn| {
            let mut statement = conn.prepare(
                "SELECT id,source_session_id,target_session_id FROM wake_trigger WHERE state='active'
                 AND next_fire_at_ms IS NULL AND kind='session' AND source_session_id IS NOT NULL
                 AND on_events IN ('done','done,ask') LIMIT ?1",
            )?;
            let mut rows = statement.query([MAX_DONE_EDGES as i64 + 1])?;
            let mut callers = HashMap::<String, Vec<String>>::new();
            for read in 0..=MAX_DONE_EDGES {
                let Some(row) = rows.next()? else { break };
                if read == MAX_DONE_EDGES {
                    return Ok(None);
                }
                let id = row.get(0)?;
                let source: String = row.get(1)?;
                let target: String = row.get(2)?;
                if !(excluded.contains(&id) || blocked.contains(&source)
                    || archives.contains(&source) || archives.contains(&target)) {
                    callers.entry(target).or_default().push(source);
                }
            }
            let mut stack = callers.remove(&source).unwrap_or_default();
            let mut visited = HashSet::from([source]);
            let mut reachable = Vec::new();
            while let Some(sid) = stack.pop() {
                if visited.insert(sid.clone()) {
                    if reachable.len() == MAX_REVERSE_NODES {
                        return Ok(None);
                    }
                    stack.extend(callers.remove(&sid).unwrap_or_default());
                    reachable.push(sid);
                }
            }
            Ok(Some(reachable))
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
    ) -> Result<usize> {
        self.write(move |tx| tx.execute(
            "UPDATE wake_trigger SET state='failed', last_error=?3, next_fire_at_ms=NULL
             WHERE source_session_id=?1 AND kind='session' AND state='active' AND on_events IN (?2,'done,ask')",
            params![source, kind.text(), reason],
        )).await
    }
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
