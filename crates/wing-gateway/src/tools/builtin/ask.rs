use std::{collections::HashSet, time::Duration};

use serde_json::{Value, json};

use crate::boundary::{json::history_literal, tools::Ask};

use super::{
    Arguments, CancellationToken, Document, ErrorKind, Result, ToolOutput, ToolRequest, ToolResult,
    check_cancel, output, python_lines, python_repr, python_space, python_text, python_truthy,
    rejected,
};

pub(super) const CANCEL_TOKEN: &str = "__wing_ask_cancelled__";
pub(super) const UNANSWERED: &str = "(user did not answer)";
const NO_ANSWER: &str = "(user gave no answer)";
const FEEDBACK_TIMEOUT: Duration = Duration::from_secs(6000);

pub(super) async fn feedback(
    request: &ToolRequest,
    questions: Vec<Document>,
    cancel: &CancellationToken,
) -> Result<String> {
    check_cancel(cancel)?;
    let answer = request
        .feedback
        .ask(
            Ask {
                tool_call_id: request.call.id.clone(),
                questions,
                timeout: FEEDBACK_TIMEOUT,
            },
            cancel,
        )
        .await;
    check_cancel(cancel)?;
    answer
}

pub(super) fn question(
    id: &str,
    header: &str,
    text: &str,
    multi: bool,
    options: Vec<Value>,
) -> Document {
    json!({"id": id, "header": header, "question": text, "multiSelect": multi, "options": options})
        .as_object()
        .unwrap()
        .clone()
}

pub(super) async fn execute(
    request: &ToolRequest,
    args: &Arguments,
    cancel: &CancellationToken,
) -> ToolResult<ToolOutput> {
    let questions = normalize(args.array("questions"))?;
    let answer = match feedback(request, questions.clone(), cancel).await {
        Ok(answer) => answer,
        Err(error) if error.kind == ErrorKind::TimedOut => {
            return Err(rejected(
                "⚠️ Feedback timeout. User did not respond in time. Please proceed with your best judgment or try again.",
            ));
        }
        Err(error) => return Err(error.into()),
    };
    if answer.trim_matches(python_space) == CANCEL_TOKEN {
        return Ok(output(
            "User cancelled the questions. Proceed with your best judgment.",
            true,
        ));
    }
    let answers = python_lines(answer.trim_matches(python_space))
        .enumerate()
        .map(|(i, line)| {
            let header = questions[i.min(questions.len() - 1)]["header"]
                .as_str()
                .unwrap();
            line.strip_prefix(&format!("{header}: ")).unwrap_or(line)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let answer = answers.trim_matches(python_space);
    Ok(output(
        if answer.is_empty() { NO_ANSWER } else { answer },
        true,
    ))
}

fn normalize(questions: &[Value]) -> ToolResult<Vec<Document>> {
    if questions.is_empty() {
        return Err(rejected("At least one question is required."));
    }
    if questions.len() > 4 {
        return Err(rejected(format!(
            "Too many questions: {} (at most 4).",
            questions.len()
        )));
    }
    let mut seen = HashSet::new();
    questions
        .iter()
        .enumerate()
        .map(|(i, raw)| {
            let obj = raw
                .as_object()
                .filter(|_| history_literal(raw).is_none())
                .ok_or_else(|| {
                    rejected(format!(
                        "Question #{} is malformed: {}",
                        i + 1,
                        python_repr(raw)
                    ))
                })?;
            let id = obj
                .get("id")
                .filter(|value| python_truthy(value))
                .map_or_else(
                    || format!("q{}", i + 1),
                    |value| python_text(value).trim_matches(python_space).to_owned(),
                );
            let header = str_field(obj, "header");
            let header = if header.is_empty() { &id } else { &header };
            let text = str_field(obj, "question");
            if text.is_empty() {
                return Err(rejected(format!(
                    "Question '{id}' has empty question text."
                )));
            }
            let multi = ["multiSelect", "multi_select"]
                .iter()
                .any(|key| obj.get(*key).is_some_and(python_truthy));
            let options = normalize_options(obj.get("options"), &id)?;
            if !seen.insert(id.to_owned()) {
                return Err(rejected(format!(
                    "Duplicate question id: '{id}'. Each question must have a unique id."
                )));
            }
            Ok(question(&id, header, &text, multi, options))
        })
        .collect()
}

fn str_field(object: &Document, field: &str) -> String {
    object
        .get(field)
        .filter(|value| python_truthy(value))
        .map_or_else(String::new, |value| {
            python_text(value).trim_matches(python_space).to_owned()
        })
}

fn normalize_options(options: Option<&Value>, id: &str) -> ToolResult<Vec<Value>> {
    let raw = match options {
        None => return Ok(Vec::new()),
        Some(value) if !python_truthy(value) => return Ok(Vec::new()),
        Some(Value::Array(raw)) => raw,
        Some(_) => {
            return Err(rejected(format!(
                "Question '{id}' options must be an array."
            )));
        }
    };
    if raw.len() > 4 {
        return Err(rejected(format!(
            "Question '{id}' has {} options; at most 4 are allowed.",
            raw.len()
        )));
    }
    let mut seen = HashSet::new();
    raw.iter()
        .map(|value| {
            let (label, description) = match value {
                Value::String(label) => {
                    (label.trim_matches(python_space).to_owned(), String::new())
                }
                Value::Object(option) if history_literal(value).is_none() => {
                    (str_field(option, "label"), str_field(option, "description"))
                }
                _ => {
                    return Err(rejected(format!(
                        "Question '{id}' has a malformed option: {}",
                        python_repr(value)
                    )));
                }
            };
            if label.is_empty() {
                return Err(rejected(format!(
                    "Question '{id}' has an option with an empty label."
                )));
            }
            if !seen.insert(label.clone()) {
                return Err(rejected(format!(
                    "Question '{id}' has duplicate option labels."
                )));
            }
            Ok(json!({"label": label, "description": description}))
        })
        .collect()
}
