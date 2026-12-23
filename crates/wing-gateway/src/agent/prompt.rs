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
    ErrorKind, GatewayError, Result,
    agent::AgentSettings,
    model::{CachePart, CacheSource, ModelContent, ModelMessage},
};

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
}

impl Prompt {
    pub(super) fn message(&self) -> ModelMessage {
        ModelMessage {
            uuid: None,
            content: ModelContent::System(self.system.to_string()),
        }
    }
}

pub(super) fn load(settings: &AgentSettings) -> Result<Prompt> {
    let append = settings.append_system_prompt.as_deref().unwrap_or_default();
    let initial = settings.system_prompt.len().saturating_add(append.len());
    let mut remaining = MAX_PROMPT_BYTES
        .checked_sub(initial)
        .ok_or_else(budget_error)?;
    let mut parts = Vec::new();
    for (label, text) in [
        ("system:base", settings.system_prompt.as_str()),
        ("system:append", append),
    ] {
        if !text.is_empty() {
            parts.push(cache_part(label.into(), text, None));
        }
    }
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
    })
}

pub(super) fn from_resources(
    settings: &AgentSettings,
    resources: crate::config::Resources,
) -> Result<Prompt> {
    let append = settings
        .append_system_prompt
        .as_deref()
        .unwrap_or_default()
        .trim();
    let system = resources.system_prompt(&settings.system_prompt, append);
    if system.len() > MAX_PROMPT_BYTES {
        return Err(budget_error());
    }
    let mut parts = Vec::new();
    for (label, text) in [
        ("system:base", settings.system_prompt.as_str()),
        ("system:append", append),
    ] {
        if !text.is_empty() {
            parts.push(cache_part(label.into(), text, None));
        }
    }
    for rule in resources.rules {
        let text = format!("{}\n\n{}", rule.source.path, rule.content);
        parts.push(cache_part(
            format!("rules:{}", rule.source.path),
            &text,
            Some(rule.source),
        ));
    }
    for skill in resources.skills {
        let text = skill.prompt_block();
        parts.push(cache_part(
            format!("skills:{}", skill.name),
            &text,
            Some(skill.source),
        ));
    }
    Ok(Prompt {
        system: system.into(),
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
