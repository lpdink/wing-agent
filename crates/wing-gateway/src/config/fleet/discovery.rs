use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, OpenOptions},
    io::{self, Read},
    path::{Component, Path, PathBuf},
    sync::{Arc, LazyLock},
    time::Duration,
};

use http::HeaderValue;
use regex::{Captures, Regex};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::boundary::{Document, ErrorKind, GatewayError, Result};

mod pattern;
use pattern::{HostPatterns, NamePattern, Names};

pub(super) const LOCAL_ALIAS: &str = "local";
const MAX_HOSTS: usize = 256;
const MAX_FILES: usize = 1024;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_STEPS: usize = 8 * 1024 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 8192;
const MAX_PATH_DEPTH: usize = 64;
const MAX_TIMER: Duration = Duration::from_secs(365 * 24 * 60 * 60);

#[derive(Deserialize)]
#[serde(default)]
pub(super) struct Settings {
    pub enabled: bool,
    include: Vec<String>,
    exclude: Vec<String>,
    remote_port: u16,
    probe_interval_seconds: f64,
    connect_timeout_seconds: f64,
    hosts: HashMap<String, Override>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            include: Vec::new(),
            exclude: Vec::new(),
            remote_port: 32523,
            probe_interval_seconds: 60.0,
            connect_timeout_seconds: 5.0,
            hosts: HashMap::new(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Override {
    hostname: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    api_key: String,
}

#[derive(PartialEq, Eq)]
pub(super) struct HostSpec {
    pub alias: String,
    pub hostname: String,
    pub user: Option<String>,
    pub port: u16,
    pub hostname_override: Option<String>,
    pub user_override: Option<String>,
    pub authorization: Option<HeaderValue>,
    pub timeout: Duration,
    pub ssh_config: Option<Arc<Path>>,
    pub home: Arc<Path>,
    revision: [u8; 32],
}

impl Settings {
    pub fn parse(document: &Document) -> Result<Self> {
        let invalid = || GatewayError::new(ErrorKind::InvalidInput, "Invalid Fleet configuration");
        let settings: Self = document
            .get("fleet")
            .map(|value| {
                let values = value.as_object().ok_or_else(invalid)?;
                serde_json::from_value(serde_json::Value::Object(values.clone()))
                    .map_err(|_| invalid())
            })
            .transpose()?
            .unwrap_or_default();
        if settings.remote_port == 0
            || !valid_seconds(settings.probe_interval_seconds)
            || !valid_seconds(settings.connect_timeout_seconds)
            || settings.hosts.values().any(|host| {
                host.port == Some(0)
                    || [&host.hostname, &host.user]
                        .into_iter()
                        .flatten()
                        .any(|s| s.is_empty() || s.bytes().any(|b| b.is_ascii_control()))
                    || !host.api_key.bytes().all(|b| (0x20..=0x7e).contains(&b))
            })
        {
            return Err(invalid());
        }
        Ok(settings)
    }

    pub fn interval(&self) -> Duration {
        duration(self.probe_interval_seconds)
    }
}

fn valid_seconds(seconds: f64) -> bool {
    seconds.is_finite() && seconds > 0.0
}

fn duration(seconds: f64) -> Duration {
    Duration::from_secs_f64(seconds.min(MAX_TIMER.as_secs_f64())).max(Duration::from_nanos(1))
}

static DIRECTIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*([A-Za-z][A-Za-z0-9]*)(?:\s*=\s*|\s+)(.*)$").unwrap());
static ENV_REF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([^}]+)\}").unwrap());

struct Directive {
    name: String,
    args: Vec<String>,
    kind: DirectiveKind,
    size: usize,
}

enum DirectiveKind {
    Host(HostPatterns),
    Match(Vec<(bool, Criterion)>),
    Include(Vec<Directives>),
    Option,
}

enum Criterion {
    All,
    Dynamic,
    Patterns(String, HostPatterns),
}

fn match_criteria(args: &[String], budget: &mut Budget<'_>) -> io::Result<Vec<(bool, Criterion)>> {
    let mut result = Vec::new();
    let mut args = args.iter();
    while let Some(raw) = args.next() {
        budget.charge(1 + raw.len())?;
        let (negate, field) = raw
            .strip_prefix('!')
            .map_or((false, raw.as_str()), |field| (true, field));
        let field = field.to_ascii_lowercase();
        let kind = match field.as_str() {
            "all" => Criterion::All,
            "canonical" | "final" => Criterion::Dynamic,
            "host" | "originalhost" | "user" | "localuser" | "tagged" => {
                let tokens = args.next().map_or("", String::as_str).split(',');
                let case_sensitive = !matches!(field.as_str(), "host" | "originalhost");
                let patterns = HostPatterns::compile(tokens, case_sensitive, budget)?;
                Criterion::Patterns(field, patterns)
            }
            _ => {
                args.next();
                Criterion::Dynamic
            }
        };
        result.push((negate, kind));
    }
    Ok(result)
}

#[derive(Default)]
struct Directives {
    all: Vec<Directive>,
    common: Vec<usize>,
    exact: HashMap<String, Vec<usize>>,
}

impl Directives {
    fn for_alias(&self, alias: &str) -> impl Iterator<Item = &Directive> {
        let exact = self.exact.get(&alias.to_ascii_lowercase());
        let mut exact = exact.into_iter().flatten().copied().peekable();
        let mut common = self.common.iter().copied().peekable();
        std::iter::from_fn(move || {
            let index = match (common.peek(), exact.peek()) {
                (Some(a), Some(b)) if a > b => exact.next(),
                (None, _) => exact.next(),
                _ => common.next(),
            }?;
            Some(&self.all[index])
        })
    }

    fn aliases<'a>(
        &'a self,
        result: &mut BTreeSet<&'a str>,
        budget: &mut Budget<'_>,
    ) -> io::Result<()> {
        for entry in &self.all {
            budget.charge(1)?;
            match &entry.kind {
                DirectiveKind::Host(patterns) => {
                    for alias in &entry.args {
                        budget.charge(1 + alias.len())?;
                        if valid_alias(alias)
                            && !patterns.excluded(&alias.to_ascii_lowercase(), budget)?
                        {
                            result.insert(alias);
                        }
                    }
                }
                DirectiveKind::Include(includes) => {
                    for include in includes {
                        include.aliases(result, budget)?;
                    }
                }
                _ => (),
            }
        }
        Ok(())
    }
}

fn valid_alias(alias: &str) -> bool {
    let mut bytes = alias.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric() || b"_.".contains(&b))
        && bytes.all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

struct Budget<'a> {
    stop: &'a CancellationToken,
    steps: usize,
    entries: usize,
}

impl<'a> Budget<'a> {
    fn new(stop: &'a CancellationToken) -> Self {
        Self {
            stop,
            steps: MAX_STEPS,
            entries: MAX_DIRECTORY_ENTRIES,
        }
    }

    fn charge(&mut self, cost: usize) -> io::Result<()> {
        if self.stop.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Fleet SSH discovery cancelled",
            ));
        }
        self.steps = self
            .steps
            .checked_sub(cost)
            .ok_or_else(|| limit("Fleet SSH discovery exceeded the work budget"))?;
        Ok(())
    }

    fn directory_entry(&mut self) -> io::Result<()> {
        self.charge(1)?;
        self.entries = self
            .entries
            .checked_sub(1)
            .ok_or_else(|| limit("Fleet SSH Include directory scan limit exceeded"))?;
        Ok(())
    }
}

struct Reader<'a> {
    root: PathBuf,
    home: &'a Path,
    files: usize,
    bytes: usize,
    budget: Budget<'a>,
}

fn limit(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Reader<'_> {
    fn read(&mut self, path: &Path, parents: &mut Vec<PathBuf>) -> io::Result<Directives> {
        self.budget.charge(1)?;
        if parents.len() > 16 {
            return Ok(Directives::default());
        }
        self.files += 1;
        if self.files > MAX_FILES {
            return Err(limit("Fleet SSH config includes too many files"));
        }
        let (path, text) = match read_file(path, parents, &mut self.budget) {
            Ok(Some(result)) => result,
            Ok(None) => return Ok(Directives::default()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Directives::default());
            }
            Err(error)
                if !parents.is_empty()
                    && !matches!(
                        error.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::Interrupted
                    ) =>
            {
                tracing::warn!(path = %path.display(), %error, "Could not read SSH include");
                return Ok(Directives::default());
            }
            Err(error) => return Err(error),
        };
        self.bytes += text.len();
        if self.bytes > MAX_BYTES {
            return Err(limit("Fleet SSH config includes exceed the read budget"));
        }
        parents.push(path);
        let result = self.parse(&String::from_utf8_lossy(&text), parents);
        parents.pop();
        result
    }

    fn parse(&mut self, text: &str, parents: &mut Vec<PathBuf>) -> io::Result<Directives> {
        let mut result = Directives::default();
        let mut exact = None;
        for line in text.lines() {
            self.budget.charge(1 + line.len())?;
            let Some(captures) = DIRECTIVE.captures(line) else {
                continue;
            };
            let name = captures[1].to_ascii_lowercase();
            let Ok(args) = shell_words::split(without_comment(&captures[2])) else {
                continue;
            };
            let kind = match name.as_str() {
                "host" => {
                    exact = match args.as_slice() {
                        [alias] if valid_alias(alias) => Some(alias.to_ascii_lowercase()),
                        _ => None,
                    };
                    DirectiveKind::Host(HostPatterns::compile(
                        args.iter().map(String::as_str),
                        false,
                        &mut self.budget,
                    )?)
                }
                "match" => {
                    exact = None;
                    DirectiveKind::Match(match_criteria(&args, &mut self.budget)?)
                }
                "include" => {
                    let mut includes = Vec::new();
                    for arg in &args {
                        self.budget.charge(1)?;
                        let Some(pattern) = self.include_path(arg) else {
                            continue;
                        };
                        for path in include_paths(&pattern, &mut self.budget)? {
                            includes.push(self.read(&path, parents)?);
                        }
                    }
                    DirectiveKind::Include(includes)
                }
                _ => DirectiveKind::Option,
            };
            let positions = match &exact {
                Some(alias) => result.exact.entry(alias.clone()).or_default(),
                None => &mut result.common,
            };
            positions.push(result.all.len());
            result.all.push(Directive {
                name,
                args,
                kind,
                size: line.len(),
            });
        }
        Ok(result)
    }

    fn include_path(&self, pattern: &str) -> Option<PathBuf> {
        let mut missing = false;
        let pattern = ENV_REF.replace_all(pattern, |captures: &Captures<'_>| {
            std::env::var(&captures[1]).unwrap_or_else(|_| {
                missing = true;
                String::new()
            })
        });
        if missing {
            return None;
        }
        if let Some(named) = pattern.strip_prefix('~') {
            let (user, suffix) = named.split_once('/').unwrap_or((named, ""));
            let home = if user.is_empty() {
                self.home.to_owned()
            } else {
                account(Some(user))?.1
            };
            return Some(home.join(suffix));
        }
        Some(self.root.join(pattern.as_ref()))
    }
}

enum Segment {
    Literal(PathBuf),
    Wildcard(NamePattern, bool),
}

fn include_paths(pattern: &Path, budget: &mut Budget<'_>) -> io::Result<Vec<PathBuf>> {
    let mut prefix = PathBuf::new();
    let mut segments = Vec::new();
    for component in pattern.components() {
        budget.charge(1)?;
        if segments.len() == MAX_PATH_DEPTH {
            return Err(limit("Fleet SSH Include exceeds the path depth limit"));
        }
        if matches!(component, Component::RootDir | Component::Prefix(_)) {
            prefix.push(component.as_os_str());
        } else if let Some(part) = component.as_os_str().to_str()
            && part.contains(['*', '?', '['])
        {
            segments.push(Segment::Wildcard(
                NamePattern::compile(part, true, budget)?,
                part.starts_with('.'),
            ));
        } else {
            segments.push(Segment::Literal(PathBuf::from(component.as_os_str())));
        }
    }
    let mut found = Vec::new();
    walk_include(&prefix, &segments, &mut found, budget)?;
    found.sort_unstable();
    Ok(found)
}

fn walk_include(
    prefix: &Path,
    segments: &[Segment],
    found: &mut Vec<PathBuf>,
    budget: &mut Budget<'_>,
) -> io::Result<()> {
    budget.charge(1)?;
    match segments.split_first() {
        None => match fs::symlink_metadata(prefix) {
            Ok(_) if found.len() >= MAX_FILES => {
                return Err(limit("Fleet SSH config includes too many files"));
            }
            Ok(_) => found.push(prefix.to_owned()),
            Err(error) if absent(&error) => (),
            Err(error) => {
                tracing::warn!(path = %prefix.display(), %error, "Could not resolve SSH include")
            }
        },
        Some((Segment::Literal(part), tail)) => {
            walk_include(&prefix.join(part), tail, found, budget)?
        }
        Some((Segment::Wildcard(pattern, hidden), tail)) => {
            let entries = match fs::read_dir(prefix) {
                Ok(entries) => entries,
                Err(error) if absent(&error) => return Ok(()),
                Err(error) => {
                    tracing::warn!(path = %prefix.display(), %error, "Could not scan SSH include directory");
                    return Ok(());
                }
            };
            for entry in entries {
                budget.directory_entry()?;
                match entry {
                    Ok(entry) => {
                        let name = entry.file_name();
                        if let Some(name) = name.to_str()
                            && (*hidden || !name.starts_with('.'))
                            && pattern.matches(name, budget)?
                        {
                            walk_include(&entry.path(), tail, found, budget)?;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(path = %prefix.display(), %error, "Could not read SSH include entry")
                    }
                }
            }
        }
    }
    Ok(())
}

fn absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn read_file(
    path: &Path,
    parents: &[PathBuf],
    budget: &mut Budget<'_>,
) -> io::Result<Option<(PathBuf, Vec<u8>)>> {
    let path = path.canonicalize()?;
    if parents.contains(&path) {
        return Ok(None);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(&path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("SSH config is not a regular file"));
    }
    let mut bytes = Vec::new();
    let mut limited = file.take((MAX_FILE_BYTES + 1) as u64);
    let mut chunk = [0; 8192];
    loop {
        budget.charge(1)?;
        let size = limited.read(&mut chunk)?;
        if size == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..size]);
    }
    if bytes.len() > MAX_FILE_BYTES {
        return Err(limit("Fleet SSH config file exceeds the read budget"));
    }
    Ok(Some((path, bytes)))
}

fn without_comment(value: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in value.char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' && quote != Some('\'') {
            escaped = true;
        } else if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() {
            match ch {
                '\'' | '"' => quote = Some(ch),
                '#' => return &value[..index],
                _ => (),
            }
        }
    }
    value
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Active {
    No,
    Yes,
    Dynamic,
}

struct Effective<'a> {
    values: HashMap<&'a str, &'a str>,
    declared: bool,
    revision: Sha256,
    local_user: &'a str,
}

impl<'a> Effective<'a> {
    fn criteria(
        &self,
        terms: &[(bool, Criterion)],
        alias: &str,
        budget: &mut Budget<'_>,
    ) -> io::Result<Active> {
        let mut state = Active::Yes;
        for (negate, criterion) in terms {
            budget.charge(1)?;
            let matched = match criterion {
                Criterion::All => true,
                Criterion::Dynamic => {
                    state = Active::Dynamic;
                    continue;
                }
                Criterion::Patterns(field, patterns) => match field.as_str() {
                    "host" => {
                        let host = self.values.get("hostname").copied().unwrap_or(alias);
                        let host = expand_hostname(host, alias, budget)?.to_ascii_lowercase();
                        patterns.matches(&host, budget)?
                    }
                    "originalhost" => patterns.matches(&alias.to_ascii_lowercase(), budget)?,
                    "user" => patterns.matches(
                        self.values.get("user").copied().unwrap_or(self.local_user),
                        budget,
                    )?,
                    "localuser" => patterns.matches(self.local_user, budget)?,
                    _ => patterns.matches(self.values.get("tag").copied().unwrap_or(""), budget)?,
                },
            };
            if matched == *negate {
                return Ok(Active::No);
            }
        }
        Ok(state)
    }

    fn record(&mut self, entry: &Directive) {
        self.revision.update(entry.name.as_bytes());
        self.revision.update([0]);
        for arg in &entry.args {
            self.revision.update((arg.len() as u64).to_le_bytes());
            self.revision.update(arg.as_bytes());
        }
        self.revision.update(u64::MAX.to_le_bytes());
    }

    fn apply(
        &mut self,
        directives: &'a Directives,
        alias: &str,
        normalized: &str,
        enclosing: Active,
        budget: &mut Budget<'_>,
    ) -> io::Result<()> {
        let mut active = enclosing;
        for entry in directives.for_alias(alias) {
            budget.charge(1)?;
            match &entry.kind {
                DirectiveKind::Host(patterns) => {
                    active = if patterns.matches(normalized, budget)? {
                        enclosing
                    } else {
                        Active::No
                    };
                    self.declared |= active == Active::Yes && patterns.declared(normalized);
                }
                DirectiveKind::Match(terms) => {
                    active = match (enclosing, self.criteria(terms, alias, budget)?) {
                        (Active::No, _) | (_, Active::No) => Active::No,
                        (Active::Yes, Active::Yes) => Active::Yes,
                        _ => Active::Dynamic,
                    };
                    if active == Active::Dynamic {
                        budget.charge(entry.size)?;
                        self.record(entry);
                    }
                }
                DirectiveKind::Include(includes) if active != Active::No => {
                    for include in includes {
                        self.apply(include, alias, normalized, active, budget)?;
                    }
                }
                DirectiveKind::Option if active != Active::No => {
                    if let Some(value) = entry.args.first() {
                        budget.charge(entry.size)?;
                        self.record(entry);
                        if active == Active::Yes {
                            self.values.entry(&entry.name).or_insert(value);
                        }
                    }
                }
                _ => (),
            }
        }
        Ok(())
    }
}

fn expand_hostname(host: &str, alias: &str, budget: &mut Budget<'_>) -> io::Result<String> {
    budget.charge(1 + host.len())?;
    let added = host.matches("%h").count().saturating_mul(alias.len());
    budget.charge(added)?;
    Ok(host.replace("%h", alias))
}

#[cfg(unix)]
fn account(name: Option<&str>) -> Option<(String, PathBuf)> {
    use std::{
        ffi::{CStr, CString, OsStr},
        mem::MaybeUninit,
        os::unix::ffi::OsStrExt,
        ptr,
    };
    let name = name.map(CString::new).transpose().ok()?;
    let mut buffer = vec![0u8; 4096];
    loop {
        let mut entry = MaybeUninit::<libc::passwd>::uninit();
        let mut result = ptr::null_mut();
        // POSIX writes the entry and its strings into these caller-owned buffers.
        let code = unsafe {
            if let Some(name) = &name {
                libc::getpwnam_r(
                    name.as_ptr(),
                    entry.as_mut_ptr(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    &mut result,
                )
            } else {
                libc::getpwuid_r(
                    libc::getuid(),
                    entry.as_mut_ptr(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    &mut result,
                )
            }
        };
        if code == libc::ERANGE && buffer.len() < 1024 * 1024 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if code != 0 || result.is_null() {
            return None;
        }
        // A nonnull result points at the initialized entry until its backing buffer is dropped.
        return unsafe {
            let entry = entry.assume_init();
            if entry.pw_name.is_null() || entry.pw_dir.is_null() {
                return None;
            }
            let user = CStr::from_ptr(entry.pw_name).to_string_lossy().into_owned();
            let home = PathBuf::from(OsStr::from_bytes(CStr::from_ptr(entry.pw_dir).to_bytes()));
            Some((user, home))
        };
    }
}

#[cfg(not(unix))]
fn account(_: Option<&str>) -> Option<(String, PathBuf)> {
    None
}

#[cfg(test)]
pub(super) fn hosts(path: Option<&Path>, settings: &Settings) -> io::Result<Vec<HostSpec>> {
    discover(path, settings, &CancellationToken::new())
}

pub(super) fn discover(
    path: Option<&Path>,
    settings: &Settings,
    stop: &CancellationToken,
) -> io::Result<Vec<HostSpec>> {
    let mut budget = Budget::new(stop);
    budget.charge(1)?;
    let (local_user, login_home) = match account(None) {
        Some((user, home)) => (user, Some(home)),
        None => (std::env::var("USER").unwrap_or_default(), None),
    };
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| login_home.clone())
        .or_else(dirs::home_dir)
        .ok_or_else(|| io::Error::other("Could not locate SSH config home"))?;
    let home = if home.is_absolute() {
        home
    } else {
        std::env::current_dir()?.join(home)
    };
    let root = home.join(".ssh");
    let path_on_disk = path
        .map(Path::to_owned)
        .unwrap_or_else(|| root.join("config"));
    // OpenSSH uses passwd for its default main file and HOME for relative Includes.
    let ssh_config = (path.is_some() || login_home.as_deref() != Some(home.as_path()))
        .then(|| Arc::<Path>::from(path_on_disk.as_path()));
    let mut reader = Reader {
        root,
        home: &home,
        files: 0,
        bytes: 0,
        budget,
    };
    let directives = reader.read(&path_on_disk, &mut Vec::new())?;
    let mut budget = reader.budget;
    let mut aliases = BTreeSet::new();
    directives.aliases(&mut aliases, &mut budget)?;
    let mut include = Names::default();
    let mut exclude = Names::default();
    for pattern in &settings.include {
        include.insert(pattern, true, &mut budget)?;
    }
    for pattern in &settings.exclude {
        exclude.insert(pattern, true, &mut budget)?;
    }
    let home = Arc::<Path>::from(home.as_path());
    let mut result = Vec::new();
    for alias in aliases {
        budget.charge(1 + alias.len())?;
        if matches!(alias, LOCAL_ALIAS | "." | "..")
            || (!settings.include.is_empty() && !include.matches(alias, &mut budget)?)
            || exclude.matches(alias, &mut budget)?
        {
            continue;
        }
        let fallback = Override::default();
        let overrides = settings.hosts.get(alias).unwrap_or(&fallback);
        let mut effective = Effective {
            values: HashMap::new(),
            declared: false,
            revision: Sha256::new(),
            local_user: &local_user,
        };
        for (name, value) in [("hostname", &overrides.hostname), ("user", &overrides.user)] {
            if let Some(value) = value {
                effective.values.insert(name, value);
            }
        }
        effective.apply(
            &directives,
            alias,
            &alias.to_ascii_lowercase(),
            Active::Yes,
            &mut budget,
        )?;
        let Some(hostname) = effective
            .values
            .get("hostname")
            .filter(|name| !name.is_empty() && effective.declared)
        else {
            continue;
        };
        if result.len() == MAX_HOSTS {
            return Err(limit(
                "Fleet SSH discovery exceeds 256 hosts; configure fleet.include or fleet.exclude",
            ));
        }
        let authorization = (!overrides.api_key.is_empty()).then(|| {
            let mut header = HeaderValue::from_str(&format!("Bearer {}", overrides.api_key))
                .expect("validated Fleet API key");
            header.set_sensitive(true);
            header
        });
        result.push(HostSpec {
            alias: alias.into(),
            hostname: expand_hostname(hostname, alias, &mut budget)?,
            user: effective.values.get("user").map(|user| (*user).into()),
            port: overrides.port.unwrap_or(settings.remote_port),
            hostname_override: overrides.hostname.clone(),
            user_override: overrides.user.clone(),
            timeout: duration(settings.connect_timeout_seconds),
            authorization,
            revision: effective.revision.finalize().into(),
            ssh_config: ssh_config.clone(),
            home: home.clone(),
        });
    }
    Ok(result)
}

#[cfg(all(test, unix))]
#[path = "tests/discovery.rs"]
mod tests;
