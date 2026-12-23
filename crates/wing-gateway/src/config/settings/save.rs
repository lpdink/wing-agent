use std::{
    fs::{self, File, Permissions},
    io::{self, Write},
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use super::{
    super::{
        Disk, Problem, ReloadReport, catalog,
        input::{MAX_CONFIG_BYTES, read_file, yaml},
    },
    SavedSettings,
    document::{self, unwritable},
    emit,
};
use crate::boundary::{Document, ErrorKind, GatewayError, Result};

pub(in crate::config) struct SetRequest {
    base: Option<String>,
    document: Option<Document>,
}

impl SetRequest {
    pub(in crate::config) fn decode(body: &[u8]) -> Option<Self> {
        #[derive(Deserialize)]
        struct Envelope<'a> {
            base: Option<String>,
            #[serde(borrow)]
            document: &'a RawValue,
        }
        if body
            .iter()
            .copied()
            .find(|byte| !byte.is_ascii_whitespace())
            != Some(b'{')
        {
            return None;
        }
        let envelope: Envelope<'_> = serde_json::from_slice(body).ok()?;
        let raw = envelope.document.get();
        let document = match serde_json::from_str(raw) {
            Ok(document) => Some(document),
            Err(error) if raw.starts_with('{') && error.is_syntax() => None,
            Err(_) => return None,
        };
        Some(Self {
            base: envelope.base,
            document,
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
    let prior = read(path, MAX_CONFIG_BYTES)?;
    let before = fingerprint(prior.as_ref().map(|(bytes, _)| bytes.as_slice()));
    if request.base.is_some_and(|base| base != before) {
        return Err(conflict(&before));
    }
    let mut warnings = Vec::new();
    let old = Disk::parse(
        prior.as_ref().map_or(b"", |(bytes, _)| bytes.as_slice()),
        before.clone(),
    );
    let raw = prior.as_ref().and_then(|(bytes, _)| {
        (old.raw.is_some())
            .then(|| yaml(bytes).ok().map(|(value, _)| value))
            .flatten()
    });
    if old.raw.is_none() {
        warnings.push("原配置文件无法解析，其中的密钥无法保留，请重新填写".to_owned());
    }
    let reject = |problems, warnings| {
        Outcome::Rejected(SetResponse {
            ok: false,
            fingerprint: before.clone(),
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
    let incoming = document::resolve(root, document::from_json(document.into()), raw.as_ref());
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
    let fp = fingerprint(Some(&bytes));
    let written = Disk::parse(&bytes, fp.clone());
    if written.effective.as_ref() != Some(&effective) {
        return Ok(reject(vec![unwritable()], warnings));
    }
    let changes = document::changes(root, old.raw.as_ref(), &sparse);
    let parent = path.parent().expect("absolute config path");
    let backup = path.with_file_name("config.yaml.bak");
    let new_file = stage(parent, &bytes, prior.as_ref().map(|(_, mode)| mode.clone()))?;
    let staged_backup = prior
        .as_ref()
        .map(|(bytes, _)| backup_stage(parent, &backup, bytes))
        .transpose()?;
    let verify = || verify_disk(path, prior.as_ref().map(|(bytes, _)| bytes.as_slice()));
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
                let now = read(path, MAX_CONFIG_BYTES)?;
                return Err(conflict(&fingerprint(
                    now.as_ref().map(|(bytes, _)| bytes.as_slice()),
                )));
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
            setup_mode_exited: false,
        },
        backup_path,
        warnings,
    })
}

pub(super) fn verify_disk(path: &Path, before: Option<&[u8]>) -> Result<()> {
    let current = read(path, MAX_CONFIG_BYTES)?;
    let bytes = current.as_ref().map(|(bytes, _)| bytes.as_slice());
    if bytes != before {
        return Err(conflict(&fingerprint(bytes)));
    }
    Ok(())
}

fn read(path: &Path, limit: usize) -> Result<Option<(Vec<u8>, Permissions)>> {
    match read_file(path, limit) {
        Ok((bytes, metadata)) => Ok(Some((bytes, metadata.permissions()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(write_error("read current configuration bytes", &error)),
    }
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
    path: &Path,
    data: &[u8],
) -> Result<(NamedTempFile, Option<NamedTempFile>)> {
    let old = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => read(path, MAX_CONFIG_BYTES)?,
        Ok(_) => {
            return Err(write_error(
                "replace config.yaml.bak",
                &io::Error::from(io::ErrorKind::InvalidInput),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(write_error("inspect config.yaml.bak", &error)),
    };
    let next = stage(parent, data, old.as_ref().map(|(_, mode)| mode.clone()))?;
    let previous = old
        .map(|(bytes, mode)| stage(parent, &bytes, Some(mode)))
        .transpose()?;
    Ok((next, previous))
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

fn fingerprint(bytes: Option<&[u8]>) -> String {
    bytes.map_or_else(
        || "absent".to_owned(),
        |data| {
            use std::fmt::Write;
            let mut fingerprint = String::with_capacity(64);
            for byte in Sha256::digest(data) {
                write!(fingerprint, "{byte:02x}").expect("write to a string");
            }
            fingerprint
        },
    )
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
