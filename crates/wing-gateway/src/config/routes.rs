use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Request, State, rejection::JsonRejection},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Value, json};

use super::{
    BootMode, ConfigService, Disk, Problem, catalog, public_url, resources, snapshot::invalid,
};
use crate::boundary::{
    Document, ErrorKind, GatewayError, Result,
    config::{ConfigSnapshot, ProviderConfig, ProviderProtocol},
    model::ToolDefinition,
    tools::ToolExecutor,
};

#[derive(Clone)]
struct RouteState {
    config: Arc<ConfigService>,
    tools: Arc<dyn ToolExecutor>,
}

pub fn routes(config: Arc<ConfigService>, tools: Arc<dyn ToolExecutor>) -> Router {
    operational_routes(config.clone(), tools).merge(settings_routes(config, None))
}

pub(crate) fn operational_routes(
    config: Arc<ConfigService>,
    tools: Arc<dyn ToolExecutor>,
) -> Router {
    Router::new()
        .route("/api/models", get(models))
        .route("/api/agents", get(agents))
        .route("/api/commands", get(commands))
        .route("/api/agent/resolve", post(resolve_agent))
        .route("/api/system/reload", post(reload))
        .route_layer(middleware::from_fn_with_state(
            config.clone(),
            require_normal,
        ))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(RouteState { config, tools })
}

pub(crate) fn settings_routes(
    config: Arc<ConfigService>,
    runtime_problem: Option<Problem>,
) -> Router {
    Router::new()
        .route("/api/settings/schema", get(settings_schema))
        .route("/api/settings/get", get(settings_get))
        .route("/api/settings/status", get(settings_status))
        .layer(Extension(runtime_problem))
        .with_state(config)
}

async fn require_normal(
    State(config): State<Arc<ConfigService>>,
    request: Request,
    next: Next,
) -> Response {
    if matches!(config.mode(), BootMode::Setup { .. }) {
        return failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "setup_mode",
            config.setup_detail(),
        );
    }
    next.run(request).await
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
    let snapshot = state.config.current()?;
    Ok(state
        .config
        .work(move || encode(&snapshot.models_document()))
        .await?)
}

async fn agents(State(state): State<RouteState>) -> ApiResult {
    let snapshot = state.config.current()?;
    Ok(state
        .config
        .work(move || encode(&snapshot.agents_document()))
        .await?)
}

async fn commands(State(state): State<RouteState>) -> ApiResult {
    let snapshot = state.config.current()?;
    Ok(state
        .config
        .work(move || encode(&json!({"commands": snapshot.commands.list().collect::<Vec<_>>() })))
        .await?)
}

async fn reload(State(state): State<RouteState>) -> ApiResult {
    Ok(encode(&state.config.reload().await?)?)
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

async fn settings_get(
    State(config): State<Arc<ConfigService>>,
    Extension(runtime_problem): Extension<Option<Problem>>,
) -> ApiResult {
    settings_read(config, runtime_problem, true).await
}

async fn settings_status(
    State(config): State<Arc<ConfigService>>,
    Extension(runtime_problem): Extension<Option<Problem>>,
) -> ApiResult {
    settings_read(config, runtime_problem, false).await
}

async fn settings_read(
    config: Arc<ConfigService>,
    runtime_problem: Option<Problem>,
    include_values: bool,
) -> ApiResult {
    let service = config.clone();
    let response = config.work(move || {
        let Disk { raw, fingerprint, mut problems, .. } = Disk::read(service.config_path());
        let setup_mode = runtime_problem.is_some() || matches!(service.mode(), BootMode::Setup { .. });
        problems.extend(runtime_problem);
        if let BootMode::Setup { problems: boot_problems, .. } = service.mode() {
            merge_problems(&mut problems, boot_problems);
        }
        if include_values {
            let mut secrets = Document::new();
            let values = catalog::root().masked(raw.as_ref(), "", &mut secrets).unwrap_or_else(|| json!({}));
            encode(&json!({"values": values, "secrets": secrets, "problems": problems, "setup_mode": setup_mode,
                "fingerprint": fingerprint, "config_path": service.config_path().to_string_lossy()}))
        } else {
            encode(&json!({"valid": !setup_mode && problems.is_empty(), "setup_mode": setup_mode,
                "problems": problems, "fingerprint": fingerprint}))
        }
    }).await?;
    Ok(response)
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
    _max_turns: Option<i64>,
}

#[derive(Deserialize)]
struct ResolveAgent {
    template: Option<String>,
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

fn optional_integer<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<i64>, D::Error> {
    Option::<Value>::deserialize(deserializer)?
        .map(|value| {
            catalog::integer(&value).ok_or_else(|| de::Error::custom("expected an integer"))
        })
        .transpose()
}

async fn resolve_agent(
    State(state): State<RouteState>,
    body: std::result::Result<Json<ResolveAgent>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => {
            let status = error.status();
            let description = error.body_text();
            if description.contains("surrogate")
                || description.contains("unicode code point")
                || description.contains("unexpected end of hex escape")
            {
                return failure(
                    StatusCode::BAD_REQUEST,
                    "bad_request",
                    "workspace, template and agent override must be UTF-8 encodable".into(),
                );
            }
            let (status, code) = if status == StatusCode::PAYLOAD_TOO_LARGE {
                (status, "payload_too_large")
            } else {
                (StatusCode::UNPROCESSABLE_ENTITY, "validation_error")
            };
            return failure(status, code, "Invalid agent resolution request".into());
        }
    };
    let service = state.config.clone();
    match state
        .config
        .work(move || encode(&resolve(&service, state.tools.as_ref(), body)?))
        .await
    {
        Ok(result) => result,
        Err(error) => ApiError(error).into_response(),
    }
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
