use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, Weak},
};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State, rejection::BytesRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Value, json, value::RawValue};

use super::{
    ActiveRuntime, BootMode, ConfigService, Disk, Problem, Snapshot, catalog, fleet::canonical,
    public_url, resources, settings::SetRequest, snapshot::invalid,
};
use crate::boundary::{
    Document, ErrorKind, GatewayError, Result,
    config::{ConfigSnapshot, ProviderConfig, ProviderProtocol},
    model::ToolDefinition,
    tools::ToolExecutor,
};

#[derive(Clone)]
struct RouteState {
    config: Weak<ConfigService>,
    tools: Arc<dyn ToolExecutor>,
}

pub fn routes(config: Arc<ConfigService>, tools: Arc<dyn ToolExecutor>) -> Router {
    operational_routes(config.clone(), tools).merge(settings_routes(config))
}

pub fn settings_routes(config: Arc<ConfigService>) -> Router {
    Router::new()
        .route("/api/settings/schema", get(settings_schema))
        .route("/api/settings/schema/", any(canonical))
        .route("/api/settings/get", get(settings_get))
        .route("/api/settings/get/", any(canonical))
        .route("/api/settings/status", get(settings_status))
        .route("/api/settings/status/", any(canonical))
        .route("/api/settings/set", post(settings_set))
        .route("/api/settings/set/", any(canonical))
        .layer(DefaultBodyLimit::disable())
        .with_state(config)
}

/// Mount in the runtime router. The platform may attach the authorized publication's snapshot.
pub fn operational_routes(config: Arc<ConfigService>, tools: Arc<dyn ToolExecutor>) -> Router {
    runtime_routes(Arc::downgrade(&config), tools)
}

pub(super) fn runtime_routes(config: Weak<ConfigService>, tools: Arc<dyn ToolExecutor>) -> Router {
    Router::new()
        .route("/api/models", get(models))
        .route("/api/models/", any(canonical))
        .route("/api/agents", get(agents))
        .route("/api/agents/", any(canonical))
        .route("/api/commands", get(commands))
        .route("/api/commands/", any(canonical))
        .route("/api/agent/resolve", post(resolve_agent))
        .route("/api/agent/resolve/", any(canonical))
        .route("/api/system/reload", post(reload))
        .route("/api/system/reload/", any(canonical))
        .layer(DefaultBodyLimit::disable())
        .with_state(RouteState { config, tools })
}

impl RouteState {
    fn config(&self) -> Result<Arc<ConfigService>> {
        self.config.upgrade().ok_or_else(|| {
            GatewayError::new(ErrorKind::Unavailable, "configuration service is closed")
        })
    }
}

fn read_snapshot(
    config: &ConfigService,
    pinned: Option<Extension<Arc<Snapshot>>>,
) -> Result<Arc<Snapshot>> {
    match pinned {
        Some(Extension(snapshot)) => Ok(snapshot),
        None => config.current(),
    }
}

fn operational_error(error: GatewayError) -> Response {
    if error.kind == ErrorKind::Unavailable {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "setup_mode", error.detail);
    }
    ApiError(error).into_response()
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

async fn models(
    State(state): State<RouteState>,
    pinned: Option<Extension<Arc<Snapshot>>>,
) -> ApiResult {
    let config = state.config()?;
    let snapshot = match read_snapshot(&config, pinned) {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(operational_error(error)),
    };
    Ok(config
        .work(move || encode(&snapshot.models_document()))
        .await?)
}

async fn agents(
    State(state): State<RouteState>,
    pinned: Option<Extension<Arc<Snapshot>>>,
) -> ApiResult {
    let config = state.config()?;
    let snapshot = match read_snapshot(&config, pinned) {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(operational_error(error)),
    };
    Ok(config
        .work(move || encode(&snapshot.agents_document()))
        .await?)
}

async fn commands(
    State(state): State<RouteState>,
    pinned: Option<Extension<Arc<Snapshot>>>,
) -> ApiResult {
    let config = state.config()?;
    let snapshot = match read_snapshot(&config, pinned) {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(operational_error(error)),
    };
    Ok(config
        .work(move || encode(&json!({"commands": snapshot.commands.list().collect::<Vec<_>>() })))
        .await?)
}

async fn reload(State(state): State<RouteState>) -> ApiResult {
    match state.config()?.reload().await {
        Ok(report) => Ok(encode(&report)?),
        Err(error) => Ok(operational_error(error)),
    }
}

async fn settings_schema(State(config): State<Arc<ConfigService>>) -> ApiResult {
    let path = config.config_path().to_string_lossy().into_owned();
    let version = option_env!("WING_BUILD_VERSION")
        .filter(|v| !v.is_empty())
        .unwrap_or(match env!("CARGO_PKG_VERSION") {
            "0.0.0" => "dev",
            version => version,
        });
    let response = config
        .work(move || {
            let mut schema = catalog::schema();
            schema.insert("config_path".into(), path.into());
            schema.insert("version".into(), version.into());
            encode(&schema)
        })
        .await?;
    Ok(response)
}

async fn settings_get(State(config): State<Arc<ConfigService>>) -> ApiResult {
    settings_read(config, true).await
}

async fn settings_status(State(config): State<Arc<ConfigService>>) -> ApiResult {
    settings_read(config, false).await
}

async fn settings_read(config: Arc<ConfigService>, include_values: bool) -> ApiResult {
    let service = config.clone();
    let response = config
        .work(move || {
            let Disk {
                raw,
                fingerprint,
                mut problems,
                ..
            } = Disk::read(service.config_path());
            let (mode, last_failure) = service.settings_diagnostics()?;
            let setup_mode = matches!(&mode, BootMode::Setup { .. });
            if let BootMode::Setup {
                problems: boot_problems,
                ..
            } = mode
            {
                merge_problems(&mut problems, &boot_problems);
            }
            if let Some(failure) = last_failure {
                if failure.revision_unconfirmed
                    || (!setup_mode && failure.fingerprint == fingerprint)
                {
                    merge_problems(&mut problems, &failure.activation);
                }
                if failure.fingerprint == fingerprint
                    && let Some(kind) = failure.notification
                {
                    problems.push(Problem::document(format!(
                        "settings_changed event failed ({kind:?})"
                    )));
                }
            }
            if include_values {
                let mut secrets = Document::new();
                let values = catalog::root()
                    .masked(raw.as_ref(), "", &mut secrets)
                    .unwrap_or_else(|| json!({}));
                #[derive(Serialize)]
                struct SettingsRead<'a> {
                    values: super::provider_values::SettingsValues<'a>,
                    secrets: Document,
                    problems: Vec<Problem>,
                    setup_mode: bool,
                    fingerprint: String,
                    config_path: std::borrow::Cow<'a, str>,
                }
                encode(&SettingsRead {
                    values: super::provider_values::SettingsValues(&values),
                    secrets,
                    problems,
                    setup_mode,
                    fingerprint,
                    config_path: service.config_path().to_string_lossy(),
                })
            } else {
                encode(
                    &json!({"valid": !setup_mode && problems.is_empty(), "setup_mode": setup_mode,
                "problems": problems, "fingerprint": fingerprint}),
                )
            }
        })
        .await?;
    Ok(response)
}

async fn settings_set(
    State(config): State<Arc<ConfigService>>,
    headers: HeaderMap,
    body: std::result::Result<Bytes, BytesRejection>,
) -> Response {
    let body = match json_body(&headers, body) {
        Ok(body) => body,
        Err(error) => return error.response(),
    };
    let request = match config.work(move || Ok(SetRequest::decode(&body))).await {
        Ok(Some(request)) => request,
        Ok(None) => return invalid_body("Invalid settings save request"),
        Err(error) => return ApiError(error).into_response(),
    };
    match config.set(request).await {
        Ok(receipt) => encode(&receipt).unwrap_or_else(|error| ApiError(error).into_response()),
        Err(error) => ApiError(error).into_response(),
    }
}

enum BodyError {
    Unreadable,
    Mime,
}

impl BodyError {
    fn response(self) -> Response {
        match self {
            Self::Unreadable => invalid_body("Could not read the request body"),
            Self::Mime => invalid_body("Expected a JSON request body"),
        }
    }
}

fn json_body(
    headers: &HeaderMap,
    body: std::result::Result<Bytes, BytesRejection>,
) -> std::result::Result<Bytes, BodyError> {
    let body = body.map_err(|_| BodyError::Unreadable)?;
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
    let key = |problem: &Problem| {
        let message = problem.path.is_none().then(|| problem.message.clone());
        (problem.path.clone(), problem.kind, message)
    };
    let mut seen: HashSet<_> = current.iter().map(&key).collect();
    current.extend(
        boot.iter()
            .filter(|problem| seen.insert(key(problem)))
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
    pinned: Option<Extension<Arc<Snapshot>>>,
    active: Option<Extension<ActiveRuntime>>,
    headers: HeaderMap,
    body: std::result::Result<Bytes, BytesRejection>,
) -> Response {
    let service = match state.config() {
        Ok(service) => service,
        Err(error) => return ApiError(error).into_response(),
    };
    let active = match active {
        Some(Extension(active)) => Some(active),
        None => match service.active_runtime() {
            Ok(active) => active,
            Err(error) => return ApiError(error).into_response(),
        },
    };
    let snapshot = match &active {
        Some(active) => active.snapshot.clone(),
        None => match read_snapshot(&service, pinned) {
            Ok(snapshot) => snapshot,
            Err(error) => return operational_error(error),
        },
    };
    let body = match json_body(&headers, body) {
        Ok(body) => body,
        Err(error) => return error.response(),
    };
    let paths = service.clone();
    match service
        .work(move || {
            if body
                .iter()
                .copied()
                .find(|byte| !byte.is_ascii_whitespace())
                != Some(b'{')
            {
                return Ok(invalid_body("Invalid agent resolution request"));
            }
            let body = match serde_json::from_slice::<ResolveAgent>(&body) {
                Ok(body) => body,
                Err(_) => {
                    return Ok(match invalid_preview_text(&body) {
                        Some(field) => failure(StatusCode::BAD_REQUEST, "bad_request", field),
                        None => invalid_body("Invalid agent resolution request"),
                    });
                }
            };
            encode(&resolve(
                &paths,
                &snapshot,
                active.as_ref(),
                state.tools.as_ref(),
                body,
            )?)
        })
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

fn resolve(
    service: &ConfigService,
    snapshot: &Snapshot,
    active: Option<&ActiveRuntime>,
    tools: &dyn ToolExecutor,
    body: ResolveAgent,
) -> Result<Value> {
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
    let provider = match active {
        Some(active) => active.active_provider_config(&model.provider_name)?,
        None => snapshot.provider(&model.provider_name)?,
    };
    let tools = select_agent_tools(tools, &template.tool_refs, overrides.tools.as_deref())?;
    let mut names = tools
        .iter()
        .map(ToolDefinition::effective_llm_name)
        .collect::<Vec<_>>();
    names.sort_unstable();
    let resources = resources::preview(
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
    let provider = provider_view(&provider, body.thinking, overrides.effort.as_deref());
    let yolo = snapshot.effective_yolo(template.yolo, overrides.yolo);
    Ok(json!({
        "template_name": template.name, "model": model.model_name, "model_id": model.model_id,
        "provider_name": model.provider_name, "model_display_name": model.display_name,
        "api_url": provider.api_url, "tools": names,
        "context_window_tokens": model.context_window_tokens, "keep_recent_tokens": model.keep_recent_tokens,
        "thinking": provider.thinking, "reasoning_effort": provider.reasoning_effort, "yolo": yolo,
        "skills_info": resources.skills_info, "skills": resources.skills.iter().map(|skill| &skill.name).collect::<Vec<_>>(),
        "rules": resources.rules.iter().map(|rule| &rule.source.path).collect::<Vec<_>>(), "system_prompt": system_prompt,
    }))
}

pub struct ProviderView<'a> {
    pub api_url: String,
    pub thinking: bool,
    pub reasoning_effort: Option<&'a str>,
}

/// Project public values from the effective provider config selected by the caller.
pub fn provider_view<'a>(
    provider: &'a ProviderConfig,
    thinking: Option<bool>,
    effort: Option<&'a str>,
) -> ProviderView<'a> {
    ProviderView {
        api_url: public_url(provider.base_url.trim_end_matches('/')),
        thinking: thinking.unwrap_or_else(|| configured_thinking(provider)),
        reasoning_effort: effort.or_else(|| {
            provider
                .options
                .get("reasoning_effort")
                .and_then(Value::as_str)
        }),
    }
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

/// Resolve template tools even when an explicit selection replaces them.
pub fn select_agent_tools(
    executor: &dyn ToolExecutor,
    template: &[String],
    overrides: Option<&[String]>,
) -> Result<Vec<ToolDefinition>> {
    let selected = resolve_template_tools(executor, template)?;
    match overrides {
        Some(overrides) => resolve_tools(executor, overrides),
        None => Ok(selected),
    }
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
