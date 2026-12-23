use std::collections::HashMap;

use indexmap::IndexMap;
use serde_json::Value;

use super::{
    Arguments, CancellationToken, State, ToolOutput, ToolRequest, ToolResult, check_cancel, output,
    python_space, python_string, python_text, python_truthy, rejected,
};

pub(super) type Sessions = IndexMap<String, Vec<Item>>;
const SESSION_CAPACITY: usize = 1024;
const MAX_TODOS: usize = 256;
const MAX_TEXT: usize = 1024;

#[derive(PartialEq, Eq, Clone, Copy)]
enum Status {
    Pending,
    Active,
    Completed,
}

pub(super) struct Item {
    content: String,
    status: Status,
    active: String,
}

pub(super) fn execute(
    state: &State,
    request: &ToolRequest,
    args: &Arguments,
    cancel: &CancellationToken,
) -> ToolResult<ToolOutput> {
    let raw = args.array("todos");
    if raw.len() > MAX_TODOS {
        return Err(rejected("TodoWrite accepts at most 256 items"));
    }
    let mut warnings = Vec::new();
    let mut items = Vec::new();
    for (i, item) in raw.iter().enumerate() {
        let content = item
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim_matches(python_space);
        if content.is_empty() {
            warnings.push(format!("Item {i}: missing or empty 'content', skipped."));
            continue;
        }
        let raw_status = item.get("status").map(python_text).unwrap_or_default();
        let status = match raw_status.as_ref() {
            "pending" => Status::Pending,
            "in_progress" => Status::Active,
            "completed" => Status::Completed,
            _ => {
                warnings.push(format!("Item {i} ('{content}'): invalid status '{raw_status}', must be one of ('pending', 'in_progress', 'completed'), skipped."));
                continue;
            }
        };
        let active = item
            .get("activeForm")
            .filter(|value| python_truthy(value))
            .map(python_text);
        let active = active
            .as_deref()
            .map(|text| text.trim_matches(python_space))
            .filter(|text| !text.is_empty())
            .unwrap_or(content);
        if content.len() > MAX_TEXT || active.len() > MAX_TEXT {
            return Err(rejected("TodoWrite item text exceeds 1024 bytes"));
        }
        items.push(Item {
            content: content.into(),
            status,
            active: active.into(),
        });
    }
    if items.is_empty() {
        let issues = if warnings.is_empty() {
            String::new()
        } else {
            format!(" Issues: {}", warnings.join("; "))
        };
        return Err(rejected(format!("No valid todo items provided.{issues}")));
    }
    let mut downgraded = Vec::new();
    if let Some(last) = items.iter().rposition(|item| item.status == Status::Active) {
        for item in &mut items[..last] {
            if item.status == Status::Active {
                item.status = Status::Pending;
                downgraded.push(item.content.as_str());
            }
        }
    }
    if !downgraded.is_empty() {
        warnings.push(format!("Multiple in_progress tasks detected. Downgraded to pending: [{}]. Only one task can be in_progress at a time.", downgraded.iter().map(|item| python_string(item)).collect::<Vec<_>>().join(", ")));
    }
    let all_done = items.iter().all(|item| item.status == Status::Completed);
    let mut result = if all_done {
        "All todos completed. Please provide a summary of what was accomplished to the user. If you have already provided a summary, stop and wait for the user's next instruction.".into()
    } else if let Some(item) = items.iter().find(|item| item.status == Status::Active) {
        format!(
            "Todo updated. Currently {}. Stay focused on this task.",
            item.active
        )
    } else if let Some(item) = items.iter().find(|item| item.status == Status::Pending) {
        format!(
            "Todo updated. Next task: {}. Start it when you're ready.",
            item.content
        )
    } else {
        "Todos have been updated successfully.".into()
    };
    let session = &request.context.session_id;
    let batch = {
        let mut sessions = state.todos.lock().unwrap();
        check_cancel(cancel)?;
        let old = sessions.shift_remove(session).unwrap_or_default();
        let previous: HashMap<_, _> = old
            .iter()
            .map(|item| (item.content.as_str(), item.status))
            .collect();
        let batch = items
            .iter()
            .filter(|item| {
                item.status == Status::Completed
                    && matches!(
                        previous.get(item.content.as_str()),
                        Some(Status::Pending | Status::Active)
                    )
            })
            .count();
        if !all_done {
            if sessions.len() >= SESSION_CAPACITY {
                sessions.shift_remove_index(0);
            }
            sessions.insert(session.clone(), items);
        }
        batch
    };
    if !warnings.is_empty() {
        result.push_str(&format!(" {}", warnings.join("; ")));
    }
    if batch >= 3 {
        result.push_str(&format!(" NOTE: You just marked {batch} tasks as completed at once. Make sure each was truly finished before closing them."));
    }
    Ok(output(result, true))
}
