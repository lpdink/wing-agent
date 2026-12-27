package sqlite

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestCacheMigrationSurvivesEngineRollbackAndRejectedCommit(t *testing.T) {
	for _, fault := range []struct{ name, trigger, cause string }{
		{"automatic rollback", `SELECT RAISE(ROLLBACK, 'abort cache reset')`, "abort cache reset"},
		{"deferred constraint", `INSERT INTO dependent VALUES (999)`, "FOREIGN KEY constraint failed"},
	} {
		t.Run(fault.name, func(t *testing.T) {
			ctx := t.Context()
			path := filepath.Join(t.TempDir(), "wing.db")
			seed := rawDB(t, path)
			stepTo(t, seed, 5)
			// The real v6 DELETE runs before DROP TABLE and the version bump. A deferred violation surfaces only at COMMIT.
			_, err := seed.Exec(`PRAGMA foreign_keys=ON;
				INSERT INTO audit_user_message(ts_ms,ts,session_id) VALUES(1,'old','saved');
				INSERT INTO cache_call(session_id,ts,fp,purpose,model,provider,prompt,cached,verdict,segment_count)
				VALUES('saved','old','fp','main','m','p',101,0,'cold',1);
				INSERT INTO cache_segment(session_id,fp,idx,label,sha,chars) VALUES('saved','fp',0,'rule','abc',9);
				CREATE TABLE dependent(id REFERENCES audit_user_message(id) DEFERRABLE INITIALLY DEFERRED);
				CREATE TRIGGER block_reset AFTER DELETE ON cache_call BEGIN ` + fault.trigger + `; END;`)
			must(t, err)
			conn, err := seed.Conn(ctx)
			must(t, err)
			err = migrate(ctx, conn, migrations, 6)
			_ = conn.Close()
			if err == nil || !strings.Contains(err.Error(), fault.cause) {
				t.Fatalf("migration error = %v, want %q", err, fault.cause)
			}
			var version, prompt, children int
			must(t, seed.QueryRow(`PRAGMA user_version`).Scan(&version))
			must(t, seed.QueryRow(`SELECT prompt, (SELECT count(*) FROM dependent)
				FROM cache_call JOIN cache_segment USING(session_id, fp) WHERE sha='abc'`).Scan(&prompt, &children))
			if version != 5 || prompt != 101 || children != 0 {
				t.Fatalf("failed migration left version=%d prompt=%d dependents=%d", version, prompt, children)
			}
			_, err = seed.Exec(`DROP TRIGGER block_reset`)
			must(t, err)
			db, err := Open(ctx, path)
			must(t, err)
			defer db.Close()
			var saved string
			var calls int
			must(t, seed.QueryRow(`PRAGMA user_version`).Scan(&version))
			must(t, seed.QueryRow(`SELECT session_id, (SELECT count(*) FROM cache_call) FROM audit_user_message`).Scan(&saved, &calls))
			if version != SchemaVersion || saved != "saved" || calls != 0 {
				t.Fatalf("retry left version=%d audit=%q calls=%d", version, saved, calls)
			}
		})
	}
}

func TestAuditWriterDoesNotRecreateMissingDatabase(t *testing.T) {
	ctx := t.Context()
	path := filepath.Join(t.TempDir(), "wing.db")
	db, err := Open(ctx, path)
	must(t, err)
	writer, err := db.OpenAuditWriter()
	must(t, err)
	defer writer.Close()
	must(t, db.Close())
	// Between migration and the first queued write the file may have moved away.
	must(t, os.Rename(path, path+".saved"))
	write := func() error {
		return writer.WithTx(ctx, 0, func(q *Queries) error {
			_, err := q.ExecContext(ctx, `INSERT INTO audit_user_message(ts_ms,ts,session_id) VALUES(1,'now','retry')`)
			return err
		})
	}
	if err := write(); err == nil {
		t.Fatal("writer accepted a row without a database")
	}
	if _, err := os.Stat(path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("writer left a replacement database: %v", err)
	}
	must(t, os.Rename(path+".saved", path))
	must(t, write())
	var rows int
	must(t, rawDB(t, path).QueryRow(`SELECT count(*) FROM audit_user_message WHERE session_id='retry'`).Scan(&rows))
	if rows != 1 {
		t.Fatalf("restored database contains %d messages", rows)
	}
}

func TestPendingMigrationRechecksPeerVersionUnderWriteLock(t *testing.T) {
	ctx := t.Context()
	path := filepath.Join(t.TempDir(), "wing.db")
	peer := rawDB(t, path)
	stepTo(t, peer, 5)
	conn, err := rawDB(t, path).Conn(ctx)
	must(t, err)
	defer conn.Close()
	current, err := version(ctx, conn)
	must(t, err)
	script, err := migrations.ReadFile("v6.sql")
	must(t, err)
	_, err = peer.Exec(`PRAGMA user_version=100000; BEGIN IMMEDIATE`)
	must(t, err)
	must(t, setBusyTimeout(ctx, conn, 0))
	// The future version is readable, but migration must first acquire the write lock.
	if _, err := version(ctx, conn); !errors.Is(err, ErrSchemaTooNew) {
		t.Fatalf("version visible during peer write = %v", err)
	}
	if err := applyMigration(ctx, conn, current+1, script); !IsBusy(err) {
		t.Fatalf("migration under peer write lock returned %v, want busy", err)
	}
	_, err = peer.Exec(`ROLLBACK`)
	must(t, err)
	if err := migrate(ctx, conn, migrations, current+1); !errors.Is(err, ErrSchemaTooNew) {
		t.Fatalf("stale migration plan returned %v", err)
	}
	// A refused migration must release its write lock to the newer process.
	_, err = peer.Exec(`INSERT INTO cache_segment(session_id,fp,idx,label,sha,chars) VALUES('peer','fp',0,'rule','abc',9)`)
	must(t, err)
	var stored int
	must(t, peer.QueryRow(`PRAGMA user_version`).Scan(&stored))
	if stored != 100000 {
		t.Fatalf("stale migration changed user_version to %d", stored)
	}
}
