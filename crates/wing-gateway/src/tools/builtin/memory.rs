use serde::Deserialize;
use serde_json::{Value, json};

use crate::boundary::json::{OwnedDocument, copy_document, dispose};

use super::{
    CancellationToken, Document, ErrorKind, Failure, GatewayError, Tool, ToolOutput, ToolRequest,
    ToolResult, check_cancel, output, python_space, rejected, warning,
};

const WRITE_UNCERTAIN: &str =
    "The memory write may have committed. Check by ID or search before retrying.";
const UNAVAILABLE: &str = "Memory storage is unavailable.";

pub(super) async fn execute(
    tool: Tool,
    request: &ToolRequest,
    cancel: &CancellationToken,
) -> ToolResult<ToolOutput> {
    check_cancel(cancel)?;
    let mut arguments = OwnedDocument::from(copy_document(&request.call.arguments));
    if tool == Tool::MemoryWrite && !arguments.contains_key("action") {
        return Err(invalid_action());
    }
    let Some(memory) = request.memory.as_deref() else {
        warn(request, UNAVAILABLE, cancel).await;
        return Err(rejected(UNAVAILABLE));
    };
    if tool == Tool::MemoryWrite {
        let action = arguments.remove("action").ok_or_else(invalid_action)?;
        let Value::String(action) = action else {
            dispose(action);
            return Err(invalid_action());
        };
        let action = action.as_str();
        if action == "create" {
            let mut origin = Document::from_iter([
                ("session_id".into(), json!(request.context.session_id)),
                ("model_name".into(), json!(request.model.model_name)),
            ]);
            if let Some(workspace) = &request.workspace {
                origin.insert(
                    "workspace".into(),
                    json!(workspace.to_str().ok_or_else(|| {
                        GatewayError::new(
                            ErrorKind::Internal,
                            "MemoryWrite origin workspace is not UTF-8",
                        )
                    })?),
                );
            }
            if let Some(previous) = arguments.insert("origin".into(), Value::Object(origin)) {
                dispose(previous);
            }
        }
        request
            .feedback
            .interruption_hint(&request.call.id, WRITE_UNCERTAIN.into());
        let receipt = memory
            .write(action, arguments.into_document(), cancel)
            .await;
        let receipt = match receipt {
            Ok(receipt) => receipt,
            Err(error) => return Err(classify(request, error, cancel).await),
        };
        return Ok(output(write_text(action, &receipt)?, true));
    }

    let detail = arguments.contains_key("id");
    let reply = match memory.query(arguments.into_document(), cancel).await {
        Ok(reply) => reply,
        Err(error) => return Err(classify(request, error, cancel).await),
    };
    check_cancel(cancel)?;
    let view = if detail {
        let detail: Detail = serde_json::from_value(Value::Object(reply)).map_err(invalid_reply)?;
        detail.render()?
    } else {
        let page: Page = serde_json::from_value(Value::Object(reply)).map_err(invalid_reply)?;
        page.render()?
    };
    for text in view.warnings {
        warn(request, &text, cancel).await;
    }
    Ok(output(view.text, true))
}

async fn classify(
    request: &ToolRequest,
    error: GatewayError,
    cancel: &CancellationToken,
) -> Failure {
    match error.kind {
        ErrorKind::InvalidInput | ErrorKind::NotFound => rejected(error.detail),
        ErrorKind::Conflict
        | ErrorKind::Unavailable
        | ErrorKind::Overloaded
        | ErrorKind::TimedOut
        | ErrorKind::WriteUncertain => {
            warn(request, &error.detail, cancel).await;
            rejected(error.detail)
        }
        _ => error.into(),
    }
}

async fn warn(request: &ToolRequest, message: &str, cancel: &CancellationToken) {
    let result = tokio::select! {
        result = warning(request, message) => result,
        () = cancel.cancelled() => return,
    };
    if let Err(error) = result {
        tracing::warn!(tool_call_id = %request.call.id, %error, "Memory notice publication failed");
    }
}

fn invalid_action() -> Failure {
    rejected(r#"Use action="create", "update" or "delete"."#)
}

fn write_text(action: &str, receipt: &Value) -> ToolResult<String> {
    let (verb, id) = match action {
        "create" => ("Created", receipt["id"].as_i64()),
        "update" => ("Updated", receipt["id"].as_i64()),
        "delete" => ("Deleted", receipt.as_i64()),
        _ => return Err(reply_error()),
    };
    let id = id.filter(|id| *id > 0).ok_or_else(reply_error)?;
    Ok(format!("{verb} {id}"))
}

fn reply_error() -> Failure {
    GatewayError::new(ErrorKind::Internal, "Invalid reply from Memory storage.").into()
}

fn invalid_reply(error: serde_json::Error) -> Failure {
    let mut failure = GatewayError::new(ErrorKind::Internal, "Invalid reply from Memory storage.");
    failure.source = Some(error.into());
    failure.into()
}

#[derive(Deserialize)]
struct Page {
    items: Vec<Summary>,
    next_offset: Option<i64>,
    #[serde(default)]
    warnings: Vec<String>,
}

#[derive(Deserialize)]
struct Summary {
    id: i64,
    source: Source,
    ts: Option<String>,
    updated_at: Option<String>,
    summary: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    Explicit,
    Dream,
    Trace,
}

impl Source {
    fn text(&self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Dream => "dream",
            Self::Trace => "trace",
        }
    }
}

#[derive(Deserialize)]
struct Detail {
    id: i64,
    source: Source,
    ts: Option<String>,
    updated_at: Option<String>,
    session_id: Option<String>,
    workspace: Option<String>,
    model_name: Option<String>,
    message_uuid: Option<String>,
    segment: Option<i64>,
    summary: Option<String>,
    content: String,
    #[serde(default)]
    warnings: Vec<String>,
}

struct View {
    text: String,
    warnings: Vec<String>,
}

impl Page {
    fn render(self) -> ToolResult<View> {
        let mut header = warning_lines(&self.warnings);
        header.push(format!("{} 条", self.items.len()));
        if let Some(offset) = self.next_offset {
            header.push(format!("next_offset={offset}"));
        }
        let mut lines = vec![header.join(" · ")];
        for item in self.items {
            if item.id <= 0 {
                return Err(reply_error());
            }
            let summary = item
                .summary
                .split(python_space)
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let date = item.ts.as_deref().and_then(date_prefix).unwrap_or("—");
            let edited = if item.updated_at.as_deref().is_some_and(|ts| !ts.is_empty()) {
                " · 已编辑"
            } else {
                ""
            };
            lines.push(format!(
                "[{}] {} {}  {}{edited}",
                item.id,
                item.source.text(),
                date,
                summary
            ));
        }
        Ok(View {
            text: lines.join("\n"),
            warnings: self.warnings,
        })
    }
}

impl Detail {
    fn render(self) -> ToolResult<View> {
        if self.id <= 0 {
            return Err(reply_error());
        }
        let mut lines = warning_lines(&self.warnings);
        lines.push(format!("[{}] {}", self.id, self.source.text()));
        for (name, value) in [
            ("ts", self.ts),
            ("updated_at", self.updated_at),
            ("session_id", self.session_id),
            ("workspace", self.workspace),
            ("model_name", self.model_name),
            ("message_uuid", self.message_uuid),
            ("segment", self.segment.map(|value| value.to_string())),
        ] {
            if let Some(value) = value {
                lines.push(format!("{name}={value}"));
            }
        }
        lines.extend(self.summary);
        lines.push(self.content);
        Ok(View {
            text: lines.join("\n"),
            warnings: self.warnings,
        })
    }
}

fn warning_lines(warnings: &[String]) -> Vec<String> {
    warnings
        .iter()
        .map(|warning| format!("Warning · {warning}"))
        .collect()
}

fn date_prefix(timestamp: &str) -> Option<&str> {
    let prefix = timestamp.get(..10)?;
    prefix
        .bytes()
        .enumerate()
        .all(|(index, byte)| {
            if index == 4 || index == 7 {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
        .then_some(prefix)
}
