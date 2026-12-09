package sqlite

import (
	"context"
	"database/sql/driver"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"
	"testing/fstest"
	"time"

	driverSQLite "modernc.org/sqlite"
)

var testFunctionID atomic.Uint64

// migrationWithStep executes a controlled SQLite function after the real DDL
// but before user_version or COMMIT on the same connection.
func migrationWithStep(t *testing.T, target int, step func()) fs.FS {
	t.Helper()
	name := fmt.Sprintf("wing_test_migration_step_%d", testFunctionID.Add(1))
	must(t, driverSQLite.RegisterScalarFunction(name, 0, func(*driverSQLite.FunctionContext, []driver.Value) (driver.Value, error) {
		step()
		return int64(1), nil
	}))
	scripts := make(fstest.MapFS)
	for version := target; version <= SchemaVersion; version++ {
		file := fmt.Sprintf("v%d.sql", version)
		script, err := migrations.ReadFile(file)
		must(t, err)
		if version == target {
			script = fmt.Appendf(script, "\nSELECT %s();\n", name)
		}
		scripts[file] = &fstest.MapFile{Data: script}
	}
	return scripts
}

func TestStartupSlowMigrationOutlivesLockBudget(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	seed := rawDB(t, path)
	stepTo(t, seed, 4)
	_, err := seed.Exec(`INSERT INTO audit_user_message(ts_ms,ts,session_id) VALUES(1,'old','existing')`)
	must(t, err)
	must(t, seed.Close())

	var executions int
	scripts := migrationWithStep(t, 5, func() {
		executions++
		time.Sleep(startupLockBudget + 100*time.Millisecond)
	})
	started := time.Now()
	db, err := open(t.Context(), path, scripts)
	must(t, err)
	defer db.Close()
	if executions != 1 || time.Since(started) <= startupLockBudget {
		t.Fatalf("slow migration executed %d times in %s", executions, time.Since(started))
	}
	must(t, db.WithConn(t.Context(), 0, func(conn *Queries) error {
		var version, audit, cacheHead int
		ctx := t.Context()
		if err := conn.QueryRowContext(ctx, "PRAGMA user_version").Scan(&version); err != nil {
			return err
		}
		if err := conn.QueryRowContext(ctx, "SELECT COUNT(*) FROM audit_user_message WHERE session_id='existing' AND origin_session_id IS NULL").Scan(&audit); err != nil {
			return err
		}
		if err := conn.QueryRowContext(ctx, "SELECT COUNT(*) FROM cache_head").Scan(&cacheHead); err != nil {
			return err
		}
		if version != SchemaVersion || audit != 1 || cacheHead != 0 {
			return fmt.Errorf("unexpected schema or data after slow migration: version=%d audit=%d cache_head=%d", version, audit, cacheHead)
		}
		return nil
	}))
	t.Logf("slow v5 committed and v6 opened after %s (lock window %s)", time.Since(started), startupLockBudget)
}

func TestStartupBusyMigrationRetriesAfterWriterReleases(t *testing.T) {
	ctx := t.Context()
	path := filepath.Join(t.TempDir(), "wing.db")
	peer := rawDB(t, path)
	stepTo(t, peer, 5)
	_, err := peer.Exec("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE; INSERT INTO audit_user_message(ts_ms,ts,session_id) VALUES(1,'peer','retained')")
	must(t, err)
	defer peer.Exec("ROLLBACK")
	waiter := rawDB(t, path)
	conn, err := waiter.Conn(ctx)
	must(t, err)
	defer conn.Close()
	script, err := migrations.ReadFile("v6.sql")
	must(t, err)

	attempts := 0
	started := time.Now()
	must(t, retryStartupLock(ctx, func(busy time.Duration) error {
		attempts++
		if err := setStartupBusyTimeout(ctx, conn, busy); err != nil {
			return err
		}
		err := applyMigration(ctx, conn, 6, script)
		if attempts == 1 {
			if !isSQLiteLockError(err) {
				return fmt.Errorf("expected real write lock contention, got %v", err)
			}
			if _, releaseErr := peer.Exec("COMMIT"); releaseErr != nil {
				return releaseErr
			}
		}
		return err
	}))
	if attempts != 2 {
		t.Fatalf("transient SQLITE_BUSY used %d attempts, want 2", attempts)
	}
	must(t, conn.Close())
	db, err := Open(ctx, path)
	must(t, err)
	defer db.Close()
	must(t, db.WithConn(ctx, 0, func(conn *Queries) error {
		var storedVersion, count int
		if err := conn.QueryRowContext(ctx, "PRAGMA user_version").Scan(&storedVersion); err != nil {
			return err
		}
		if err := conn.QueryRowContext(ctx, "SELECT COUNT(*) FROM audit_user_message WHERE session_id='retained'").Scan(&count); err != nil {
			return err
		}
		if storedVersion != SchemaVersion || count != 1 {
			return fmt.Errorf("unexpected re-open state: version=%d peer rows=%d", storedVersion, count)
		}
		return nil
	}))
	t.Logf("observed SQLITE_BUSY, released a real WAL writer, and committed v6 on attempt %d after %s", attempts, time.Since(started))
}

func TestStartupCallerCancellationRollsBackInFlightMigration(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	seed := rawDB(t, path)
	stepTo(t, seed, 4)
	must(t, seed.Close())
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	scripts := migrationWithStep(t, 5, cancel)
	db, err := open(ctx, path, scripts)
	if db != nil {
		_ = db.Close()
	}
	if db != nil || !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled migration returned %v, %v", db, err)
	}
	inspect := rawDB(t, path)
	var version, column int
	must(t, inspect.QueryRow("PRAGMA user_version").Scan(&version))
	must(t, inspect.QueryRow("SELECT count(*) FROM pragma_table_info('audit_user_message') WHERE name='origin_session_id'").Scan(&column))
	if version != 4 || column != 0 {
		t.Fatalf("canceled v5 leaked schema: version=%d column count=%d", version, column)
	}
	must(t, inspect.Close())
	db, err = Open(t.Context(), path)
	must(t, err)
	must(t, db.Close())
	t.Log("caller cancellation rolled back v5 DDL and version; the next open reached v6")
}

func TestStartupUnusablePathFailsWithoutLockRetry(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	must(t, os.Mkdir(path, 0o700))
	started := time.Now()
	db, err := Open(t.Context(), path)
	if db != nil {
		_ = db.Close()
	}
	var sqliteErr *driverSQLite.Error
	if db != nil || !errors.As(err, &sqliteErr) || isSQLiteLockError(err) {
		t.Fatalf("directory occupying database path returned %v, %v", db, err)
	}
	if duration := time.Since(started); duration >= startupLockBudget {
		t.Fatalf("permanent open failure consumed a lock retry window: %s", duration)
	}
}

func TestStartupCanceledContextLeavesMissingPathUntouched(t *testing.T) {
	path := filepath.Join(t.TempDir(), "uncreated", "wing.db")
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	db, err := Open(ctx, path)
	if db != nil {
		_ = db.Close()
	}
	if db != nil || !errors.Is(err, context.Canceled) {
		t.Fatalf("pre-canceled open returned %v, %v", db, err)
	}
	if _, err := os.Stat(filepath.Dir(path)); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("canceled open created directory, stat error %v", err)
	}
}

func TestStartupOpenWaitsForTransientWALWriter(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	peer := rawDB(t, path)
	stepTo(t, peer, 5)
	_, err := peer.Exec("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE")
	must(t, err)
	ctx, cancel := context.WithTimeout(t.Context(), 4*time.Second)
	defer cancel()

	// Start Open against the existing writer. Hold it beyond one busy slice.
	hold := 2*startupBusyTimeout + 50*time.Millisecond
	started, released := time.Now(), make(chan error, 1)
	go func() {
		timer := time.NewTimer(hold)
		defer timer.Stop()
		select {
		case <-timer.C:
		case <-ctx.Done():
		}
		_, err := peer.Exec("ROLLBACK")
		released <- err
	}()
	db, openErr := Open(ctx, path)
	elapsed := time.Since(started)
	must(t, <-released)
	must(t, openErr)
	must(t, db.Close())
	if elapsed < hold {
		t.Fatalf("Open returned before the writer was released after %s: %s", hold, elapsed)
	}
	var version int
	must(t, peer.QueryRow("PRAGMA user_version").Scan(&version))
	if version != SchemaVersion {
		t.Fatalf("Open returned before migration committed, version %d", version)
	}
	t.Logf("one Open waited %s for the transient writer and published schema v%d", elapsed, version)
}

func TestStartupPermissionFailureIsTerminal(t *testing.T) {
	parent := t.TempDir()
	must(t, os.Chmod(parent, 0o500))
	defer func() { must(t, os.Chmod(parent, 0o700)) }()
	if err := os.WriteFile(filepath.Join(parent, "permission-check"), nil, 0o600); !errors.Is(err, fs.ErrPermission) {
		t.Skipf("filesystem permits writes to the test directory: %v", err)
	}
	path := filepath.Join(parent, "wing.db")
	db, err := Open(t.Context(), path)
	if db != nil {
		_ = db.Close()
	}
	if db != nil || err == nil || isSQLiteLockError(err) || errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("permission failure misclassified: %v, %v", db, err)
	}
	if _, err := os.Stat(path); !errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("permission failure created a replacement database: %v", err)
	}
}
