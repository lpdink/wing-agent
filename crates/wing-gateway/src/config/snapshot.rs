use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use indexmap::IndexMap;
use serde_json::{Value, json};

use super::{
    catalog::{Problem, Problems, clamp},
    resources::Commands,
};
use crate::boundary::{
    Document, ErrorKind, GatewayError, Result,
    config::{AgentTemplate, ConfigSnapshot, ModelBinding, ProviderConfig, ProviderProtocol},
};

pub struct Snapshot {
    pub(super) generation: u64,
    pub(super) effective: Document,
    pub(super) commands: Commands,
    providers: IndexMap<String, Arc<ProviderConfig>>,
    models: IndexMap<String, ModelBinding>,
    hints: ModelHints,
    templates: IndexMap<String, StoredTemplate>,
    default: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelOrigin {
    Id,
    Recorded,
    Template,
}

pub struct RestoredModel {
    pub binding: ModelBinding,
    pub origin: ModelOrigin,
    pub warning: Option<String>,
}

struct StoredTemplate {
    model_id: String,
    system_prompt: String,
    tool_refs: Vec<String>,
    skill_patterns: Vec<String>,
    rule_patterns: Vec<String>,
    max_turns: Option<i64>,
    yolo: Option<bool>,
}

impl Snapshot {
    /// Resolve session yolo while preserving explicit false at each override level.
    pub fn effective_yolo(&self, template: Option<bool>, override_yolo: Option<bool>) -> bool {
        override_yolo
            .or(template)
            .or_else(|| self.effective.get("yolo").and_then(Value::as_bool))
            .unwrap_or(false)
    }

    pub(super) fn new(effective: Document, commands: Commands, generation: u64) -> Self {
        let providers = items(effective.get("providers"))
            .map(|provider| {
                let mut options = provider.as_object().expect("validated provider").clone();
                let name = take_text(&mut options, "name");
                let protocol = match take_text(&mut options, "protocol").as_str() {
                    "openai" => ProviderProtocol::OpenAi,
                    "anthropic" => ProviderProtocol::Anthropic,
                    _ => unreachable!("validated provider protocol"),
                };
                let base_url = take_text(&mut options, "base_url");
                let api_key = take_text(&mut options, "api_key");
                (
                    name.clone(),
                    Arc::new(ProviderConfig {
                        name,
                        protocol,
                        base_url,
                        api_key,
                        options,
                    }),
                )
            })
            .collect::<IndexMap<_, _>>();
        let models = providers
            .values()
            .flat_map(|provider| {
                items(provider.options.get("models")).map(|spec| {
                    let id = model_id(spec);
                    let binding = binding(provider, spec);
                    (id.to_owned(), binding)
                })
            })
            .collect::<IndexMap<_, _>>();
        let hints = ModelHints::new(models.iter().map(|(id, binding)| {
            (
                id.as_str(),
                binding.model_name.as_str(),
                binding.provider_name.as_str(),
            )
        }));
        let templates = items(effective.get("agents"))
            .map(|agent| {
                let name = text(agent, "name").to_owned();
                let template = StoredTemplate {
                    model_id: text(agent, "model").trim().to_owned(),
                    system_prompt: text(agent, "system_prompt").to_owned(),
                    tool_refs: texts(agent.get("tools")),
                    skill_patterns: texts(agent.get("skills")),
                    rule_patterns: texts(agent.get("rules")),
                    max_turns: agent["max_turns"].as_i64(),
                    yolo: agent["yolo"].as_bool(),
                };
                (name, template)
            })
            .collect::<IndexMap<_, _>>();
        let default = items(effective.get("agents"))
            .find(|agent| agent["default"] == true)
            .map(|agent| text(agent, "name"))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| templates.first().expect("validated nonempty templates").0)
            .to_owned();
        Self {
            generation,
            effective,
            commands,
            providers,
            models,
            hints,
            templates,
            default,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn identify_model(&self, provider_name: &str, model_name: &str) -> Option<&str> {
        let provider = self.providers.get(provider_name)?;
        let spec = items(provider.options.get("models"))
            .find(|model| text(model, "name") == model_name)?;
        Some(model_id(spec))
    }

    /// Resolve stored identity using the same precedence for cold lists and resume.
    pub fn restore_model(
        &self,
        id: Option<&str>,
        provider: Option<&str>,
        name: Option<&str>,
        fallback: &ModelBinding,
    ) -> RestoredModel {
        if let Some(binding) = id.and_then(|id| self.models.get(id.trim())) {
            return RestoredModel {
                binding: binding.clone(),
                origin: ModelOrigin::Id,
                warning: None,
            };
        }
        let Some((provider, name)) = provider.zip(name) else {
            return RestoredModel {
                binding: fallback.clone(),
                origin: ModelOrigin::Template,
                warning: None,
            };
        };
        if let Err(error) = self.provider(provider) {
            return RestoredModel {
                binding: fallback.clone(),
                origin: ModelOrigin::Template,
                warning: Some(error.detail),
            };
        }
        if let Some(binding) = self
            .identify_model(provider, name)
            .and_then(|id| self.models.get(id))
        {
            let warning = id.map(|id| {
                format!(
                    "recorded model id '{}' is not in config; restoring recorded model",
                    clamp(id, 128)
                )
            });
            return RestoredModel {
                binding: binding.clone(),
                origin: ModelOrigin::Recorded,
                warning,
            };
        }
        RestoredModel {
            binding: ModelBinding {
                model_id: None,
                model_name: name.to_owned(),
                provider_name: provider.to_owned(),
                display_name: None,
                vision: false,
                context_window_tokens: fallback.context_window_tokens,
                keep_recent_tokens: fallback.keep_recent_tokens,
            },
            origin: ModelOrigin::Recorded,
            warning: Some(
                "recorded model is not declared by provider; restoring without an id".into(),
            ),
        }
    }

    /// Resolve the template binding first, with an optional explicit request model override.
    pub fn select_template(
        &self,
        name: Option<&str>,
        model_id: Option<&str>,
    ) -> Result<AgentTemplate> {
        let mut template = self.template(name)?;
        if let Some(id) = model_id {
            template.model = self.model(id)?;
        }
        Ok(template)
    }

    pub(super) fn models_document(&self) -> Value {
        let providers = self
            .providers
            .values()
            .map(|provider| {
                let models = items(provider.options.get("models"))
                    .map(|spec| {
                        json!({
                            "id": model_id(spec),
                            "name": spec["name"],
                            "display_name": spec["display_name"],
                            "description": spec["description"],
                            "context_window_tokens": spec["context_window_tokens"],
                            "keep_recent_tokens": spec["keep_recent_tokens"],
                            "capabilities": spec["capabilities"],
                        })
                    })
                    .collect::<Vec<_>>();
                json!({"provider": provider.name, "models": models})
            })
            .collect::<Vec<_>>();
        json!({"providers": providers})
    }

    pub(super) fn agents_document(&self) -> Value {
        json!({"agents": self.templates.keys().collect::<Vec<_>>(), "default_agent": self.default})
    }
}

impl ConfigSnapshot for Snapshot {
    fn generation_id(&self) -> Option<u64> {
        Some(self.generation())
    }

    fn restore_recorded_model(
        &self,
        id: Option<&str>,
        provider: Option<&str>,
        name: Option<&str>,
        fallback: &ModelBinding,
    ) -> Option<ModelBinding> {
        let restored = self.restore_model(id, provider, name, fallback);
        if let Some(warning) = restored.warning {
            super::warn_in_background(format!("restoring recorded session model: {warning}"));
        }
        Some(restored.binding)
    }

    fn model(&self, id: &str) -> Result<ModelBinding> {
        self.models
            .get(id.trim())
            .cloned()
            .ok_or_else(|| invalid(self.hints.unknown(id)))
    }

    fn provider(&self, name: &str) -> Result<Arc<ProviderConfig>> {
        if name.is_empty() {
            return Err(invalid("provider name is required"));
        }
        self.providers
            .get(name)
            .cloned()
            .ok_or_else(|| invalid(format!("provider '{name}' not found")))
    }

    fn template(&self, name: Option<&str>) -> Result<AgentTemplate> {
        let name = name.unwrap_or(&self.default);
        let template = self.templates.get(name).ok_or_else(|| {
            invalid(format!(
                "Agent 模板 '{name}' 不存在。可用模板: {:?}",
                self.templates
                    .keys()
                    .take(11)
                    .map(|key| clamp(key, 128))
                    .collect::<Vec<_>>()
            ))
        })?;
        Ok(AgentTemplate {
            name: name.to_owned(),
            model: self.model(&template.model_id)?,
            system_prompt: template.system_prompt.clone(),
            tool_refs: template.tool_refs.clone(),
            skill_patterns: template.skill_patterns.clone(),
            rule_patterns: template.rule_patterns.clone(),
            max_turns: template.max_turns,
            yolo: template.yolo,
        })
    }

    fn expand_prompt(&self, name: &str, arguments: &str) -> Option<String> {
        self.commands.expand(name, arguments)
    }

    fn effective(&self) -> &Document {
        &self.effective
    }
}

pub(crate) fn provider_model(provider: &ProviderConfig, id: &str) -> Option<ModelBinding> {
    items(provider.options.get("models"))
        .find(|entry| model_id(entry) == id)
        .map(|entry| binding(provider, entry))
}

fn binding(provider: &ProviderConfig, model: &Value) -> ModelBinding {
    ModelBinding {
        model_id: Some(model_id(model).to_owned()),
        model_name: text(model, "name").to_owned(),
        provider_name: provider.name.clone(),
        display_name: model["display_name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned),
        vision: model["capabilities"]["vision"] == true,
        context_window_tokens: token_count(model, "context_window_tokens")
            .expect("validated window"),
        keep_recent_tokens: token_count(model, "keep_recent_tokens").expect("validated retention"),
    }
}

fn token_count(model: &Value, key: &str) -> Option<usize> {
    usize::try_from(model[key].as_u64()?).ok()
}

pub(super) fn validate(config: &Value, problems: &mut Problems) {
    let mut providers = HashSet::new();
    let mut models = IndexMap::new();
    for (i, provider) in items(config.get("providers")).enumerate() {
        let path = format!("providers[{i}]");
        validate_provider(provider, &path, &mut providers, &mut models, problems);
    }
    let hints = ModelHints::new(
        models
            .iter()
            .map(|(id, (name, provider))| (*id, *name, *provider)),
    );
    let mut agents = HashSet::new();
    for (i, agent) in items(config.get("agents")).enumerate() {
        if let Some(name) = agent["name"].as_str()
            && !agents.insert(name)
        {
            problems.push(Problem::field(
                &format!("agents[{i}].name"),
                "duplicate",
                "duplicate agent name",
            ));
        }
        if let Some(id) = agent["model"].as_str()
            && !models.contains_key(id.trim())
        {
            let message = hints.unknown(id);
            problems.push(Problem::field(
                &format!("agents[{i}].model"),
                "unknown_reference",
                message,
            ));
        }
    }
    for (i, entry) in items(config["gateway"]["auth"].get("keys")).enumerate() {
        if let Some(key) = entry["key"].as_str()
            && (key.is_empty() || !printable_ascii(key))
        {
            problems.push(Problem::field(
                &format!("gateway.auth.keys[{i}].key"),
                "invalid_value",
                "API key must contain only ASCII printable characters (0x20-0x7E)",
            ));
        }
    }
    if let Some(hosts) = config["fleet"]["hosts"].as_object() {
        for (alias, host) in hosts {
            if let Some(key) = host["api_key"].as_str()
                && !printable_ascii(key)
            {
                problems.push(Problem::field(
                    &format!("fleet.hosts[{}].api_key", json!(alias)),
                    "invalid_value",
                    "API key must contain only ASCII printable characters (0x20-0x7E)",
                ));
            }
        }
    }
    if config["tool_result_truncate"]["keep_chars"]
        .as_i64()
        .is_some_and(|n| n < 0)
    {
        problems.push(Problem::field(
            "tool_result_truncate.keep_chars",
            "invalid_value",
            "keep_chars must be >= 0",
        ));
    }
}

fn validate_provider<'a>(
    provider: &'a Value,
    path: &str,
    providers: &mut HashSet<&'a str>,
    models: &mut IndexMap<&'a str, (&'a str, &'a str)>,
    problems: &mut Problems,
) {
    let name = text(provider, "name");
    if provider["name"].is_string() {
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            problems.push(Problem::field(
                &format!("{path}.name"),
                "invalid_value",
                "provider name must match ^[a-zA-Z0-9_-]+$",
            ));
        } else if !providers.insert(name) {
            problems.push(Problem::field(
                &format!("{path}.name"),
                "duplicate",
                "duplicate provider name",
            ));
        }
    }
    if provider["image_max_bytes"].as_i64().is_some_and(|n| n <= 0) {
        problems.push(Problem::field(
            &format!("{path}.image_max_bytes"),
            "invalid_value",
            "image_max_bytes must be > 0 when set",
        ));
    }
    let mut call_names = HashSet::new();
    for (index, spec) in items(provider.get("models")).enumerate() {
        let path = format!("{path}.models[{index}]");
        let call_name = text(spec, "name");
        if !spec["name"].is_string() {
            continue;
        }
        if call_name.is_empty() || call_name.trim() != call_name {
            problems.push(Problem::field(
                &format!("{path}.name"),
                "invalid_value",
                "model name must be non-empty and have no leading/trailing whitespace",
            ));
        } else if !call_names.insert(call_name) {
            problems.push(Problem::field(
                &format!("{path}.name"),
                "duplicate",
                format!("duplicate model name: '{}'", clamp(call_name, 128)),
            ));
        }
        let explicit = spec["id"].as_str();
        let id = model_id(spec);
        let id_path = format!("{path}.{}", if explicit.is_some() { "id" } else { "name" });
        if explicit.is_some()
            && (id.is_empty()
                || id.trim() != id
                || id.chars().count() > 128
                || id.chars().any(|c| c < ' ' || c == '\x7f'))
        {
            problems.push(Problem::field(&id_path, "invalid_value", "model id must be non-empty, at most 128 characters, and contain no control characters or surrounding whitespace"));
        }
        if let Some((_, owner)) = models.get(id) {
            let shown_id = clamp(id, 128);
            let shown_name = clamp(name, 128);
            let shown_owner = clamp(owner, 128);
            let message = if *owner == name {
                format!(
                    "duplicate model id '{shown_id}' declared twice by provider '{shown_name}'."
                )
            } else {
                format!(
                    "duplicate model id '{shown_id}': declared by provider '{shown_owner}' and provider '{shown_name}'."
                )
            };
            let shown_call = clamp(call_name, 128);
            let mut problem = Problem::field(
                &id_path,
                "duplicate",
                format!(
                    "{message}\nGive one an explicit id, e.g.:\n  - id: {shown_name}-{shown_call}\n    name: {shown_call}"
                ),
            );
            problem.public_message = Some(
                message
                    .chars()
                    .map(|character| {
                        if character.is_control() {
                            '�'
                        } else {
                            character
                        }
                    })
                    .collect(),
            );
            problem.hint = Some("给其中一个声明显式 id（id 是全局唯一引用词）");
            problems.push(problem);
        } else {
            models.insert(id, (call_name, name));
        }
        let window = token_count(spec, "context_window_tokens");
        let keep = token_count(spec, "keep_recent_tokens");
        if let (Some(window), Some(keep)) = (window, keep)
            && keep >= window
        {
            problems.push(Problem::field(&format!("{path}.keep_recent_tokens"), "invalid_value", format!("model '{}': keep_recent_tokens ({keep}) must be less than context_window_tokens ({window})", clamp(call_name, 128))));
        }
    }
}

struct ModelHints {
    available: String,
    calls: HashMap<String, CallHints>,
}

#[derive(Default)]
struct CallHints {
    entries: Vec<(String, String)>,
    more: bool,
}

impl ModelHints {
    fn new<'a>(refs: impl Iterator<Item = (&'a str, &'a str, &'a str)>) -> Self {
        let mut ids = Vec::new();
        let mut calls: HashMap<String, CallHints> = HashMap::new();
        for (id, name, provider) in refs {
            if ids.len() < 10 {
                ids.push(clamp(id, 96));
            } else if ids.len() == 10 {
                ids.push("…".into());
            }
            let call = calls.entry(name.to_owned()).or_default();
            if call.entries.len() < 8 {
                call.entries
                    .push((clamp(id, 96).into_owned(), clamp(provider, 64).into_owned()));
            } else {
                call.more = true;
            }
        }
        Self {
            available: ids.join(", "),
            calls,
        }
    }

    fn unknown(&self, id: &str) -> String {
        let shown = clamp(id, 128);
        let mut message = format!(
            "unknown model id '{shown}'; available ids: {}",
            self.available
        );
        if let Some(call) = self.calls.get(id.trim()) {
            let single = call.entries.len() == 1;
            let noun = if single { "model id" } else { "model ids" };
            let target = if single {
                format!("send '{}'", call.entries[0].0)
            } else {
                "send one of those ids".into()
            };
            let mut described = call
                .entries
                .iter()
                .map(|(id, provider)| format!("'{id}' (provider '{provider}')"))
                .collect::<Vec<_>>()
                .join(" and ");
            if call.more {
                described.push_str(" and …");
            }
            message.push_str(&format!("; note: '{shown}' is the call name of {noun} {described} — declare an explicit id or {target}"));
        }
        message
    }
}

fn printable_ascii(key: &str) -> bool {
    key.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

fn model_id(spec: &Value) -> &str {
    spec["id"].as_str().unwrap_or_else(|| text(spec, "name"))
}

fn take_text(doc: &mut Document, key: &str) -> String {
    match doc.shift_remove(key) {
        Some(Value::String(text)) => text,
        _ => unreachable!("validated provider field {key}"),
    }
}

pub(super) fn invalid(message: impl Into<String>) -> GatewayError {
    GatewayError::new(ErrorKind::InvalidInput, message)
}

pub(super) fn items(value: Option<&Value>) -> impl Iterator<Item = &Value> {
    value.and_then(Value::as_array).into_iter().flatten()
}

pub(super) fn texts(value: Option<&Value>) -> Vec<String> {
    items(value)
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

pub(super) fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}
