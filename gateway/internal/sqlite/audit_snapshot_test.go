package sqlite

import (
	"context"
	"path/filepath"
	"testing"
	"time"
)

func TestAuditPoolSharesRelativeDatabaseAcrossReadSnapshots(t *testing.T) {
	ctx := t.Context()
	t.Chdir(t.TempDir())
	db, err := Open(ctx, filepath.Join("data #1", "wing.db"))
	must(t, err)
	defer db.Close()
	// The writer opens its connection lazily. It must stay attached to the migrated file.
	t.Chdir(t.TempDir())
	writer, err := db.OpenAuditWriter()
	must(t, err)
	defer writer.Close()
	read := func(q *Queries, want int) {
		t.Helper()
		var n int
		must(t, q.QueryRowContext(ctx, `SELECT COUNT(*) FROM audit_llm_call`).Scan(&n))
		if n != want {
			t.Fatalf("snapshot sees %d calls, want %d", n, want)
		}
	}
	must(t, db.WithReadTx(ctx, 0, func(q *Queries) error {
		read(q, 0)
		writeCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
		defer cancel()
		must(t, writer.WithTx(writeCtx, DiagnosticBusyTimeout, func(tx *Queries) error {
			_, err := tx.ExecContext(writeCtx, `INSERT INTO audit_llm_call(ts_ms,ts,model) VALUES(0,'1970-01-01T00:00:00','model')`)
			return err
		}))
		read(q, 0)
		return nil
	}))
	must(t, db.WithReadTx(ctx, 0, func(q *Queries) error { read(q, 1); return nil }))
}
