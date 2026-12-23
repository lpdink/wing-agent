use std::{
    collections::{BTreeSet, HashMap},
    fs::OpenOptions,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

use glob::{MatchOptions, Pattern};
use http::HeaderValue;
use regex::{Captures, Regex};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::boundary::{Document, ErrorKind, GatewayError, Result};

pub(super) const LOCAL_ALIAS: &str = "local";
const MAX_HOSTS: usize = 256;
const MAX_FILES: usize = 1024;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_FILE_BYTES: usize = 1024 * 1024;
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
    includes: Vec<Directives>,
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

    fn aliases<'a>(&'a self, result: &mut BTreeSet<&'a str>) {
        for entry in &self.all {
            if entry.name == "host" {
                result.extend(
                    entry.args.iter().map(String::as_str).filter(|alias| {
                        valid_alias(alias) && host_matches(alias, &entry.args, false)
                    }),
                );
            }
            for include in &entry.includes {
                include.aliases(result);
            }
        }
    }
}

fn valid_alias(alias: &str) -> bool {
    let mut bytes = alias.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric() || b"_.".contains(&b))
        && bytes.all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn wildcard(value: &str, pattern: &str) -> bool {
    let options = MatchOptions {
        case_sensitive: true,
        require_literal_separator: false,
        require_literal_leading_dot: false,
    };
    let pattern = single_stars(pattern);
    Pattern::new(&pattern)
        .or_else(|_| Pattern::new(&pattern.replace('[', "[[]")))
        .is_ok_and(|pattern| pattern.matches_with(value, options))
}

fn single_stars(pattern: &str) -> String {
    let mut previous = '\0';
    pattern
        .chars()
        .filter(|&character| {
            let repeated_star = previous == '*' && character == '*';
            previous = character;
            !repeated_star
        })
        .collect()
}

fn host_matches(value: &str, patterns: &[String], case_sensitive: bool) -> bool {
    let value = if case_sensitive {
        value.to_owned()
    } else {
        value.to_ascii_lowercase()
    };
    let mut matched = false;
    for pattern in patterns {
        let (negative, pattern) = pattern
            .strip_prefix('!')
            .map_or((false, pattern.as_str()), |p| (true, p));
        let pattern = if case_sensitive {
            pattern.to_owned()
        } else {
            pattern.to_ascii_lowercase()
        };
        if wildcard(&value, &pattern.replace('[', "[[]")) {
            if negative {
                return false;
            }
            matched = true;
        }
    }
    matched
}

struct Reader<'a> {
    root: &'a Path,
    home: Option<&'a Path>,
    files: usize,
    bytes: usize,
}

fn limit(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Reader<'_> {
    fn read(&mut self, path: &Path, parents: &mut Vec<PathBuf>) -> io::Result<Directives> {
        if parents.len() > 16 {
            return Ok(Directives::default());
        }
        self.files += 1;
        if self.files > MAX_FILES {
            return Err(limit("Fleet SSH config includes too many files"));
        }
        let (path, text) = match read_file(path, parents) {
            Ok(Some(result)) => result,
            Ok(None) => return Ok(Directives::default()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Directives::default());
            }
            Err(error) if !parents.is_empty() && error.kind() != io::ErrorKind::InvalidData => {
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
            let Some(captures) = DIRECTIVE.captures(line) else {
                continue;
            };
            let name = captures[1].to_ascii_lowercase();
            let Ok(args) = shell_words::split(without_comment(&captures[2])) else {
                continue;
            };
            let mut includes = Vec::new();
            match name.as_str() {
                "host" => {
                    exact = match args.as_slice() {
                        [alias] if valid_alias(alias) => Some(alias.to_ascii_lowercase()),
                        _ => None,
                    }
                }
                "match" => exact = None,
                "include" => {
                    for arg in &args {
                        let Some(pattern) = self.include_path(arg) else {
                            continue;
                        };
                        let Some(pattern) = pattern.to_str() else {
                            continue;
                        };
                        let Ok(paths) = glob::glob_with(
                            &single_stars(pattern),
                            MatchOptions {
                                require_literal_leading_dot: true,
                                ..MatchOptions::new()
                            },
                        ) else {
                            continue;
                        };
                        // glob yields matching paths in sorted order.
                        for path in paths {
                            match path {
                                Ok(path) => includes.push(self.read(&path, parents)?),
                                Err(error) => {
                                    tracing::warn!(%error, "Could not resolve SSH include")
                                }
                            }
                        }
                    }
                }
                _ => (),
            }
            let positions = match &exact {
                Some(alias) => result.exact.entry(alias.clone()).or_default(),
                None => &mut result.common,
            };
            positions.push(result.all.len());
            result.all.push(Directive {
                name,
                args,
                includes,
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
                self.home?.to_owned()
            } else {
                account(Some(user))?.1
            };
            return Some(home.join(suffix));
        }
        Some(self.root.join(pattern.as_ref()))
    }
}

fn read_file(path: &Path, parents: &[PathBuf]) -> io::Result<Option<(PathBuf, Vec<u8>)>> {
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
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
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
    fn criteria(&self, args: &[String], alias: &str) -> Active {
        let hostname = self
            .values
            .get("hostname")
            .copied()
            .unwrap_or(alias)
            .replace("%h", alias);
        let mut state = Active::Yes;
        let mut args = args.iter();
        while let Some(raw) = args.next() {
            let (negate, condition) = raw
                .strip_prefix('!')
                .map_or((false, raw.as_str()), |c| (true, c));
            let condition = condition.to_ascii_lowercase();
            let matched = match condition.as_str() {
                "all" => Some(true),
                "canonical" | "final" => None,
                name => {
                    let patterns = args.next().map_or("", String::as_str);
                    let value = match name {
                        "host" => Some(hostname.as_str()),
                        "originalhost" => Some(alias),
                        "user" => Some(self.values.get("user").copied().unwrap_or(self.local_user)),
                        "localuser" => Some(self.local_user),
                        "tagged" => Some(self.values.get("tag").copied().unwrap_or("")),
                        _ => None,
                    };
                    value.map(|value| {
                        host_matches(
                            value,
                            &patterns.split(',').map(str::to_owned).collect::<Vec<_>>(),
                            !matches!(name, "host" | "originalhost"),
                        )
                    })
                }
            };
            match matched {
                Some(value) if value == negate => return Active::No,
                None => state = Active::Dynamic,
                _ => (),
            }
        }
        state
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

    fn apply(&mut self, directives: &'a Directives, alias: &str, enclosing: Active) {
        let mut active = enclosing;
        for entry in directives.for_alias(alias) {
            match entry.name.as_str() {
                "host" => {
                    active = if host_matches(alias, &entry.args, false) {
                        enclosing
                    } else {
                        Active::No
                    };
                    self.declared |= active == Active::Yes
                        && entry.args.iter().any(|p| p.eq_ignore_ascii_case(alias));
                }
                "match" => {
                    active = match (enclosing, self.criteria(&entry.args, alias)) {
                        (Active::No, _) | (_, Active::No) => Active::No,
                        (Active::Yes, Active::Yes) => Active::Yes,
                        _ => Active::Dynamic,
                    };
                    if active == Active::Dynamic {
                        self.record(entry);
                    }
                }
                "include" if active != Active::No => {
                    for include in &entry.includes {
                        self.apply(include, alias, active);
                    }
                }
                name if active != Active::No => {
                    if let Some(value) = entry.args.first() {
                        self.record(entry);
                        if active == Active::Yes {
                            self.values.entry(name).or_insert(value);
                        }
                    }
                }
                _ => (),
            }
        }
    }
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

pub(super) fn hosts(path: Option<&Path>, settings: &Settings) -> io::Result<Vec<HostSpec>> {
    let (local_user, login_home) = match account(None) {
        Some((user, home)) => (user, Some(home)),
        None => (std::env::var("USER").unwrap_or_default(), None),
    };
    // OpenSSH reads the default config from the account home and globs ~/.ssh Includes under HOME.
    let home = dirs::home_dir().or_else(|| login_home.clone());
    let root = home.as_ref().map(|home| home.join(".ssh"));
    let default_path = login_home
        .as_ref()
        .or(home.as_ref())
        .map(|home| home.join(".ssh/config"));
    let path = path
        .or(default_path.as_deref())
        .ok_or_else(|| io::Error::other("Could not locate SSH config home"))?;
    let mut reader = Reader {
        root: root
            .as_deref()
            .ok_or_else(|| io::Error::other("Could not locate SSH include directory"))?,
        home: home.as_deref(),
        files: 0,
        bytes: 0,
    };
    let directives = reader.read(path, &mut Vec::new())?;
    let mut aliases = BTreeSet::new();
    directives.aliases(&mut aliases);
    let mut result = Vec::new();
    for alias in aliases {
        if matches!(alias, LOCAL_ALIAS | "." | "..")
            || (!settings.include.is_empty()
                && !settings.include.iter().any(|p| wildcard(alias, p)))
            || settings.exclude.iter().any(|p| wildcard(alias, p))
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
        effective.apply(&directives, alias, Active::Yes);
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
            hostname: hostname.replace("%h", alias),
            user: effective.values.get("user").map(|user| (*user).into()),
            port: overrides.port.unwrap_or(settings.remote_port),
            hostname_override: overrides.hostname.clone(),
            user_override: overrides.user.clone(),
            timeout: duration(settings.connect_timeout_seconds),
            authorization,
            revision: effective.revision.finalize().into(),
        });
    }
    Ok(result)
}
