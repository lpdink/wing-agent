use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Request, State, rejection::BytesRejection},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Value, json, value::RawValue};

use super::{
    ConfigService, Disk, Problem, catalog, public_url, resources,
    settings::{SetRequest, SettingsService},
    snapshot::invalid,
};
use crate::boundary::{
    Document, ErrorKind, GatewayError, Result,
    config::{ConfigSnapshot, ProviderConfig, ProviderProtocol},
    model::ToolDefinition,
    tools::ToolExecutor,
};

#[derive(Clone)]
struct RouteState {
    settings: Arc<SettingsService>,
    tools: Arc<dyn ToolExecutor>,
}

pub fn routes(config: Arc<ConfigService>, tools: Arc<dyn ToolExecutor>) -> Router {
    let settings = SettingsService::standalone(config);
    operational_routes(settings.clone(), tools).merge(settings_routes(settings))
}

pub fn settings_routes(settings: Arc<SettingsService>) -> Router {
    Router::new()
        .route("/api/settings/schema", get(settings_schema))
        .route("/api/settings/get", get(settings_get))
        .route("/api/settings/status", get(settings_status))
        .route("/api/settings/set", post(settings_set))
        .layer(DefaultBodyLimit::max(super::input::MAX_CONFIG_BYTES))
        .with_state(settings)
}

pub(super) fn operational_routes(
    settings: Arc<SettingsService>,
    tools: Arc<dyn ToolExecutor>,
) -> Router {
    Router::new()
        .route("/api/models", get(models))
        .route("/api/agents", get(agents))
        .route("/api/commands", get(commands))
        .route("/api/agent/resolve", post(resolve_agent))
        .route("/api/system/reload", post(reload))
        .route_layer(middleware::from_fn_with_state(
            settings.clone(),
            require_normal,
        ))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(RouteState { settings, tools })
}

async fn require_normal(
    State(settings): State<Arc<SettingsService>>,
    request: Request,
    next: Next,
) -> Response {
    match settings.setup_problems() {
        Ok(None) => next.run(request).await,
        Ok(Some(problems)) => {
            let mut detail = format!(
                "网关处于修复模式（配置不可用，共 {} 条问题）：\n",
                problems.len()
            );
            for problem in problems.iter().take(10) {
                use std::fmt::Write;
                writeln!(
                    detail,
                    "- {}: {}",
                    problem.path.as_deref().unwrap_or("<document>"),
                    problem.message
                )
                .expect("write to a string");
            }
            if problems.len() > 10 {
                detail.push_str(&format!("……另有 {} 条问题。\n", problems.len() - 10));
            }
            detail.push_str("运行 `wing` 打开设置面板修复，或 `wing config doctor` 查看详情。");
            failure(StatusCode::SERVICE_UNAVAILABLE, "setup_mode", detail)
        }
        Err(error) => ApiError(error).into_response(),
    }
}

struct ApiError(GatewayError);

type ApiResult = std::result::Result<Response, ApiError>;

impl From<GatewayError> for ApiError {
    fn from(error: GatewayError) -> Self {
        Self(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code) = match self.0.kind {
            ErrorKind::InvalidInput => (StatusCode::BAD_REQUEST, "bad_request"),
            ErrorKind::Conflict => (StatusCode::CONFLICT, "conflict"),
            ErrorKind::Overloaded | ErrorKind::Unavailable => {
                (StatusCode::SERVICE_UNAVAILABLE, "service_unavailable")
            }
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        failure(status, code, self.0.detail)
    }
}

fn failure(status: StatusCode, code: &str, detail: String) -> Response {
    (status, Json(json!({"error": code, "detail": detail}))).into_response()
}

fn encode(value: &impl Serialize) -> Result<Response> {
    let bytes = serde_json::to_vec(value).map_err(|_| {
        GatewayError::new(
            ErrorKind::Internal,
            "configuration response could not be serialized",
        )
    })?;
    Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
}

async fn models(State(state): State<RouteState>) -> ApiResult {
    let config = state.settings.config();
    let snapshot = config.current()?;
    Ok(config
        .work(move || encode(&snapshot.models_document()))
        .await?)
}

async fn agents(State(state): State<RouteState>) -> ApiResult {
    let config = state.settings.config();
    let snapshot = config.current()?;
    Ok(config
        .work(move || encode(&snapshot.agents_document()))
        .await?)
}

async fn commands(State(state): State<RouteState>) -> ApiResult {
    let config = state.settings.config();
    let snapshot = config.current()?;
    Ok(config
        .work(move || encode(&json!({"commands": snapshot.commands.list().collect::<Vec<_>>() })))
        .await?)
}

async fn reload(State(state): State<RouteState>) -> ApiResult {
    Ok(encode(&state.settings.reload().await?)?)
}

async fn settings_schema(State(settings): State<Arc<SettingsService>>) -> ApiResult {
    let path = settings
        .config()
        .config_path()
        .to_string_lossy()
        .into_owned();
    let version = option_env!("WING_BUILD_VERSION")
        .filter(|v| !v.is_empty())
        .unwrap_or(match env!("CARGO_PKG_VERSION") {
            "0.0.0" => "dev",
            version => version,
        });
    let response = settings
        .read(move || {
            let mut schema = catalog::schema();
            schema.insert("config_path".into(), path.into());
            schema.insert("version".into(), version.into());
            encode(&schema)
        })
        .await?;
    Ok(response)
}

async fn settings_get(State(settings): State<Arc<SettingsService>>) -> ApiResult {
    settings_read(settings, true).await
}

async fn settings_status(State(settings): State<Arc<SettingsService>>) -> ApiResult {
    settings_read(settings, false).await
}

async fn settings_read(settings: Arc<SettingsService>, include_values: bool) -> ApiResult {
    let service = settings.clone();
    let response = settings.read(move || {
        let Disk { raw, fingerprint, mut problems, .. } = Disk::read(service.config().config_path());
        let setup = service.setup_problems()?;
        let setup_mode = setup.is_some();
        if let Some(boot_problems) = setup {
            merge_problems(&mut problems, &boot_problems);
        } else if let Some(failure) = service.last_failure()?
            && failure.fingerprint == fingerprint
        {
            problems.extend(failure.activation);
        }
        if include_values {
            let mut secrets = Document::new();
            let values = catalog::root().masked(raw.as_ref(), "", &mut secrets).unwrap_or_else(|| json!({}));
            encode(&json!({"values": values, "secrets": secrets, "problems": problems, "setup_mode": setup_mode,
                "fingerprint": fingerprint, "config_path": service.config().config_path().to_string_lossy()}))
        } else {
            encode(&json!({"valid": !setup_mode && problems.is_empty(), "setup_mode": setup_mode,
                "problems": problems, "fingerprint": fingerprint}))
        }
    }).await?;
    Ok(response)
}

async fn settings_set(
    State(settings): State<Arc<SettingsService>>,
    headers: HeaderMap,
    body: std::result::Result<Bytes, BytesRejection>,
) -> Response {
    let body = match json_body(&headers, body) {
        Ok(body) => body,
        Err(error) => return error.response(),
    };
    let Some(request) = SetRequest::decode(&body) else {
        return invalid_body("Invalid settings save request");
    };
    match settings.set(request).await {
        Ok(receipt) => encode(&receipt).unwrap_or_else(|error| ApiError(error).into_response()),
        Err(error) => ApiError(error).into_response(),
    }
}

enum BodyError {
    TooLarge,
    Unreadable,
    Mime,
}

impl BodyError {
    fn response(self) -> Response {
        match self {
            Self::TooLarge => failure(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "Request body exceeds the byte limit".into(),
            ),
            Self::Unreadable => invalid_body("Could not read the request body"),
            Self::Mime => invalid_body("Expected a JSON request body"),
        }
    }
}

fn json_body(
    headers: &HeaderMap,
    body: std::result::Result<Bytes, BytesRejection>,
) -> std::result::Result<Bytes, BodyError> {
    let body = body.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            BodyError::TooLarge
        } else {
            BodyError::Unreadable
        }
    })?;
    let is_json = headers.get(header::CONTENT_TYPE).is_none_or(|header| {
        header
            .to_str()
            .ok()
            .and_then(|text| text.split(';').next())
            .map(|mime| mime.trim().to_ascii_lowercase())
            .is_some_and(|mime| {
                mime.strip_prefix("application/")
                    .is_some_and(|subtype| subtype == "json" || subtype.ends_with("+json"))
            })
    });
    if is_json {
        Ok(body)
    } else {
        Err(BodyError::Mime)
    }
}

fn invalid_body(detail: &str) -> Response {
    failure(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_error",
        detail.into(),
    )
}

fn merge_problems(current: &mut Vec<Problem>, boot: &[Problem]) {
    let mut seen: HashSet<_> = current
        .iter()
        .map(|problem| (problem.path.clone(), problem.kind))
        .collect();
    current.extend(
        boot.iter()
            .filter(|problem| seen.insert((problem.path.clone(), problem.kind)))
            .cloned(),
    );
}

#[derive(Default, Deserialize)]
struct AgentOverride {
    model_id: Option<String>,
    system_prompt: Option<String>,
    append_system_prompt: Option<String>,
    tools: Option<Vec<String>>,
    effort: Option<String>,
    #[serde(default, deserialize_with = "optional_bool")]
    yolo: Option<bool>,
    #[serde(default, rename = "max_turns", deserialize_with = "optional_integer")]
    _max_turns: Option<()>,
}

#[derive(Deserialize)]
struct ResolveAgent {
    template: Option<String>,
    #[serde(default, deserialize_with = "optional_agent")]
    agent: Option<AgentOverride>,
    #[serde(default, deserialize_with = "optional_bool")]
    thinking: Option<bool>,
    workspace: Option<String>,
}

fn optional_bool<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<bool>, D::Error> {
    Option::<Value>::deserialize(deserializer)?
        .map(|value| {
            catalog::boolean(&value, false).ok_or_else(|| de::Error::custom("expected a boolean"))
        })
        .transpose()
}

fn optional_agent<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<AgentOverride>, D::Error> {
    Option::<Box<RawValue>>::deserialize(deserializer)?
        .map(|raw| {
            if !raw.get().starts_with('{') {
                return Err(de::Error::custom("expected an agent object"));
            }
            serde_json::from_str(raw.get()).map_err(de::Error::custom)
        })
        .transpose()
}

fn optional_integer<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<()>, D::Error> {
    Option::<Box<RawValue>>::deserialize(deserializer)?
        .map(|raw| {
            let text = raw.get();
            let valid = if text.starts_with('"') {
                static INT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
                let int = INT.get_or_init(|| {
                    regex::Regex::new(r"^[+-]?[0-9]+(?:_[0-9]+)*(?:\.0+)?$")
                        .expect("integer string grammar")
                });
                serde_json::from_str::<String>(text).is_ok_and(|value| int.is_match(value.trim()))
            } else if matches!(text, "true" | "false")
                || text
                    .strip_prefix('-')
                    .unwrap_or(text)
                    .bytes()
                    .all(|b| b.is_ascii_digit())
            {
                true
            } else {
                text.parse::<f64>().is_ok_and(|value| {
                    value.fract() == 0.0 && (i64::MIN as f64..-(i64::MIN as f64)).contains(&value)
                })
            };
            valid
                .then_some(())
                .ok_or_else(|| de::Error::custom("expected an integer"))
        })
        .transpose()
}

async fn resolve_agent(
    State(state): State<RouteState>,
    headers: HeaderMap,
    body: std::result::Result<Bytes, BytesRejection>,
) -> Response {
    let body = match json_body(&headers, body) {
        Ok(body) => body,
        Err(error) => return error.response(),
    };
    if body
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
        != Some(b'{')
    {
        return invalid_body("Invalid agent resolution request");
    }
    let body = match serde_json::from_slice::<ResolveAgent>(&body) {
        Ok(body) => body,
        Err(_) => {
            return match invalid_preview_text(&body) {
                Some(field) => failure(StatusCode::BAD_REQUEST, "bad_request", field),
                None => invalid_body("Invalid agent resolution request"),
            };
        }
    };
    let service = state.settings.config().clone();
    match state
        .settings
        .read(move || encode(&resolve(&service, state.tools.as_ref(), body)?))
        .await
    {
        Ok(response) => response,
        Err(error) => ApiError(error).into_response(),
    }
}

fn invalid_preview_text(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct TextFields<'a> {
        #[serde(borrow)]
        template: Option<&'a RawValue>,
        #[serde(borrow)]
        workspace: Option<&'a RawValue>,
        #[serde(borrow)]
        agent: Option<&'a RawValue>,
    }
    let fields: TextFields<'_> = serde_json::from_slice(body).ok()?;
    for (name, value) in [
        ("template", fields.template),
        ("workspace", fields.workspace),
    ] {
        if value.is_some_and(invalid_utf8_string) {
            return Some(format!("{name} must be UTF-8 encodable"));
        }
    }
    let agent: HashMap<String, &RawValue> = serde_json::from_str(fields.agent?.get()).ok()?;
    for name in [
        "model_id",
        "system_prompt",
        "append_system_prompt",
        "effort",
    ] {
        if agent.get(name).copied().is_some_and(invalid_utf8_string) {
            return Some(invalid_override_text(name));
        }
    }
    let tools: Vec<&RawValue> = serde_json::from_str(agent.get("tools")?.get()).ok()?;
    tools
        .into_iter()
        .position(invalid_utf8_string)
        .map(|index| invalid_override_text(&format!("tools[{index}]")))
}

fn invalid_override_text(field: &str) -> String {
    format!("agent override must be UTF-8 encodable: {field} (lone surrogates are not valid UTF-8)")
}

fn invalid_utf8_string(raw: &RawValue) -> bool {
    raw.get().starts_with('"') && serde_json::from_str::<String>(raw.get()).is_err()
}

fn resolve(service: &ConfigService, tools: &dyn ToolExecutor, body: ResolveAgent) -> Result<Value> {
    let snapshot = service.current()?;
    let template = snapshot.template(body.template.as_deref())?;
    let overrides = body.agent.unwrap_or_default();
    if let Some(effort) = &overrides.effort
        && !matches!(effort.as_str(), "low" | "medium" | "high" | "xhigh" | "max")
    {
        return Err(invalid(format!(
            "invalid effort '{effort}', expected: low|medium|high|xhigh|max"
        )));
    }
    let model = match overrides.model_id {
        Some(id) => snapshot.model(&id)?,
        None => template.model,
    };
    let provider = snapshot.provider(&model.provider_name)?;
    let template_tools = resolve_template_tools(tools, &template.tool_refs)?;
    let tools = match overrides.tools {
        Some(refs) => resolve_tools(tools, &refs)?,
        None => template_tools,
    };
    let mut names = tools
        .iter()
        .map(ToolDefinition::effective_llm_name)
        .collect::<Vec<_>>();
    names.sort_unstable();
    let resources = resources::load(
        &template.skill_patterns,
        &template.rule_patterns,
        body.workspace.as_deref().map(Path::new),
        &service.cwd,
        &service.home,
    )?;
    let system_prompt = resources.system_prompt(
        overrides
            .system_prompt
            .as_deref()
            .unwrap_or(&template.system_prompt),
        overrides
            .append_system_prompt
            .as_deref()
            .unwrap_or_default(),
    );
    let thinking = body
        .thinking
        .unwrap_or_else(|| configured_thinking(&provider));
    let effort = overrides.effort.as_deref().or_else(|| {
        provider
            .options
            .get("reasoning_effort")
            .and_then(Value::as_str)
    });
    let yolo = overrides.yolo.or(template.yolo).unwrap_or_else(|| {
        snapshot
            .effective()
            .get("yolo")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });
    Ok(json!({
        "template_name": template.name, "model": model.model_name, "model_id": model.model_id,
        "provider_name": model.provider_name, "model_display_name": model.display_name,
        "api_url": public_url(provider.base_url.trim_end_matches('/')), "tools": names,
        "context_window_tokens": model.context_window_tokens, "keep_recent_tokens": model.keep_recent_tokens,
        "thinking": thinking, "reasoning_effort": effort, "yolo": yolo,
        "skills_info": resources.skills_info, "skills": resources.skills.iter().map(|skill| &skill.name).collect::<Vec<_>>(),
        "rules": resources.rules.iter().map(|rule| &rule.source.path).collect::<Vec<_>>(), "system_prompt": system_prompt,
    }))
}

pub fn configured_thinking(provider: &ProviderConfig) -> bool {
    let extra_body = provider.options.get("extra_body");
    match provider.protocol {
        ProviderProtocol::Anthropic => {
            extra_body.and_then(|body| body["thinking"]["type"].as_str()) == Some("enabled")
        }
        ProviderProtocol::OpenAi => extra_body
            .and_then(|body| body.get("enable_thinking"))
            .is_none_or(truthy),
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::Null => false,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

pub fn resolve_tools(
    executor: &dyn ToolExecutor,
    references: &[String],
) -> Result<Vec<ToolDefinition>> {
    resolve_references(executor, references, true)
}

pub fn resolve_template_tools(
    executor: &dyn ToolExecutor,
    references: &[String],
) -> Result<Vec<ToolDefinition>> {
    resolve_references(executor, references, false)
}

fn resolve_references(
    executor: &dyn ToolExecutor,
    references: &[String],
    strict: bool,
) -> Result<Vec<ToolDefinition>> {
    let mut names = HashMap::new();
    let mut tools = Vec::with_capacity(references.len());
    for reference in references {
        let tool = match executor.resolve(reference) {
            Ok(tool) => tool,
            Err(error) if matches!(error.kind, ErrorKind::NotFound | ErrorKind::InvalidInput) => {
                if strict {
                    return Err(invalid(format!(
                        "cannot resolve tool reference: '{reference}'"
                    )));
                }
                tracing::warn!("template tool reference unavailable: {reference}");
                continue;
            }
            Err(error) => return Err(error),
        };
        let name = tool.effective_llm_name().to_owned();
        if let Some(existing) = names.insert(name.clone(), reference) {
            return Err(invalid(format!(
                "LLM name collision: '{name}' is claimed by both {existing} and {reference}"
            )));
        }
        tools.push(tool);
    }
    Ok(tools)
}
