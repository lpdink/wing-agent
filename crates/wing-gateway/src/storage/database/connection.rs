use std::{
    fs,
    io::{self, ErrorKind as IoErrorKind},
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use rusqlite::{
    Connection, OpenFlags, TransactionBehavior,
    hooks::{AuthAction, AuthContext, Authorization},
};

use super::{check_cancelled, is_busy, sqlite_error, unavailable};
use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result};

const MIGRATIONS: [&str; 8] = [
    include_str!("v1.sql"),
    include_str!("v2.sql"),
    include_str!("v3.sql"),
    include_str!("v4.sql"),
    include_str!("v5.sql"),
    include_str!("v6.sql"),
    include_str!("v7.sql"),
    include_str!("v8.sql"),
];
const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;
const MAIN_OPEN_BUDGET: Duration = Duration::from_secs(2);
const OPEN_BUSY: Duration = Duration::from_millis(200);
const MAIN_BUSY: Duration = Duration::from_secs(5);
const USAGE_READ_BUSY: Duration = Duration::from_millis(250);
const MEMORY_BUSY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Main,
    UsageReads,
    AuditWriter,
    AuditWitness,
    Memory,
}

impl Kind {
    pub(super) fn busy_timeout(self) -> Duration {
        match self {
            Self::Main | Self::AuditWriter => MAIN_BUSY,
            Self::UsageReads | Self::AuditWitness => USAGE_READ_BUSY,
            Self::Memory => MEMORY_BUSY,
        }
    }

    pub(super) fn is_reader(self) -> bool {
        matches!(self, Self::UsageReads | Self::AuditWitness)
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Main => "wing.db",
            Self::UsageReads => "wing.db usage reads",
            Self::AuditWriter => "wing.db audit writer",
            Self::AuditWitness => "wing.db audit witness",
            Self::Memory => "memory.db",
        }
    }
}

pub(super) fn connect(path: &Path, kind: Kind, cancel: &CancellationToken) -> Result<Connection> {
    let budget = match kind {
        Kind::Main | Kind::UsageReads | Kind::AuditWriter | Kind::AuditWitness => MAIN_OPEN_BUDGET,
        Kind::Memory => MEMORY_BUSY,
    };
    let deadline = Instant::now() + budget;
    let mut backoff = Duration::from_millis(50);
    loop {
        check_cancelled(cancel)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        match connect_once(path, kind, OPEN_BUSY.min(remaining), cancel) {
            Err(error) if retryable(&error) && Instant::now() < deadline => {
                std::thread::sleep(backoff.min(deadline.saturating_duration_since(Instant::now())));
                backoff = (backoff + Duration::from_millis(50)).min(OPEN_BUSY);
            }
            result => return result,
        }
    }
}

fn retryable(error: &GatewayError) -> bool {
    error
        .source
        .as_ref()
        .and_then(|cause| cause.downcast_ref())
        .is_some_and(is_busy)
}

fn connect_once(
    path: &Path,
    kind: Kind,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Connection> {
    if kind.is_reader() || kind == Kind::AuditWriter {
        return connect_migrated(path, kind, timeout);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let memory_path;
    let (path, flags) = if kind == Kind::Memory {
        prepare_memory(path, parent)
            .map_err(|error| unavailable("Cannot prepare Memory database files", error))?;
        memory_path = fs::canonicalize(parent)
            .map_err(|error| unavailable("Cannot resolve Memory database directory", error))?
            .join("memory.db");
        (
            memory_path.as_path(),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
    } else {
        fs::create_dir_all(parent)
            .map_err(|error| unavailable("Cannot create SQLite directory", error))?;
        (
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    };
    let mut conn = Connection::open_with_flags(path, flags).map_err(sqlite_error)?;
    conn.busy_timeout(timeout).map_err(sqlite_error)?;
    if conn.is_readonly("main").map_err(sqlite_error)? {
        return Err(GatewayError::new(
            ErrorKind::Unavailable,
            "SQLite database is read-only",
        ));
    }
    match kind {
        Kind::Main => {
            let version = checked_version(&conn)?;
            if journal_mode(&conn)? != "wal" {
                let mode: String = conn
                    .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
                    .map_err(sqlite_error)?;
                if mode != "wal" {
                    return Err(GatewayError::new(
                        ErrorKind::Unavailable,
                        "SQLite could not enable WAL",
                    ));
                }
            }
            conn.pragma_update(None, "synchronous", "NORMAL")
                .map_err(sqlite_error)?;
            migrate(&mut conn, version, cancel)?;
        }
        Kind::Memory => {
            // The Memory service enables WAL only after confirming its schema.
            conn.pragma_update(None, "synchronous", "FULL")
                .map_err(sqlite_error)?;
        }
        Kind::UsageReads | Kind::AuditWriter | Kind::AuditWitness => {
            unreachable!("opened as a migrated database")
        }
    }
    conn.busy_timeout(kind.busy_timeout())
        .map_err(sqlite_error)?;
    Ok(conn)
}

fn journal_mode(conn: &Connection) -> Result<String> {
    conn.pragma_query_value(None, "journal_mode", |row| row.get(0))
        .map_err(sqlite_error)
}

fn connect_migrated(path: &Path, kind: Kind, timeout: Duration) -> Result<Connection> {
    let access = if kind.is_reader() {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let conn = Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(sqlite_error)?;
    conn.busy_timeout(timeout).map_err(sqlite_error)?;
    if checked_version(&conn)? != SCHEMA_VERSION
        || journal_mode(&conn)? != "wal"
        || conn.is_readonly("main").map_err(sqlite_error)? != kind.is_reader()
    {
        let detail = match kind {
            Kind::UsageReads => "Usage reads require the migrated wing.db in WAL mode",
            Kind::AuditWriter => {
                "The Audit writer requires the migrated wing.db in WAL mode with write access"
            }
            Kind::AuditWitness => {
                "The Audit witness requires the migrated wing.db in WAL mode with read-only access"
            }
            _ => unreachable!("only auxiliary lanes check the migrated database"),
        };
        return Err(GatewayError::new(ErrorKind::Unavailable, detail));
    }
    conn.busy_timeout(kind.busy_timeout())
        .map_err(sqlite_error)?;
    if kind.is_reader() {
        set_read_only(&conn)?;
    } else {
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(sqlite_error)?;
    }
    Ok(conn)
}

pub(super) fn connect_memory_read(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let conn = Connection::open_with_flags(path, flags).map_err(sqlite_error)?;
    conn.busy_timeout(MEMORY_BUSY).map_err(sqlite_error)?;
    set_read_only(&conn)?;
    Ok(conn)
}

fn set_read_only(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "query_only", true)
        .map_err(sqlite_error)?;
    conn.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read { .. }
        | AuthAction::Select
        | AuthAction::Function { .. }
        | AuthAction::Recursive
        | AuthAction::Transaction { .. }
        | AuthAction::Savepoint { .. } => Authorization::Allow,
        AuthAction::Pragma {
            pragma_name,
            pragma_value: None,
        } if !pragma_name.eq_ignore_ascii_case("wal_checkpoint") => Authorization::Allow,
        _ => Authorization::Deny,
    }))
    .map_err(sqlite_error)
}

fn checked_version(conn: &Connection) -> Result<i64> {
    let version = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(sqlite_error)?;
    if !(0..=SCHEMA_VERSION).contains(&version) {
        return Err(GatewayError::new(
            ErrorKind::Unavailable,
            format!("Unsupported wing.db schema version {version} (supports 0–{SCHEMA_VERSION})"),
        ));
    }
    Ok(version)
}

pub(in crate::storage) fn inspect_cutback_schema(conn: &Connection) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};

    let version = checked_version(conn)?;
    ensure!(
        (1..=8).contains(&version),
        "unsupported or uninitialized BASE main schema ({version})"
    );
    // Compare the expected layout without ever preparing a migration on the inspected connection.
    let reference = Connection::open_in_memory()?;
    for migration in &MIGRATIONS[..version as usize] {
        reference.execute_batch(migration)?;
    }
    let mut query = reference.prepare("SELECT name FROM sqlite_schema WHERE type='table'")?;
    let mut tables = query.query([])?;
    while let Some(row) = tables.next()? {
        let name: String = row.get(0)?;
        let kind: String = conn
            .query_row(
                "SELECT type FROM sqlite_schema WHERE name=?1",
                [&name],
                |row| row.get(0),
            )
            .with_context(|| format!("missing BASE SQLite table {name}"))?;
        ensure!(
            kind == "table" && columns(conn, &name)? == columns(&reference, &name)?,
            "incompatible BASE SQLite table {name}"
        );
    }
    Ok(())
}

#[derive(PartialEq)]
struct Column {
    name: String,
    kind: String,
    required: bool,
    default: Option<String>,
    primary_key: i64,
}

fn columns(conn: &Connection, table: &str) -> rusqlite::Result<Vec<Column>> {
    let mut query = conn.prepare(
        "SELECT name,type,\"notnull\",dflt_value,pk FROM pragma_table_info(?1) ORDER BY cid",
    )?;
    query
        .query_map([table], |row| {
            Ok(Column {
                name: row.get(0)?,
                kind: row.get(1)?,
                required: row.get(2)?,
                default: row.get(3)?,
                primary_key: row.get(4)?,
            })
        })?
        .collect()
}

fn migrate(conn: &mut Connection, current: i64, cancel: &CancellationToken) -> Result<()> {
    for (index, script) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        check_cancelled(cancel)?;
        let version = index as i64 + 1;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_error)?;
        if checked_version(&tx)? < version {
            tx.execute_batch(script)
                .map_err(|error| migration_error(version, error))?;
            tx.pragma_update(None, "user_version", version)
                .map_err(|error| migration_error(version, error))?;
        }
        tx.commit()
            .map_err(|error| migration_error(version, error))?;
    }
    Ok(())
}

fn migration_error(version: i64, error: rusqlite::Error) -> GatewayError {
    let mut error = sqlite_error(error);
    error.detail = format!("wing.db migration {version}: {}", error.detail);
    error
}

fn prepare_memory(path: &Path, parent: &Path) -> io::Result<()> {
    static CREATE_FILE: Mutex<()> = Mutex::new(());
    let mut dir = fs::DirBuilder::new();
    dir.recursive(true);
    let mut file = fs::OpenOptions::new();
    file.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        dir.mode(0o700);
        file.mode(0o600);
    }
    dir.create(parent)?;
    {
        // Closing a raw fd for an existing SQLite inode can release this process's locks.
        let _create = CREATE_FILE.lock().unwrap();
        match file.open(path) {
            Ok(_) => (),
            Err(error) if error.kind() == IoErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
    }
    for name in [
        "memory.db",
        "memory.db-wal",
        "memory.db-shm",
        "memory.db-journal",
    ] {
        let file = parent.join(name);
        match file.symlink_metadata() {
            Ok(metadata) if metadata.is_file() => restrict_mode(&file, &metadata)?,
            Ok(_) => {
                return Err(io::Error::new(
                    IoErrorKind::InvalidData,
                    "Memory database files must be regular files",
                ));
            }
            Err(error) if error.kind() == IoErrorKind::NotFound && name != "memory.db" => (),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn restrict_mode(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    use nix::{
        fcntl::AT_FDCWD,
        sys::stat::{FchmodatFlags, Mode, fchmodat},
    };
    use std::os::unix::fs::PermissionsExt;

    let mode = metadata.permissions().mode() & 0o7777;
    let private = mode & 0o600;
    if mode != private {
        fchmodat(
            AT_FDCWD,
            path,
            Mode::from_bits_truncate(private),
            FchmodatFlags::NoFollowSymlink,
        )?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn restrict_mode(_path: &Path, _metadata: &fs::Metadata) -> io::Result<()> {
    Ok(())
}
