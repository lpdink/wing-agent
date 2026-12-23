use std::{collections::HashMap, time::Instant};

use chrono::{Datelike, Days, Local, NaiveDate};
use rusqlite::{OptionalExtension, Row, TransactionBehavior, params_from_iter, types::Value};
use serde::{Serialize, Serializer, ser::SerializeSeq};
use serde_json::Value as JsonValue;

use crate::boundary::{CancellationToken, Document, ErrorKind, GatewayError, Result};

use super::{rollup, sql};

const GROUPS: &str = "day, model, session, tool, workspace, agent, origin";
const WINDOW_DAYS: u64 = 84;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Day,
    Model,
    Session,
    Tool,
    Workspace,
    Agent,
    Origin,
}

impl Group {
    fn name(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Model => "model",
            Self::Session => "session",
            Self::Tool => "tool",
            Self::Workspace => "workspace",
            Self::Agent => "agent",
            Self::Origin => "origin",
        }
    }
}

pub(super) struct Request {
    since: Option<NaiveDate>,
    all: bool,
    until: NaiveDate,
    group: Group,
    session_id: Option<String>,
    tree: bool,
    limit: usize,
}

pub(super) enum QueryError {
    Semantic(GatewayError),
    Shape(String),
}

impl Request {
    pub fn parse(raw: Option<String>) -> std::result::Result<Self, QueryError> {
        use QueryError::{Semantic, Shape};
        let mut params: HashMap<_, _> =
            url::form_urlencoded::parse(raw.as_deref().unwrap_or_default().as_bytes())
                .into_owned()
                .collect();
        let tree = params
            .remove("tree")
            .map_or(Ok(false), |raw| parse_tree(&raw));
        let limit = params
            .remove("limit")
            .map_or(Ok(20), |raw| parse_limit(&raw));
        let (tree, limit) = match (tree, limit) {
            (Ok(tree), Ok(limit)) => (tree, limit),
            (Err(first), Err(second)) => return Err(Shape(format!("{first}; {second}"))),
            (Err(error), _) | (_, Err(error)) => return Err(Shape(error.into())),
        };
        let group = match params.get("group_by").map(String::as_str).unwrap_or("day") {
            "day" => Group::Day,
            "model" => Group::Model,
            "session" => Group::Session,
            "tool" => Group::Tool,
            "workspace" => Group::Workspace,
            "agent" => Group::Agent,
            "origin" => Group::Origin,
            other => {
                return Err(Semantic(invalid(format!(
                    "unknown group_by: {}; available: {GROUPS}",
                    repr(other)
                ))));
            }
        };
        let session_id = params.remove("session_id");
        if tree && session_id.is_none() {
            return Err(Semantic(invalid("tree requires session_id")));
        }
        if let Some(id) = &session_id {
            validate_id(id).map_err(Semantic)?;
        }
        let until = params
            .get("until")
            .map_or_else(
                || Ok(Local::now().date_naive()),
                |raw| parse_day(raw, "until"),
            )
            .map_err(Semantic)?;
        let (since, all) = match params.get("since") {
            Some(raw) if raw.trim().eq_ignore_ascii_case("all") => (None, true),
            Some(raw) => (Some(parse_day(raw, "since").map_err(Semantic)?), false),
            None => (
                Some(
                    until
                        .checked_sub_days(Days::new(WINDOW_DAYS))
                        .filter(|date| date.year() >= 1)
                        .ok_or_else(|| {
                            Semantic(invalid("usage date is outside the supported calendar"))
                        })?,
                ),
                false,
            ),
        };
        if let Some(start) = since {
            check_window(start, until).map_err(Semantic)?;
        }
        Ok(Self {
            since,
            all,
            until,
            group,
            session_id,
            tree,
            limit,
        })
    }
}

fn parse_tree(raw: &str) -> std::result::Result<bool, &'static str> {
    match raw.to_ascii_lowercase().as_str() {
        "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
        "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
        _ => Err("Input should be a valid boolean, unable to interpret input"),
    }
}

fn parse_limit(raw: &str) -> std::result::Result<usize, &'static str> {
    let trimmed = raw.trim();
    let integer = match trimmed.split_once('.') {
        Some((integer, zeros)) if !zeros.is_empty() && zeros.bytes().all(|byte| byte == b'0') => {
            integer
        }
        _ => trimmed,
    };
    let limit = integer
        .parse::<i64>()
        .map_err(|_| "Input should be a valid integer, unable to parse string as an integer")?;
    match limit {
        ..=0 => Err("Input should be greater than or equal to 1"),
        1..=200 => Ok(limit as usize),
        _ => Err("Input should be less than or equal to 200"),
    }
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 128
        || id.starts_with('.')
        || id.contains(['/', '\\'])
        || id.contains("..")
        || id.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(invalid(format!(
            "invalid session id: {} (expect non-empty UTF-8 encodable id, ≤ 128 bytes, no path separator / '..' / control char / leading '.')",
            repr(id)
        )));
    }
    Ok(())
}

fn repr(raw: &str) -> String {
    let quote = if raw.contains('\'') && !raw.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = String::with_capacity(raw.len() + 2);
    result.push(quote);
    for ch in raw.chars() {
        match ch {
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\\' => result.push_str("\\\\"),
            ch if ch == quote => {
                result.push('\\');
                result.push(ch);
            }
            ch if ch.is_ascii_control() => {
                use std::fmt::Write;
                let _ = write!(result, "\\x{:02x}", ch as u32);
            }
            ch => result.push(ch),
        }
    }
    result.push(quote);
    result
}

fn invalid(detail: impl Into<String>) -> GatewayError {
    GatewayError::new(ErrorKind::InvalidInput, detail)
}

fn parse_day(value: &str, field: &str) -> Result<NaiveDate> {
    let trimmed = value.trim();
    if trimmed.as_bytes().get(4) == Some(&b'-')
        && let Ok(day) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        && (1..=9999).contains(&day.year())
    {
        return Ok(day);
    }
    Err(invalid(format!(
        "invalid {field}: {} (expect YYYY-MM-DD)",
        repr(value)
    )))
}

fn check_window(since: NaiveDate, until: NaiveDate) -> Result<()> {
    if since > until {
        return Err(invalid(format!("since ({since}) is after until ({until})")));
    }
    Ok(())
}

#[derive(Default, Serialize)]
struct Measures {
    sessions: i64,
    user_messages: i64,
    human_messages: i64,
    llm_calls: i64,
    tool_calls: i64,
    tool_errors: i64,
    prompt_tokens: i64,
    completion_tokens: i64,
    cached_tokens: i64,
    llm_time_ms: i64,
    tool_time_ms: i64,
}

const FULL: &str = "COUNT(DISTINCT NULLIF(f.session_id, '')) AS sessions,
    COALESCE(SUM(f.user_messages), 0) AS user_messages,
    COALESCE(SUM(f.human_messages), 0) AS human_messages,
    COALESCE(SUM(f.llm_calls), 0) AS llm_calls, COALESCE(SUM(f.tool_calls), 0) AS tool_calls,
    COALESCE(SUM(f.tool_errors), 0) AS tool_errors, COALESCE(SUM(f.prompt_tokens), 0) AS prompt_tokens,
    COALESCE(SUM(f.completion_tokens), 0) AS completion_tokens, COALESCE(SUM(f.cached_tokens), 0) AS cached_tokens,
    COALESCE(SUM(f.llm_time_ms), 0) AS llm_time_ms, COALESCE(SUM(f.tool_time_ms), 0) AS tool_time_ms";
const SESSION_SUMS: &str = "SUM(f.sessions), SUM(CAST(f.user_messages AS INTEGER)),
    SUM(CAST(f.human_messages AS INTEGER)), SUM(CAST(f.llm_calls AS INTEGER)), SUM(CAST(f.tool_calls AS INTEGER)),
    SUM(CAST(f.tool_errors AS INTEGER)), SUM(CAST(f.prompt_tokens AS INTEGER)),
    SUM(CAST(f.completion_tokens AS INTEGER)), SUM(CAST(f.cached_tokens AS INTEGER)),
    SUM(CAST(f.llm_time_ms AS INTEGER)), SUM(CAST(f.tool_time_ms AS INTEGER))";
const LLM: &str = "COUNT(DISTINCT NULLIF(f.session_id, '')), 0, 0, SUM(f.llm_calls), 0, 0,
    SUM(f.prompt_tokens), SUM(f.completion_tokens), SUM(f.cached_tokens), SUM(f.llm_time_ms), 0";
const TOOL: &str =
    "COUNT(DISTINCT NULLIF(f.session_id, '')), 0, 0, 0, SUM(f.tool_calls), SUM(f.tool_errors),
    0, 0, 0, 0, SUM(f.tool_time_ms)";

#[derive(Debug, thiserror::Error)]
#[error("usage aggregate exceeds the signed 64-bit range")]
struct AggregateOverflow;

fn aggregate_error(error: rusqlite::Error) -> GatewayError {
    let overflow = match &error {
        rusqlite::Error::SqliteFailure(_, Some(message)) => message == "integer overflow",
        rusqlite::Error::FromSqlConversionFailure(_, _, cause) => cause.is::<AggregateOverflow>(),
        _ => false,
    };
    if overflow {
        return GatewayError::new(ErrorKind::Unavailable, AggregateOverflow.to_string());
    }
    sql(error)
}

impl Measures {
    fn from_row(row: &Row<'_>, offset: usize) -> rusqlite::Result<Self> {
        fn count(row: &Row<'_>, index: usize) -> rusqlite::Result<i64> {
            use rusqlite::types::ValueRef;
            const MIN: f64 = i64::MIN as f64;
            Ok(match row.get_ref(index)? {
                ValueRef::Integer(value) => value,
                ValueRef::Real(value) if (MIN..-MIN).contains(&value) => value as i64,
                ValueRef::Real(_) => {
                    return Err(rusqlite::Error::FromSqlConversionFailure(
                        index,
                        rusqlite::types::Type::Real,
                        Box::new(AggregateOverflow),
                    ));
                }
                _ => 0,
            })
        }
        Ok(Self {
            sessions: count(row, offset)?,
            user_messages: count(row, offset + 1)?,
            human_messages: count(row, offset + 2)?,
            llm_calls: count(row, offset + 3)?,
            tool_calls: count(row, offset + 4)?,
            tool_errors: count(row, offset + 5)?,
            prompt_tokens: count(row, offset + 6)?,
            completion_tokens: count(row, offset + 7)?,
            cached_tokens: count(row, offset + 8)?,
            llm_time_ms: count(row, offset + 9)?,
            tool_time_ms: count(row, offset + 10)?,
        })
    }
}

#[derive(Serialize)]
struct Bucket {
    key: String,
    label: Option<String>,
    parent_session_id: Option<String>,
    #[serde(flatten)]
    measures: Measures,
}

impl Bucket {
    fn empty(key: String) -> Self {
        Self {
            key,
            label: None,
            parent_session_id: None,
            measures: Measures::default(),
        }
    }
}

#[derive(Serialize)]
struct Range {
    since: NaiveDate,
    until: NaiveDate,
    data_since: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Report {
    range: Range,
    group_by: &'static str,
    totals: Measures,
    rows: Rows,
    truncated: bool,
    #[serde(skip)]
    pub(super) cold: bool,
}

struct Rows {
    days: Option<(NaiveDate, NaiveDate)>,
    observed: Vec<Bucket>,
}

impl Rows {
    fn new(group: Group, since: NaiveDate, until: NaiveDate, observed: Vec<Bucket>) -> Self {
        Self {
            days: (group == Group::Day).then_some((since, until)),
            observed,
        }
    }
}

impl Serialize for Rows {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let Some((since, until)) = self.days else {
            return self.observed.serialize(serializer);
        };
        let len = ((until - since).num_days() + 1) as usize;
        let mut sequence = serializer.serialize_seq(Some(len))?;
        let mut observed = self.observed.iter().peekable();
        for day in since.iter_days().take(len) {
            let key = day.to_string();
            while observed.next_if(|row| row.key < key).is_some() {}
            if let Some(row) = observed.next_if(|row| row.key == key) {
                sequence.serialize_element(row)?;
            } else {
                sequence.serialize_element(&Bucket::empty(key))?;
            }
        }
        sequence.end()
    }
}

impl Report {
    pub(super) fn needs_streaming(&self) -> bool {
        self.rows
            .days
            .is_some_and(|(since, until)| (until - since).num_days() >= 1024)
    }
}

pub(super) fn empty(request: Request) -> Report {
    let since = request.since.unwrap_or(request.until);
    let rows = match request.group {
        Group::Session => request.session_id.into_iter().map(Bucket::empty).collect(),
        Group::Origin => ["me", "agents"].map(|key| Bucket::empty(key.into())).into(),
        _ => Vec::new(),
    };
    Report {
        range: Range {
            since,
            until: request.until,
            data_since: None,
        },
        group_by: request.group.name(),
        totals: Measures::default(),
        rows: Rows::new(request.group, since, request.until, rows),
        truncated: false,
        cold: false,
    }
}

const SCOPE_EXISTS: &str = "SELECT 1 FROM (
    SELECT 1 FROM session_catalog WHERE session_id = ?1 UNION ALL
    SELECT 1 FROM audit_llm_call WHERE session_id = ?1 UNION ALL
    SELECT 1 FROM audit_tool_call WHERE session_id = ?1 UNION ALL
    SELECT 1 FROM audit_user_message WHERE session_id = ?1
) LIMIT 1";
const AUDIT_EARLIEST: &str = "SELECT MIN(day) FROM (
    SELECT (SELECT substr(ts, 1, 10) FROM audit_llm_call ORDER BY ts_ms LIMIT 1) AS day UNION ALL
    SELECT (SELECT substr(ts, 1, 10) FROM audit_tool_call ORDER BY ts_ms LIMIT 1) UNION ALL
    SELECT (SELECT substr(ts, 1, 10) FROM audit_user_message WHERE tool_call_id IS NULL ORDER BY ts_ms LIMIT 1)
)";

pub(super) fn read_until<T>(
    conn: &mut rusqlite::Connection,
    cancel: CancellationToken,
    deadline: Instant,
    read: impl FnOnce(&mut rusqlite::Connection) -> Result<T>,
) -> Result<T> {
    super::cancelled(&cancel)?;
    if Instant::now() >= deadline {
        return Err(read_timeout());
    }
    let token = cancel.clone();
    conn.progress_handler(
        1024,
        Some(move || token.is_cancelled() || Instant::now() >= deadline),
    )
    .map_err(sql)?;
    struct Handler<'a>(&'a mut rusqlite::Connection);
    impl Drop for Handler<'_> {
        fn drop(&mut self) {
            if let Err(error) = self.0.progress_handler(0, None::<fn() -> bool>) {
                tracing::error!(%error, "could not clear SQLite usage progress handler");
            }
        }
    }
    let active = Handler(conn);
    let result = read(active.0);
    drop(active);
    super::cancelled(&cancel)?;
    if Instant::now() >= deadline {
        return Err(read_timeout());
    }
    result
}

pub(super) fn read_timeout() -> GatewayError {
    GatewayError::new(ErrorKind::TimedOut, "usage query timed out")
}

pub(super) fn report(
    conn: &mut rusqlite::Connection,
    request: Request,
    config: &Document,
) -> Result<Report> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(sql)?;
    let built = rollup::built(&tx).map_err(sql)?;
    let earliest = if built {
        "SELECT CASE WHEN typeof(day) = 'text' THEN day END FROM (SELECT MIN(day) AS day FROM usage_rollup)"
    } else {
        AUDIT_EARLIEST
    };
    let data_since: Option<String> = tx.query_row(earliest, [], |row| row.get(0)).map_err(sql)?;
    let since = if request.all {
        data_since
            .as_deref()
            .map(|day| parse_day(day, "since"))
            .transpose()?
            .unwrap_or(request.until)
            .min(request.until)
    } else {
        request.since.unwrap_or(request.until)
    };
    check_window(since, request.until)?;
    if let Some(id) = &request.session_id
        && tx
            .query_row(SCOPE_EXISTS, [id], |_| Ok(()))
            .optional()
            .map_err(sql)?
            .is_none()
    {
        return Err(GatewayError::new(
            ErrorKind::NotFound,
            format!("session not found: {}", repr(id)),
        ));
    }
    let scope = match (&request.session_id, request.tree) {
        (Some(_), true) => "AND session_id IN (WITH RECURSIVE tree(sid) AS (
            SELECT ?3 UNION SELECT c.session_id FROM session_catalog c JOIN tree ON c.parent_session_id = tree.sid
        ) SELECT sid FROM tree)",
        (Some(_), false) => "AND session_id = ?3",
        (None, _) => "",
    };
    let source = rollup::source_sql(built, scope);
    let epoch = |date: NaiveDate| {
        date.and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
    };
    const DAY_MS: i64 = 86_400_000;
    let params = [
        Value::Text(since.to_string()),
        Value::Text(request.until.to_string()),
        request.session_id.clone().map_or(Value::Null, Value::Text),
        Value::Integer(epoch(since) - 2 * DAY_MS),
        Value::Integer(epoch(request.until) + 3 * DAY_MS),
        Value::Integer(request.limit as i64 + 1),
    ];
    let total_sql = format!("WITH facts AS ({source}) SELECT {FULL} FROM facts f");
    let mut statement = tx.prepare(&total_sql).map_err(sql)?;
    let totals = statement
        .query_row(
            params_from_iter(&params[..statement.parameter_count()]),
            |row| Measures::from_row(row, 0),
        )
        .map_err(aggregate_error)?;
    drop(statement);
    let (mut rows, truncated) = buckets(&tx, &source, &params, &request, config)?;
    tx.commit().map_err(sql)?;
    if request.group == Group::Origin {
        let mut by_origin: HashMap<_, _> =
            rows.into_iter().map(|row| (row.key.clone(), row)).collect();
        rows = ["me", "agents"]
            .into_iter()
            .map(|key| {
                by_origin
                    .remove(key)
                    .unwrap_or_else(|| Bucket::empty(key.into()))
            })
            .collect();
    }
    Ok(Report {
        range: Range {
            since,
            until: request.until,
            data_since,
        },
        group_by: request.group.name(),
        totals,
        rows: Rows::new(request.group, since, request.until, rows),
        truncated,
        cold: !built,
    })
}

fn buckets(
    conn: &rusqlite::Connection,
    source: &str,
    params: &[Value],
    request: &Request,
    config: &Document,
) -> Result<(Vec<Bucket>, bool)> {
    let catalog = "LEFT JOIN session_catalog c ON c.session_id = f.session_id";
    let (key, extra, join, filter, group, measures) = match request.group {
        Group::Day => ("f.day", "NULL", "", "", "key", FULL),
        Group::Model => (
            "CASE WHEN typeof(f.provider) = 'text' THEN f.provider ELSE '' END",
            "f.model",
            "",
            "WHERE f.llm_calls > 0 AND typeof(f.model) = 'text'",
            "f.provider, f.model",
            LLM,
        ),
        Group::Tool => (
            "f.tool_name",
            "NULL",
            "",
            "WHERE f.tool_calls > 0 AND typeof(f.tool_name) = 'text'",
            "key",
            TOOL,
        ),
        Group::Session => (
            "f.session_id",
            "CASE WHEN typeof(c.parent_session_id) = 'text' THEN c.parent_session_id END",
            catalog,
            "WHERE typeof(f.session_id) = 'text' AND f.session_id <> ''",
            "key",
            FULL,
        ),
        Group::Workspace => (
            "CASE WHEN typeof(c.workspace) = 'text' THEN c.workspace ELSE '' END",
            "NULL",
            catalog,
            "WHERE typeof(f.session_id) = 'text' AND f.session_id <> ''",
            "key",
            SESSION_SUMS,
        ),
        Group::Agent => (
            "CASE WHEN typeof(c.template_name) = 'text' THEN c.template_name ELSE '' END",
            "NULL",
            catalog,
            "WHERE typeof(f.session_id) = 'text' AND f.session_id <> ''",
            "key",
            SESSION_SUMS,
        ),
        Group::Origin => (
            "CASE WHEN typeof(c.parent_session_id) = 'text' THEN 'agents' ELSE 'me' END",
            "NULL",
            catalog,
            "WHERE typeof(f.session_id) = 'text' AND f.session_id <> ''",
            "key",
            SESSION_SUMS,
        ),
    };
    let per_session = matches!(
        request.group,
        Group::Workspace | Group::Agent | Group::Origin
    );
    let aggregate = if per_session {
        format!("SELECT f.session_id, {FULL} FROM facts f GROUP BY f.session_id")
    } else {
        "SELECT * FROM facts".to_owned()
    };
    let projected = format!(
        "WITH facts AS ({source}), input AS ({aggregate})
        SELECT {key} AS key, {extra}, {measures} FROM input f {join}"
    );
    let order = match request.group {
        Group::Day => "ORDER BY key",
        Group::Origin => "",
        Group::Tool => "ORDER BY SUM(f.tool_calls) DESC, key LIMIT ?6",
        Group::Model => {
            "ORDER BY CAST(SUM(f.prompt_tokens) AS INTEGER) + CAST(SUM(f.completion_tokens) AS INTEGER) DESC, (key || '/' || f.model) LIMIT ?6"
        }
        Group::Workspace | Group::Agent => {
            "ORDER BY SUM(CAST(f.prompt_tokens AS INTEGER)) + SUM(CAST(f.completion_tokens AS INTEGER)) DESC, key LIMIT ?6"
        }
        Group::Session => {
            "ORDER BY CAST(SUM(f.prompt_tokens) AS INTEGER) + CAST(SUM(f.completion_tokens) AS INTEGER) DESC, key LIMIT ?6"
        }
    };
    let row = |row: &Row<'_>| {
        let key: String = row.get(0)?;
        let extra: Option<String> = row.get(1)?;
        let measures = Measures::from_row(row, 2)?;
        Ok(match request.group {
            Group::Model => {
                let model = extra.as_deref().unwrap_or_default();
                let label = model_spec(config, &key, model, false)
                    .and_then(|m| m.get("display_name"))
                    .and_then(JsonValue::as_str)
                    .filter(|name| !name.trim().is_empty())
                    .map(str::to_owned);
                Bucket {
                    key: format!("{key}/{model}"),
                    label,
                    parent_session_id: None,
                    measures,
                }
            }
            Group::Session => Bucket {
                key,
                label: None,
                parent_session_id: extra,
                measures,
            },
            _ => Bucket {
                key,
                label: None,
                parent_session_id: None,
                measures,
            },
        })
    };
    let mut statement = conn
        .prepare(&format!("{projected} {filter} GROUP BY {group} {order}"))
        .map_err(sql)?;
    let mut result = statement
        .query_map(
            params_from_iter(&params[..statement.parameter_count()]),
            row,
        )
        .map_err(sql)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(aggregate_error)?;
    let truncated =
        !matches!(request.group, Group::Day | Group::Origin) && result.len() > request.limit;
    if truncated {
        result.truncate(request.limit);
    }
    if request.group == Group::Session
        && let Some(id) = &request.session_id
        && result.iter().all(|row| row.key != *id)
    {
        let mut statement = conn
            .prepare(&format!("{projected} WHERE f.session_id = ?3 GROUP BY key"))
            .map_err(sql)?;
        let anchor = statement
            .query_row(
                params_from_iter(&params[..statement.parameter_count()]),
                row,
            )
            .optional()
            .map_err(sql)?
            .unwrap_or_else(|| Bucket::empty(id.clone()));
        result.push(anchor);
    }
    Ok((result, truncated))
}

pub(super) fn provider_spec<'a>(config: &'a Document, provider: &str) -> Option<&'a JsonValue> {
    config
        .get("providers")?
        .as_array()?
        .iter()
        .find(|entry| entry["name"].as_str() == Some(provider))
}

pub(super) fn model_spec<'a>(
    config: &'a Document,
    provider: &str,
    model: &str,
    accept_id: bool,
) -> Option<&'a JsonValue> {
    provider_spec(config, provider)?
        .get("models")?
        .as_array()?
        .iter()
        .find(|entry| {
            entry["name"].as_str() == Some(model)
                || (accept_id && entry["id"].as_str() == Some(model))
        })
}
