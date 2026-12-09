package cacheledger

import (
	"math"
	"path/filepath"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/provider/cache"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

func testLedger(t *testing.T) *Ledger {
	t.Helper()
	db, err := sqlite.Open(t.Context(), filepath.Join(t.TempDir(), "wing.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	return New(db, nil)
}

func executeSQL(t *testing.T, ledger *Ledger, sql string, args ...any) {
	t.Helper()
	if err := ledger.db.WithConn(t.Context(), 0, func(q *sqlite.Queries) error {
		_, err := q.ExecContext(t.Context(), sql, args...)
		return err
	}); err != nil {
		t.Fatal(err)
	}
}

func TestRecordRollsBackWhenHeadWriteFails(t *testing.T) {
	ledger := testLedger(t)
	call := Call{SessionID: "session", Prompt: 1000, Segments: []cache.Segment{cache.Text("first", "part", nil)}}
	if got := ledger.Record(t.Context(), call); got.Verdict != cold {
		t.Fatalf("first attribution = %+v", got)
	}
	executeSQL(t, ledger, `CREATE TRIGGER reject_head BEFORE UPDATE ON cache_head BEGIN SELECT RAISE(ABORT, 'forced'); END`)
	call.Segments = append(call.Segments, cache.Text("second", "part", nil))
	call.Cached = 1000
	if got := ledger.Record(t.Context(), call); got != (Attribution{}) {
		t.Fatalf("uncommitted attribution = %+v", got)
	}
	report := ledger.Report(t.Context(), "session", "alias", MaxCalls)
	if report.SessionID != "alias" || report.Summary.Calls != 1 || report.Calls[0].Fingerprint != cache.Fingerprint(call.Segments[:1]) {
		t.Fatalf("after rollback: %+v", report)
	}
	executeSQL(t, ledger, `DROP TRIGGER reject_head`)
	if got := ledger.Record(t.Context(), call); got.Verdict != hit || got.Expected == nil || *got.Expected != 1000 {
		t.Fatalf("retry attribution = %+v", got)
	}
	ledger.Clear(t.Context(), "session")
	if got := ledger.Record(t.Context(), call); got.Verdict != cold {
		t.Fatalf("fresh session attribution = %+v", got)
	}
}

func TestDamagedHeadIsReplacedAndWeakTypesAreIsolated(t *testing.T) {
	ledger := testLedger(t)
	call := Call{SessionID: "session", Prompt: 1000,
		Segments: []cache.Segment{cache.Text("first", "part", nil), cache.Text("second", "old", nil)}}
	ledger.Record(t.Context(), call)
	executeSQL(t, ledger, `UPDATE cache_head SET segments = X'017BAD' WHERE session_id = ?`, call.SessionID)
	call.Segments[1] = cache.Text("second", "new", nil)
	if got := ledger.Record(t.Context(), call); got.Verdict != prefixBroken || got.Diverged != "" {
		t.Fatalf("attribution with damaged head = %+v", got)
	}
	call.Segments[1] = cache.Text("second", "newer", nil)
	if got := ledger.Record(t.Context(), call); got.Verdict != prefixBroken || got.Diverged != "second" {
		t.Fatalf("attribution with replaced head = %+v", got)
	}
	executeSQL(t, ledger, `UPDATE cache_call SET prompt = 'wrong' WHERE id = 1`)
	executeSQL(t, ledger, `UPDATE cache_call SET fork_index = 'wrong', model = X'FF' WHERE id = 3`)
	report := ledger.Report(t.Context(), call.SessionID, call.SessionID, MaxCalls)
	if report.Summary.Calls != 2 || len(report.Forks) != 0 || report.Calls[0].Model != "" {
		t.Fatalf("report with corrupt rows = %+v", report)
	}
}

func TestReferenceExpiryAndExactAggregate(t *testing.T) {
	ledger := testLedger(t)
	base := time.Date(2026, 12, 9, 12, 0, 0, 0, time.UTC)
	call := Call{SessionID: "session", Prompt: math.MaxInt64, Cached: math.MaxInt64,
		Segments: []cache.Segment{cache.Text(cache.SystemBase, "base", nil)}}
	first := ledger.recordAt(t.Context(), call, base)
	expired := ledger.recordAt(t.Context(), call, base.Add(72*time.Hour+time.Microsecond))
	fresh := ledger.recordAt(t.Context(), call, base.Add(73*time.Hour))
	if first.Verdict != cold || expired.Verdict != coldExpired || fresh.Verdict != hit || fresh.Expected == nil || *fresh.Expected != math.MaxInt64 {
		t.Fatalf("first = %+v, expired = %+v, fresh = %+v", first, expired, fresh)
	}
	report := ledger.Report(t.Context(), call.SessionID, call.SessionID, 1)
	if report.Summary.PromptTokens != "27670116110564327421" || report.Summary.ActualRate == nil || *report.Summary.ActualRate != 1 ||
		report.Summary.Calls != 3 || len(report.Calls) != 1 {
		t.Fatalf("large counts report = %+v", report)
	}
}
