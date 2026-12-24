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

#[cfg(unix)]
struct Directory {
    path: PathBuf,
    handle: std::fs::File,
}

#[cfg(unix)]
impl Directory {
    fn open(path: &Path) -> Result<Self, LockError> {
        use std::os::unix::fs::OpenOptionsExt;
        let canonical = std::fs::canonicalize(path).map_err(|error| LockError::at(path, error))?;
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&canonical)
            .map_err(|error| LockError::at(path, error))?;
        let directory = Self {
            path: canonical,
            handle,
        };
        directory.verify(path)?;
        Ok(directory)
    }

    fn verify(&self, path: &Path) -> Result<(), LockError> {
        use std::os::unix::fs::MetadataExt;
        let pinned = self
            .handle
            .metadata()
            .map_err(|error| LockError::at(path, error))?;
        let current = std::fs::metadata(path).map_err(|error| LockError::at(path, error))?;
        if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
            return Err(LockError::at(
                path,
                io::Error::other("locked directory identity changed"),
            ));
        }
        Ok(())
    }
}

pub struct InstanceLock {
    #[cfg(unix)]
    files: Vec<(PathBuf, nix::fcntl::Flock<std::fs::File>)>,
    #[cfg(unix)]
    started_at: String,
    #[cfg(unix)]
    core: Directory,
    #[cfg(unix)]
    sessions: Option<Directory>,
    #[cfg(unix)]
    endpoint: (String, u16),
}

impl InstanceLock {
    #[cfg(unix)]
    pub fn acquire(paths: &Paths, host: &str, port: u16) -> Result<Self, LockError> {
        Self::acquire_inner(paths, host, port, false)
    }

    pub(super) fn acquire_startup(paths: &Paths, host: &str, port: u16) -> Result<Self, LockError> {
        #[cfg(unix)]
        return Self::acquire_inner(paths, host, port, true);
        #[cfg(not(unix))]
        Self::acquire(paths, host, port)
    }

    #[cfg(unix)]
    fn acquire_inner(
        paths: &Paths,
        host: &str,
        port: u16,
        repair_default: bool,
    ) -> Result<Self, LockError> {
        std::fs::create_dir_all(&paths.core).map_err(|error| LockError::at(&paths.core, error))?;
        let core = Directory::open(&paths.core)?;
        let mut lock = Self {
            files: vec![(
                core.path.join(CORE_LOCK),
                acquire_file(&core.path.join(CORE_LOCK), &core)?,
            )],
            started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false),
            core,
            sessions: None,
            endpoint: (host.into(), port),
        };
        match lock.lock_sessions(&paths.sessions) {
            Ok(()) => {}
            Err(LockError::Io { .. })
                if repair_default
                    && paths.sessions == paths.core.join("sessions")
                    && std::fs::symlink_metadata(&paths.sessions)
                        .is_ok_and(|metadata| metadata.is_file()) => {}
            Err(error) => return Err(error),
        }
        lock.core.verify(&paths.core)?;
        lock.publish(host, port)?;
        Ok(lock)
    }

    #[cfg(unix)]
    fn lock_sessions(&mut self, requested: &Path) -> Result<(), LockError> {
        std::fs::create_dir_all(requested).map_err(|error| LockError::at(requested, error))?;
        let sessions = Directory::open(requested)?;
        let mut locks = session_locks(requested, &sessions.path)?;
        locks.retain(|path| !self.files.iter().any(|(held, _)| path == held));
        let opened = locks
            .into_iter()
            .map(|path| {
                let parent = path.parent().expect("lock parent");
                let file = if parent == sessions.path {
                    acquire_file(&path, &sessions)?
                } else {
                    acquire_file(&path, &Directory::open(parent)?)?
                };
                Ok((path, file))
            })
            .collect::<Result<Vec<_>, LockError>>()?;
        sessions.verify(requested)?;
        sessions.verify(&sessions.path)?;
        self.files.extend(opened);
        self.sessions = Some(sessions);
        Ok(())
    }

    #[cfg(unix)]
    pub(super) fn storage_paths(&mut self, requested: &Paths) -> Result<Paths, LockError> {
        self.core.verify(&requested.core)?;
        self.core.verify(&self.core.path)?;
        if self.sessions.is_none() {
            self.lock_sessions(&requested.sessions)?;
            let (host, port) = self.endpoint.clone();
            self.publish(&host, port)?;
        }
        let sessions = self.sessions.as_ref().expect("sessions lock acquired");
        sessions.verify(&requested.sessions)?;
        sessions.verify(&sessions.path)?;
        Ok(Paths {
            core: self.core.path.clone(),
            sessions: sessions.path.clone(),
        })
    }

    #[cfg(not(unix))]
    pub(super) fn storage_paths(&mut self, requested: &Paths) -> Result<Paths, LockError> {
        Err(LockError::at(
            &requested.sessions,
            io::ErrorKind::Unsupported.into(),
        ))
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
        self.endpoint = (host.into(), port);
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
fn session_locks(requested: &Path, sessions: &Path) -> Result<Vec<PathBuf>, LockError> {
    let mut locks = Vec::new();
    // BASE may own a default core/sessions root through its parent gateway.lock alone.
    for candidate in [requested, sessions] {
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
    locks.push(sessions.join(SESSIONS_LOCK));
    Ok(locks)
}

#[cfg(unix)]
fn acquire_file(
    path: &Path,
    directory: &Directory,
) -> Result<nix::fcntl::Flock<std::fs::File>, LockError> {
    use nix::{
        errno::Errno,
        fcntl::{Flock, FlockArg, OFlag, openat},
        sys::stat::Mode,
    };
    use std::{fs::File, io::Read};

    let name = path.file_name().expect("lock filename");
    let fd = openat(
        &directory.handle,
        name,
        OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::S_IRUSR | Mode::S_IWUSR,
    )
    .map_err(|error| LockError::at(path, error.into()))?;
    let file = File::from(fd);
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
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;

    #[test]
    fn occupied_lock_preserves_long_holder_fields_within_the_read_limit() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths {
            core: root.path().join("core"),
            sessions: root.path().join("sessions"),
        };
        let _lock = InstanceLock::acquire(&paths, "fixture", 42).unwrap();
        let prefix = "界".repeat(200);
        let version = format!("{prefix}-version-tail");
        for size in [64 * 1024, 64 * 1024 + 1] {
            let mut holder = serde_json::json!({
                "host": format!("{prefix}\x1b-peer-tail"), "port": 42,
                "version": version, "padding": "",
            });
            let overhead = serde_json::to_vec(&holder).unwrap().len();
            holder["padding"] = "x".repeat(size - overhead).into();
            fs::write(
                paths.core.join(CORE_LOCK),
                serde_json::to_vec(&holder).unwrap(),
            )
            .unwrap();
            let Err(LockError::Occupied(message)) = InstanceLock::acquire(&paths, "another", 43)
            else {
                panic!("expected the core lock to remain occupied")
            };
            if size == 64 * 1024 {
                assert!(message.contains(&format!("{prefix}?-peer-tail:42")));
                assert!(message.contains(&version));
                assert!(!message.contains('\x1b'));
            } else {
                assert!(message.contains("占位者未写入身份信息"));
            }
        }
    }

    #[test]
    fn locks_follow_initial_alias_and_refuse_a_different_directory_identity() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        let alias = root.path().join("alias");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        symlink(&first, &alias).unwrap();
        let paths = Paths {
            core: root.path().join("parent"),
            sessions: alias.clone(),
        };
        let mut owner = InstanceLock::acquire(&paths, "127.0.0.1", 42).unwrap();
        let second_paths = Paths {
            core: root.path().join("other"),
            sessions: second.clone(),
        };
        let _competitor = InstanceLock::acquire(&second_paths, "127.0.0.1", 43).unwrap();
        assert_eq!(owner.storage_paths(&paths).unwrap().sessions, first);
        fs::remove_file(&alias).unwrap();
        symlink(&second, &alias).unwrap();
        assert!(
            owner
                .storage_paths(&paths)
                .unwrap_err()
                .to_string()
                .contains("identity changed")
        );
        fs::remove_file(&alias).unwrap();
        symlink(first, &alias).unwrap();
        assert!(owner.storage_paths(&paths).is_ok());
    }
}
