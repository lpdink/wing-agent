use std::{
    collections::HashSet,
    fs::OpenOptions,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::{DateTime, Local};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result,
    agent::{AgentControl, AgentSettings},
    config::ConfigSnapshot,
    model::{CachePart, CacheSource, ModelContent, ModelMessage},
};

use super::{Factory, Runtime, check_cancel, history::compute};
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

pub(super) struct Prompt {
    pub(super) system: Arc<str>,
    pub(super) parts: Arc<[CachePart]>,
    generation: Option<u64>,
}

impl Prompt {
    pub(super) fn message(&self) -> ModelMessage {
        ModelMessage {
            uuid: None,
            content: ModelContent::System(self.system.to_string()),
        }
    }
}

impl Factory {
    pub(super) fn configuration(&self) -> Result<(Arc<dyn ConfigSnapshot>, Option<u64>)> {
        if let Some(service) = &self.config_service {
            let config = service.current()?;
            let generation = config.generation();
            Ok((config, Some(generation)))
        } else {
            Ok((self.deps.config.snapshot()?, None))
        }
    }

    pub(super) fn check_generation(&self, generation: Option<u64>) -> Result<()> {
        if let Some(service) = &self.config_service
            && Some(service.current()?.generation()) != generation
        {
            return Err(GatewayError::new(
                ErrorKind::Conflict,
                "configuration changed while preparing the agent request; retry the update",
            ));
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
        if let Some(service) = &self.config_service {
            let resources = service
                .load_resources(
                    settings.workspace.clone(),
                    settings.skill_patterns.clone(),
                    settings.rule_patterns.clone(),
                )
                .await?;
            check_cancel(cancel)?;
            return compute(&self.workers, cancel, move || {
                from_resources(&settings, resources, generation)
            })
            .await;
        }
        compute(&self.workers, cancel, move || load_from_paths(&settings)).await
    }
}

impl Runtime {
    /// With no overrides, refreshes only after a new S7 configuration generation.
    pub(super) async fn refresh_request_configuration(
        &mut self,
        incoming: Option<AgentSettings>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.check_not_fenced()?;
        check_cancel(cancel)?;
        let (config, generation) = self.factory.configuration()?;
        let new_generation = self.prompt.generation != generation;
        if incoming.is_none() && !new_generation {
            return Ok(());
        }
        let steer = steer(config.as_ref());
        let (mut settings, tools) = if let Some(settings) = incoming {
            validate_model(config.as_ref(), &self.settings, &settings)?;
            let tools = self.factory.resolve_tools(&settings)?;
            (settings, tools)
        } else {
            (self.settings.clone(), self.tools.clone())
        };
        if self.settings.workspace != settings.workspace
            && let Some(workspace) = settings.workspace.take()
        {
            settings.workspace = Some(
                compute(&self.factory.workers, cancel, move || {
                    validate_workspace(workspace)
                })
                .await?,
            );
        }
        let current = self.control.request_snapshot()?.prefix.messages;
        let prompt_changed = new_generation
            || self.settings.system_prompt != settings.system_prompt
            || self.settings.append_system_prompt != settings.append_system_prompt
            || self.settings.rule_patterns != settings.rule_patterns
            || self.settings.skill_patterns != settings.skill_patterns;
        let (replacement, messages) = if prompt_changed {
            let prompt = self
                .factory
                .load_prompt(&settings, generation, cancel)
                .await?;
            let system = prompt.message();
            let messages = compute(&self.factory.workers, cancel, move || {
                Ok(std::iter::once(system)
                    .chain(current.iter().skip(1).cloned())
                    .collect())
            })
            .await?;
            (Some(prompt), messages)
        } else {
            (None, current)
        };
        self.factory.check_generation(generation)?;
        check_cancel(cancel)?;
        self.settings = settings;
        self.tools = tools;
        self.steer = steer;
        if let Some(prompt) = replacement {
            self.prompt = prompt;
        }
        self.install_prefix(messages);
        Ok(())
    }
}

pub(super) fn steer(config: &dyn ConfigSnapshot) -> bool {
    config
        .effective()
        .get("steer")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true)
}

fn validate_model(
    config: &dyn ConfigSnapshot,
    old: &AgentSettings,
    settings: &AgentSettings,
) -> Result<()> {
    let model = &settings.model;
    let old = &old.model;
    if model.model_id == old.model_id
        && model.provider_name == old.provider_name
        && model.model_name == old.model_name
    {
        return Ok(());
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
    config.provider(&model.provider_name)?;
    Ok(())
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
    let append = settings.append_system_prompt.as_deref().unwrap_or_default();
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
    let mut parts = initial_parts(settings);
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
        system: rendered.into(),
        parts: parts.into(),
        generation,
    })
}

fn initial_parts(settings: &AgentSettings) -> Vec<CachePart> {
    [
        ("system:base", settings.system_prompt.as_str()),
        (
            "system:append",
            settings.append_system_prompt.as_deref().unwrap_or_default(),
        ),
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
    let mut parts = initial_parts(settings);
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
        system: system.into(),
        parts: parts.into(),
        generation: None,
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
