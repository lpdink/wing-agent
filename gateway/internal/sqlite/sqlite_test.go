package sqlite

import (
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func rawDB(t *testing.T, path string) *sql.DB {
	t.Helper()
	uri := url.URL{Scheme: "file", Path: path}
	db, err := sql.Open("sqlite", uri.String()+"?_pragma=busy_timeout(1000)")
	must(t, err)
	db.SetMaxOpenConns(1)
	t.Cleanup(func() { must(t, db.Close()) })
	return db
}

func stepTo(t *testing.T, db *sql.DB, target int) {
	t.Helper()
	for next := 1; next <= target; next++ {
		script, err := migrations.ReadFile(fmt.Sprintf("v%d.sql", next))
		must(t, err)
		_, err = db.Exec(string(script))
		must(t, err)
	}
	_, err := db.Exec(fmt.Sprintf("PRAGMA user_version=%d", target))
	must(t, err)
}

func TestOpenMigrationsPreserveExistingRows(t *testing.T) {
	for version := 0; version <= SchemaVersion; version++ {
		t.Run(fmt.Sprintf("v%d", version), func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "wing ?#ä.db")
			seed := rawDB(t, path)
			stepTo(t, seed, version)
			if version >= 1 {
				_, err := seed.Exec(`INSERT INTO audit_llm_call(ts_ms,ts,model,session_id) VALUES(3,'tick','original','session')`)
				must(t, err)
			}
			if version >= 2 {
				_, err := seed.Exec(`INSERT INTO wake_trigger(kind,target_session_id,created_at_ms) VALUES('timer','session',4)`)
				must(t, err)
			}
			if version >= 3 {
				_, err := seed.Exec(`INSERT INTO cache_call(session_id,ts,fp,purpose,model,provider,prompt,cached,verdict,segment_count) VALUES('session','tick','fp','react','m','p',3,1,'cold',1)`)
				must(t, err)
			}
			if version >= 4 {
				_, err := seed.Exec(`INSERT INTO audit_user_message(ts_ms,ts,session_id) VALUES(3,'tick','session')`)
				must(t, err)
			}
			if version >= 5 {
				_, err := seed.Exec(`UPDATE audit_user_message SET origin_session_id='sender'`)
				must(t, err)
			}
			if version >= 6 {
				_, err := seed.Exec(`INSERT INTO cache_head(session_id,fp,segments) VALUES('session','fp',x'0100ff')`)
				must(t, err)
			}
			must(t, seed.Close())
			db, err := Open(t.Context(), path)
			must(t, err)
			defer db.Close()
			must(t, db.WithConn(t.Context(), 0, func(conn *Queries) error {
				checks := []struct {
					query string
					want  int
				}{
					{"PRAGMA user_version", SchemaVersion},
					{"PRAGMA synchronous", 1},
					{"PRAGMA busy_timeout", 5000},
					{"SELECT count(*) FROM audit_llm_call WHERE model='original'", bit(version >= 1)},
					{"SELECT count(*) FROM wake_trigger WHERE target_session_id='session'", bit(version >= 2)},
					{"SELECT count(*) FROM audit_user_message WHERE session_id='session'", bit(version >= 4)},
					{"SELECT count(*) FROM audit_user_message WHERE origin_session_id='sender'", bit(version >= 5)},
					{"SELECT count(*) FROM cache_call WHERE fp='fp'", bit(version >= 6)},
					{"SELECT count(*) FROM sqlite_schema WHERE name='cache_segment'", 0},
					{"SELECT count(*) FROM sqlite_schema WHERE type='index' AND name='idx_session_catalog_parent'", 1},
				}
				for _, check := range checks {
					var got int
					if err := conn.QueryRowContext(t.Context(), check.query).Scan(&got); err != nil {
						return err
					}
					if got != check.want {
						return fmt.Errorf("%s got %d, want %d", check.query, got, check.want)
					}
				}
				var journal string
				if err := conn.QueryRowContext(t.Context(), "PRAGMA journal_mode").Scan(&journal); err != nil || journal != "wal" {
					return fmt.Errorf("journal mode %q: %v", journal, err)
				}
				if version >= 6 {
					var blob []byte
					if err := conn.QueryRowContext(t.Context(), "SELECT segments FROM cache_head WHERE fp='fp'").Scan(&blob); err != nil || !bytes.Equal(blob, []byte{1, 0, 255}) {
						return fmt.Errorf("existing BLOB %x: %v", blob, err)
					}
				}
				return nil
			}))
		})
	}
}

func bit(value bool) int {
	if value {
		return 1
	}
	return 0
}

func TestFutureVersionAndCorruptFileStayUntouched(t *testing.T) {
	for _, test := range []string{"future", "corrupt"} {
		t.Run(test, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "wing.db")
			if test == "future" {
				seed := rawDB(t, path)
				_, err := seed.Exec("CREATE TABLE future(value); PRAGMA user_version=9; INSERT INTO future VALUES(42)")
				must(t, err)
				must(t, seed.Close())
			} else {
				must(t, os.WriteFile(path, []byte("not a database"), 0o600))
			}
			before, err := os.ReadFile(path)
			must(t, err)
			db, err := Open(t.Context(), path)
			if db != nil || err == nil || (test == "future" && !errors.Is(err, ErrSchemaTooNew)) {
				t.Fatalf("bad file opened: %v, %v", db, err)
			}
			after, err := os.ReadFile(path)
			must(t, err)
			if !bytes.Equal(before, after) {
				t.Fatal("unusable database was changed")
			}
		})
	}
}

func TestMigrationFailureRollsBackEntireStep(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	seed := rawDB(t, path)
	stepTo(t, seed, 5)
	// v6 fails only after its ALTER TABLE statements and cache deletion.
	_, err := seed.Exec(`CREATE TABLE cache_head(conflict);
		INSERT INTO cache_call(session_id,ts,fp,purpose,model,provider,prompt,cached,verdict,segment_count)
		VALUES('session','tick','fp','react','m','p',3,1,'cold',1)`)
	must(t, err)
	db, err := Open(t.Context(), path)
	if db != nil || err == nil {
		t.Fatalf("migration unexpectedly succeeded: %v, %v", db, err)
	}
	var version, calls, columns, segments int
	must(t, seed.QueryRow("PRAGMA user_version").Scan(&version))
	must(t, seed.QueryRow("SELECT count(*) FROM cache_call").Scan(&calls))
	must(t, seed.QueryRow("SELECT count(*) FROM pragma_table_info('cache_call') WHERE name='fork_src_size'").Scan(&columns))
	must(t, seed.QueryRow("SELECT count(*) FROM sqlite_schema WHERE name='cache_segment'").Scan(&segments))
	if version != 5 || calls != 1 || columns != 0 || segments != 1 {
		t.Fatalf("migration leaked changes: version=%d calls=%d columns=%d segments=%d", version, calls, columns, segments)
	}
}

func TestConcurrentFirstOpen(t *testing.T) {
	path := filepath.Join(t.TempDir(), "new", "wing.db")
	var wg sync.WaitGroup
	start := make(chan struct{})
	for range 8 {
		wg.Go(func() {
			<-start
			db, err := Open(t.Context(), path)
			if err != nil {
				t.Error(err)
				return
			}
			if err := db.WithConn(t.Context(), 0, func(conn *Queries) error {
				_, err := conn.ExecContext(t.Context(), "INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES(0,'now','m')")
				return err
			}); err != nil {
				t.Error(err)
			}
			if err := db.Close(); err != nil {
				t.Error(err)
			}
		})
	}
	close(start)
	wg.Wait()
	var count int
	must(t, rawDB(t, path).QueryRow("SELECT count(*) FROM audit_llm_call").Scan(&count))
	if count != 8 {
		t.Fatal(count)
	}
}

func TestBusyBudgetAndWAL(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	db, err := Open(t.Context(), path)
	must(t, err)
	defer db.Close()
	peer := rawDB(t, path)
	_, err = peer.Exec("BEGIN IMMEDIATE; INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES(0,'now','pending')")
	must(t, err)
	must(t, db.WithConn(t.Context(), 50*time.Millisecond, func(conn *Queries) error {
		var count, wait int
		if err := conn.QueryRowContext(t.Context(), "SELECT count(*) FROM audit_llm_call").Scan(&count); err != nil {
			return err
		}
		if err := conn.QueryRowContext(t.Context(), "PRAGMA busy_timeout").Scan(&wait); err != nil {
			return err
		}
		if count != 0 || wait != 50 {
			return fmt.Errorf("WAL read saw %d records and %d ms busy timeout", count, wait)
		}
		return nil
	}))
	begin := time.Now()
	err = db.WithTx(t.Context(), DiagnosticBusyTimeout, func(*Queries) error {
		t.Fatal("ran transaction body while sqlite write lock was held")
		return nil
	})
	if elapsed := time.Since(begin); err == nil || elapsed < 150*time.Millisecond || elapsed > 2*time.Second {
		t.Fatalf("diagnostic transaction returned %v after %s", err, elapsed)
	}
	_, err = peer.Exec("COMMIT")
	must(t, err)
	must(t, db.WithConn(t.Context(), 0, func(conn *Queries) error {
		var wait, count int
		if err := conn.QueryRowContext(t.Context(), "SELECT count(*) FROM audit_llm_call").Scan(&count); err != nil {
			return err
		}
		if err := conn.QueryRowContext(t.Context(), "PRAGMA busy_timeout").Scan(&wait); err != nil {
			return err
		}
		if wait != 5000 || count != 1 {
			return fmt.Errorf("busy timeout not restored or WAL write hidden: %d %d", wait, count)
		}
		return nil
	}))
}

func TestFailedTransactionNeverReportsCommit(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	db, err := Open(t.Context(), path)
	must(t, err)
	defer db.Close()
	must(t, db.WithConn(t.Context(), 0, func(conn *Queries) error {
		_, err := conn.ExecContext(t.Context(), `PRAGMA foreign_keys=ON;
			CREATE TABLE parent(id INTEGER PRIMARY KEY);
			CREATE TABLE child(parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);`)
		return err
	}))
	for _, fault := range []string{"read", "write", "commit"} {
		t.Run(fault, func(t *testing.T) {
			err := db.WithTx(t.Context(), DiagnosticBusyTimeout, func(tx *Queries) error {
				if _, err := tx.ExecContext(t.Context(), "INSERT INTO parent VALUES(1)"); err != nil {
					return err
				}
				switch fault {
				case "read":
					var val string
					return tx.QueryRowContext(t.Context(), "SELECT name FROM unknown_table").Scan(&val)
				case "write":
					_, err := tx.ExecContext(t.Context(), "INSERT INTO parent VALUES(1)")
					return err
				default:
					_, err := tx.ExecContext(t.Context(), "INSERT INTO child VALUES(2)")
					return err // Only COMMIT discovers the deferred foreign-key violation.
				}
			})
			if err == nil {
				t.Fatalf("transaction with %s failure committed", fault)
			}
			must(t, db.WithConn(t.Context(), 0, func(conn *Queries) error {
				var count, wait int
				if err := conn.QueryRowContext(t.Context(), "SELECT count(*) FROM parent").Scan(&count); err != nil {
					return err
				}
				if err := conn.QueryRowContext(t.Context(), "PRAGMA busy_timeout").Scan(&wait); err != nil {
					return err
				}
				if count != 0 || wait != 5000 {
					return fmt.Errorf("connection retained failed transaction state: %d %d", count, wait)
				}
				return nil
			}))
		})
	}
	if err := (*DB)(nil).WithConn(context.Background(), 0, func(*Queries) error {
		t.Fatal("disabled connection ran callback")
		return nil
	}); !errors.Is(err, ErrUnavailable) {
		t.Fatal(err)
	}
}

func TestStartupExclusiveLockHonorsBudgets(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	peer := rawDB(t, path)
	_, err := peer.Exec(`PRAGMA journal_mode=DELETE; CREATE TABLE locked(id); BEGIN EXCLUSIVE; INSERT INTO locked VALUES (1)`)
	must(t, err)
	defer peer.Exec("ROLLBACK")
	for _, tc := range []struct {
		name          string
		callerTimeout time.Duration
		minTime       time.Duration
		maxTime       time.Duration
	}{
		{"caller deadline", 35 * time.Millisecond, 20 * time.Millisecond, 550 * time.Millisecond},
		{"startup deadline", 0, 1500 * time.Millisecond, 2500 * time.Millisecond},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := t.Context()
			if tc.callerTimeout != 0 {
				var cancel context.CancelFunc
				ctx, cancel = context.WithTimeout(ctx, tc.callerTimeout)
				defer cancel()
			}
			start := time.Now()
			db, err := Open(ctx, path)
			duration := time.Since(start)
			if db != nil {
				must(t, db.Close())
			}
			if db != nil || !errors.Is(err, context.DeadlineExceeded) || duration < tc.minTime || duration > tc.maxTime {
				t.Fatalf("Open = %v, %v in %s, want deadline in [%s, %s]", db, err, duration, tc.minTime, tc.maxTime)
			}
		})
	}
}

func TestQueryErrorsAbortEvenWhenCallbackReturnsNil(t *testing.T) {
	db, err := Open(t.Context(), filepath.Join(t.TempDir(), "wing.db"))
	must(t, err)
	defer db.Close()
	ctx := t.Context()
	for _, fault := range []string{"exec", "query", "row", "iteration", "scan"} {
		t.Run(fault, func(t *testing.T) {
			err := db.WithTx(ctx, 0, func(tx *Queries) error {
				if _, err := tx.ExecContext(ctx, "INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES(0,'now','rolled back')"); err != nil {
					return err
				}
				switch fault {
				case "exec":
					_, _ = tx.ExecContext(ctx, "INSERT INTO missing_table VALUES(1)")
				case "query":
					_, _ = tx.QueryContext(ctx, "SELECT * FROM missing_table")
				case "row":
					var model string
					_ = tx.QueryRowContext(ctx, "SELECT * FROM missing_table").Scan(&model)
				case "iteration":
					rows, err := tx.QueryContext(ctx, "SELECT 1 UNION ALL SELECT abs(-9223372036854775808)")
					if err == nil {
						for rows.Next() {
						}
					}
				case "scan":
					var model int
					_ = tx.QueryRowContext(ctx, "SELECT model FROM audit_llm_call").Scan(&model)
				}
				return nil
			})
			if err == nil {
				t.Fatalf("%s failure did not abort transaction", fault)
			}
		})
	}
	must(t, db.WithTx(ctx, 0, func(tx *Queries) error {
		// An unscanned row or an unclosed set is released at scope exit.
		_ = tx.QueryRowContext(ctx, "SELECT 1")
		_, err := tx.QueryContext(ctx, "SELECT 1")
		if err != nil {
			return err
		}
		var count int
		if err := tx.QueryRowContext(ctx, "SELECT count(*) FROM audit_llm_call").Scan(&count); err != nil || count != 0 {
			return fmt.Errorf("rolled-back rows remained: %d %v", count, err)
		}
		var none int
		if err := tx.QueryRowContext(ctx, "SELECT 1 WHERE 0").Scan(&none); !errors.Is(err, sql.ErrNoRows) {
			return fmt.Errorf("empty result returned %v", err)
		}
		return nil
	}))
}

func TestSchemasMatchPythonMigrationFixture(t *testing.T) {
	fixture, err := os.ReadFile(filepath.Join("testdata", "python_schema.sha256"))
	must(t, err)
	expected := strings.Split(strings.TrimSpace(string(fixture)), "\n")
	if len(expected) != SchemaVersion {
		t.Fatalf("fixture has %d versions, expected %d", len(expected), SchemaVersion)
	}
	ctx := t.Context()
	db := rawDB(t, filepath.Join(t.TempDir(), "wing.db"))
	conn, err := db.Conn(ctx)
	must(t, err)
	defer conn.Close()
	for version := 1; version <= SchemaVersion; version++ {
		must(t, migrate(ctx, conn, migrations, version))
		rows, err := conn.QueryContext(ctx, "SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
		must(t, err)
		var schema strings.Builder
		for rows.Next() {
			var kind, name, table, sqlText string
			must(t, rows.Scan(&kind, &name, &table, &sqlText))
			schema.WriteString(strings.Join([]string{kind, name, table, strings.Join(strings.Fields(sqlText), "")}, "\t"))
			schema.WriteByte('\n')
		}
		must(t, rows.Err())
		must(t, rows.Close())
		if digest := fmt.Sprintf("%d %x", version, sha256.Sum256([]byte(schema.String()))); digest != expected[version-1] {
			t.Errorf("SQLite migration digest %q, Python fixture %q", digest, expected[version-1])
		}
	}
}

func TestStatementRollbackPreventsLaterAutocommit(t *testing.T) {
	ctx := t.Context()
	db, err := Open(ctx, filepath.Join(t.TempDir(), "wing.db"))
	must(t, err)
	defer db.Close()
	must(t, db.WithConn(ctx, 0, func(q *Queries) error {
		_, err := q.ExecContext(ctx, `CREATE TABLE items (n INTEGER);
			CREATE TRIGGER fail_insert BEFORE INSERT ON items WHEN NEW.n = 2
			BEGIN SELECT RAISE(ROLLBACK, 'forced'); END;`)
		return err
	}))
	err = db.WithTx(ctx, 0, func(q *Queries) error {
		for _, n := range []int{1, 2, 3} {
			_, err := q.ExecContext(ctx, "INSERT INTO items VALUES (?)", n)
			if (n > 1) != (err != nil) {
				t.Errorf("insert %d: %v", n, err)
			}
		}
		return nil
	})
	if err == nil {
		t.Fatal("rolled back transaction reported a commit")
	}
	must(t, db.WithConn(ctx, 0, func(q *Queries) error {
		var count int
		if err := q.QueryRowContext(ctx, "SELECT COUNT(*) FROM items").Scan(&count); err != nil {
			return err
		}
		if count != 0 {
			t.Errorf("%d rows escaped rollback", count)
		}
		return nil
	}))
}

func TestUsageMigrationsLeaveNoPartialSchema(t *testing.T) {
	for _, test := range []struct {
		oldVersion int
		conflict   string
		partial    string
	}{
		{6, "ALTER TABLE audit_user_message ADD COLUMN tool_call_id TEXT",
			"SELECT COUNT(*) FROM pragma_table_info('audit_user_message') WHERE name='sender_kind'"},
		{7, "CREATE TABLE usage_rollup_meta (conflict TEXT)",
			"SELECT COUNT(*) FROM sqlite_schema WHERE name='usage_rollup'"},
	} {
		t.Run(fmt.Sprintf("v%d", test.oldVersion+1), func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "wing.db")
			seed := rawDB(t, path)
			stepTo(t, seed, test.oldVersion)
			_, err := seed.Exec(test.conflict)
			must(t, err)
			db, err := Open(t.Context(), path)
			if err == nil || db != nil {
				t.Fatalf("conflicting migration returned %v, %v", db, err)
			}
			var version, partial int
			must(t, seed.QueryRow("PRAGMA user_version").Scan(&version))
			must(t, seed.QueryRow(test.partial).Scan(&partial))
			if version != test.oldVersion || partial != 0 {
				t.Fatalf("failed migration left version %d and %d partial changes", version, partial)
			}
		})
	}
}
