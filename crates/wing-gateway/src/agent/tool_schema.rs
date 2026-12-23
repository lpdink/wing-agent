use std::{collections::BTreeSet, fmt::Write as _};

use serde_json::{Value, json};

use crate::boundary::{Document, ErrorKind, GatewayError, Result, model::ToolDefinition};

// S5's OpenAI projection is private. Keep these field rules in sync with provider/wire.rs.
fn openai_schema(tool: &ToolDefinition) -> Result<Value> {
    let mut properties = Document::new();
    let mut required = Vec::new();
    for param in &tool.params {
        let (Some(name), Some(kind)) = (
            param.get("name").and_then(Value::as_str),
            param.get("type").and_then(Value::as_str),
        ) else {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "model tool parameter is missing its name or type",
            ));
        };
        let mut schema = json!({"type":kind});
        if let Some(description) = param
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            schema["description"] = json!(description);
        }
        if let Some(values) = param
            .get("enum")
            .and_then(Value::as_array)
            .filter(|values| !values.is_empty())
        {
            schema["enum"] = json!(values);
        }
        let default = param.get("default").filter(|default| !default.is_null());
        if let Some(default) = default {
            schema["default"] = default.clone();
        }
        if kind == "array"
            && let Some(items) = param.get("items")
        {
            if let Some(kind) = items.as_str().filter(|kind| !kind.is_empty()) {
                schema["items"] = json!({"type":kind});
            } else if items.as_object().is_some_and(|fields| !fields.is_empty()) {
                schema["items"] = items.clone();
            }
        }
        if param
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(default.is_none())
        {
            required.push(name);
        }
        properties.insert(name.into(), schema);
    }
    let mut schema = json!({"type":"object", "properties":properties, "required":required});
    if tool.strict_args {
        schema["additionalProperties"] = json!(false);
    }
    let name = tool.effective_llm_name();
    Ok(
        json!({"type":"function", "function":{"name":name, "description":tool.description, "parameters":schema}}),
    )
}

pub(super) fn reminder(old: &[ToolDefinition], tools: &[ToolDefinition]) -> Result<Option<String>> {
    fn names(tools: &[ToolDefinition]) -> BTreeSet<(&str, &str)> {
        tools
            .iter()
            .map(|tool| (tool.namespace.as_str(), tool.effective_llm_name()))
            .collect()
    }
    let old = names(old);
    let new = names(tools);
    if old == new {
        return Ok(None);
    }
    let mut text = "[System Reminder] Your available tools have changed.\n\n".to_owned();
    for (label, difference) in [
        ("Removed", old.difference(&new)),
        ("Added", new.difference(&old)),
    ] {
        let details = difference
            .map(|(namespace, name)| format!("{name} (namespace: {namespace})"))
            .collect::<Vec<_>>();
        if !details.is_empty() {
            writeln!(text, "{label}: {}", details.join(", ")).unwrap();
        }
    }
    text.push_str("\nAvailable tools (full schema):\n<tools>\n");
    for tool in tools {
        write_schema(&mut text, &openai_schema(tool)?);
        text.push('\n');
        if text.len() > super::MAX_INPUT_BYTES {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "tool change reminder exceeds its byte budget",
            ));
        }
    }
    text.push_str(concat!(
        "</tools>\n\nThe tools listed in the system prompt above may be outdated.\n",
        "Use ONLY the tools listed in this reminder going forward.\n",
        "If you attempt to call a removed tool, you will receive an error.",
    ));
    Ok(Some(text))
}

fn write_schema(out: &mut String, value: &Value) {
    match value {
        Value::Object(fields) => {
            out.push('{');
            for (index, (key, value)) in fields.iter().enumerate() {
                if index != 0 {
                    out.push_str(", ");
                }
                write!(out, "{}: ", serde_json::to_string(key).unwrap()).unwrap();
                write_schema(out, value);
            }
            out.push('}');
        }
        Value::Array(values) => {
            out.push('[');
            for (index, value) in values.iter().enumerate() {
                if index != 0 {
                    out.push_str(", ");
                }
                write_schema(out, value);
            }
            out.push(']');
        }
        Value::Number(number) if number.is_f64() => {
            let text = format!("{:?}", number.as_f64().unwrap());
            if let Some((mantissa, exponent)) = text.split_once('e') {
                let exponent = exponent.parse::<i32>().unwrap();
                write!(out, "{mantissa}e{exponent:+03}").unwrap();
            } else {
                out.push_str(&text);
            }
        }
        _ => write!(out, "{value}").unwrap(),
    }
}
