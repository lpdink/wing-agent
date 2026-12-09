// Package sqlite owns the gateway database connection and on-disk schema.
package sqlite

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"embed"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"time"

	driverSQLite "modernc.org/sqlite"
)

const (
	SchemaVersion         = 6
	DefaultBusyTimeout    = 5 * time.Second
	DiagnosticBusyTimeout = 250 * time.Millisecond
	startupBusyTimeout    = 200 * time.Millisecond
	startupBudget         = 2 * time.Second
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
}

// Open opens the supplied wing.db path and completes migrations before returning.
func Open(ctx context.Context, path string) (*DB, error) {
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
	uri := url.URL{Scheme: "file", Path: path}
	params := uri.Query()
	// A replacement connection also needs NORMAL. Leave its initial busy
	// timeout at SQLite's zero default until the caller has leased it.
	params.Add("_pragma", "synchronous(NORMAL)")
	params.Set("_txlock", "immediate")
	uri.RawQuery = params.Encode()
	pool, err := sql.Open("sqlite", uri.String())
	if err != nil {
		return nil, err
	}
	pool.SetMaxOpenConns(1)
	pool.SetMaxIdleConns(1)
	db := &DB{pool: pool}
	startup, cancel := context.WithTimeout(ctx, startupBudget)
	defer cancel()
	for delay := 50 * time.Millisecond; ; delay = min(delay+50*time.Millisecond, 200*time.Millisecond) {
		err = db.withConn(startup, startupBusyTimeout, func(conn *sql.Conn) error {
			return initialize(startup, conn)
		})
		if err == nil {
			return db, nil
		}
		var sqliteErr *driverSQLite.Error
		if !errors.As(err, &sqliteErr) || (sqliteErr.Code()&0xff != 5 && sqliteErr.Code()&0xff != 6) {
			break
		}
		select {
		case <-startup.Done():
			_ = db.Close()
			return nil, fmt.Errorf("open wing.db %q: %w", path, errors.Join(startup.Err(), err))
		case <-time.After(delay):
		}
	}
	_ = db.Close()
	return nil, fmt.Errorf("open wing.db %q: %w", path, err)
}

func initialize(ctx context.Context, conn *sql.Conn) error {
	current, err := version(ctx, conn)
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
	for target := current + 1; target <= SchemaVersion; target++ {
		if err := migrate(ctx, conn, target); err != nil {
			return fmt.Errorf("migrate to SQLite schema %d: %w", target, err)
		}
	}
	return nil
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

func migrate(ctx context.Context, conn *sql.Conn, target int) error {
	script, err := migrations.ReadFile(fmt.Sprintf("v%d.sql", target))
	if err != nil {
		return err
	}
	return transact(ctx, conn, func(tx *sql.Tx) error {
		current, err := version(ctx, tx)
		if err != nil || current >= target {
			return err
		}
		if _, err := tx.ExecContext(ctx, string(script)); err != nil {
			return err
		}
		_, err = tx.ExecContext(ctx, fmt.Sprintf("PRAGMA user_version=%d", target))
		return err
	})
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
		return transact(ctx, conn, func(tx *sql.Tx) error {
			return runQueries(tx, fn)
		})
	})
}

func transact(ctx context.Context, conn *sql.Conn, fn func(*sql.Tx) error) error {
	tx, err := conn.BeginTx(ctx, nil)
	if err != nil {
		return err
	}
	defer func() {
		if err := tx.Rollback(); err != nil && !errors.Is(err, sql.ErrTxDone) {
			discard(conn)
		}
	}()
	if err := fn(tx); err != nil {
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
