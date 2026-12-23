use std::{collections::VecDeque, sync::Arc};

use indexmap::IndexMap;
use serde_json::Value;

use crate::boundary::{Document, ErrorKind, GatewayError, Result, storage::HistoryLine};

use super::{Counts, Point};
use crate::services::memory::{analyzer::space, request::CONTENT_LIMIT};

const MAX_TOOL_ROWS: usize = 4096;
const MAX_TOOL_CHARS: usize = 32 * 1024 * 1024;

fn too_large() -> GatewayError {
    GatewayError::new(
        ErrorKind::HistoryTooLarge,
        "tool group exceeds trace capacity",
    )
}

fn text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.trim_matches(space).is_empty() && !text.contains('\0'))
}

fn truth(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64() != Some(0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}

fn invalid_body(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(raw)) => !raw.trim_matches(space).is_empty() && text(value).is_none(),
        _ => true,
    }
}

#[derive(Default)]
pub(super) struct Attribution {
    pub model: Option<String>,
    pub workspace: Option<String>,
}

pub(super) struct Evidence {
    pub uuid: Arc<str>,
    pub timestamp: Option<Arc<str>>,
    pub attribution: Arc<Attribution>,
    title: String,
    body: String,
    start: usize,
    segment: i64,
    split: bool,
}

impl Evidence {
    fn new(
        uuid: &str,
        title: String,
        body: String,
        row: &Document,
        attribution: Arc<Attribution>,
    ) -> Self {
        let room = CONTENT_LIMIT - title.chars().count() - 1;
        Self {
            uuid: uuid.into(),
            timestamp: row.get("ts").and_then(Value::as_str).map(Arc::from),
            attribution,
            split: body.chars().nth(room).is_some(),
            title,
            body,
            start: 0,
            segment: 1,
        }
    }

    pub fn segment(&self) -> (i64, String, usize) {
        let number = self.segment;
        let mut content = if self.split {
            format!("{} · 第 {number} 段\n", self.title)
        } else {
            format!("{}\n", self.title)
        };
        let rest = &self.body[self.start..];
        let room = CONTENT_LIMIT - content.chars().count();
        let end = rest
            .char_indices()
            .nth(room)
            .map_or(rest.len(), |(end, _)| {
                rest[..end].rfind('\n').map_or(end, |newline| newline + 1)
            });
        content.push_str(&rest[..end]);
        (number, content, end)
    }

    pub fn advance(&mut self, amount: usize) -> bool {
        self.start += amount;
        self.segment += 1;
        self.start == self.body.len()
    }
}

struct Call {
    name: String,
    argument: String,
    seen: bool,
    result: Option<Evidence>,
}

impl Call {
    fn memory(&self) -> bool {
        matches!(self.name.as_str(), "MemoryQuery" | "MemoryWrite")
    }
}

fn argument(name: &str, args: Option<&Value>) -> String {
    let get = |key| text(args.and_then(|args| args.get(key)));
    match name {
        "Bash" => get("command").map_or_else(String::new, |command| format!("$ {command}")),
        "Read" | "ReadImage" | "Write" | "Edit" => {
            get("path").map_or_else(String::new, |path| format!("path: {path}"))
        }
        "Grep" | "Glob" => ["pattern", "path"]
            .into_iter()
            .filter_map(|key| get(key).map(|value| format!("{key}: {value}")))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn block_text(block: &Value, key: &str) -> bool {
    block.get(key).is_none_or(Value::is_string)
}

fn optional_text(block: &Value, key: &str) -> bool {
    block
        .get(key)
        .is_none_or(|value| value.is_null() || value.is_string())
}

fn valid_bool(value: &Value) -> bool {
    value.is_boolean()
        || matches!(value.as_f64(), Some(0.0 | 1.0))
        || value.as_str().is_some_and(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "0" | "1" | "off" | "on" | "f" | "t" | "false" | "true" | "n" | "y" | "no" | "yes"
            )
        })
}

#[derive(Default)]
struct Turn {
    attribution: Arc<Attribution>,
    plain: Option<Evidence>,
    calls: IndexMap<String, Option<Call>>,
    ambiguous: i64,
    rows: usize,
    chars: usize,
    bytes: usize,
    bad: i64,
    unpaired: i64,
}

impl Turn {
    fn parse(row: &Document) -> Result<Option<Self>> {
        let blocks = match row.get("content_blocks") {
            None | Some(Value::Null) => return Ok(Some(Self::default())),
            Some(Value::Array(blocks)) => blocks,
            _ => return Ok(None),
        };
        let mut turn = Self::default();
        let mut body = String::new();
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let Some(text) = block.get("text").and_then(Value::as_str) else {
                        return Ok(None);
                    };
                    body.push_str(text);
                }
                Some("thinking")
                    if block_text(block, "thinking")
                        && optional_text(block, "signature")
                        && block.get("redacted").is_none_or(valid_bool) => {}
                Some("tool_use")
                    if block.get("input").is_none_or(Value::is_object)
                        && optional_text(block, "input_error") =>
                {
                    let (Some(id), Some(name)) = (
                        block.get("id").and_then(Value::as_str),
                        block.get("name").and_then(Value::as_str),
                    ) else {
                        return Ok(None);
                    };
                    match turn.calls.entry(id.to_owned()) {
                        indexmap::map::Entry::Occupied(mut existing) => {
                            turn.ambiguous += 1 + i64::from(existing.get().is_some());
                            existing.insert(None);
                        }
                        indexmap::map::Entry::Vacant(entry) => {
                            if text(block.get("id")).is_some() && text(block.get("name")).is_some()
                            {
                                entry.insert(Some(Call {
                                    name: name.to_owned(),
                                    argument: argument(name, block.get("input")),
                                    seen: false,
                                    result: None,
                                }));
                            } else {
                                turn.ambiguous += 1;
                                entry.insert(None);
                            }
                        }
                    }
                    if turn.calls.len() > MAX_TOOL_ROWS {
                        return Err(too_large());
                    }
                }
                _ => return Ok(None),
            }
        }
        turn.attribution = Arc::new(Attribution {
            model: text(row.get("usage").and_then(|usage| usage.get("model")))
                .or_else(|| text(row.get("model_name")))
                .map(str::to_owned),
            workspace: text(row.get("workspace")).map(str::to_owned),
        });
        let uuid = text(row.get("uuid"));
        if !body.is_empty()
            && (uuid.is_none() || (body.contains('\0') && !body.trim_matches(space).is_empty()))
        {
            turn.bad += 1;
        }
        if let Some(uuid) = uuid
            && !body.trim_matches(space).is_empty()
            && !body.contains('\0')
        {
            turn.plain = Some(Evidence::new(
                uuid,
                "Assistant".into(),
                body,
                row,
                turn.attribution.clone(),
            ));
        }
        Ok(Some(turn))
    }

    fn pending(&self) -> bool {
        self.unpaired < self.ambiguous || self.calls.values().flatten().any(|call| !call.seen)
    }

    fn damaged(&self) -> bool {
        self.pending()
            || self
                .calls
                .values()
                .flatten()
                .any(|call| !call.memory() && call.result.is_none())
    }

    fn add_result(&mut self, row: &Document) -> Result<()> {
        self.rows += 1;
        if self.rows > MAX_TOOL_ROWS {
            return Err(too_large());
        }
        let Some(call) = text(row.get("tool_call_id"))
            .and_then(|id| self.calls.get_mut(id))
            .and_then(Option::as_mut)
        else {
            self.unpaired += 1;
            return Ok(());
        };
        if call.memory() {
            call.seen = true;
            return Ok(());
        }
        if std::mem::replace(&mut call.seen, true) {
            call.result = None;
            self.unpaired += 1;
            return Ok(());
        }
        let Some(uuid) = text(row.get("uuid")).filter(|_| !invalid_body(row.get("content"))) else {
            self.bad += 1;
            return Ok(());
        };
        let mut body = std::mem::take(&mut call.argument);
        if let Some(result) = text(row.get("content")) {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(result);
        }
        self.chars += body.chars().count();
        self.bytes += uuid.len() + row.get("ts").and_then(Value::as_str).map_or(0, str::len);
        if self.chars > MAX_TOOL_CHARS || self.bytes > MAX_TOOL_CHARS {
            return Err(too_large());
        }
        let name = call
            .name
            .split(space)
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let name: String = name.chars().take(120).collect();
        let status = match row.get("tool_success").and_then(Value::as_bool) {
            Some(true) => "成功",
            Some(false) => "失败",
            None => "未知",
        };
        call.result = Some(Evidence::new(
            uuid,
            format!("{name} · {status}"),
            body,
            row,
            self.attribution.clone(),
        ));
        Ok(())
    }

    fn finish(self, output: &mut Output, broken: bool) {
        if let Some(plain) = self.plain {
            output.push(plain);
        }
        output.counts.bad += self.bad;
        output.counts.unmatched += self.unpaired + self.ambiguous;
        for call in self
            .calls
            .into_values()
            .flatten()
            .filter(|call| !call.memory())
        {
            match call.result.filter(|_| !broken) {
                Some(result) => output.push(result),
                None => output.counts.unmatched += 1,
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Output {
    pub evidence: VecDeque<Evidence>,
    pub counts: Counts,
}

impl Output {
    fn push(&mut self, evidence: Evidence) {
        self.counts.model_known += i64::from(evidence.attribution.model.is_some());
        self.counts.model_total += i64::from(evidence.title != "User");
        self.counts.workspace_known += i64::from(evidence.attribution.workspace.is_some());
        self.counts.workspace_total += 1;
        self.evidence.push_back(evidence);
    }
}

pub(super) struct Projection {
    pub point: Point,
    last: Point,
    turn: Option<Turn>,
}

impl Projection {
    pub fn new(point: Point) -> Self {
        Self {
            last: point.clone(),
            point,
            turn: None,
        }
    }

    pub fn pending(&self) -> bool {
        self.turn.as_ref().is_some_and(Turn::pending)
    }

    pub fn consume(&mut self, line: HistoryLine, output: &mut Output) -> Result<()> {
        let point = Point {
            offset: line.end,
            prefix: Some(line.prefix),
        };
        if !line.blank {
            let record = line.record.as_ref();
            let role = record
                .filter(|record| {
                    record.get("uuid").is_none_or(|uuid| {
                        uuid.is_null() || Some(uuid) != record.get("usage_boundary_uuid")
                    })
                })
                .and_then(|record| record.get("role"))
                .and_then(Value::as_str);
            if role != Some("tool") {
                self.finish(output, record.is_none(), false);
            }
            self.last = point;
            match (role, record) {
                (_, None) => output.counts.bad += 1,
                (Some("assistant"), Some(row)) => match Turn::parse(row)? {
                    None => output.counts.bad += 1,
                    Some(turn) => {
                        self.turn = Some(turn);
                        if self.turn.as_ref().is_some_and(|turn| turn.calls.is_empty()) {
                            self.finish(output, false, false);
                        }
                    }
                },
                (Some("tool"), Some(row)) => match &mut self.turn {
                    Some(turn) => turn.add_result(row)?,
                    None => output.counts.unmatched += 1,
                },
                (Some("user"), Some(row)) => user(row, output),
                _ => {}
            }
        } else {
            self.last = point;
        }
        if self.turn.is_none() {
            self.point = self.last.clone();
        }
        Ok(())
    }

    pub fn finish(&mut self, output: &mut Output, broken: bool, damaged_tail: bool) {
        if damaged_tail && self.turn.as_ref().is_some_and(Turn::damaged) {
            return;
        }
        if let Some(turn) = self.turn.take() {
            turn.finish(output, broken);
        }
        self.point = self.last.clone();
    }
}

fn user(row: &Document, output: &mut Output) {
    if !matches!(row.get("sender"), None | Some(Value::Null))
        && row.get("sender").and_then(Value::as_str) != Some("user")
        || truth(row.get("origin_session_id"))
        || truth(row.get("unzip_last_uuid"))
    {
        return;
    }
    let raw = row.get("content");
    if let (Some(body), Some(uuid)) = (text(raw), text(row.get("uuid"))) {
        output.push(Evidence::new(
            uuid,
            "User".into(),
            body.to_owned(),
            row,
            Arc::new(Attribution {
                model: None,
                workspace: text(row.get("workspace")).map(str::to_owned),
            }),
        ));
    } else if invalid_body(raw) || text(raw).is_some() {
        output.counts.bad += 1;
    }
}
