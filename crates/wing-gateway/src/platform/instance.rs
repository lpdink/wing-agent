use std::{
    io,
    path::{Path, PathBuf},
};

use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use thiserror::Error;

use crate::boundary::config::Paths;

use super::health::{build_commit, build_version};

const CORE_LOCK: &str = "gateway.lock";
const SESSIONS_LOCK: &str = ".gateway.lock";
pub const INSTANCE_LOCKED: u8 = 75;

#[derive(Debug, Error)]
pub enum LockError {
    #[error("{0}")]
    Occupied(String),
    #[error("cannot lock gateway data at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl LockError {
    fn at(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }
}

#[derive(Serialize)]
struct Holder<'a> {
    pid: u32,
    host: &'a str,
    port: u16,
    version: &'static str,
    commit: Option<&'static str>,
    started_at: &'a str,
}

pub struct InstanceLock {
    #[cfg(unix)]
    files: Vec<(PathBuf, nix::fcntl::Flock<std::fs::File>)>,
    #[cfg(unix)]
    started_at: String,
}

impl InstanceLock {
    #[cfg(unix)]
    pub fn acquire(paths: &Paths, host: &str, port: u16) -> Result<Self, LockError> {
        let mut lock = Self {
            files: Vec::new(),
            started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false),
        };
        for path in lock_plan(paths)? {
            let file = acquire_file(&path)?;
            lock.files.push((path, file));
        }
        lock.publish(host, port)?;
        Ok(lock)
    }

    #[cfg(not(unix))]
    pub fn acquire(paths: &Paths, _: &str, _: u16) -> Result<Self, LockError> {
        Err(LockError::at(
            &paths.core,
            io::Error::new(
                io::ErrorKind::Unsupported,
                "gateway instance lock requires POSIX flock",
            ),
        ))
    }

    #[cfg(unix)]
    pub fn publish(&mut self, host: &str, port: u16) -> Result<(), LockError> {
        let started_at = &self.started_at;
        let holder = Holder {
            pid: std::process::id(),
            host,
            port,
            version: build_version(),
            commit: build_commit(),
            started_at,
        };
        for (path, file) in &mut self.files {
            write_holder(file, &holder).map_err(|err| LockError::at(path, err))?;
        }
        Ok(())
    }

    #[cfg(not(unix))]
    pub fn publish(&mut self, _: &str, _: u16) -> Result<(), LockError> {
        Ok(())
    }
}

#[cfg(unix)]
fn lock_plan(paths: &Paths) -> Result<Vec<PathBuf>, LockError> {
    fn canonical_dir(path: &Path) -> Result<PathBuf, LockError> {
        std::fs::create_dir_all(path).map_err(|error| LockError::at(path, error))?;
        std::fs::canonicalize(path).map_err(|error| LockError::at(path, error))
    }

    let core = canonical_dir(&paths.core)?;
    let sessions = canonical_dir(&paths.sessions)?;
    let mut locks = vec![core.join(CORE_LOCK)];
    // BASE owns a default core/sessions root through its parent gateway.lock alone.
    for candidate in [&paths.sessions, &sessions] {
        if candidate.file_name().is_some_and(|name| name == "sessions")
            && let Some(parent) = candidate.parent()
            && (parent.file_name().is_some_and(|name| name == "core")
                || parent.join(CORE_LOCK).exists())
        {
            let owner =
                std::fs::canonicalize(parent).map_err(|error| LockError::at(parent, error))?;
            locks.push(owner.join(CORE_LOCK));
        }
    }
    locks.sort_unstable();
    locks.dedup();
    // A BASE process using this directory as an external root takes this lock even for our default.
    locks.push(sessions.join(SESSIONS_LOCK));
    Ok(locks)
}

#[cfg(unix)]
fn acquire_file(path: &Path) -> Result<nix::fcntl::Flock<std::fs::File>, LockError> {
    use nix::{
        errno::Errno,
        fcntl::{Flock, FlockArg},
    };
    use std::{fs, io::Read, os::unix::fs::OpenOptionsExt};

    fs::create_dir_all(path.parent().expect("lock has a parent"))
        .map_err(|err| LockError::at(path, err))?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| LockError::at(path, err))?;
    if !file
        .metadata()
        .map_err(|err| LockError::at(path, err))?
        .is_file()
    {
        return Err(LockError::at(
            path,
            io::Error::new(io::ErrorKind::InvalidInput, "lock must be a regular file"),
        ));
    }
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => Ok(lock),
        Err((file, error)) if error == Errno::EWOULDBLOCK || error == Errno::EAGAIN => {
            let mut bytes = Vec::new();
            let holder = file
                .take(64 * 1024)
                .read_to_end(&mut bytes)
                .ok()
                .and_then(|_| serde_json::from_slice(&bytes).ok());
            Err(LockError::Occupied(describe(path, holder.as_ref())))
        }
        Err((_, error)) => Err(LockError::at(path, error.into())),
    }
}

#[cfg(unix)]
fn write_holder(file: &mut std::fs::File, holder: &Holder<'_>) -> io::Result<()> {
    use std::io::{Seek, Write};
    let encoded = serde_json::to_vec(holder)?;
    file.rewind()?;
    file.set_len(0)?;
    file.write_all(&encoded)
}

#[cfg(unix)]
fn describe(path: &Path, holder: Option<&serde_json::Value>) -> String {
    let sessions = path.file_name().is_some_and(|name| name == SESSIONS_LOCK);
    let (scope, variable) = if sessions {
        ("同一份会话存储", "WING_SESSIONS_PATH")
    } else {
        ("这个 WING_HOME", "WING_HOME")
    };
    let mut parts = vec![
        path.parent()
            .expect("lock has a parent")
            .display()
            .to_string(),
    ];
    if let Some(holder) = holder {
        if let Some(pid) = holder.get("pid").and_then(serde_json::Value::as_u64) {
            parts.push(format!("pid {pid}"));
        }
        if let (Some(host), Some(port)) = (
            holder.get("host").and_then(serde_json::Value::as_str),
            holder.get("port").and_then(serde_json::Value::as_u64),
        ) {
            parts.push(format!("{}:{port}", clean_text(host)));
        }
        if let Some(version) = holder.get("version").and_then(serde_json::Value::as_str) {
            parts.push(clean_text(version));
        }
    }
    if parts.len() == 1 {
        parts.push("占位者未写入身份信息".into());
    }
    format!(
        "另一个 wing-gateway 正在使用{scope}（{}）。\n   它可能已经关掉端口但还没退出（在等回合收尾）：等它退出，或换一个 {variable} 再起。",
        parts.join("，")
    )
}

#[cfg(unix)]
fn clean_text(text: &str) -> String {
    text.chars()
        .take(200)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}
