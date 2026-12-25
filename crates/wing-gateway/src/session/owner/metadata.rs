use std::path::PathBuf;

use chrono::{Local, NaiveDateTime, TimeZone};
use serde_json::{Map, Value, json};

use crate::boundary::{
    Document, ErrorKind, Result,
    agent::AgentSettings,
    config::{AgentOverrides, ConfigSnapshot, ModelBinding},
    session::SessionStatus,
};

use super::invalid;

pub(super) fn now() -> String {
    Local::now()
        .naive_local()
        .format("%Y-%m-%dT%H:%M:%S%.6f")
        .to_string()
}

pub(super) fn new_id() -> String {
    format!(
        "{}-{}",
        Local::now().format("%Y%m%d-%H%M%S"),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    )
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && !id.contains("..")
        && !id
            .bytes()
            .any(|b| b.is_ascii_control() || b == b'/' || b == b'\\')
}

pub(super) fn validate_request_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(invalid(
            "invalid request_id: expected 1–64 ASCII letters, digits, underscores or hyphens",
        ));
    }
    Ok(())
}

pub(super) fn validate_title(title: &str) -> Result<()> {
    if title.trim().is_empty() {
        return Err(invalid("session title must not be blank"));
    }
    if title.chars().count() > 100 {
        return Err(invalid("session title must be at most 100 characters"));
    }
    if title
        .chars()
        .any(|ch| ch.is_ascii_control() || matches!(ch, '\u{85}' | '\u{2028}' | '\u{2029}'))
    {
        return Err(invalid(
            "session title must be a single line (no line breaks or control characters)",
        ));
    }
    Ok(())
}

pub(super) async fn canonical_workspace(workspace: &str) -> Result<String> {
    let workspace = workspace.to_owned();
    super::projection::settle(move || resolve_workspace(&workspace)).await
}

fn resolve_workspace(workspace: &str) -> Result<String> {
    let path = if workspace == "~" || workspace.starts_with("~/") {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| invalid("cannot expand workspace without a home directory"))?;
        PathBuf::from(home).join(workspace.get(2..).unwrap_or_default())
    } else if workspace.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(workspace)
    };
    let resolved = std::fs::canonicalize(path)
        .map_err(|err| invalid(format!("invalid workspace path {workspace:?}: {err}")))?;
    let attrs = std::fs::metadata(&resolved)
        .map_err(|err| invalid(format!("invalid workspace path {workspace:?}: {err}")))?;
    if !attrs.is_dir() {
        return Err(invalid(format!(
            "workspace path is not a directory: {}",
            resolved.display()
        )));
    }
    resolved
        .into_os_string()
        .into_string()
        .map_err(|_| invalid("workspace path must be UTF-8"))
}

pub(super) fn title_line(text: &str) -> Option<String> {
    let mut words = text
        .split([
            '\n', '\r', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
            '\u{2029}',
        ])
        .map(str::split_whitespace)
        .find(|words| words.clone().next().is_some())?;
    let first = words.next()?;
    Some(
        first
            .chars()
            .chain(words.flat_map(|word| std::iter::once(' ').chain(word.chars())))
            .take(100)
            .collect(),
    )
}

pub(super) fn str_field<'a>(data: &'a Document, key: &str) -> Option<&'a str> {
    data.get(key).and_then(Value::as_str)
}

pub(super) fn put(data: &mut Document, key: &str, value: Value) {
    if value.is_null() {
        data.shift_remove(key);
    } else {
        data.insert(key.into(), value);
    }
}

fn valid_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.chars().count() <= 64
        && !tag.starts_with('-')
        && !tag
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == ',')
}

pub(super) fn tags(meta: &Document) -> Vec<String> {
    let mut result = Vec::new();
    for tag in meta
        .get("tags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if valid_tag(tag) && !result.iter().any(|known| known == tag) {
            result.push(tag.to_owned());
        }
    }
    result
}

pub(super) fn tag_meta(meta: &Document, tags: &[String]) -> Document {
    meta.get("tag_meta")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| {
            if !tags.contains(key) {
                return None;
            }
            let added_at = value.as_object()?.get("added_at");
            let time = match added_at {
                None | Some(Value::Null) => Value::Null,
                Some(Value::String(time)) => json!(time),
                _ => return None,
            };
            Some((key.clone(), json!({"added_at":time})))
        })
        .collect()
}

pub(super) fn apply_tags(
    id: &str,
    meta: &mut Document,
    add: Vec<String>,
    remove: Vec<String>,
) -> Result<(Document, bool)> {
    if let Some(tag) = add.iter().chain(&remove).find(|tag| !valid_tag(tag)) {
        let len = tag.chars().count();
        if len > 64 {
            return Err(invalid(format!(
                "invalid tag {tag:?}: too long ({len} > 64 chars)"
            )));
        }
        return Err(invalid(format!("invalid tag: {tag:?}")));
    }
    let previous = tags(meta);
    let mut next = previous.clone();
    for tag in add {
        if !next.contains(&tag) {
            next.push(tag);
        }
    }
    next.retain(|tag| !remove.contains(tag));
    if next.len() > 64 && next.len() > previous.len() {
        return Err(invalid("too many tags: limit is 64"));
    }
    let added: Vec<_> = next.iter().filter(|tag| !previous.contains(tag)).collect();
    let removed: Vec<_> = previous.iter().filter(|tag| !next.contains(tag)).collect();
    let changed = !added.is_empty() || !removed.is_empty();
    let mut times = tag_meta(meta, &next);
    let stamp = now();
    for tag in &added {
        times.insert((*tag).clone(), json!({"added_at":stamp}));
    }
    if changed {
        put(
            meta,
            "tags",
            if next.is_empty() {
                Value::Null
            } else {
                json!(next)
            },
        );
        put(
            meta,
            "tag_meta",
            if times.is_empty() {
                Value::Null
            } else {
                Value::Object(
                    times
                        .iter()
                        .map(|(tag, stamp)| {
                            let disk_value = if stamp["added_at"].is_null() {
                                json!({})
                            } else {
                                stamp.clone()
                            };
                            (tag.clone(), disk_value)
                        })
                        .collect(),
                )
            },
        );
    }
    Ok((
        object(
            json!({"session_id":id,"tags":next,"added":added,"removed":removed,"tag_meta":times}),
        ),
        changed,
    ))
}

pub(super) fn object(value: Value) -> Document {
    match value {
        Value::Object(map) => map,
        _ => unreachable!("object literal"),
    }
}

pub(super) fn status_name(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Inactive => "inactive",
        SessionStatus::Idle => "idle",
        SessionStatus::Working => "working",
        SessionStatus::Waiting => "waiting",
    }
}

pub(super) fn sort_time(id: &str, meta: &Document) -> f64 {
    activity_time(id, meta).unwrap_or_default()
}

pub(super) fn activity_time(id: &str, meta: &Document) -> Option<f64> {
    let parse = |text: &str| {
        chrono::DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|t| t.timestamp_micros())
            .or_else(|| {
                NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                    .ok()
                    .and_then(|t| Local.from_local_datetime(&t).earliest())
                    .map(|t| t.timestamp_micros())
            })
    };
    let epoch = |micros: i64| micros as f64 / 1_000_000.0;
    meta.get("last_interaction")
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(parse).map(epoch))
        })
        .or_else(|| {
            meta.get("creation")
                .and_then(|v| v.get("created_at"))
                .and_then(Value::as_str)
                .and_then(parse)
                .map(epoch)
        })
        .or_else(|| {
            id.get(..15)
                .and_then(|s| NaiveDateTime::parse_from_str(s, "%Y%m%d-%H%M%S").ok())
                .and_then(|t| Local.from_local_datetime(&t).earliest())
                .map(|t| t.timestamp_micros())
                .map(epoch)
        })
}

pub(super) fn record_model(meta: &mut Document, binding: &ModelBinding) {
    put(meta, "model_id", json!(binding.model_id));
    put(meta, "model_name", json!(binding.model_name));
    put(meta, "provider_name", json!(binding.provider_name));
}

pub(super) fn resolve_template(
    config: &dyn ConfigSnapshot,
    template: Option<&str>,
    fallback: bool,
) -> Result<crate::boundary::config::AgentTemplate> {
    match config.template(template) {
        Err(e) if fallback && matches!(e.kind, ErrorKind::NotFound | ErrorKind::InvalidInput) => {
            config.template(None)
        }
        result => result,
    }
}

pub(super) fn template_settings(
    config: &dyn ConfigSnapshot,
    template: Option<&str>,
    meta: &Document,
    fallback: bool,
) -> Result<(String, AgentSettings)> {
    let template = resolve_template(config, template, fallback)?;
    let model = match config.restore_recorded_model(
        str_field(meta, "model_id"),
        str_field(meta, "provider_name"),
        str_field(meta, "model_name"),
        &template.model,
    ) {
        Some(model) => model,
        None => recorded_model(config, meta)?.unwrap_or(template.model),
    };
    let settings = AgentSettings {
        model,
        workspace: str_field(meta, "workspace").map(PathBuf::from),
        system_prompt: str_field(meta, "system_prompt")
            .map_or(template.system_prompt, str::to_owned),
        append_system_prompt: str_field(meta, "append_system_prompt").map(str::to_owned),
        tool_refs: meta.get("tools").and_then(Value::as_array).map_or(
            template.tool_refs,
            |tools| {
                tools
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            },
        ),
        skill_patterns: template.skill_patterns,
        rule_patterns: template.rule_patterns,
        max_turns: meta
            .get("max_turns")
            .and_then(Value::as_i64)
            .or(template.max_turns),
        yolo: meta
            .get("yolo")
            .and_then(Value::as_bool)
            .or(template.yolo)
            .unwrap_or_default(),
        thinking: meta.get("thinking").and_then(Value::as_bool),
        reasoning_effort: str_field(meta, "reasoning_effort").map(str::to_owned),
    };
    Ok((template.name, settings))
}

pub(super) fn select_template_tool_refs(
    tools: &dyn crate::boundary::tools::ToolExecutor,
    template: &[String],
    overrides: Option<&[String]>,
) -> Result<Vec<String>> {
    crate::config::select_agent_tools(tools, template, overrides).map(canonical_tool_refs)
}

fn canonical_tool_refs(tools: Vec<crate::boundary::model::ToolDefinition>) -> Vec<String> {
    tools
        .into_iter()
        .map(|tool| {
            if tool.namespace == "default" {
                tool.name
            } else {
                format!("{}.{}", tool.namespace, tool.name)
            }
        })
        .collect()
}

pub(super) fn recovered_tool_refs(
    tools: &dyn crate::boundary::tools::ToolExecutor,
    recorded: Option<&[String]>,
    template: &[String],
) -> Result<Vec<String>> {
    if let Some(refs) = recorded {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        match crate::config::resolve_template_tools(tools, refs) {
            Ok(resolved) if !resolved.is_empty() => return Ok(canonical_tool_refs(resolved)),
            Ok(_) => tracing::warn!("no recorded tool resolves; keeping template tools"),
            Err(err) if err.kind == ErrorKind::InvalidInput => {
                tracing::warn!(%err, "recorded tool selection conflicts; keeping template tools");
            }
            Err(err) => return Err(err),
        }
    }
    select_template_tool_refs(tools, template, None)
}

pub(super) fn recorded_model(
    config: &dyn ConfigSnapshot,
    meta: &Document,
) -> Result<Option<ModelBinding>> {
    if let Some(id) = str_field(meta, "model_id") {
        match config.model(id) {
            Ok(model) => return Ok(Some(model)),
            Err(err) if matches!(err.kind, ErrorKind::InvalidInput | ErrorKind::NotFound) => {}
            Err(err) => return Err(err),
        }
    }
    match (
        str_field(meta, "provider_name"),
        str_field(meta, "model_name"),
    ) {
        (Some(provider), Some(name)) => find_binding(config, provider, name),
        _ => Ok(None),
    }
}

pub(super) fn refresh_display_name(
    config: &dyn ConfigSnapshot,
    binding: &mut ModelBinding,
) -> Result<()> {
    binding.display_name = find_binding(config, &binding.provider_name, &binding.model_name)?
        .and_then(|current| current.display_name);
    Ok(())
}

pub(super) fn refresh_resident_model(
    provider: &crate::boundary::config::ProviderConfig,
    binding: &mut ModelBinding,
) {
    let Some(models) = provider.options.get("models").and_then(Value::as_array) else {
        return;
    };
    if let Some(model) = binding
        .model_id
        .as_deref()
        .and_then(|id| crate::config::provider_model(provider, id))
    {
        *binding = model;
        return;
    }
    let spec = models.iter().find(|model| {
        model.as_str() == Some(&binding.model_name)
            || model.get("name").and_then(Value::as_str) == Some(&binding.model_name)
    });
    if let Some(spec) = spec {
        if let Some(name) = spec.get("name").and_then(Value::as_str) {
            binding.model_name = name.to_owned();
        }
        binding.display_name = spec
            .get("display_name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned);
    }
}

fn find_binding(
    config: &dyn ConfigSnapshot,
    provider: &str,
    name: &str,
) -> Result<Option<ModelBinding>> {
    let configured = match config.provider(provider) {
        Ok(configured) => configured,
        Err(err) if matches!(err.kind, ErrorKind::NotFound | ErrorKind::InvalidInput) => {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let spec = configured
        .options
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|model| {
            model.as_str() == Some(name) || model.get("name").and_then(Value::as_str) == Some(name)
        });
    if let Some(spec) = spec {
        let id = spec.get("id").and_then(Value::as_str).unwrap_or(name);
        match config.model(id) {
            Ok(model) if model.provider_name == provider && model.model_name == name => {
                return Ok(Some(model));
            }
            Err(err) if !matches!(err.kind, ErrorKind::NotFound | ErrorKind::InvalidInput) => {
                return Err(err);
            }
            _ => {}
        }
    }
    let field = |key| spec.and_then(|value| value.get(key));
    let tokens = |key, default| {
        field(key)
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or(default)
    };
    Ok(Some(ModelBinding {
        model_id: None,
        model_name: name.into(),
        provider_name: provider.into(),
        display_name: field("display_name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned),
        vision: field("capabilities")
            .and_then(|value| value.get("vision"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        context_window_tokens: tokens("context_window_tokens", 256_000),
        keep_recent_tokens: tokens("keep_recent_tokens", 50_000),
    }))
}

pub(super) fn overrides(
    config: &dyn ConfigSnapshot,
    meta: &mut Document,
    agent: AgentOverrides,
    create: bool,
) -> Result<()> {
    if let Some(id) = agent.model_id {
        record_model(meta, &config.model(&id)?);
    }
    if let Some(effort) = agent.effort {
        put(meta, "reasoning_effort", json!(effort));
    }
    if let Some(tools) = agent.tools {
        put(meta, "tools", json!(tools));
    }
    if create {
        for (key, value) in [
            ("system_prompt", json!(agent.system_prompt)),
            ("append_system_prompt", json!(agent.append_system_prompt)),
            ("max_turns", json!(agent.max_turns)),
            ("yolo", json!(agent.yolo)),
        ] {
            if !value.is_null() {
                put(meta, key, value);
            }
        }
    }
    Ok(())
}

pub(super) fn default_usage() -> Document {
    [
        "user_messages",
        "human_messages",
        "llm_calls",
        "tool_calls",
        "turns",
        "prompt_tokens",
        "completion_tokens",
        "cached_tokens",
        "llm_time_ms",
        "tool_time_ms",
    ]
    .into_iter()
    .map(|key| (key.into(), 0.into()))
    .collect::<Map<_, _>>()
}
