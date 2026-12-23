use rusqlite::{
    Connection, Params, Row,
    hooks::{AuthAction, AuthContext, Authorization},
};

use super::{rollback, sqlite_error, write_uncertain};
use crate::boundary::{ErrorKind, GatewayError, Result};

/// Runs an atomic read/modify/write inside a database job. The first SQL error aborts the unit.
/// Publish any returned value only after the job's successful `Database::execute` receipt.
pub fn transaction<T>(
    conn: &Connection,
    operation: impl FnOnce(&mut Transaction<'_>) -> Result<T>,
) -> Result<T> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(sqlite_error)?;
    let mut tx = Transaction::new(conn)?;
    let result = operation(&mut tx);
    let failed = tx.failed;
    drop(tx);
    let value = match result {
        Ok(value) if !failed => value,
        other => {
            rollback(conn)?;
            return other.and_then(|_| Err(aborted()));
        }
    };
    if let Err(error) = conn.execute_batch("COMMIT") {
        if conn.is_autocommit() {
            return Err(write_uncertain(
                "SQLite commit could not be confirmed",
                error,
            ));
        }
        rollback(conn)?;
        return Err(sqlite_error(error));
    }
    Ok(value)
}

/// SQL operations for one transaction. Transaction control belongs to the connection owner.
pub struct Transaction<'a> {
    conn: &'a Connection,
    failed: bool,
}

impl<'a> Transaction<'a> {
    fn new(conn: &'a Connection) -> Result<Self> {
        // SQLite calls the authorizer when compiling SQL, including statements in a batch.
        conn.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Transaction { .. } | AuthAction::Savepoint { .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .map_err(sqlite_error)?;
        Ok(Self {
            conn,
            failed: false,
        })
    }

    pub fn execute(&mut self, sql: &str, params: impl Params) -> Result<usize> {
        self.run(|conn| conn.execute(sql, params))
    }

    pub fn execute_batch(&mut self, sql: &str) -> Result<()> {
        self.run(|conn| conn.execute_batch(sql))
    }

    pub fn query_row<T>(
        &mut self,
        sql: &str,
        params: impl Params,
        read: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<T> {
        self.run(|conn| conn.query_row(sql, params, read))
    }

    pub fn query<T>(
        &mut self,
        sql: &str,
        params: impl Params,
        read: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        self.run(|conn| conn.prepare(sql)?.query_map(params, read)?.collect())
    }

    pub fn last_insert_rowid(&self) -> i64 {
        self.conn.last_insert_rowid()
    }

    fn run<T>(&mut self, operation: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        if self.failed || self.conn.is_autocommit() {
            self.failed = true;
            return Err(aborted());
        }
        let result = operation(self.conn).map_err(sqlite_error);
        self.failed = result.is_err();
        result
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        let _ = self
            .conn
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    }
}

fn aborted() -> GatewayError {
    GatewayError::new(
        ErrorKind::Unavailable,
        "SQLite transaction aborted after a statement failure",
    )
}
