use std::fmt::Write;

use indexmap::IndexMap;
use serde_json::Value;

use crate::boundary::model::{ContentBlock, ModelContent, ModelMessage};

const BODY: &str = r#"You have been working on the task described above but have not yet completed it. Write a continuation summary that will allow you (or another instance of yourself) to resume work efficiently in a future context window where the conversation history will be replaced with this summary. Your summary should be structured, concise, and actionable. Include:

    1. Task Overview
    The user's core request and success criteria
    Any clarifications or constraints they specified

    2. Current State
    What has been completed so far
    Files created, modified, or analyzed (with paths if relevant)
    Key outputs or artifacts produced

    3. Important Discoveries
    Technical constraints or requirements uncovered
    Decisions made and their rationale
    Errors encountered and how they resolved
    What approaches were tried that didn't work (and why)

    4. Next Steps
    Specific actions needed to complete the task
    Any blockers or open questions to resolve
    Priority order if multiple steps remain

    5. Context to Preserve
    User preferences or style requirements
    Domain-specific details that aren't obvious
    Any promises made to the user

    Be concise but complete - err on the side of including information that would prevent duplicate work or repeated mistakes. Write in a way that enables immediate resumption of the task."#;

const TOOL_BAN: &str = r#"## CRITICAL: DO NOT call any tools or functions.
    ## DO NOT execute any tool calls.
    ## Any tool calls in your response will be SILENTLY IGNORED.

    "#;

const FORMAT: &str = r#"

    Wrap your summary in <summary></summary> tags.

    ## Your entire response must be ONLY the summary wrapped in <summary> tags."#;

pub(super) fn instruction(text: Option<&str>) -> String {
    let mut prompt = String::from(TOOL_BAN);
    prompt.push_str(BODY);
    if let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) {
        prompt.push_str("\n\n    ## Additional instruction from the user (highest priority for summary content):\n    ");
        prompt.push_str(text);
    }
    prompt.push_str(FORMAT);
    prompt
}

pub(super) fn extract(text: &str, attempted_tools: bool) -> Option<(String, &'static str)> {
    let text = text.trim();
    let (prefix, remainder) = text.split_once("<summary>")?;
    let (body, suffix) = remainder.split_once("</summary>")?;
    let tags = [
        "summary",
        "last-user-message",
        "read-files",
        "modified-files",
    ];
    let mut summary = body.trim().to_owned();
    for tag in tags {
        summary = summary.replace(&format!("<{tag}>"), "");
        summary = summary.replace(&format!("</{tag}>"), "");
    }
    let format = if summary.trim().is_empty() {
        "empty_summary"
    } else if attempted_tools {
        "tool_attempted"
    } else if !prefix.is_empty()
        || !suffix.is_empty()
        || summary != body.trim()
        || tags
            .iter()
            .any(|tag| body.contains(&format!("<{tag} ")) || body.contains(&format!("<{tag}/>")))
    {
        "noncanonical"
    } else {
        "valid"
    };
    Some((summary.trim().to_owned(), format))
}

pub(super) fn without_media(mut message: ModelMessage) -> ModelMessage {
    let (match_text, attachments) = match &mut message.content {
        ModelContent::User { text, media, .. } | ModelContent::Tool { text, media, .. } => {
            (text, media)
        }
        _ => return message,
    };
    if !attachments.is_empty() {
        if match_text.is_empty() {
            *match_text = "[image message]".into();
            message.uuid = None;
        }
        *attachments = Vec::new();
    }
    message
}

pub(super) fn render(
    summary: &str,
    interval: &[ModelMessage],
    records: &[std::sync::Arc<crate::boundary::storage::HistoryRecord>],
) -> String {
    let mut output = format!("[Compact] {summary}");
    let user = interval
        .iter()
        .zip(records)
        .rev()
        .find_map(|(message, row)| {
            let ModelContent::User { text, .. } = &message.content else {
                return None;
            };
            let sender = row.get("sender").and_then(Value::as_str);
            (!text.trim().is_empty()
                && !matches!(sender, Some("wake" | "system" | "compaction" | "mixed")))
            .then_some(text.as_str())
        });
    let inherited = || {
        let row = records.first()?;
        if row.get("sender").and_then(Value::as_str) != Some("compaction") {
            return None;
        }
        let (_, rest) = row
            .get("content")?
            .as_str()?
            .split_once("<last-user-message>\n")?;
        let (text, _) = rest.rsplit_once("\n</last-user-message>")?;
        (!text.is_empty()).then_some(text)
    };
    if let Some(user) = user.or_else(inherited) {
        block(&mut output, "last-user-message", user);
    }

    let mut calls = std::collections::HashMap::new();
    for message in interval {
        if let ModelContent::Assistant(blocks) = &message.content {
            for block in blocks {
                if let ContentBlock::ToolUse(call) = block {
                    calls.insert(call.id.as_str(), call);
                }
            }
        }
    }
    let mut paths = IndexMap::new();
    for (message, row) in interval.iter().zip(records) {
        if let ModelContent::Tool { tool_call_id, .. } = &message.content
            && row.get("tool_success").and_then(Value::as_bool) == Some(true)
            && let Some(call) = calls.get(tool_call_id.as_str())
            && matches!(call.name.as_str(), "Read" | "Write" | "Edit")
            && let Some(path) = call.arguments.get("path").and_then(Value::as_str)
            && !path.trim().is_empty()
        {
            let modified = paths.shift_remove(path).unwrap_or(false) || call.name != "Read";
            paths.insert(path, modified);
        }
    }
    for (tag, modified) in [("read-files", false), ("modified-files", true)] {
        let body = paths
            .iter()
            .rev()
            .filter_map(|(&path, &was_modified)| (was_modified == modified).then_some(path))
            .collect::<Vec<_>>();
        if !body.is_empty() {
            block(&mut output, tag, &body.join("\n"));
        }
    }
    output
}

fn block(output: &mut String, tag: &str, text: &str) {
    write!(output, "\n\n<{tag}>\n{text}\n</{tag}>").unwrap();
}
