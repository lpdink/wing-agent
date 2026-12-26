package observability

import (
	"bytes"
	"context"
	"database/sql"
	"errors"
	"fmt"
	"log/slog"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

func TestAuditWriterCountsInFlightCapacityAndDrainsFIFO(t *testing.T) {
	ctx := t.Context()
	seed, path := openLedger(t, time.Now())
	var logs bytes.Buffer
	var dropped atomic.Int64
	ledger := NewLedger(seed.db, LedgerOptions{AsyncAudit: true, Logger: slog.New(slog.NewTextHandler(&logs, nil)),
		DatabaseFailure: func(kind string) {
			if kind == "audit_dropped" {
				dropped.Add(1)
			}
		}})
	t.Cleanup(func() { _ = ledger.CloseAudit(context.Background()) })
	peer, err := sql.Open("sqlite", path)
	if err != nil {
		t.Fatal(err)
	}
	defer peer.Close()
	lock, err := peer.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer lock.Close()
	if _, err := lock.ExecContext(ctx, "BEGIN IMMEDIATE"); err != nil {
		t.Fatal(err)
	}
	defer lock.ExecContext(context.Background(), "ROLLBACK")

	for i := range auditBatchSize {
		ledger.RecordUserMessage(ctx, UserMessage{SessionID: fmt.Sprintf("audit-%04d", i), At: time.Now()})
	}
	inFlight := false
	deadline := time.Now().Add(time.Second)
	for !inFlight && time.Now().Before(deadline) {
		ledger.writer.mu.Lock()
		inFlight = ledger.writer.dequeued == auditBatchSize && ledger.writer.finished == 0
		ledger.writer.mu.Unlock()
		if !inFlight {
			time.Sleep(time.Millisecond)
		}
	}
	if !inFlight {
		t.Fatal("audit batch did not reach the held write lock")
	}
	for i := auditBatchSize; i < auditCapacity+2; i++ {
		ledger.RecordUserMessage(ctx, UserMessage{SessionID: fmt.Sprintf("audit-%04d", i), At: time.Now()})
	}
	if got := dropped.Load(); got != 2 {
		t.Fatalf("dropped %d rows, want 2", got)
	}
	wait, cancel := context.WithTimeout(ctx, 25*time.Millisecond)
	defer cancel()
	if err := ledger.CloseAudit(wait); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("close under held write lock returned %v", err)
	}
	if _, err := lock.ExecContext(ctx, "ROLLBACK"); err != nil {
		t.Fatal(err)
	}
	if err := ledger.CloseAudit(ctx); err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(logs.String(), "audit: queue unavailable") || !strings.Contains(logs.String(), "audit: queue recovered") {
		t.Fatalf("overload or recovery missing: %s", &logs)
	}
	if _, err := ledger.Report(ctx, UsageQuery{}, nil); !errors.Is(err, ErrAuditUnavailable) {
		t.Fatalf("usage on stopped writer returned %v", err)
	}
	if err := seed.db.WithConn(ctx, 0, func(q *sqlite.Queries) error {
		rows, err := q.QueryContext(ctx, "SELECT session_id FROM audit_user_message ORDER BY id")
		if err != nil {
			return err
		}
		defer rows.Close()
		n := 0
		for rows.Next() {
			var sid string
			if err := rows.Scan(&sid); err != nil {
				return err
			}
			if want := fmt.Sprintf("audit-%04d", n); sid != want {
				return fmt.Errorf("row %d = %s, want %s", n, sid, want)
			}
			n++
		}
		if n != auditCapacity {
			return fmt.Errorf("drained %d rows, want %d", n, auditCapacity)
		}
		return rows.Err()
	}); err != nil {
		t.Fatal(err)
	}
}

func TestAuditBatchIsolatesPoisonedRowAfterRollback(t *testing.T) {
	ledger, path := openLedger(t, time.Now())
	ctx := t.Context()
	writeSQL(t, ledger, `CREATE TRIGGER reject_poison BEFORE INSERT ON audit_user_message
		WHEN NEW.session_id = 'poison' BEGIN SELECT RAISE(ROLLBACK, 'forced audit rollback'); END`)
	ms, ts := timestamp(time.Now())
	var rows []auditRow
	for _, id := range []string{"first", "poison", "last"} {
		rows = append(rows, auditRow{operation: "test", insert: `INSERT INTO audit_user_message (ts_ms, ts, session_id, sender_kind)
			VALUES (?, ?, ?, 'user')`, args: []any{ms, ts, id}, rollup: upsertRollupMessage, rollupArgs: []any{ts, id, 1}})
	}
	if err := ledger.writeAuditBatch(ctx, ledger.db, 0, rows); err != nil {
		t.Fatal(err)
	}
	requireRows(t, path, "SELECT session_id FROM audit_user_message ORDER BY id", [][]any{{"first"}, {"last"}})
	requireRows(t, path, "SELECT SUM(user_messages), SUM(human_messages) FROM usage_rollup", [][]any{{int64(2), int64(2)}})
}
