use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Local};
use glob::{MatchOptions, Pattern};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;

use super::input::{expand_home, read_file, yaml};
use crate::boundary::{ErrorKind, GatewayError, Result, model::CacheSource};

const FILE_BYTES: usize = 256 * 1024;
const TOTAL_BYTES: usize = 4 * 1024 * 1024;
const SCAN_STEPS: usize = 16_384;
const MAX_DEPTH: usize = 64;
const SKILL_INTRO: &str = "# Agent Skills\nThe agent skills are a collection of folds of instructions, scripts, \
    and resources that you can load dynamically to improve performance on specialized tasks. Each agent skill \
    has a `SKILL.md` file in its folder that describes how to use the skill. Read its `SKILL.md` file if necessarily.";

#[derive(Default)]
pub(super) struct Commands {
    entries: IndexMap<String, Command>,
    aliases: HashMap<String, String>,
}

#[derive(Serialize)]
pub(super) struct Command {
    name: String,
    aliases: Vec<String>,
    description: String,
    params: &'static str,
    #[serde(skip)]
    body: String,
    #[serde(skip)]
    path: PathBuf,
}

impl Commands {
    pub(super) fn load(paths: &[String], cwd: &Path, home: &Path) -> Result<Self> {
        let mut budget = Budget::default();
        let mut entries = IndexMap::new();
        for pattern in paths {
            for path in budget.paths(pattern, cwd, home, ResourceKind::Command)? {
                let Some((input, _)) = budget.read(cwd, &path)? else {
                    continue;
                };
                let Ok((header, body)) = frontmatter(&input) else {
                    budget.warning(&path, "missing or invalid command front matter");
                    continue;
                };
                let Some(name) = header
                    .get("name")
                    .filter(|value| nonempty(value))
                    .map(scalar_text)
                else {
                    budget.warning(&path, "missing command name");
                    continue;
                };
                let name = name.replace(' ', "");
                if name.is_empty() {
                    budget.warning(&path, "empty command name");
                    continue;
                }
                if !header["aliases"].is_null() && !header["aliases"].is_array() {
                    budget.warning(&path, "command aliases must be a list");
                }
                let command = Command {
                    name: name.clone(),
                    aliases: header
                        .get("aliases")
                        .and_then(Value::as_array)
                        .map(|list| list.iter().map(scalar_text).collect())
                        .unwrap_or_default(),
                    description: header
                        .get("description")
                        .map(scalar_text)
                        .unwrap_or_default(),
                    params: "[args]",
                    body: body.to_owned(),
                    path,
                };
                entries.shift_remove(&name);
                entries.insert(name, command);
            }
        }
        let mut aliases = HashMap::new();
        for (name, command) in &entries {
            for alias in &command.aliases {
                if !entries.contains_key(alias) {
                    aliases.insert(alias.clone(), name.clone());
                }
            }
        }
        for (name, command) in &mut entries {
            let mut seen = HashSet::new();
            command
                .aliases
                .retain(|alias| aliases.get(alias) == Some(name) && seen.insert(alias.clone()));
        }
        Ok(Self { entries, aliases })
    }

    pub(super) fn list(&self) -> impl Iterator<Item = &Command> {
        self.entries.values()
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.command(name).is_some()
    }

    fn command(&self, name: &str) -> Option<&Command> {
        let name = self.aliases.get(name).map_or(name, String::as_str);
        self.entries.get(name)
    }

    pub(super) fn expand(&self, name: &str, arguments: &str) -> Option<String> {
        let command = self.command(name)?;
        match expand_body(&command.body, arguments) {
            Ok(prompt) => Some(prompt),
            Err(error) => {
                super::warn_in_background(format!(
                    "prompt command expansion failed: {}",
                    error.detail
                ));
                None
            }
        }
    }

    pub(super) fn expand_current(
        &self,
        name: &str,
        arguments: &str,
        cwd: &Path,
    ) -> Result<Option<String>> {
        let Some(command) = self.command(name) else {
            return Ok(None);
        };
        let mut budget = Budget::default();
        let Some((input, _)) = budget.read(cwd, &command.path)? else {
            return Ok(None);
        };
        let Ok((_, body)) = frontmatter(&input) else {
            budget.warning(&command.path, "invalid command front matter");
            return Ok(None);
        };
        Ok(Some(expand_body(body, arguments)?))
    }
}

fn expand_body(body: &str, arguments: &str) -> Result<String> {
    const MARKER: &str = "$ARGUMENTS";
    const OPEN: &str = " <user_input>";
    const CLOSE: &str = "</user_input>";
    const LIMIT: usize = TOTAL_BYTES;
    let copies = body.matches(MARKER).count();
    let literal_bytes = body.len() - copies * MARKER.len();
    let payload_bytes = literal_bytes.saturating_add(copies.saturating_mul(arguments.len()));
    let suffix_bytes = if arguments.is_empty() {
        0
    } else {
        OPEN.len()
            .saturating_add(arguments.len())
            .saturating_add(CLOSE.len())
    };
    let bytes = payload_bytes.saturating_add(suffix_bytes);
    let too_large = || {
        GatewayError::new(
            ErrorKind::Overloaded,
            "prompt command expansion exceeded the byte limit",
        )
    };
    if bytes > LIMIT {
        return Err(too_large());
    }
    let mut prompt = body.replace(MARKER, arguments);
    if prompt.trim_start().starts_with('/') {
        if bytes == LIMIT {
            return Err(too_large());
        }
        prompt.insert(0, ' ');
    }
    if !arguments.is_empty() {
        prompt.push_str(OPEN);
        prompt.push_str(arguments);
        prompt.push_str(CLOSE);
    }
    Ok(prompt)
}

pub struct RuleFile {
    pub source: CacheSource,
    pub content: String,
}

pub struct Skill {
    pub name: String,
    pub description: String,
    pub source: CacheSource,
}

impl Skill {
    pub fn prompt_block(&self) -> String {
        let path = Path::new(&self.source.path).join("SKILL.md");
        format!(
            "## {}\n{}\nMore detail in: \"{}\" ",
            self.name,
            self.description,
            path.display()
        )
    }
}

pub struct Resources {
    pub rules: Vec<RuleFile>,
    pub skills: Vec<Skill>,
    pub rules_prompt: String,
    pub skills_prompt: String,
    pub skills_info: String,
}

impl Resources {
    /// Render the prompt using the same final UTF-8 byte limit as agent creation.
    pub fn checked_system_prompt(&self, base: &str, appended: &str) -> Result<String> {
        let prompt = self.system_prompt(base, appended);
        if prompt.len() > TOTAL_BYTES {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "agent system prompt resources exceed their budget",
            ));
        }
        Ok(prompt)
    }

    pub fn system_prompt(&self, base: &str, appended: &str) -> String {
        [
            base,
            appended.trim(),
            &self.rules_prompt,
            &self.skills_prompt,
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
    }
}

pub(super) fn load(
    skills_patterns: &[String],
    rules_patterns: &[String],
    workspace: Option<&Path>,
    cwd: &Path,
    home: &Path,
) -> Result<Resources> {
    load_with_budget(
        skills_patterns,
        rules_patterns,
        workspace,
        cwd,
        home,
        Budget::default(),
    )
}

pub(super) fn preview(
    skills_patterns: &[String],
    rules_patterns: &[String],
    workspace: Option<&Path>,
    cwd: &Path,
    home: &Path,
) -> Result<Resources> {
    let budget = Budget {
        warns: false,
        ..Budget::default()
    };
    load_with_budget(
        skills_patterns,
        rules_patterns,
        workspace,
        cwd,
        home,
        budget,
    )
}

fn load_with_budget(
    skills_patterns: &[String],
    rules_patterns: &[String],
    workspace: Option<&Path>,
    cwd: &Path,
    home: &Path,
    mut budget: Budget,
) -> Result<Resources> {
    let workspace = workspace
        .filter(|p| !p.as_os_str().is_empty())
        .map(|path| resolve_workspace(&cwd.join(path)))
        .transpose()
        .map_err(|_| {
            GatewayError::new(ErrorKind::InvalidInput, "workspace could not be resolved")
        })?;
    let base = workspace.as_deref().unwrap_or(cwd);
    let mut rules = Vec::new();
    for pattern in rules_patterns {
        for path in budget.paths(pattern, base, home, ResourceKind::Rule)? {
            let path = workspace
                .as_ref()
                .map_or(path.clone(), |workspace| workspace.join(path));
            if let Some((content, metadata)) = budget.read(cwd, &path)? {
                rules.push(RuleFile {
                    source: source(&path, &metadata),
                    content,
                });
            }
        }
    }
    let mut skills = Vec::new();
    let mut seen = HashSet::new();
    for pattern in skills_patterns {
        for path in budget.paths(pattern, base, home, ResourceKind::Skill)? {
            let path = workspace
                .as_ref()
                .map_or(path.clone(), |workspace| workspace.join(path));
            let Some((input, metadata)) = budget.read(cwd, &path)? else {
                continue;
            };
            let Ok((header, _)) = frontmatter(&input) else {
                budget.warning(&path, "missing or invalid skill front matter");
                continue;
            };
            let (Some(name), Some(description)) = (
                header
                    .get("name")
                    .filter(|value| nonempty(value))
                    .map(scalar_text),
                header
                    .get("description")
                    .filter(|value| nonempty(value))
                    .map(scalar_text),
            ) else {
                budget.warning(&path, "skill requires name and description");
                continue;
            };
            if !seen.insert(name.clone()) {
                budget.warning(&path, "duplicate skill declaration");
                continue;
            }
            let directory = path
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let facts = if path.file_name() == Some(std::ffi::OsStr::new("SKILL.md")) {
                Some(metadata)
            } else {
                budget.step()?;
                fs::metadata(cwd.join(directory).join("SKILL.md"))
                    .ok()
                    .filter(fs::Metadata::is_file)
                    .or_else(|| fs::metadata(cwd.join(directory)).ok())
            };
            let source = facts.as_ref().map_or_else(
                || CacheSource {
                    path: directory.to_string_lossy().into_owned(),
                    mtime: None,
                    size: None,
                },
                |facts| source(directory, facts),
            );
            skills.push(Skill {
                name,
                description,
                source,
            });
        }
    }
    let rules_prompt = rules
        .iter()
        .flat_map(|rule| [rule.source.path.as_str(), &rule.content])
        .collect::<Vec<_>>()
        .join("\n\n");
    let skills_prompt = if skills.is_empty() {
        String::new()
    } else {
        std::iter::once(SKILL_INTRO.to_owned())
            .chain(skills.iter().map(Skill::prompt_block))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let skills_info = skills_info(skills_patterns, &skills, rules_patterns, &rules);
    Ok(Resources {
        rules,
        skills,
        rules_prompt,
        skills_prompt,
        skills_info,
    })
}

fn skills_info(
    skill_patterns: &[String],
    skills: &[Skill],
    rule_patterns: &[String],
    rules: &[RuleFile],
) -> String {
    let mut lines = Vec::new();
    if !skill_patterns.is_empty() {
        lines.push("📚 Skills patterns:".into());
        lines.extend(
            skill_patterns
                .iter()
                .map(|pattern| format!("  - {pattern}")),
        );
        lines.push(String::new());
    }
    if skills.is_empty() {
        lines.push("暂无已加载的 Skills".into());
    } else {
        lines.push("已加载的 Skills:".into());
        lines.extend(
            skills
                .iter()
                .map(|skill| format!("  {}: {}", skill.name, skill.description)),
        );
    }
    if !rule_patterns.is_empty() {
        lines.push(String::new());
        lines.push("Rules patterns:".into());
        lines.extend(rule_patterns.iter().map(|pattern| format!("  - {pattern}")));
        if rules.is_empty() {
            lines.push("暂无已加载的 Rules 文件".into());
        } else {
            lines.push("已加载的 Rules 文件:".into());
            lines.extend(rules.iter().map(|rule| format!("  {}", rule.source.path)));
        }
    }
    lines.join("\n")
}

fn source(path: &Path, metadata: &fs::Metadata) -> CacheSource {
    let mtime = metadata.modified().ok().map(|time| {
        let local = DateTime::<Local>::from(time).naive_local();
        let format = if local.and_utc().timestamp_subsec_micros() == 0 {
            "%Y-%m-%dT%H:%M:%S"
        } else {
            "%Y-%m-%dT%H:%M:%S%.6f"
        };
        local.format(format).to_string()
    });
    CacheSource {
        path: path.to_string_lossy().into_owned(),
        mtime,
        size: Some(metadata.len()),
    }
}

fn resolve_workspace(path: &Path) -> io::Result<PathBuf> {
    let mut resolved = PathBuf::new();
    let mut remaining_links = MAX_DEPTH;
    let mut remaining_parts = 1024_usize;
    follow_workspace(
        path,
        &mut resolved,
        &mut remaining_links,
        &mut remaining_parts,
    )?;
    Ok(resolved)
}

fn follow_workspace(
    path: &Path,
    resolved: &mut PathBuf,
    links: &mut usize,
    parts: &mut usize,
) -> io::Result<()> {
    for component in path.components() {
        *parts = parts
            .checked_sub(1)
            .ok_or_else(|| io::Error::other("workspace component limit exceeded"))?;
        match component {
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::Normal(_) => {
                resolved.push(component);
                match fs::symlink_metadata(&resolved) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        *links = links.checked_sub(1).ok_or_else(|| {
                            io::Error::other("workspace symbolic link limit exceeded")
                        })?;
                        let target = fs::read_link(&resolved)?;
                        resolved.pop();
                        follow_workspace(&target, resolved, links, parts)?;
                    }
                    Ok(_) => {}
                    Err(error) if absent(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            _ => resolved.push(component),
        }
    }
    Ok(())
}

fn frontmatter(input: &str) -> std::result::Result<(Value, &str), ()> {
    let input = input.trim_start_matches('\u{feff}').trim();
    let empty = || (Value::Object(serde_json::Map::new()), input);
    let Some((start, rest)) = input.split_once('\n') else {
        return Ok(empty());
    };
    let yaml_header = delimiter(start);
    if !yaml_header && start != "{" {
        return Ok(empty());
    }
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if (yaml_header && delimiter(line.trim_end_matches('\n')))
            || (!yaml_header && line.trim_end_matches('\n') == "}")
        {
            let header = if yaml_header {
                yaml(&rest.as_bytes()[..offset]).map_err(|_| ())?.0.json()
            } else {
                serde_json::from_str(&input[..start.len() + 1 + offset + 1]).map_err(|_| ())?
            };
            return Ok((header, rest[offset + line.len()..].trim()));
        }
        offset += line.len();
    }
    Ok(empty())
}

fn delimiter(line: &str) -> bool {
    let chars = line.trim_end().as_bytes();
    chars.len() >= 3 && chars.iter().all(|&b| b == b'-')
}

fn nonempty(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(value) => value.to_owned(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => number.to_string(),
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(metadata_repr)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| {
                    format!("{}: {}", quote_metadata(key), metadata_repr(value))
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn metadata_repr(value: &Value) -> String {
    match value {
        Value::String(value) => quote_metadata(value),
        _ => scalar_text(value),
    }
}

fn quote_metadata(text: &str) -> String {
    use std::fmt::Write;
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = String::new();
    result.push(quote);
    for ch in text.chars() {
        match ch {
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\\' => result.push_str("\\\\"),
            c if c == quote => {
                result.push('\\');
                result.push(c);
            }
            c if c.is_control() => write!(result, "\\x{:02x}", c as u32).expect("writing a string"),
            c => result.push(c),
        }
    }
    result.push(quote);
    result
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResourceKind {
    Rule,
    Skill,
    Command,
}

struct Budget {
    bytes: usize,
    steps: usize,
    warns: bool,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            bytes: TOTAL_BYTES,
            steps: SCAN_STEPS,
            warns: true,
        }
    }
}

impl Budget {
    fn warning(&self, path: &Path, message: &str) {
        if self.warns {
            super::warn_in_background(format!("{}: {message}", path.display()));
        }
    }

    fn step(&mut self) -> Result<()> {
        self.steps = self.steps.checked_sub(1).ok_or_else(|| {
            GatewayError::new(
                ErrorKind::Overloaded,
                "resource discovery exceeded the scan limit",
            )
        })?;
        Ok(())
    }

    fn read(&mut self, base: &Path, path: &Path) -> Result<Option<(String, fs::Metadata)>> {
        self.step()?;
        let (bytes, metadata) = match read_file(&base.join(path), FILE_BYTES) {
            Ok(result) => result,
            Err(error) => {
                if error.kind() == io::ErrorKind::InvalidData {
                    return Err(GatewayError::new(
                        ErrorKind::Overloaded,
                        "resource file exceeded the byte limit",
                    ));
                }
                self.warning(path, &format!("resource read failed ({:?})", error.kind()));
                return Ok(None);
            }
        };
        self.bytes = self.bytes.checked_sub(bytes.len()).ok_or_else(|| {
            GatewayError::new(
                ErrorKind::Overloaded,
                "resource discovery exceeded the byte limit",
            )
        })?;
        match String::from_utf8(bytes) {
            Ok(text) => Ok(Some((
                text.replace("\r\n", "\n").replace('\r', "\n"),
                metadata,
            ))),
            Err(_) => {
                self.warning(path, "resource must be UTF-8");
                Ok(None)
            }
        }
    }

    fn paths(
        &mut self,
        pattern: &str,
        cwd: &Path,
        home: &Path,
        kind: ResourceKind,
    ) -> Result<Vec<PathBuf>> {
        let raw = Path::new(pattern);
        let pattern = match expand_home(raw, home) {
            Ok(path) => path,
            Err(error) if kind == ResourceKind::Command => {
                return Err(GatewayError::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "could not expand resource pattern home ({:?})",
                        error.kind()
                    ),
                ));
            }
            Err(_) => raw.to_owned(),
        };
        let start = if pattern.is_absolute() {
            Path::new("/")
        } else {
            Path::new("")
        };
        let mut segments = Vec::new();
        for part in pattern
            .components()
            .filter(|part| !matches!(part, std::path::Component::RootDir))
        {
            let part = part.as_os_str().to_str().ok_or_else(|| {
                GatewayError::new(ErrorKind::InvalidInput, "resource pattern must be UTF-8")
            })?;
            let segment = if part == "**" && kind != ResourceKind::Rule {
                Segment::Recursive
            } else if part.contains(['*', '?', '[']) {
                let compact: String = part
                    .chars()
                    .scan(false, |previous_star, ch| {
                        let repeat = *previous_star && ch == '*';
                        *previous_star = ch == '*';
                        Some((!repeat).then_some(ch))
                    })
                    .flatten()
                    .collect();
                let matcher = Pattern::new(&compact)
                    .or_else(|_| Pattern::new(&compact.replace('[', "[[]")))
                    .map_err(|_| {
                        GatewayError::new(ErrorKind::InvalidInput, "invalid resource glob pattern")
                    })?;
                Segment::Glob(matcher)
            } else {
                Segment::Literal(part)
            };
            segments.push(segment);
        }
        let mut scan = Scan {
            cwd,
            found: Vec::new(),
            ancestors: Vec::new(),
        };
        if !segments.is_empty() {
            self.walk(start, &segments, 0, &mut scan)?;
        }
        scan.found.sort_unstable();
        Ok(scan.found)
    }

    fn walk(
        &mut self,
        prefix: &Path,
        rest: &[Segment<'_>],
        depth: usize,
        scan: &mut Scan<'_>,
    ) -> Result<()> {
        self.step()?;
        if depth > MAX_DEPTH {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "resource glob exceeded the depth limit",
            ));
        }
        let Some((segment, tail)) = rest.split_first() else {
            match fs::symlink_metadata(scan.cwd.join(prefix)) {
                Ok(_) => scan.found.push(prefix.to_owned()),
                Err(error) if absent(&error) => {}
                Err(error) => self.warning(
                    prefix,
                    &format!("resource search failed ({:?})", error.kind()),
                ),
            }
            return Ok(());
        };
        match segment {
            Segment::Literal(part) => self.walk(&prefix.join(part), tail, depth + 1, scan),
            Segment::Glob(pattern) => self.scan_dir(prefix, rest, depth, scan, Some(pattern)),
            Segment::Recursive => {
                let real_path = match fs::canonicalize(scan.cwd.join(prefix)) {
                    Ok(path) => path,
                    Err(error) if absent(&error) => return Ok(()),
                    Err(error) => {
                        self.warning(
                            prefix,
                            &format!(
                                "recursive resource path could not be resolved ({:?})",
                                error.kind()
                            ),
                        );
                        return Ok(());
                    }
                };
                if scan.ancestors.contains(&real_path) {
                    self.warning(
                        prefix,
                        "recursive resource discovery skipped a directory link cycle",
                    );
                    return Ok(());
                }
                self.walk(prefix, tail, depth + 1, scan)?;
                scan.ancestors.push(real_path);
                let result = self.scan_dir(prefix, rest, depth, scan, None);
                scan.ancestors.pop();
                result
            }
        }
    }

    fn scan_dir(
        &mut self,
        prefix: &Path,
        rest: &[Segment<'_>],
        depth: usize,
        scan: &mut Scan<'_>,
        pattern: Option<&Pattern>,
    ) -> Result<()> {
        let entries = match fs::read_dir(scan.cwd.join(prefix)) {
            Ok(entries) => entries,
            Err(error) if absent(&error) => return Ok(()),
            Err(error) => {
                self.warning(
                    prefix,
                    &format!("resource directory search failed ({:?})", error.kind()),
                );
                return Ok(());
            }
        };
        let tail = &rest[1..];
        for entry in entries {
            self.step()?;
            let entry = entry.map_err(|error| {
                GatewayError::new(
                    ErrorKind::Unavailable,
                    format!(
                        "resource directory entry could not be read ({:?})",
                        error.kind()
                    ),
                )
            })?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let path = prefix.join(name);
            if let Some(pattern) = pattern {
                if pattern.matches_with(
                    name,
                    MatchOptions {
                        require_literal_leading_dot: true,
                        ..MatchOptions::new()
                    },
                ) {
                    self.walk(&path, tail, depth + 1, scan)?;
                }
            } else if !name.starts_with('.') {
                match fs::metadata(entry.path()) {
                    Ok(metadata) if metadata.is_dir() => {
                        self.walk(&path, rest, depth + 1, scan)?;
                    }
                    Ok(_) if tail.is_empty() => scan.found.push(path),
                    Ok(_) => {}
                    Err(error) => self.warning(
                        &path,
                        &format!("resource entry could not be read ({:?})", error.kind()),
                    ),
                }
            }
        }
        Ok(())
    }
}

fn absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

struct Scan<'a> {
    cwd: &'a Path,
    found: Vec<PathBuf>,
    ancestors: Vec<PathBuf>,
}

enum Segment<'a> {
    Literal(&'a str),
    Glob(Pattern),
    Recursive,
}
