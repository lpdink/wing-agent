use std::{
    collections::HashMap,
    fs::{self, File, Permissions},
    io::{self, Write},
    path::Path,
};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use tempfile::NamedTempFile;

use super::{
    super::{
        Disk, Problem, ReloadReport, catalog,
        input::{
            YamlKey, YamlMap, YamlValue, config_file, config_fingerprint, fingerprint, scan_config,
            yaml,
        },
    },
    SavedSettings,
    document::{self, unwritable},
    emit,
};
use crate::boundary::{
    Document, ErrorKind, GatewayError, Result,
    json::{NonFinite, settings_text},
};

pub(in crate::config) struct SetRequest {
    base: Option<String>,
    document: Option<YamlValue>,
}

impl SetRequest {
    pub(in crate::config) fn decode(body: &[u8]) -> Option<Self> {
        #[derive(Deserialize)]
        struct Envelope<'a> {
            base: Option<String>,
            #[serde(borrow)]
            document: &'a RawValue,
        }
        let (source, nonfinite) = settings_text(body).ok()?;
        if source
            .as_bytes()
            .iter()
            .copied()
            .find(|byte| !byte.is_ascii_whitespace())
            != Some(b'{')
        {
            return None;
        }
        let envelope: Envelope<'_> = serde_json::from_str(&source).ok()?;
        let raw = envelope.document.get();
        let decoder = Input {
            start: source.as_ptr() as usize,
            nonfinite,
        };
        let document = match decoder.decode_known(catalog::root(), envelope.document) {
            Ok(document @ YamlValue::Mapping(_)) => Some(document),
            Ok(_) => return None,
            Err(error) if raw.starts_with('{') && error.is_syntax() => None,
            Err(_) => return None,
        };
        Some(Self {
            base: envelope.base,
            document,
        })
    }
}

struct Input {
    start: usize,
    nonfinite: HashMap<usize, NonFinite>,
}

impl Input {
    fn decode_known(&self, node: &catalog::Node, raw: &RawValue) -> serde_json::Result<YamlValue> {
        if node.kind == catalog::Kind::Int
            && !raw.get().contains(['.', 'e', 'E'])
            && let Some(wide) =
                super::super::provider_values::oversized_literal(&node.key, raw.get())
        {
            return Ok(YamlValue::RawScalar(wide));
        }
        match (node.kind, raw.get().as_bytes().first()) {
            (catalog::Kind::Object | catalog::Kind::Map, Some(b'{'))
                if node.kind == catalog::Kind::Object || node.element.is_some() =>
            {
                let fields: IndexMap<String, &RawValue> = serde_json::from_str(raw.get())?;
                fields
                    .into_iter()
                    .filter_map(|(name, value)| {
                        let child = if node.kind == catalog::Kind::Object {
                            node.children.iter().find(|child| child.key == name)
                        } else {
                            node.element.as_deref()
                        }?;
                        Some(
                            self.decode_known(child, value)
                                .map(|value| (YamlKey::Text(name), value)),
                        )
                    })
                    .collect::<serde_json::Result<YamlMap>>()
                    .map(YamlValue::Mapping)
            }
            (catalog::Kind::List, Some(b'[')) => {
                let element = node.element.as_deref().expect("catalog list element");
                serde_json::from_str::<Vec<&RawValue>>(raw.get())?
                    .into_iter()
                    .map(|item| self.decode_known(element, item))
                    .collect::<serde_json::Result<Vec<_>>>()
                    .map(YamlValue::List)
            }
            _ => self.decode_value(raw, node.key == "max_retry_delay"),
        }
    }

    fn decode_value(
        &self,
        raw: &RawValue,
        nonfinite_allowed: bool,
    ) -> serde_json::Result<YamlValue> {
        let token = raw.get();
        if let Some(value) = self.nonfinite.get(&(token.as_ptr() as usize - self.start)) {
            let literal = match value {
                NonFinite::NaN => ".nan",
                NonFinite::PositiveInfinity => ".inf",
                NonFinite::NegativeInfinity => "-.inf",
            };
            return Ok(YamlValue::RawScalar(literal.to_owned()));
        }
        stacker::maybe_grow(64 * 1024, 1024 * 1024, || {
            match raw.get().as_bytes().first() {
                Some(b'{') => serde_json::from_str::<IndexMap<String, &RawValue>>(raw.get())?
                    .into_iter()
                    .map(|(key, value)| Ok((YamlKey::Text(key), self.decode_value(value, false)?)))
                    .collect::<serde_json::Result<YamlMap>>()
                    .map(|map| YamlValue::Mapping(map).shared()),
                Some(b'[') => serde_json::from_str::<Vec<&RawValue>>(raw.get())?
                    .into_iter()
                    .map(|raw| self.decode_value(raw, false))
                    .collect::<serde_json::Result<Vec<_>>>()
                    .map(|items| YamlValue::List(items).shared()),
                Some(b'-' | b'0'..=b'9') if !raw.get().contains(['.', 'e', 'E']) => {
                    let text = raw.get();
                    Ok(text
                        .parse::<i64>()
                        .map(|n| YamlValue::Scalar(n.into()))
                        .or_else(|_| text.parse::<u64>().map(|n| YamlValue::Scalar(n.into())))
                        .unwrap_or_else(|_| YamlValue::RawScalar(text.to_owned())))
                }
                Some(b'-' | b'0'..=b'9') => {
                    let float = token.parse::<f64>().map_err(serde::de::Error::custom)?;
                    if let Some(value) = serde_json::Number::from_f64(float) {
                        Ok(YamlValue::Scalar(Value::Number(value)))
                    } else if nonfinite_allowed {
                        Ok(YamlValue::RawScalar(
                            super::super::provider_values::delay_literal(float).to_owned(),
                        ))
                    } else {
                        Err(serde::de::Error::custom("non-finite number"))
                    }
                }
                _ => serde_json::from_str(raw.get()).map(YamlValue::Scalar),
            }
        })
    }
}

#[derive(Serialize)]
pub(in crate::config) struct SetResponse {
    pub(super) ok: bool,
    pub(super) fingerprint: String,
    pub(super) problems: Vec<Problem>,
    pub(super) changed: Vec<String>,
    pub(super) restart_required: Vec<String>,
    pub(super) reload: Option<ReloadReport>,
    pub(super) setup_mode_exited: bool,
    pub(super) backup_path: Option<String>,
    pub(super) warnings: Vec<String>,
}

pub(super) enum Outcome {
    Rejected(SetResponse),
    Saved {
        effective: Document,
        change: SavedSettings,
        backup_path: Option<String>,
        warnings: Vec<String>,
    },
}

pub(super) fn save(path: &Path, request: SetRequest) -> Result<Outcome> {
    let prior = config_file(path)
        .map_err(|error| write_error("read current configuration bytes", &error))?;
    let before = prior
        .as_ref()
        .map_or("absent", |file| file.fingerprint.as_str());
    if request.base.is_some_and(|base| base != before) {
        return Err(conflict(before));
    }
    let mut warnings = Vec::new();
    let old = Disk::from_file(prior.as_ref());
    let raw = prior
        .as_ref()
        .map(|file| file.bytes.as_slice())
        .and_then(|bytes| {
            old.raw.as_ref()?;
            yaml(bytes).ok().map(|(value, _)| value)
        });
    if old.raw.is_none() {
        warnings.push("原配置文件无法解析，其中的密钥无法保留，请重新填写".to_owned());
    }
    let reject = |problems, warnings| {
        Outcome::Rejected(SetResponse {
            ok: false,
            fingerprint: before.to_owned(),
            problems,
            warnings,
            changed: Vec::new(),
            restart_required: Vec::new(),
            reload: None,
            setup_mode_exited: false,
            backup_path: None,
        })
    };
    let Some(document) = request.document else {
        return Ok(reject(vec![unwritable()], warnings));
    };
    let root = catalog::root();
    let incoming = document::resolve(root, document, raw.as_ref());
    warnings.extend(incoming.warnings);
    let mut problems = catalog::Problems::default();
    for problem in incoming.problems {
        problems.push(problem);
    }
    let sparse = catalog::project_yaml(incoming.value.clone(), Some(root), "", &mut problems);
    let effective = root.effective(Some(&sparse), "", &mut problems);
    super::super::snapshot::validate(&effective, &mut problems);
    let problems = problems.into_items();
    if !problems.is_empty() {
        return Ok(reject(problems, warnings));
    }
    let Some(effective) = effective.as_object().cloned() else {
        return Ok(reject(vec![unwritable()], warnings));
    };
    let candidate = document::with_extras(root, incoming.value, raw.as_ref())
        .and_then(|value| emit::prepare(root, &value));
    let bytes = match candidate {
        Ok(bytes) => bytes,
        Err(problem) => return Ok(reject(vec![problem], warnings)),
    };
    let fp = fingerprint(&bytes);
    let written = Disk::parse(&bytes, fp.clone());
    if written.effective.as_ref() != Some(&effective) {
        return Ok(reject(vec![unwritable()], warnings));
    }
    let changes = document::changes(root, old.raw.as_ref(), &sparse);
    let parent = path.parent().expect("absolute config path");
    let backup = path.with_file_name("config.yaml.bak");
    let new_file = stage(
        parent,
        &bytes,
        prior.as_ref().map(|file| file.permissions.clone()),
    )?;
    let staged_backup = if prior.is_some() {
        Some(backup_stage(parent, path, &backup, before)?)
    } else {
        None
    };
    let verify = || verify_disk(path, before);
    verify()?;
    let backup_path = if let Some((next_backup, previous_backup)) = staged_backup {
        replace_with_backup(
            new_file,
            path,
            next_backup,
            &backup,
            previous_backup,
            verify,
        )?;
        Some(backup.to_string_lossy().into_owned())
    } else {
        match new_file.persist_noclobber(path) {
            Ok(_) => None,
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                let now = config_fingerprint(path)
                    .map_err(|error| write_error("read current configuration bytes", &error))?;
                return Err(conflict(&now));
            }
            Err(error) => return Err(write_error("create config.yaml", &error.error)),
        }
    };
    #[cfg(unix)]
    if let Err(error) = File::open(parent).and_then(|file| file.sync_all()) {
        warnings.push(format!(
            "config.yaml was replaced but its directory could not be synced ({:?})",
            error.kind()
        ));
    }
    Ok(Outcome::Saved {
        effective,
        change: SavedSettings {
            fingerprint: fp,
            changed: changes.changed,
            restart_required: changes.restart_required,
        },
        backup_path,
        warnings,
    })
}

pub(super) fn verify_disk(path: &Path, before: &str) -> Result<()> {
    let current = config_fingerprint(path)
        .map_err(|error| write_error("read current configuration bytes", &error))?;
    if current != before {
        return Err(conflict(&current));
    }
    Ok(())
}

fn stage(parent: &Path, data: &[u8], permissions: Option<Permissions>) -> Result<NamedTempFile> {
    let write = || {
        let mut temp = NamedTempFile::new_in(parent)?;
        temp.write_all(data)?;
        if let Some(permissions) = permissions {
            temp.as_file().set_permissions(permissions)?;
        }
        temp.as_file().sync_all()?;
        Ok(temp)
    };
    write().map_err(|error| write_error("stage configuration bytes", &error))
}

fn backup_stage(
    parent: &Path,
    source: &Path,
    path: &Path,
    before: &str,
) -> Result<(NamedTempFile, Option<NamedTempFile>)> {
    let old = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            copy_to_stage(parent, path, Some(metadata.permissions()))?
                .map(|(file, _)| (file, metadata.permissions()))
        }
        Ok(_) => {
            return Err(write_error(
                "replace config.yaml.bak",
                &io::Error::from(io::ErrorKind::InvalidInput),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(write_error("inspect config.yaml.bak", &error)),
    };
    let Some((next, fingerprint)) =
        copy_to_stage(parent, source, old.as_ref().map(|(_, mode)| mode.clone()))?
    else {
        return Err(conflict("absent"));
    };
    if fingerprint != before {
        return Err(conflict(&fingerprint));
    }
    Ok((next, old.map(|(file, _)| file)))
}

fn copy_to_stage(
    parent: &Path,
    path: &Path,
    mode: Option<Permissions>,
) -> Result<Option<(NamedTempFile, String)>> {
    let copy = || {
        let mut staged = NamedTempFile::new_in(parent)?;
        let Some((fingerprint, _)) = scan_config(path, |chunk| staged.write_all(chunk))? else {
            return Ok(None);
        };
        if let Some(mode) = mode {
            staged.as_file().set_permissions(mode)?;
        }
        staged.as_file().sync_all()?;
        Ok(Some((staged, fingerprint)))
    };
    copy().map_err(|error| write_error("stage configuration backup", &error))
}

pub(super) fn replace_with_backup(
    file: NamedTempFile,
    path: &Path,
    backup: NamedTempFile,
    backup_path: &Path,
    previous_backup: Option<NamedTempFile>,
    verify: impl FnOnce() -> Result<()>,
) -> Result<()> {
    persist(backup, backup_path)?;
    // Backup replacement can take time. Recheck disk before replacing the main file.
    if let Err(error) = verify().and_then(|()| persist(file, path)) {
        let restored = match previous_backup {
            Some(previous) => previous
                .persist(backup_path)
                .map(|_| ())
                .map_err(|err| err.error),
            None => fs::remove_file(backup_path),
        };
        return Err(match restored {
            Ok(()) => error,
            Err(restore) => {
                write_error("restore config.yaml.bak after replacement failed", &restore)
            }
        });
    }
    Ok(())
}

fn persist(file: NamedTempFile, path: &Path) -> Result<()> {
    file.persist(path)
        .map(|_| ())
        .map_err(|error| write_error("replace configuration file", &error.error))
}

fn conflict(fingerprint: &str) -> GatewayError {
    GatewayError::new(
        ErrorKind::Conflict,
        format!("config.yaml changed on disk (current fingerprint: {fingerprint})"),
    )
}

fn write_error(action: &str, error: &io::Error) -> GatewayError {
    GatewayError::new(
        ErrorKind::Internal,
        format!(
            "failed to write config.yaml: could not {action} ({:?})",
            error.kind()
        ),
    )
}
