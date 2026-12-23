use std::{
    collections::HashSet,
    fs::OpenOptions,
    future::Future,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use chrono::{DateTime, Local};
use reqwest::{Url, header::HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result,
    agent::AgentSettings,
    config::{ConfigSnapshot, ProviderProtocol},
    model::{CachePart, CacheSource, ModelContent, ModelMessage},
};

use super::{
    ConfigurationCommitted, Factory, InstalledResources, Runtime, ToolChangeUncertain,
    check_cancel,
    history::{Append, compute, message_record, object},
    tool_schema,
};
use crate::config::Resources;

const SKILLS_HEADER: &str = concat!(
    "# Agent Skills\nThe agent skills are a collection of folds of instructions, scripts, ",
    "and resources that you can load dynamically to improve performance on specialized tasks. ",
    "Each agent skill has a `SKILL.md` file in its folder that describes how to use the skill. ",
    "Read its `SKILL.md` file if necessarily."
);
const MAX_PROMPT_BYTES: usize = 4 * 1024 * 1024;
const MAX_RESOURCES: usize = 256;

#[derive(Deserialize)]
struct Skill {
    name: String,
    description: String,
}

#[derive(Clone)]
pub(super) struct Prompt {
    pub(super) resources: InstalledResources,
    pub(super) parts: Arc<[CachePart]>,
}

impl Prompt {
    pub(super) fn message(&self) -> ModelMessage {
        ModelMessage {
            uuid: None,
            content: ModelContent::System(self.resources.system_prompt.to_string()),
        }
    }
}

impl Factory {
    pub(super) fn configuration(&self) -> Result<(Arc<dyn ConfigSnapshot>, Option<u64>)> {
        let config = self.deps.config.snapshot()?;
        let generation = config.generation_id();
        Ok((config, generation))
    }

    pub(super) fn check_generation(&self, generation: Option<u64>) -> Result<()> {
        if self.deps.config.latest_snapshot()?.generation_id() != generation {
            return Err(GatewayError::new(
                ErrorKind::Conflict,
                "configuration changed while preparing the agent request; retry the update",
            ));
        }
        Ok(())
    }

    pub(super) fn check_provider(&self, config: &dyn ConfigSnapshot, name: &str) -> Result<()> {
        let provider = config.provider(name)?;
        if self.config_service.is_none() && !self.reload_resources_explicitly {
            return Ok(());
        }

        // Keep data-only rejection aligned with S5 Transport::new until it exposes preflight.
        let invalid = |field| {
            GatewayError::new(
                ErrorKind::InvalidInput,
                format!("invalid upstream provider configuration ({field})"),
            )
        };
        let url = Url::parse(&provider.base_url).map_err(|_| invalid("base_url"))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.cannot_be_a_base()
        {
            return Err(invalid("base_url"));
        }
        HeaderValue::from_str(&provider.api_key).map_err(|_| invalid("api_key"))?;
        let options = &provider.options;
        if provider.protocol == ProviderProtocol::Anthropic {
            if let Some(version) = options.get("anthropic_version").and_then(Value::as_str) {
                HeaderValue::from_str(version).map_err(|_| invalid("anthropic_version"))?;
            }
        } else if config
            .effective()
            .get("user_agent")
            .and_then(|value| value["preset"].as_str())
            .is_some_and(|preset| !matches!(preset, "opencode" | "qwen-code"))
        {
            return Err(invalid("user_agent.preset"));
        }
        if let Some(connections) = options
            .get("max_connections")
            .filter(|value| !value.is_null())
            && connections
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .is_none_or(|value| !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&value))
        {
            return Err(invalid("max_connections"));
        }
        if options
            .get("max_retries")
            .and_then(Value::as_i64)
            .is_some_and(|value| value >= i64::from(u32::MAX))
        {
            return Err(invalid("max_retries"));
        }
        for field in ["timeout_first_chunk", "timeout_total", "max_retry_delay"] {
            if let Some(seconds) = options.get(field).and_then(Value::as_f64)
                && Duration::try_from_secs_f64(seconds.max(0.0))
                    .ok()
                    .is_none_or(|duration| duration.as_secs() > i32::MAX as u64)
            {
                return Err(invalid(field));
            }
        }
        Ok(())
    }

    pub(super) async fn load_prompt(
        &self,
        settings: &AgentSettings,
        generation: Option<u64>,
        cancel: &CancellationToken,
    ) -> Result<Prompt> {
        let settings = settings.clone();
        wait_for_preparation(cancel, async {
            let workspace = settings.workspace.clone();
            let skills = settings.skill_patterns.clone();
            let rules = settings.rule_patterns.clone();
            let resources = if let Some(source) = &self.resources {
                source
                    .clone()
                    .load_resources(workspace, skills, rules)
                    .await?
            } else if let Some(service) = &self.config_service {
                let service = service.upgrade().ok_or_else(|| {
                    GatewayError::new(ErrorKind::Unavailable, "configuration service is closed")
                })?;
                service.load_resources(workspace, skills, rules).await?
            } else {
                return compute(&self.workers, cancel, move || load_from_paths(&settings)).await;
            };
            compute(&self.workers, cancel, move || {
                from_resources(&settings, resources, generation)
            })
            .await
        })
        .await
    }
}

impl Runtime {
    pub(super) async fn apply_prepared_resources(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if self.request_blocked || cancel.is_cancelled() {
            return Ok(());
        }
        let Some(refresh) = &self.control.resources else {
            return Ok(());
        };
        let Some(prepared) = refresh.prepared() else {
            return Ok(());
        };
        let (prompt, steer) = prepared.as_ref();
        let generation = prompt.resources.generation;
        if self.factory.deps.config.latest_snapshot()?.generation_id() != generation {
            refresh.finish(&prepared);
            return Ok(());
        }
        let current = self.control.stored_prefix()?.messages;
        let ready = prompt.clone();
        let messages = compute(&self.factory.workers, cancel, move || {
            Ok(std::iter::once(ready.message())
                .chain(current.iter().skip(1).cloned())
                .collect())
        })
        .await?;
        check_cancel(cancel)?;
        if self.factory.deps.config.latest_snapshot()?.generation_id() == generation
            && refresh.finish(&prepared)
        {
            self.prompt = prompt.clone();
            self.steer = *steer;
            self.install_prefix(messages);
        }
        Ok(())
    }

    /// With no overrides, refreshes only after a new S7 configuration generation.
    pub(super) async fn refresh_request_configuration(
        &mut self,
        incoming: Option<AgentSettings>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.apply_prepared_resources(cancel).await?;
        if self.factory.reload_resources_explicitly && incoming.is_none() && !self.request_blocked {
            return Ok(());
        }
        self.refresh_configuration(incoming, false, cancel).await
    }

    pub(super) async fn refresh_configuration(
        &mut self,
        incoming: Option<AgentSettings>,
        rebind_tools: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.check_not_fenced()?;
        check_cancel(cancel)?;
        let (config, generation) = self.factory.configuration()?;
        let new_generation = self.request_blocked || self.prompt.resources.generation != generation;
        if incoming.is_none() && !new_generation {
            return Ok(());
        }
        let mut enabled_steer = steer(config.as_ref());
        let mut settings = incoming.unwrap_or_else(|| self.settings.as_ref().clone());
        let changed_model = validate_model(config.as_ref(), &self.settings, &settings)?;
        if changed_model || (new_generation && !self.factory.reload_resources_explicitly) {
            self.factory
                .check_provider(config.as_ref(), &settings.model.provider_name)?;
        }
        let tools = if !rebind_tools && settings.tool_refs == self.settings.tool_refs {
            self.tools.clone()
        } else {
            self.factory.resolve_tools(&settings)?
        };
        if self.settings.workspace != settings.workspace
            && let Some(workspace) = settings.workspace.take()
        {
            settings.workspace = Some(
                wait_for_preparation(
                    cancel,
                    compute(&self.factory.workers, cancel, move || {
                        validate_workspace(workspace)
                    }),
                )
                .await?,
            );
        }
        let current = self.control.stored_prefix()?.messages;
        let prompt_changed = new_generation
            || self.settings.system_prompt != settings.system_prompt
            || self.settings.append_system_prompt != settings.append_system_prompt
            || self.settings.workspace != settings.workspace
            || self.settings.rule_patterns != settings.rule_patterns
            || self.settings.skill_patterns != settings.skill_patterns;
        let (mut replacement, mut messages) = if prompt_changed {
            let prompt = self
                .factory
                .load_prompt(&settings, generation, cancel)
                .await?;
            let (prompt, messages) = wait_for_preparation(
                cancel,
                compute(&self.factory.workers, cancel, move || {
                    let messages = std::iter::once(prompt.message())
                        .chain(current.iter().skip(1).cloned())
                        .collect();
                    Ok((prompt, messages))
                }),
            )
            .await?;
            (Some(prompt), messages)
        } else {
            (None, current)
        };
        let active = messages.iter().any(|message| {
            matches!(
                &message.content,
                ModelContent::User { .. } | ModelContent::Assistant(_)
            )
        });
        let reminder = if active && !Arc::ptr_eq(&tools, &self.tools) {
            let old = self.declared_tools.clone();
            let next = tools.clone();
            compute(&self.factory.workers, cancel, move || {
                tool_schema::reminder(&old, &next)
            })
            .await?
        } else {
            None
        };
        self.factory.check_generation(generation)?;
        check_cancel(cancel)?;
        let mut committed_error = None;
        if let Some(content) = reminder {
            let record = message_record(
                "user",
                object(json!({"content": content, "sender": "system"})),
            );
            let reminder_uuid = record["uuid"].as_str().unwrap().to_owned();
            let factory = self.factory.clone();
            messages = self
                .append_messages(messages, vec![record], Append::Regular, cancel, move || {
                    factory.check_generation(generation)
                })
                .await
                .map_err(|error| {
                    if error.kind == ErrorKind::WriteUncertain {
                        GatewayError {
                            kind: error.kind,
                            detail: format!(
                                "tool reminder {reminder_uuid} could not be confirmed: {}",
                                error.detail
                            ),
                            source: Some(
                                ToolChangeUncertain {
                                    reminder_uuid: reminder_uuid.clone(),
                                    write_error: error,
                                }
                                .into(),
                            ),
                        }
                    } else {
                        error
                    }
                })?;
            if self.factory.check_generation(generation).is_err() {
                match self
                    .reprepare_committed_prompt(&settings, messages.clone())
                    .await
                {
                    Ok((prompt, prefix, steer)) => {
                        replacement = Some(prompt);
                        messages = prefix;
                        enabled_steer = steer;
                    }
                    Err(refresh_error) => {
                        committed_error = Some(ConfigurationCommitted {
                            reminder_uuid,
                            refresh_error,
                        });
                    }
                }
            }
        }
        if !active {
            self.declared_tools = tools.clone();
        }
        if let Some(refresh) = &self.control.resources {
            refresh.reset(settings.clone());
        }
        self.settings = Arc::new(settings);
        self.tools = tools;
        self.steer = enabled_steer;
        self.request_blocked = committed_error.is_some();
        if let Some(prompt) = replacement {
            self.prompt = prompt;
        }
        self.install_prefix(messages);
        committed_error.map_or(Ok(()), |error| {
            Err(GatewayError {
                kind: ErrorKind::Unavailable,
                detail: error.to_string(),
                source: Some(error.into()),
            })
        })
    }

    async fn reprepare_committed_prompt(
        &self,
        settings: &AgentSettings,
        messages: Arc<[ModelMessage]>,
    ) -> Result<(Prompt, Arc<[ModelMessage]>, bool)> {
        let (config, generation) = self.factory.configuration()?;
        self.factory
            .check_provider(config.as_ref(), &settings.model.provider_name)?;
        let token = CancellationToken::new();
        let prompt = self
            .factory
            .load_prompt(settings, generation, &token)
            .await?;
        let (prompt, prefix) = compute(&self.factory.workers, &token, move || {
            let prefix = std::iter::once(prompt.message())
                .chain(messages.iter().skip(1).cloned())
                .collect();
            Ok((prompt, prefix))
        })
        .await?;
        self.factory.check_generation(generation)?;
        Ok((prompt, prefix, steer(config.as_ref())))
    }
}

pub(super) fn steer(config: &dyn ConfigSnapshot) -> bool {
    config
        .effective()
        .get("steer")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true)
}

async fn wait_for_preparation<T>(
    cancel: &CancellationToken,
    prepare: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(super::cancelled()),
        result = prepare => result,
    }
}

fn validate_model(
    config: &dyn ConfigSnapshot,
    old: &AgentSettings,
    settings: &AgentSettings,
) -> Result<bool> {
    let model = &settings.model;
    let old = &old.model;
    if model.model_id == old.model_id
        && model.provider_name == old.provider_name
        && model.model_name == old.model_name
    {
        return Ok(false);
    }
    if let Some(id) = &model.model_id {
        let configured = config.model(id)?;
        if configured.provider_name != model.provider_name
            || configured.model_name != model.model_name
        {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "model binding does not match configuration",
            ));
        }
    }
    Ok(true)
}

fn validate_workspace(workspace: PathBuf) -> Result<PathBuf> {
    let resolved = workspace.canonicalize().map_err(|error| {
        GatewayError::new(
            ErrorKind::InvalidInput,
            format!("cannot resolve workspace {}: {error}", workspace.display()),
        )
    })?;
    if !resolved.is_dir() || resolved.to_str().is_none() {
        return Err(GatewayError::new(
            ErrorKind::InvalidInput,
            "workspace must be a UTF-8 directory",
        ));
    }
    Ok(resolved)
}

fn from_resources(
    settings: &AgentSettings,
    resources: Resources,
    generation: Option<u64>,
) -> Result<Prompt> {
    let append = settings
        .append_system_prompt
        .as_deref()
        .unwrap_or_default()
        .trim();
    let system = [
        settings.system_prompt.as_str(),
        append,
        &resources.rules_prompt,
        &resources.skills_prompt,
    ];
    let bytes =
        system
            .iter()
            .filter(|part| !part.is_empty())
            .try_fold(0_usize, |total, part| {
                total
                    .checked_add(part.len() + if total == 0 { 0 } else { 2 })
                    .filter(|&size| size <= MAX_PROMPT_BYTES)
                    .ok_or_else(budget_error)
            })?;
    let mut rendered = String::with_capacity(bytes);
    for part in system.into_iter().filter(|part| !part.is_empty()) {
        if !rendered.is_empty() {
            rendered.push_str("\n\n");
        }
        rendered.push_str(part);
    }
    let rules = resources
        .rules
        .iter()
        .map(|rule| rule.source.path.clone())
        .collect();
    let skills = resources
        .skills
        .iter()
        .map(|skill| skill.name.clone())
        .collect();
    let mut parts = initial_parts(settings, append);
    for rule in resources.rules {
        let label = format!("rules:{}", rule.source.path);
        let text = format!("{}\n\n{}", rule.source.path, rule.content);
        parts.push(cache_part(label, &text, Some(rule.source)));
    }
    for skill in resources.skills {
        let block = skill.prompt_block();
        parts.push(cache_part(
            format!("skills:{}", skill.name),
            &block,
            Some(skill.source),
        ));
    }
    Ok(Prompt {
        resources: InstalledResources {
            generation,
            system_prompt: rendered.into(),
            rules,
            skills,
            skills_info: resources.skills_info.into(),
        },
        parts: parts.into(),
    })
}

fn initial_parts(settings: &AgentSettings, append: &str) -> Vec<CachePart> {
    [
        ("system:base", settings.system_prompt.as_str()),
        ("system:append", append),
    ]
    .into_iter()
    .filter(|(_, text)| !text.is_empty())
    .map(|(label, text)| cache_part(label.into(), text, None))
    .collect()
}

fn load_from_paths(settings: &AgentSettings) -> Result<Prompt> {
    let append = settings.append_system_prompt.as_deref().unwrap_or_default();
    let initial = settings.system_prompt.len().saturating_add(append.len());
    let mut remaining = MAX_PROMPT_BYTES
        .checked_sub(initial)
        .ok_or_else(budget_error)?;
    let mut parts = initial_parts(settings, append);
    let mut rules = Vec::new();
    for path in paths(&settings.rule_patterns, settings.workspace.as_deref())? {
        let (content, source) = read(&path, &mut remaining)?;
        let label = format!("rules:{}", source.path);
        let section = format!("{}\n\n{content}", source.path);
        parts.push(cache_part(label, &section, Some(source)));
        rules.push(section);
    }
    let mut skills = Vec::new();
    let mut names = HashSet::new();
    for path in paths(&settings.skill_patterns, settings.workspace.as_deref())? {
        let (content, mut source) = read(&path, &mut remaining)?;
        let Some((header, _)) = content
            .strip_prefix("---\n")
            .and_then(|text| text.split_once("\n---"))
        else {
            tracing::warn!(path = %path.display(), "skill has no YAML front matter");
            continue;
        };
        let skill = match serde_yaml_ng::from_str::<Skill>(header) {
            Ok(skill) if !skill.name.is_empty() && !skill.description.is_empty() => skill,
            _ => {
                tracing::warn!(path = %path.display(), "skill front matter has no valid name and description");
                continue;
            }
        };
        if !names.insert(skill.name.clone()) {
            tracing::warn!(path = %path.display(), "duplicate skill name");
            continue;
        }
        let dir = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_string_lossy();
        let block = format!(
            "## {}\n{}\nMore detail in: \"{dir}/SKILL.md\" ",
            skill.name, skill.description
        );
        source.path = dir.into_owned();
        parts.push(cache_part(
            format!("skills:{}", skill.name),
            &block,
            Some(source),
        ));
        skills.push(block);
    }
    if !skills.is_empty() {
        skills.insert(0, SKILLS_HEADER.into());
    }
    let rules = rules.join("\n\n");
    let skills = skills.join("\n");
    let system = [settings.system_prompt.as_str(), append, &rules, &skills]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if system.len() > MAX_PROMPT_BYTES {
        return Err(budget_error());
    }
    Ok(Prompt {
        resources: InstalledResources {
            generation: None,
            system_prompt: system.into(),
            skills: parts
                .iter()
                .filter_map(|part| part.label.strip_prefix("skills:").map(str::to_owned))
                .collect(),
            rules: resource_paths(&parts, "rules:"),
            skills_info: "".into(),
        },
        parts: parts.into(),
    })
}

fn paths(patterns: &[String], workspace: Option<&Path>) -> Result<Vec<PathBuf>> {
    if patterns.len() > MAX_RESOURCES {
        return Err(budget_error());
    }
    let mut files = Vec::new();
    for pattern in patterns {
        let expanded = if let Some(rest) = pattern.strip_prefix("~/") {
            dirs::home_dir()
                .ok_or_else(|| {
                    GatewayError::new(
                        ErrorKind::Unavailable,
                        "cannot resolve home for prompt resource",
                    )
                })?
                .join(rest)
        } else {
            PathBuf::from(pattern)
        };
        let path =
            workspace.map_or_else(|| expanded.clone(), |workspace| workspace.join(&expanded));
        let pattern = path.to_str().ok_or_else(|| {
            GatewayError::new(ErrorKind::InvalidInput, "prompt resource path is not UTF-8")
        })?;
        let matches = glob::glob_with(
            pattern,
            glob::MatchOptions {
                require_literal_leading_dot: true,
                ..glob::MatchOptions::new()
            },
        )
        .map_err(|error| {
            GatewayError::new(
                ErrorKind::InvalidInput,
                format!("invalid prompt resource glob: {error}"),
            )
        })?;
        let start = files.len();
        for entry in matches {
            let path = entry.map_err(|error| {
                GatewayError::new(
                    ErrorKind::Unavailable,
                    format!("cannot scan prompt resource: {error}"),
                )
            })?;
            if files.len() >= MAX_RESOURCES {
                return Err(budget_error());
            }
            if !path.is_file() {
                tracing::warn!(path = %path.display(), "prompt resource match is not a readable file");
                continue;
            }
            files.push(path);
        }
        files[start..].sort_unstable();
    }
    Ok(files)
}

fn read(path: &Path, remaining: &mut usize) -> Result<(String, CacheSource)> {
    let error = |error| {
        GatewayError::new(
            ErrorKind::Unavailable,
            format!("cannot read prompt resource {}: {error}", path.display()),
        )
    };
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(error)?;
    let metadata = file.metadata().map_err(error)?;
    if !metadata.is_file() {
        return Err(GatewayError::new(
            ErrorKind::InvalidInput,
            "prompt resource must be a regular file",
        ));
    }
    let mut content = String::new();
    file.take(*remaining as u64 + 1)
        .read_to_string(&mut content)
        .map_err(error)?;
    *remaining = remaining
        .checked_sub(content.len())
        .ok_or_else(budget_error)?;
    let source = CacheSource {
        path: path.to_string_lossy().into_owned(),
        mtime: metadata.modified().ok().map(|time| {
            DateTime::<Local>::from(time)
                .naive_local()
                .to_string()
                .replace(' ', "T")
        }),
        size: Some(metadata.len()),
    };
    Ok((content.replace("\r\n", "\n").replace('\r', "\n"), source))
}

fn cache_part(label: String, text: &str, source: Option<CacheSource>) -> CachePart {
    let canonical = serde_json::to_string(text).expect("strings serialize as JSON");
    let digest = Sha256::digest(canonical);
    let sha = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    CachePart {
        label,
        sha,
        chars: text.chars().count(),
        source,
    }
}

fn budget_error() -> GatewayError {
    GatewayError::new(
        ErrorKind::Overloaded,
        "agent system prompt resources exceed their budget",
    )
}

fn resource_paths(parts: &[CachePart], prefix: &str) -> Arc<[String]> {
    parts
        .iter()
        .filter_map(|part| {
            part.label
                .starts_with(prefix)
                .then_some(part.source.as_ref())
                .flatten()
                .map(|source| source.path.clone())
        })
        .collect()
}
