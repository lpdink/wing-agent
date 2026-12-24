//! Fail-closed, offline inspection of the data set that BASE would open.

use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use flate2::read::MultiGzDecoder;
use rusqlite::{Connection, OpenFlags, OptionalExtension};

#[expect(
    clippy::duplicate_mod,
    reason = "reuse the Memory owner's frozen SQL constants in offline storage inspection"
)]
#[path = "../services/memory/schema_sql.rs"]
mod memory_schema;

use crate::{
    boundary::config::Paths,
    platform::{InstanceLock, LockError},
};

use super::{archive, disk, json, session};

#[derive(Debug, thiserror::Error)]
pub enum CutbackError {
    #[error("{0}")]
    Locked(LockError),
    #[error("{0:#}")]
    Refused(anyhow::Error),
}

impl From<anyhow::Error> for CutbackError {
    fn from(error: anyhow::Error) -> Self {
        Self::Refused(error)
    }
}

/// The two gateways must remain stopped and no external process may modify the roots.
/// Only the instance lock metadata may be rewritten.
pub fn check(paths: &Paths) -> Result<Paths, CutbackError> {
    let core = Identity::directory(&paths.core)?;
    let sessions = Identity::directory(&paths.sessions)?;
    ensure_roots(&core, &sessions)?;
    let locks = lock_paths(&core.path, &sessions.path)?;
    file(&core.path.join("config.yaml"))?
        .context("config.yaml is missing from the selected core")?;
    file(&core.path.join("wing.db"))?.context("wing.db is missing from the selected core")?;
    let _lock = InstanceLock::acquire(paths, "offline-cutback-check", 0).map_err(|error| {
        if matches!(error, LockError::Occupied(_)) {
            CutbackError::Locked(error)
        } else {
            anyhow::Error::new(error).into()
        }
    })?;
    let verify = || -> Result<()> {
        core.verify()?;
        sessions.verify()?;
        locks.iter().try_for_each(Identity::verify)
    };
    verify()?;
    let archive = inspect_sessions(&sessions.path)?;
    inspect_core(&core.path, &archive)?;
    verify()?;
    Ok(Paths {
        core: core.path,
        sessions: sessions.path,
    })
}

struct Identity {
    path: PathBuf,
    key: String,
    directory: bool,
}

impl Identity {
    fn directory(path: &Path) -> Result<Self> {
        let absolute = std::path::absolute(path)?;
        let canonical =
            fs::canonicalize(&absolute).with_context(|| format!("resolve {absolute:?}"))?;
        ensure!(
            absolute == canonical,
            "directory must be a direct path without links or parent aliases: {absolute:?}"
        );
        Self::capture(canonical, true)
    }

    fn capture(path: PathBuf, directory: bool) -> Result<Self> {
        let metadata = fs::symlink_metadata(&path).with_context(|| format!("inspect {path:?}"))?;
        if directory {
            ensure!(metadata.is_dir(), "expected a real directory at {path:?}");
        } else {
            ensure_regular(&path, &metadata)?;
        }
        Ok(Self {
            path,
            key: disk::physical_id(&metadata),
            directory,
        })
    }

    fn verify(&self) -> Result<()> {
        let current = Self::capture(self.path.clone(), self.directory)?;
        ensure!(
            current.key == self.key && fs::canonicalize(&self.path)? == self.path,
            "locked path was replaced: {:?}",
            self.path
        );
        Ok(())
    }
}

fn ensure_roots(core: &Identity, sessions: &Identity) -> Result<()> {
    ensure!(
        core.key != sessions.key && !core.path.starts_with(&sessions.path),
        "core and sessions roots overlap"
    );
    Ok(())
}

fn lock_paths(core: &Path, sessions: &Path) -> Result<Vec<Identity>> {
    let mut paths = vec![core.join("gateway.lock"), sessions.join(".gateway.lock")];
    if sessions.file_name().is_some_and(|name| name == "sessions")
        && let Some(parent) = sessions.parent()
        && parent != core
        && (parent.file_name().is_some_and(|name| name == "core")
            || exists(&parent.join("gateway.lock"))?)
    {
        paths.push(parent.join("gateway.lock"));
    }
    paths
        .into_iter()
        .map(|path| Identity::capture(path, false))
        .collect()
}

fn ensure_regular(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    ensure!(metadata.is_file(), "expected a regular file at {path:?}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(metadata.nlink() == 1, "unexpected hard link at {path:?}");
    }
    Ok(())
}

pub(super) fn exists(path: &Path) -> Result<bool> {
    Ok(disk::optional(fs::symlink_metadata(path))?.is_some())
}

pub(super) fn file(path: &Path) -> Result<Option<File>> {
    if let Some(info) = disk::optional(fs::symlink_metadata(path))? {
        ensure_regular(path, &info)?;
        let opened = disk::regular(path, false)?.context("file disappeared during inspection")?;
        ensure!(
            disk::physical_id(&opened.metadata()?) == disk::physical_id(&info),
            "file changed: {path:?}"
        );
        return Ok(Some(opened));
    }
    Ok(None)
}

fn bounded(file: File, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= max,
        "document exceeds inspection limit"
    );
    Ok(bytes)
}

fn inspect_sessions(root: &Path) -> Result<HashSet<String>> {
    let live = inspect_area(root, false)?;
    let archived = disk::archive_root(root);
    let archive = if exists(&archived)? {
        inspect_area(&archived, true)?
    } else {
        HashSet::new()
    };
    for id in &archive {
        ensure!(
            !live.contains(id),
            "session {id:?} exists in both storage areas"
        );
    }
    file(&archived.join("index.json"))?;
    let moves = session::check_cutback_moves(root)?;
    session::check_cutback_index(&archived, &archive, &moves)?;
    Ok(archive)
}

fn inspect_area(root: &Path, archived: bool) -> Result<HashSet<String>> {
    disk::directory(root)?.context("session area disappeared during inspection")?;
    let mut ids = HashSet::new();
    for child in fs::read_dir(root)? {
        let child = child?;
        let path = child.path();
        let name = child.file_name();
        let name = name
            .to_str()
            .with_context(|| format!("invalid storage entry name at {path:?}"))?;
        match (archived, name) {
            (false, ".archive" | ".wing-moves") | (true, "index.json") => continue,
            (false, ".fork-staging") => {
                inspect_fork_staging(&path)?;
                continue;
            }
            (true, ".compress") => {
                ensure_empty(&path)?;
                continue;
            }
            (false, ".gateway.lock") => continue,
            _ => ensure!(
                disk::valid_id(name) && child.file_type()?.is_dir(),
                "unrecognized storage entry at {path:?}"
            ),
        }
        inspect_session(&path, name, archived).with_context(|| format!("inspect {path:?}"))?;
        ids.insert(name.to_owned());
    }
    Ok(ids)
}

fn inspect_fork_staging(path: &Path) -> Result<()> {
    disk::directory(path)?.context("fork staging disappeared")?;
    for child in fs::read_dir(path)? {
        let child = child?;
        ensure!(
            child.file_name() == "names",
            "unsettled storage staging at {:?}",
            child.path()
        );
        ensure_empty(&child.path())?;
    }
    Ok(())
}

fn ensure_empty(path: &Path) -> Result<()> {
    disk::directory(path)?.context("staging directory disappeared")?;
    ensure!(
        fs::read_dir(path)?.next().transpose()?.is_none(),
        "unsettled storage staging at {path:?}"
    );
    Ok(())
}

fn inspect_session(path: &Path, id: &str, archived: bool) -> Result<()> {
    session::check_cutback_publication(path, id)?;
    session::check_cutback_append(path)?;
    ensure!(
        !exists(&path.join(session::METADATA_INTENT))?,
        "session metadata update requires settlement"
    );
    archive::check_cutback_replacement(path)?;
    for child in fs::read_dir(path)? {
        let child = child?;
        let name = child.file_name();
        let name = name.to_str().context("non-UTF-8 session entry")?;
        match name {
            "owner_history_uncertain.json"
            | "owner_metadata_uncertain.json"
            | "owner_tool_settings.json"
            | "owner_inbox.json"
            | "pending_compact_apply.json"
            | "pending_compact_write.json" => bail!("recovery guard still present: {name}"),
            "files" | "media" => inspect_assets(&child.path(), name == "media")?,
            ".wing-publication-settled.json"
            | ".wing-publication-aborted.json"
            | ".archive-index-time" => {
                file(&child.path())?;
            }
            _ if name.starts_with('.') => bail!("unrecognized private session entry {name:?}"),
            disk::HISTORY | disk::GZIP => (),
            _ => {
                let input = file(&child.path())?.context("session entry disappeared")?;
                if name.ends_with(".json") {
                    let contents = bounded(input, 64 * 1024 * 1024)?;
                    ensure!(
                        json::decode(&contents)?.is_some(),
                        "invalid session document {name:?}"
                    );
                }
            }
        }
    }
    session::check_cutback_stamp(path)?;
    let plain = file(&path.join(disk::HISTORY))?;
    let gzip = file(&path.join(disk::GZIP))?;
    match (plain, gzip) {
        (Some(_), Some(_)) => bail!("competing plain and gzip history copies"),
        (Some(input), None) => inspect_history(BufReader::new(input)),
        (None, Some(input)) if archived && input.metadata()?.len() != 0 => {
            inspect_history(BufReader::new(MultiGzDecoder::new(input)))
                .context("validate gzip history")
        }
        (None, Some(_)) => bail!("unverified compressed history in this storage area"),
        (None, None) => Ok(()),
    }
}

fn inspect_history(mut reader: impl BufRead) -> Result<()> {
    let mut line = Vec::new();
    let mut number = 0;
    loop {
        line.clear();
        let read = reader
            .by_ref()
            .take(disk::MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(());
        }
        number += 1;
        ensure!(
            read <= disk::MAX_LINE,
            "history line {number} exceeds the inspection limit"
        );
        ensure!(
            line.iter().all(u8::is_ascii_whitespace) || json::decode(&line)?.is_some(),
            "invalid history line {number}"
        );
    }
}

fn inspect_assets(path: &Path, media: bool) -> Result<()> {
    disk::directory(path)?.context("asset directory disappeared")?;
    for child in fs::read_dir(path)? {
        let child = child?;
        let name = child.file_name();
        let name = name.to_str().context("non-UTF-8 asset name")?;
        if media {
            disk::media_id(name)?;
        } else {
            disk::file_name(name)?;
        }
        file(&child.path())?.context("asset disappeared during inspection")?;
    }
    Ok(())
}

fn inspect_core(core: &Path, archived: &HashSet<String>) -> Result<()> {
    let config = file(&core.join("config.yaml"))?
        .context("config.yaml is missing from the selected core")?;
    let config: serde_yaml_ng::Value =
        serde_yaml_ng::from_slice(&bounded(config, 8 * 1024 * 1024)?)?;
    ensure!(config.is_mapping(), "config.yaml must contain a mapping");
    let main = core.join("wing.db");
    let db = inspect_database(&main)?.context("wing.db is missing from the selected core")?;
    inspect_wake(&db, archived).with_context(|| format!("inspect Wake state in {main:?}"))?;
    let memory = core.join("memory");
    if exists(&memory)? {
        disk::directory(&memory)?.context("Memory directory disappeared")?;
        let path = memory.join("memory.db");
        if let Some(db) = inspect_database(&path)? {
            inspect_memory(&db).with_context(|| format!("inspect Memory state in {path:?}"))?;
        }
    }
    let spills = core.join("tmp");
    if exists(&spills)? {
        disk::directory(&spills)?.context("spill directory disappeared")?;
        for child in fs::read_dir(&spills)? {
            let child = child?;
            let name = child.file_name();
            if name.as_encoded_bytes().starts_with(b"wing_truncated_") {
                ensure!(
                    !name.as_encoded_bytes().ends_with(b".pending"),
                    "unfinished spill at {:?}",
                    child.path()
                );
                file(&child.path())?.context("spill disappeared during inspection")?;
            }
        }
    }
    Ok(())
}

fn inspect_database(path: &Path) -> Result<Option<Connection>> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        ensure!(
            !exists(Path::new(&sidecar))?,
            "SQLite sidecar requires managed recovery: {sidecar:?}"
        );
    }
    let Some(opened) = file(path)? else {
        return Ok(None);
    };
    ensure!(
        opened.metadata()?.len() >= 100,
        "uninitialized SQLite file {path:?}"
    );
    // SQLite must never create sidecars or replay a log during inspection.
    let mut uri =
        url::Url::from_file_path(path).map_err(|_| io::Error::other("invalid SQLite path"))?;
    uri.set_query(Some("mode=ro&immutable=1"));
    let db = Connection::open_with_flags(
        uri.as_str(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("open SQLite database read-only at {path:?}"))?;
    let result: String = db.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    ensure!(
        result == "ok",
        "SQLite integrity check failed at {path:?}: {result}"
    );
    Ok(Some(db))
}

fn table(db: &Connection, name: &str) -> Result<bool> {
    let mut query = db.prepare("SELECT type FROM sqlite_schema WHERE name = ?1 COLLATE NOCASE")?;
    let mut rows = query.query([name])?;
    let Some(row) = rows.next()? else {
        return Ok(false);
    };
    ensure!(
        row.get::<_, String>(0)? == "table",
        "unexpected SQLite object for {name}"
    );
    Ok(true)
}

fn inspect_wake(db: &Connection, archived: &HashSet<String>) -> Result<()> {
    super::database::inspect_cutback_schema(db)?;
    if table(db, "wake_archive_cancellation")? {
        ensure!(
            !db.prepare("SELECT 1 FROM wake_archive_cancellation LIMIT 1")?
                .exists([])?,
            "Wake archive cancellation is pending"
        );
    }
    let wake_table = table(db, "wake_trigger")?;
    let newest: i64 = if wake_table {
        db.query_row("SELECT coalesce(max(id), 0) FROM wake_trigger", [], |row| {
            row.get(0)
        })?
    } else {
        0
    };
    for (name, sql, frozen) in [
        (
            "wake_archive_freezes",
            "SELECT operation, session_id, through_id, released FROM wake_archive_freezes",
            true,
        ),
        (
            "wake_archive_completed",
            "SELECT operation, session_id, through_id, canceled FROM wake_archive_completed",
            false,
        ),
    ] {
        if table(db, name)? {
            let mut query = db.prepare(sql)?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                let operation: String = row.get(0)?;
                let id: String = row.get(1)?;
                let through: i64 = row.get(2)?;
                let status: i64 = row.get(3)?;
                ensure!(
                    uuid::Uuid::parse_str(&operation).is_ok_and(|uuid| !uuid.is_nil())
                        && disk::valid_id(&id)
                        && (0..=newest).contains(&through)
                        && status >= 0,
                    "invalid Wake archive proof in {name}"
                );
                ensure!(
                    !frozen || status == 1,
                    "Wake archive freeze still active for {id:?}"
                );
            }
        }
    }
    if wake_table {
        let mut query = db.prepare(
            "SELECT target_session_id, source_session_id FROM wake_trigger WHERE state='active'",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let dest: String = row.get(0)?;
            let src: Option<String> = row.get(1)?;
            ensure!(
                !archived.contains(&dest) && !src.is_some_and(|id| archived.contains(&id)),
                "active Wake references an archived session"
            );
        }
    }
    Ok(())
}

fn inspect_memory(db: &Connection) -> Result<()> {
    use memory_schema::{FTS_SHADOWS, INDEX_VERSION, SCHEMA, TRACE_PROJECTION};

    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version == 0
        && !db
            .prepare("SELECT 1 FROM sqlite_schema LIMIT 1")?
            .exists([])?
    {
        return Ok(());
    }
    ensure!(
        (0..=(INDEX_VERSION | 0x00ff_ffff)).contains(&version),
        "unsupported BASE Memory analyzer version {version}"
    );
    ensure!(
        !db.prepare(
            "SELECT 1 FROM sqlite_schema WHERE type='trigger' AND
        (lower(tbl_name) IN ('memory_documents','memory_fts','memory_metadata','trace_cursors')
         OR lower(tbl_name) GLOB 'memory_fts_*') LIMIT 1",
        )?
        .exists([])?,
        "incompatible trigger on the BASE Memory schema"
    );
    let mut definition = db.prepare("SELECT type, sql FROM sqlite_schema WHERE name=?1")?;
    for &(name, kind, expected) in SCHEMA.iter().chain(FTS_SHADOWS) {
        let actual = definition
            .query_row([name], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .optional()?;
        ensure!(
            actual.is_some_and(
                |(actual_kind, sql)| actual_kind == kind && sql.as_deref() == Some(expected)
            ),
            "incompatible BASE Memory schema object {name}"
        );
    }
    let projection: i64 = db.query_row("SELECT trace_projection FROM memory_metadata WHERE id=1 AND typeof(trace_projection)='integer'", [], |row| row.get(0))?;
    ensure!(
        projection == TRACE_PROJECTION,
        "unsupported BASE Trace projection {projection}"
    );
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
