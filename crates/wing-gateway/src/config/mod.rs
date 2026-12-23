//! Configuration discovery, immutable generations and configuration HTTP routes.

mod catalog;
mod input;
mod resources;
mod routes;
mod snapshot;

use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::{
    boundary::{
        Document, ErrorKind, GatewayError, Result,
        config::{ConfigSnapshot, ConfigSource, Paths},
    },
    platform::{DEFAULT_HOST, DEFAULT_PORT},
};

pub use catalog::Problem;
pub use resources::{Resources, RuleFile, Skill};
pub use routes::{configured_thinking, resolve_tools, routes};
pub use snapshot::Snapshot;

use input::{MAX_CONFIG_BYTES, expand_home, read_file, yaml};
use resources::Commands;
use snapshot::texts;

const TEMPLATE: &str = include_str!("template.yaml");
const MAX_BLOCKING_JOBS: usize = 4;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
}

impl Default for Endpoint {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.into(),
            port: DEFAULT_PORT,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BootFailure {
    MissingFile,
    ParseError,
    Invalid,
    TemplateCreated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootMode {
    Normal,
    Setup {
        reason: BootFailure,
        problems: Vec<Problem>,
    },
}

pub struct Boot {
    pub paths: Paths,
    pub endpoint: Endpoint,
    pub service: Arc<ConfigService>,
    pub source: Arc<dyn ConfigSource>,
    pub mode: BootMode,
    pub warnings: Vec<String>,
}

pub struct ConfigService {
    config_path: PathBuf,
    cwd: PathBuf,
    home: PathBuf,
    mode: BootMode,
    current: RwLock<Option<Arc<Snapshot>>>,
    workers: Arc<Semaphore>,
    reload: Arc<Semaphore>,
}

#[derive(Serialize)]
pub struct ReloadItem {
    pub name: &'static str,
    pub ok: bool,
    pub detail: Option<String>,
}

#[derive(Serialize)]
pub struct ReloadReport {
    pub ok: bool,
    pub results: Vec<ReloadItem>,
}

impl ReloadReport {
    fn failed(name: &'static str, detail: String) -> Self {
        Self {
            ok: false,
            results: vec![ReloadItem {
                name,
                ok: false,
                detail: Some(detail),
            }],
        }
    }
}

pub async fn boot() -> Result<Boot> {
    blocking(|| {
        let cwd = env::current_dir()
            .map_err(|error| io_failure("resolve the gateway working directory", &error))?;
        let home = dirs::home_dir().ok_or_else(|| {
            GatewayError::new(ErrorKind::Unavailable, "user home directory is unavailable")
        })?;
        let paths = resolve_paths(
            &cwd,
            &home,
            env::var_os("WING_HOME").as_deref(),
            env::var_os("WING_SESSIONS_PATH").as_deref(),
        );
        Ok(boot_with(paths, cwd, home))
    })
    .await
}

fn resolve_paths(
    cwd: &Path,
    home: &Path,
    wing_home: Option<&std::ffi::OsStr>,
    sessions: Option<&std::ffi::OsStr>,
) -> Paths {
    let expand = |value: &std::ffi::OsStr| cwd.join(expand_home(Path::new(value), home));
    let core = wing_home
        .filter(|s| !s.is_empty())
        .map(expand)
        .unwrap_or_else(|| home.join(".wing"))
        .join("core");
    let sessions = sessions
        .filter(|s| !s.is_empty())
        .map(expand)
        .unwrap_or_else(|| core.join("sessions"));
    Paths { core, sessions }
}

fn boot_with(paths: Paths, cwd: PathBuf, home: PathBuf) -> Boot {
    let config_path = paths.core.join("config.yaml");
    let mut candidate = Disk::read(&config_path);
    if candidate.is_missing() {
        candidate = match create_template(&config_path) {
            Ok(created) => {
                let mut disk = Disk::read(&config_path);
                if created && disk.problems.iter().any(|p| p.kind == "empty_list") {
                    disk.reason = Some(BootFailure::TemplateCreated);
                }
                disk
            }
            Err(error) => Disk::failed(
                BootFailure::MissingFile,
                "absent",
                io_failure("create config.yaml template", &error).detail,
            ),
        };
    }
    let endpoint = candidate.endpoint.clone();
    let active = candidate.build(&cwd, &home, 1);
    let (current, mode, warnings) = match active {
        Ok(snapshot) => {
            let warnings = operational_warnings(&snapshot.effective);
            (Some(Arc::new(snapshot)), BootMode::Normal, warnings)
        }
        Err((reason, problems)) => (
            None,
            BootMode::Setup {
                reason: reason.unwrap_or(BootFailure::Invalid),
                problems,
            },
            Vec::new(),
        ),
    };
    let service = Arc::new(ConfigService {
        config_path,
        cwd,
        home,
        mode: mode.clone(),
        current: RwLock::new(current),
        workers: Arc::new(Semaphore::new(MAX_BLOCKING_JOBS)),
        reload: Arc::new(Semaphore::new(1)),
    });
    Boot {
        paths,
        endpoint,
        source: service.clone(),
        service,
        mode,
        warnings,
    }
}

impl ConfigSource for ConfigService {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(self.current()?)
    }
}

impl ConfigService {
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn mode(&self) -> &BootMode {
        &self.mode
    }

    pub fn current(&self) -> Result<Arc<Snapshot>> {
        self.current
            .read()
            .map_err(|_| state_error())?
            .clone()
            .ok_or_else(|| GatewayError::new(ErrorKind::Unavailable, self.setup_detail()))
    }

    pub fn setup_detail(&self) -> String {
        let BootMode::Setup { problems, .. } = &self.mode else {
            return String::new();
        };
        let mut detail = format!(
            "网关处于修复模式（配置不可用，共 {} 条问题）：\n",
            problems.len()
        );
        for problem in problems.iter().take(10) {
            detail.push_str(&format!(
                "- {}: {}\n",
                problem.path.as_deref().unwrap_or("<document>"),
                problem.message
            ));
        }
        if problems.len() > 10 {
            detail.push_str(&format!("……另有 {} 条问题。\n", problems.len() - 10));
        }
        detail.push_str("修复 config.yaml 并重启网关，或运行 `wing config doctor` 查看详情。");
        detail
    }

    pub async fn reload(self: &Arc<Self>) -> Result<ReloadReport> {
        let permit = self.reload.clone().try_acquire_owned().map_err(|_| {
            GatewayError::new(
                ErrorKind::Overloaded,
                "configuration reload is already in progress",
            )
        })?;
        let service = self.clone();
        self.work(move || {
            let _permit = permit;
            let previous = service.current()?;
            let mut disk = Disk::read(&service.config_path);
            if disk.is_missing() {
                match create_template(&service.config_path) {
                    Ok(true) => {
                        return Ok(ReloadReport::failed(
                            "config.yaml",
                            format!(
                                "Config file not found, created template: {}",
                                service.config_path.display()
                            ),
                        ));
                    }
                    Ok(false) => disk = Disk::read(&service.config_path),
                    Err(error) => {
                        return Ok(ReloadReport::failed(
                            "config.yaml",
                            io_failure("create config.yaml template", &error).detail,
                        ));
                    }
                }
            }
            let generation = previous.generation.checked_add(1).ok_or_else(state_error)?;
            let empty = disk
                .raw
                .as_ref()
                .and_then(Value::as_object)
                .is_some_and(Document::is_empty);
            let snapshot = match disk.build(&service.cwd, &service.home, generation) {
                Ok(snapshot) => snapshot,
                Err((reason, problems)) => {
                    let item = if reason.is_none() {
                        "prompt commands"
                    } else {
                        "config.yaml"
                    };
                    let detail = reload_detail(reason, empty, &service.config_path, &problems);
                    return Ok(ReloadReport::failed(item, detail));
                }
            };
            let detail = operational_warnings(&snapshot.effective).into_iter().next();
            let old = service
                .current
                .write()
                .map_err(|_| state_error())?
                .replace(Arc::new(snapshot));
            drop(old);
            Ok(ReloadReport {
                ok: true,
                results: vec![
                    ReloadItem {
                        name: "config.yaml",
                        ok: true,
                        detail,
                    },
                    ReloadItem {
                        name: "prompt commands",
                        ok: true,
                        detail: None,
                    },
                ],
            })
        })
        .await
    }

    pub async fn load_resources(
        self: &Arc<Self>,
        workspace: Option<PathBuf>,
        skill_patterns: Vec<String>,
        rule_patterns: Vec<String>,
    ) -> Result<Resources> {
        let service = self.clone();
        self.work(move || {
            resources::load(
                &skill_patterns,
                &rule_patterns,
                workspace.as_deref(),
                &service.cwd,
                &service.home,
            )
        })
        .await
    }

    async fn work<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = self.workers.clone().try_acquire_owned().map_err(|_| {
            GatewayError::new(
                ErrorKind::Overloaded,
                "configuration I/O capacity exhausted",
            )
        })?;
        blocking(move || {
            let _permit = permit;
            job()
        })
        .await
    }
}

async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(job)
        .await
        .map_err(|_| GatewayError::new(ErrorKind::Internal, "configuration worker failed"))?
}

struct Disk {
    raw: Option<Value>,
    effective: Option<Document>,
    fingerprint: String,
    endpoint: Endpoint,
    reason: Option<BootFailure>,
    problems: Vec<Problem>,
}

impl Disk {
    fn read(path: &Path) -> Self {
        match read_file(path, MAX_CONFIG_BYTES) {
            Ok((bytes, _)) => {
                let mut fingerprint = String::with_capacity(64);
                for byte in Sha256::digest(&bytes) {
                    use std::fmt::Write as _;
                    write!(fingerprint, "{byte:02x}").expect("formatting a string");
                }
                Self::parse(&bytes, fingerprint)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Self::parse(b"", "absent".into())
            }
            Err(error) => Self::failed(
                BootFailure::ParseError,
                "unavailable",
                io_failure("read config.yaml", &error).detail,
            ),
        }
    }

    fn parse(bytes: &[u8], fingerprint: String) -> Self {
        let (raw, non_string_top_key) = match yaml(bytes) {
            Ok((Value::Null, _)) => (Value::Object(Document::new()), false),
            Ok((raw @ Value::Object(_), non_string_top_key)) => (raw, non_string_top_key),
            Ok(_) => {
                return Self::failed(
                    BootFailure::ParseError,
                    fingerprint,
                    "config.yaml 顶层必须是映射",
                );
            }
            Err(error) => {
                let location = error
                    .location()
                    .map(|p| format!("（第 {} 行，第 {} 列）", p.line(), p.column()))
                    .unwrap_or_default();
                return Self::failed(
                    BootFailure::ParseError,
                    fingerprint,
                    format!("config.yaml 不是合法 YAML{location}，或超出解析限制"),
                );
            }
        };
        let mut problems = Vec::new();
        if non_string_top_key {
            problems.push(Problem::document("config.yaml 顶层键必须是字符串"));
        }
        let effective = catalog::root().effective(Some(&raw), "", &mut problems);
        snapshot::validate(&effective, &mut problems);
        let endpoint = if problems.is_empty() {
            endpoint(&effective)
        } else {
            endpoint(&raw)
        };
        let reason = (!problems.is_empty()).then_some(BootFailure::Invalid);
        let effective = match effective {
            Value::Object(doc) if reason.is_none() => Some(doc),
            _ => None,
        };
        Self {
            raw: Some(raw),
            effective,
            fingerprint,
            endpoint,
            reason,
            problems,
        }
    }

    fn failed(
        reason: BootFailure,
        fingerprint: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            raw: None,
            effective: None,
            fingerprint: fingerprint.into(),
            endpoint: Endpoint::default(),
            reason: Some(reason),
            problems: vec![Problem::document(message)],
        }
    }

    fn is_missing(&self) -> bool {
        self.fingerprint == "absent"
    }

    fn build(
        self,
        cwd: &Path,
        home: &Path,
        generation: u64,
    ) -> std::result::Result<Snapshot, (Option<BootFailure>, Vec<Problem>)> {
        let Some(effective) = self.effective else {
            return Err((self.reason, self.problems));
        };
        let paths = effective
            .get("commands")
            .and_then(|section| section.get("paths"));
        let commands = Commands::load(&texts(paths), cwd, home).map_err(|error| {
            (
                None,
                vec![Problem::field(
                    "commands.paths",
                    "invalid_value",
                    error.detail,
                )],
            )
        })?;
        Ok(Snapshot::new(effective, commands, generation))
    }
}

fn endpoint(raw: &Value) -> Endpoint {
    let defaults = Endpoint::default();
    let gateway = &raw["gateway"];
    if gateway.is_null() {
        return defaults;
    }
    let Some(gateway) = gateway.as_object() else {
        return defaults;
    };
    let host = match gateway.get("host") {
        None => &defaults.host,
        Some(Value::String(host)) if !host.is_empty() => host,
        _ => return defaults,
    };
    let port = match gateway.get("port") {
        None => defaults.port,
        Some(value) => match value.as_u64().and_then(|port| u16::try_from(port).ok()) {
            Some(port) => port,
            None => return defaults,
        },
    };
    Endpoint {
        host: host.to_owned(),
        port,
    }
}

fn create_template(path: &Path) -> io::Result<bool> {
    let parent = path.parent().expect("absolute config path");
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(TEMPLATE.as_bytes())?;
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.error),
    }
}

fn reload_detail(
    reason: Option<BootFailure>,
    empty: bool,
    path: &Path,
    problems: &[Problem],
) -> String {
    let prefix = match reason {
        Some(BootFailure::Invalid) if empty && problems.iter().all(|p| p.kind == "empty_list") => {
            "Config file is empty"
        }
        Some(BootFailure::Invalid) => "Invalid config",
        Some(_) => "Could not read config",
        None => "Could not load prompt commands",
    };
    let detail = problems
        .iter()
        .take(10)
        .map(|p| match &p.path {
            Some(path) => format!("{path}: {}", p.message),
            None => p.message.clone(),
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!("{prefix}: {}: {detail}", path.display())
}

fn operational_warnings(config: &Document) -> Vec<String> {
    let auth = config
        .get("gateway")
        .and_then(|gateway| gateway.get("auth"));
    if auth.is_some_and(|auth| {
        auth["enabled"] == true && auth["keys"].as_array().is_some_and(Vec::is_empty)
    }) {
        vec!["gateway authentication is enabled but keys list is empty".into()]
    } else {
        Vec::new()
    }
}

fn io_failure(action: &str, error: &io::Error) -> GatewayError {
    GatewayError::new(
        ErrorKind::Unavailable,
        format!("could not {action} ({:?})", error.kind()),
    )
}

fn state_error() -> GatewayError {
    GatewayError::new(ErrorKind::Internal, "configuration state is unavailable")
}

fn public_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(url) if !matches!(url.scheme(), "http" | "https") => String::new(),
        Ok(mut url)
            if !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some() =>
        {
            if url.set_username("").is_err() || url.set_password(None).is_err() {
                return String::new();
            }
            url.set_query(None);
            url.set_fragment(None);
            url.into()
        }
        Ok(_) => raw.to_owned(),
        Err(_) => String::new(),
    }
}

#[cfg(test)]
mod tests;
