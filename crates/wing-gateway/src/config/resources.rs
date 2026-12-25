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

use super::input::{YamlKey, YamlValue, expand_home, read_file, yaml};
use crate::boundary::{ErrorKind, GatewayError, Result, model::CacheSource};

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
        let resources = ResourceReader { warns: true };
        let mut entries = IndexMap::new();
        for pattern in paths {
            for path in resources.paths(pattern, cwd, home, ResourceKind::Command)? {
                let Some((input, _)) = resources.read(cwd, &path) else {
                    continue;
                };
                let Ok((header, body)) = frontmatter(&input, true) else {
                    resources.warning(&path, "missing or invalid command front matter");
                    continue;
                };
                let Some(name) = header.name else {
                    resources.warning(&path, "missing command name");
                    continue;
                };
                let name = name.replace(' ', "");
                if name.is_empty() {
                    resources.warning(&path, "empty command name");
                    continue;
                }
                let aliases = header.aliases.unwrap_or_else(|()| {
                    resources.warning(&path, "command aliases must be a list");
                    Vec::new()
                });
                let command = Command {
                    name: name.clone(),
                    aliases,
                    description: header.description.unwrap_or_default(),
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
        Some(expand_body(&command.body, arguments))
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
        let resources = ResourceReader { warns: true };
        let Some((input, _)) = resources.read(cwd, &command.path) else {
            return Ok(None);
        };
        let Ok((_, body)) = frontmatter(&input, false) else {
            resources.warning(&command.path, "invalid command front matter");
            return Ok(None);
        };
        Ok(Some(expand_body(body, arguments)))
    }
}

fn expand_body(body: &str, arguments: &str) -> String {
    const MARKER: &str = "$ARGUMENTS";
    const OPEN: &str = " <user_input>";
    const CLOSE: &str = "</user_input>";
    let mut prompt = body.replace(MARKER, arguments);
    if prompt.trim_start().starts_with('/') {
        prompt.insert(0, ' ');
    }
    if !arguments.is_empty() {
        prompt.push_str(OPEN);
        prompt.push_str(arguments);
        prompt.push_str(CLOSE);
    }
    prompt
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
    load_resources(skills_patterns, rules_patterns, workspace, cwd, home, true)
}

pub(super) fn preview(
    skills_patterns: &[String],
    rules_patterns: &[String],
    workspace: Option<&Path>,
    cwd: &Path,
    home: &Path,
) -> Result<Resources> {
    load_resources(skills_patterns, rules_patterns, workspace, cwd, home, false)
}

fn load_resources(
    skills_patterns: &[String],
    rules_patterns: &[String],
    workspace: Option<&Path>,
    cwd: &Path,
    home: &Path,
    warns: bool,
) -> Result<Resources> {
    let workspace = workspace
        .filter(|p| !p.as_os_str().is_empty())
        .map(|path| resolve_workspace(&cwd.join(path)))
        .transpose()
        .map_err(|_| {
            GatewayError::new(ErrorKind::InvalidInput, "workspace could not be resolved")
        })?;
    let base = workspace.as_deref().unwrap_or(cwd);
    let resources = ResourceReader { warns };
    let mut rules = Vec::new();
    for pattern in rules_patterns {
        for path in resources.paths(pattern, base, home, ResourceKind::Rule)? {
            let path = workspace
                .as_ref()
                .map_or(path.clone(), |workspace| workspace.join(path));
            if let Some((content, metadata)) = resources.read(cwd, &path) {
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
        for path in resources.paths(pattern, base, home, ResourceKind::Skill)? {
            let path = workspace
                .as_ref()
                .map_or(path.clone(), |workspace| workspace.join(path));
            let Some((input, metadata)) = resources.read(cwd, &path) else {
                continue;
            };
            let Ok((header, _)) = frontmatter(&input, false) else {
                resources.warning(&path, "missing or invalid skill front matter");
                continue;
            };
            let (Some(name), Some(description)) = (
                header.name,
                header.description.filter(|value| !value.is_empty()),
            ) else {
                resources.warning(&path, "skill requires name and description");
                continue;
            };
            if !seen.insert(name.clone()) {
                resources.warning(&path, "duplicate skill declaration");
                continue;
            }
            let directory = path
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let facts = if path.file_name() == Some(std::ffi::OsStr::new("SKILL.md")) {
                Some(metadata)
            } else {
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
    enum Step {
        Component(PathBuf),
        LeaveLink(PathBuf),
    }

    let components = |path: &Path| {
        path.components()
            .rev()
            .map(|part| Step::Component(PathBuf::from(part.as_os_str())))
            .collect::<Vec<_>>()
    };
    let mut pending = components(path);
    let mut resolved = PathBuf::new();
    let mut links = HashSet::new();
    while let Some(step) = pending.pop() {
        let part = match step {
            Step::Component(part) => part,
            Step::LeaveLink(path) => {
                links.remove(&path);
                continue;
            }
        };
        if part == Path::new("..") {
            resolved.pop();
            continue;
        }
        resolved.push(part);
        match fs::symlink_metadata(&resolved) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if !links.insert(resolved.clone()) {
                    return Err(io::Error::other("workspace symbolic link cycle"));
                }
                let target = fs::read_link(&resolved)?;
                pending.push(Step::LeaveLink(resolved.clone()));
                pending.extend(components(&target));
                resolved.pop();
            }
            Ok(_) => {}
            Err(error) if absent(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(resolved)
}

struct Metadata {
    name: Option<String>,
    description: Option<String>,
    aliases: std::result::Result<Vec<String>, ()>,
}

impl Metadata {
    fn read(header: &YamlValue, command: bool) -> Self {
        let field = |name: &str| match header.get() {
            YamlValue::Mapping(map) => map.get(&YamlKey::Text(name.to_owned())),
            _ => None,
        };
        Self {
            name: field("name")
                .filter(|value| nonempty(value))
                .map(scalar_text),
            description: field("description")
                .filter(|value| command || nonempty(value))
                .map(scalar_text),
            aliases: match field("aliases").map(YamlValue::get).filter(|_| command) {
                Some(YamlValue::List(items)) => Ok(items.iter().map(scalar_text).collect()),
                None
                | Some(
                    YamlValue::Scalar(Value::Null)
                    | YamlValue::RawScalar(_)
                    | YamlValue::Tagged(..)
                    | YamlValue::Merge
                    | YamlValue::RecursiveAlias(_),
                ) => Ok(Vec::new()),
                _ => Err(()),
            },
        }
    }
}

fn frontmatter(input: &str, command: bool) -> std::result::Result<(Metadata, &str), ()> {
    let input = input.trim_start_matches('\u{feff}').trim();
    let empty = || {
        (
            Metadata::read(&YamlValue::Scalar(Value::Null), command),
            input,
        )
    };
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
                yaml(&rest.as_bytes()[..offset]).map_err(|_| ())?.0
            } else {
                YamlValue::from_json(
                    serde_json::from_str(&input[..start.len() + 1 + offset + 1]).map_err(|_| ())?,
                )
            };
            return Ok((
                Metadata::read(&header, command),
                rest[offset + line.len()..].trim(),
            ));
        }
        offset += line.len();
    }
    Ok(empty())
}

fn delimiter(line: &str) -> bool {
    let chars = line.trim_end().as_bytes();
    chars.len() >= 3 && chars.iter().all(|&b| b == b'-')
}

fn nonempty(value: &YamlValue) -> bool {
    match value.get() {
        YamlValue::Scalar(Value::Bool(value)) => *value,
        YamlValue::Scalar(Value::Number(value)) => value.as_f64() != Some(0.0),
        YamlValue::Scalar(Value::String(value)) => !value.is_empty(),
        YamlValue::List(items) => !items.is_empty(),
        YamlValue::Mapping(map) => map.keys().any(|key| matches!(key, YamlKey::Text(_))),
        _ => false,
    }
}

fn scalar_text(value: &YamlValue) -> String {
    if let YamlValue::Scalar(Value::String(value)) = value.get() {
        return value.clone();
    }
    enum Part<'a> {
        Node(&'a YamlValue),
        Key(&'a str),
        Separator(&'static str),
    }
    let mut pending = vec![Part::Node(value)];
    let mut out = String::new();
    while let Some(part) = pending.pop() {
        match part {
            Part::Key(key) => out.push_str(&quote_metadata(key)),
            Part::Separator(text) => out.push_str(text),
            Part::Node(value) => match value.get() {
                YamlValue::Scalar(Value::String(value)) => out.push_str(&quote_metadata(value)),
                YamlValue::Scalar(Value::Bool(true)) => out.push_str("True"),
                YamlValue::Scalar(Value::Bool(false)) => out.push_str("False"),
                YamlValue::Scalar(Value::Number(value)) => out.push_str(&value.to_string()),
                YamlValue::List(items) => {
                    out.push('[');
                    pending.push(Part::Separator("]"));
                    for (index, item) in items.iter().enumerate().rev() {
                        pending.push(Part::Node(item));
                        if index != 0 {
                            pending.push(Part::Separator(", "));
                        }
                    }
                }
                YamlValue::Mapping(map) => {
                    out.push('{');
                    pending.push(Part::Separator("}"));
                    for (index, (key, value)) in map
                        .iter()
                        .rev()
                        .filter_map(|(key, value)| match key {
                            YamlKey::Text(text) => Some((text, value)),
                            _ => None,
                        })
                        .enumerate()
                    {
                        if index != 0 {
                            pending.push(Part::Separator(", "));
                        }
                        pending.push(Part::Node(value));
                        pending.push(Part::Separator(": "));
                        pending.push(Part::Key(key));
                    }
                }
                _ => out.push_str("None"),
            },
        }
    }
    out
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

struct ResourceReader {
    warns: bool,
}

impl ResourceReader {
    fn warning(&self, path: &Path, message: &str) {
        if self.warns {
            super::warn_in_background(format!("{}: {message}", path.display()));
        }
    }

    fn read(&self, base: &Path, path: &Path) -> Option<(String, fs::Metadata)> {
        let (bytes, metadata) = match read_file(&base.join(path)) {
            Ok(result) => result,
            Err(error) => {
                self.warning(path, &format!("resource read failed ({:?})", error.kind()));
                return None;
            }
        };
        match String::from_utf8(bytes) {
            Ok(text) => Some((text.replace("\r\n", "\n").replace('\r', "\n"), metadata)),
            Err(_) => {
                self.warning(path, "resource must be UTF-8");
                None
            }
        }
    }

    fn paths(
        &self,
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
        let mut found = Vec::new();
        if !segments.is_empty() {
            self.walk(start, &segments, cwd, &mut found)?;
        }
        found.sort_unstable();
        Ok(found)
    }

    fn walk(
        &self,
        start: &Path,
        segments: &[Segment<'_>],
        cwd: &Path,
        found: &mut Vec<PathBuf>,
    ) -> Result<()> {
        let mut pending = vec![Walk::Visit(start.to_owned(), segments)];
        let mut ancestors = HashSet::new();
        while let Some(step) = pending.pop() {
            let (mut prefix, mut rest) = match step {
                Walk::Visit(prefix, rest) => (prefix, rest),
                Walk::Descend(prefix, rest, real_path) => {
                    ancestors.insert(real_path.clone());
                    pending.push(Walk::Leave(real_path));
                    self.scan_dir(&prefix, rest, cwd, None, found, &mut pending)?;
                    continue;
                }
                Walk::Leave(path) => {
                    ancestors.remove(&path);
                    continue;
                }
            };
            while let Some((Segment::Literal(part), tail)) = rest.split_first() {
                prefix.push(part);
                rest = tail;
            }
            match rest.split_first() {
                None => match fs::symlink_metadata(cwd.join(&prefix)) {
                    Ok(_) => found.push(prefix),
                    Err(error) if absent(&error) => (),
                    Err(error) => self.warning(
                        &prefix,
                        &format!("resource search failed ({:?})", error.kind()),
                    ),
                },
                Some((Segment::Glob(pattern), _)) => {
                    self.scan_dir(&prefix, rest, cwd, Some(pattern), found, &mut pending)?;
                }
                Some((Segment::Recursive, tail)) => {
                    let real_path = match fs::canonicalize(cwd.join(&prefix)) {
                        Ok(path) => path,
                        Err(error) if absent(&error) => continue,
                        Err(error) => {
                            self.warning(
                                &prefix,
                                &format!(
                                    "recursive resource path could not be resolved ({:?})",
                                    error.kind()
                                ),
                            );
                            continue;
                        }
                    };
                    if ancestors.contains(&real_path) {
                        self.warning(
                            &prefix,
                            "recursive resource discovery skipped a directory link cycle",
                        );
                        continue;
                    }
                    pending.push(Walk::Descend(prefix.clone(), rest, real_path));
                    pending.push(Walk::Visit(prefix, tail));
                }
                Some((Segment::Literal(_), _)) => unreachable!("literal prefix already consumed"),
            }
        }
        Ok(())
    }

    fn scan_dir<'a, 'p>(
        &self,
        prefix: &Path,
        rest: &'a [Segment<'p>],
        cwd: &Path,
        pattern: Option<&Pattern>,
        found: &mut Vec<PathBuf>,
        pending: &mut Vec<Walk<'a, 'p>>,
    ) -> Result<()> {
        let entries = match fs::read_dir(cwd.join(prefix)) {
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
                    pending.push(Walk::Visit(path, tail));
                }
            } else if !name.starts_with('.') {
                match fs::metadata(entry.path()) {
                    Ok(metadata) if metadata.is_dir() => {
                        pending.push(Walk::Visit(path, rest));
                    }
                    Ok(_) if tail.is_empty() => found.push(path),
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

enum Walk<'a, 'p> {
    Visit(PathBuf, &'a [Segment<'p>]),
    Descend(PathBuf, &'a [Segment<'p>], PathBuf),
    Leave(PathBuf),
}

enum Segment<'a> {
    Literal(&'a str),
    Glob(Pattern),
    Recursive,
}
