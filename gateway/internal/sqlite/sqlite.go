// Package sqlite owns the gateway database connection and on-disk schema.
package sqlite

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"embed"
	"errors"
	"fmt"
	"io/fs"
	"net/url"
	"os"
	"path/filepath"
	"time"

	driverSQLite "modernc.org/sqlite"
)

const (
	SchemaVersion         = 8
	DefaultBusyTimeout    = 5 * time.Second
	DiagnosticBusyTimeout = 250 * time.Millisecond
	startupBusyTimeout    = 200 * time.Millisecond
	startupLockBudget     = 2 * time.Second
	migrationBudget       = 15 * time.Second
)

var (
	ErrSchemaTooNew = errors.New("SQLite schema is newer than supported")
	ErrUnavailable  = errors.New("SQLite database unavailable")
)

//go:embed v*.sql
var migrations embed.FS

// DB owns one physical connection at a time. A nil DB represents disabled storage.
type DB struct {
	pool *sql.DB
	path string
}

// Open opens the supplied wing.db path and completes migrations before returning.
func Open(ctx context.Context, path string) (*DB, error) {
	return open(ctx, path, migrations)
}

func open(ctx context.Context, path string, scripts fs.FS) (*DB, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if path == "" {
		return nil, errors.New("empty SQLite path")
	}
	if !filepath.IsAbs(path) {
		cwd, err := os.Getwd()
		if err != nil {
			return nil, err
		}
		path = cwd + string(os.PathSeparator) + path
	}
	parent, _ := filepath.Split(path)
	if err := os.MkdirAll(parent, 0o777); err != nil {
		return nil, err
	}
	db, err := openPool(path, false)
	if err != nil {
		return nil, err
	}
	if err := initialize(ctx, db, scripts); err != nil {
		_ = db.Close()
		return nil, fmt.Errorf("open wing.db %q: %w", path, err)
	}
	return db, nil
}

// OpenAuditWriter creates a separate connection pool for an already migrated database.
// The audit writer owns this pool and closes it after its accepted writes settle.
func (db *DB) OpenAuditWriter() (*DB, error) {
	return openPool(db.path, true)
}

func openPool(path string, existing bool) (*DB, error) {
	uri := url.URL{Scheme: "file", Path: path}
	params := uri.Query()
	if existing {
		params.Set("mode", "rw")
		params.Add("_pragma", fmt.Sprintf("busy_timeout(%d)", DefaultBusyTimeout.Milliseconds()))
	}
	params.Add("_pragma", "synchronous(NORMAL)")
	params.Set("_txlock", "immediate")
	uri.RawQuery = params.Encode()
	pool, err := sql.Open("sqlite", uri.String())
	if err != nil {
		return nil, err
	}
	pool.SetMaxOpenConns(1)
	pool.SetMaxIdleConns(1)
	return &DB{pool: pool, path: path}, nil
}

func initialize(ctx context.Context, db *DB, scripts fs.FS) error {
	var conn *sql.Conn
	err := retryStartupLock(ctx, func(time.Duration) error {
		var err error
		conn, err = db.pool.Conn(ctx)
		return err
	})
	if conn != nil {
		defer conn.Close()
	}
	if err != nil {
		return err
	}

	var current int
	if err := retryStartupLock(ctx, func(busy time.Duration) error {
		if err := setStartupBusyTimeout(ctx, conn, busy); err != nil {
			return err
		}
		var err error
		current, err = version(ctx, conn)
		if err != nil {
			return err
		}
		var journal string
		if err := conn.QueryRowContext(ctx, "PRAGMA journal_mode=WAL").Scan(&journal); err != nil {
			return err
		}
		if journal != "wal" {
			return fmt.Errorf("could not enable WAL, journal mode is %q", journal)
		}
		return nil
	}); err != nil {
		return err
	}
	for target := current + 1; target <= SchemaVersion; target++ {
		if err := migrate(ctx, conn, scripts, target); err != nil {
			return fmt.Errorf("migrate to SQLite schema %d: %w", target, err)
		}
	}
	return setBusyTimeout(ctx, conn, DefaultBusyTimeout)
}

// The retry window starts with actual SQLite contention. A slow successful
// operation can complete under its own context and never spends this window.
func retryStartupLock(ctx context.Context, attempt func(time.Duration) error) error {
	var until time.Time
	var lockErr error
	for delay := 50 * time.Millisecond; ; delay = min(delay+50*time.Millisecond, 200*time.Millisecond) {
		if err := ctx.Err(); err != nil {
			return errors.Join(err, lockErr)
		}
		busy := startupBusyTimeout
		if !until.IsZero() {
			remaining := time.Until(until)
			if remaining <= 0 {
				return fmt.Errorf("SQLite startup lock wait: %w", errors.Join(context.DeadlineExceeded, lockErr))
			}
			busy = min(busy, remaining)
		}
		err := attempt(busy)
		if err == nil {
			return ctx.Err()
		}
		if ctx.Err() != nil {
			return errors.Join(ctx.Err(), err)
		}
		if errors.Is(err, context.DeadlineExceeded) || errors.Is(err, context.Canceled) || !IsBusy(err) {
			return err
		}
		lockErr = err
		if until.IsZero() {
			until = time.Now().Add(startupLockBudget)
		}
		select {
		case <-ctx.Done():
			return errors.Join(ctx.Err(), lockErr)
		case <-time.After(min(delay, time.Until(until))):
		}
	}
}

// IsBusy recognizes SQLite lock contention, including extended result codes.
func IsBusy(err error) bool {
	var sqliteErr *driverSQLite.Error
	if !errors.As(err, &sqliteErr) {
		return false
	}
	const sqliteBusy, sqliteLocked = 5, 6
	code := sqliteErr.Code() & 0xff
	return code == sqliteBusy || code == sqliteLocked
}

func setStartupBusyTimeout(ctx context.Context, conn *sql.Conn, busy time.Duration) error {
	if deadline, ok := ctx.Deadline(); ok {
		busy = min(busy, time.Until(deadline))
	}
	if busy <= 0 {
		return context.DeadlineExceeded
	}
	return setBusyTimeout(ctx, conn, busy)
}

func version(ctx context.Context, query interface {
	QueryRowContext(context.Context, string, ...any) *sql.Row
}) (int, error) {
	var current int
	if err := query.QueryRowContext(ctx, "PRAGMA user_version").Scan(&current); err != nil {
		return 0, err
	}
	if current > SchemaVersion {
		return 0, fmt.Errorf("%w: user_version=%d, supported=%d", ErrSchemaTooNew, current, SchemaVersion)
	}
	return current, nil
}

func migrate(ctx context.Context, conn *sql.Conn, scripts fs.FS, target int) error {
	script, err := fs.ReadFile(scripts, fmt.Sprintf("v%d.sql", target))
	if err != nil {
		return err
	}
	return retryStartupLock(ctx, func(busy time.Duration) error {
		if err := setStartupBusyTimeout(ctx, conn, busy); err != nil {
			return err
		}
		return applyMigration(ctx, conn, target, script)
	})
}

func applyMigration(ctx context.Context, conn *sql.Conn, target int, script []byte) (err error) {
	if _, err := conn.ExecContext(ctx, "BEGIN IMMEDIATE"); err != nil {
		return err
	}
	// The migration clock starts once this version holds the write lock.
	// Explicit transaction SQL keeps that clock independent of BEGIN.
	execution, cancel := context.WithTimeout(ctx, migrationBudget)
	defer cancel()
	var committed bool
	defer func() {
		if !committed {
			if _, rollbackErr := conn.ExecContext(context.Background(), "ROLLBACK"); rollbackErr != nil {
				discard(conn)
			}
			if execution.Err() != nil {
				err = errors.Join(execution.Err(), err)
			}
		}
	}()
	current, err := version(execution, conn)
	if err != nil {
		return err
	}
	if current < target {
		if _, err := conn.ExecContext(execution, string(script)); err != nil {
			return err
		}
		if _, err := conn.ExecContext(execution, fmt.Sprintf("PRAGMA user_version=%d", target)); err != nil {
			return err
		}
	}
	if _, err := conn.ExecContext(execution, "COMMIT"); err != nil {
		return err
	}
	committed = true
	return nil
}

// WithConn runs fn on the active connection. Zero busy uses the default lock
// budget. The caller's context governs time spent waiting for the connection.
func (db *DB) WithConn(ctx context.Context, busy time.Duration, fn func(*Queries) error) error {
	return db.withConn(ctx, busy, func(conn *sql.Conn) error {
		return runQueries(conn, fn)
	})
}

func (db *DB) withConn(ctx context.Context, busy time.Duration, fn func(*sql.Conn) error) error {
	if db == nil {
		return ErrUnavailable
	}
	if busy < 0 || busy > DefaultBusyTimeout {
		return fmt.Errorf("invalid SQLite busy timeout %s", busy)
	}
	conn, err := db.pool.Conn(ctx)
	if err != nil {
		return err
	}
	defer conn.Close()
	if busy == 0 {
		busy = DefaultBusyTimeout
	}
	if deadline, ok := ctx.Deadline(); ok {
		busy = min(busy, time.Until(deadline))
	}
	if busy < 0 {
		return context.DeadlineExceeded
	}
	if err := setBusyTimeout(ctx, conn, busy); err != nil {
		discard(conn)
		return err
	}
	if busy != DefaultBusyTimeout {
		defer func() {
			if err := setBusyTimeout(context.Background(), conn, DefaultBusyTimeout); err != nil {
				discard(conn)
			}
		}()
	}
	return fn(conn)
}

// WithTx runs an immediate transaction on one connection. An operation or
// callback error rolls back the transaction. A nil return confirms commit.
func (db *DB) WithTx(ctx context.Context, busy time.Duration, fn func(*Queries) error) error {
	return db.withConn(ctx, busy, func(conn *sql.Conn) error {
		return transact(ctx, conn, nil, fn)
	})
}

// WithReadTx holds a WAL read snapshot without taking SQLite's write lock.
func (db *DB) WithReadTx(ctx context.Context, busy time.Duration, fn func(*Queries) error) error {
	return db.withConn(ctx, busy, func(conn *sql.Conn) error {
		return transact(ctx, conn, &sql.TxOptions{ReadOnly: true}, fn)
	})
}

func transact(ctx context.Context, conn *sql.Conn, options *sql.TxOptions, fn func(*Queries) error) error {
	tx, err := conn.BeginTx(ctx, options)
	if err != nil {
		return err
	}
	defer func() {
		if err := tx.Rollback(); err != nil && !errors.Is(err, sql.ErrTxDone) {
			discard(conn)
		}
	}()
	if err := runQueries(tx, fn); err != nil {
		return err
	}
	if err := tx.Commit(); err != nil {
		discard(conn)
		return err
	}
	return nil
}

func setBusyTimeout(ctx context.Context, conn *sql.Conn, busy time.Duration) error {
	_, err := conn.ExecContext(ctx, fmt.Sprintf("PRAGMA busy_timeout=%d", busy.Milliseconds()))
	return err
}

func discard(conn *sql.Conn) {
	_ = conn.Raw(func(any) error { return driver.ErrBadConn })
}

// Close releases the process connection and lets SQLite checkpoint the WAL.
func (db *DB) Close() error {
	if db == nil {
		return nil
	}
	return db.pool.Close()
}
