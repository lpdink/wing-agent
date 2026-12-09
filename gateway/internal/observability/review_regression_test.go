package observability

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"reflect"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

func TestUsageAllFollowsFrozenDatesAcrossTimezoneChanges(t *testing.T) {
	ledger, _ := openLedger(t, time.Now())
	ctx := t.Context()
	firstEpoch := time.Date(2026, 6, 1, 10, 5, 0, 0, time.UTC)
	for _, record := range []struct {
		epoch time.Time
		wall  string
	}{
		{firstEpoch, "2026-06-02T00:05:00"},                       // UTC+14
		{firstEpoch.Add(10 * time.Minute), "2026-06-01T00:15:00"}, // UTC-10
	} {
		writeSQL(t, ledger, `INSERT INTO audit_user_message (ts_ms, ts, session_id) VALUES (?, ?, 'same-session')`, record.epoch.UnixMilli(), record.wall)
	}
	lastDay := "2026-06-02"
	all, err := ledger.Report(ctx, UsageQuery{Since: ptr("all"), Until: &lastDay}, nil)
	if err != nil {
		t.Fatal(err)
	}
	explicit, err := ledger.Report(ctx, UsageQuery{Since: ptr("2026-06-01"), Until: &lastDay}, nil)
	if err != nil {
		t.Fatal(err)
	}
	dayOne := Measures{Sessions: 1, UserMessages: 1}
	want := []UsageRow{{Key: "2026-06-01", Measures: dayOne}, {Key: "2026-06-02", Measures: dayOne}}
	if !reflect.DeepEqual(all, explicit) || all.Range.Since != "2026-06-01" || textOrEmpty(all.Range.DataSince) != "2026-06-01" ||
		!reflect.DeepEqual(all.Rows, want) || all.Totals != (Measures{Sessions: 1, UserMessages: 2}) {
		t.Fatalf("all = %+v, explicit = %+v", all, explicit)
	}

	// Even the oldest-date lookup gets its candidate set through the ts_ms indexes.
	if err := ledger.db.WithConn(ctx, sqlite.DiagnosticBusyTimeout, func(queries *sqlite.Queries) error {
		rows, err := queries.QueryContext(ctx, "EXPLAIN QUERY PLAN "+earliestUsageDay, sql.Named("epoch_guard", (48*time.Hour).Milliseconds()))
		if err != nil {
			return err
		}
		defer rows.Close()
		plan := make(map[string]bool)
		for rows.Next() {
			var id, parent, unused int
			var detail string
			if err := rows.Scan(&id, &parent, &unused, &detail); err != nil {
				return err
			}
			plan[detail] = true
		}
		for _, table := range []string{"audit_llm_call", "audit_tool_call", "audit_user_message"} {
			if !plan["SEARCH "+table+" USING INDEX idx_"+table+"_ts (ts_ms<?)"] {
				t.Errorf("expected bounded scan for %s, plan %v", table, plan)
			}
		}
		return rows.Err()
	}); err != nil {
		t.Fatal(err)
	}
}

func TestAuditHonorsShortDeadlineUnderSQLiteWriteLock(t *testing.T) {
	at := time.Now()
	ledger, path := openLedger(t, at)
	other, err := sql.Open("sqlite", "file:"+path)
	if err != nil {
		t.Fatal(err)
	}
	defer other.Close()
	ctx := t.Context()
	conn, err := other.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if _, err := conn.ExecContext(ctx, "BEGIN IMMEDIATE"); err != nil {
		t.Fatal(err)
	}
	defer conn.ExecContext(ctx, "ROLLBACK")
	var failures []string
	ledger.dbFailure = func(kind string) { failures = append(failures, kind) }
	operation, cancel := context.WithTimeout(ctx, 30*time.Millisecond)
	defer cancel()
	started := time.Now()
	ledger.RecordUserMessage(operation, UserMessage{At: at, SessionID: "blocked"})
	spent := time.Since(started)
	if spent > 500*time.Millisecond {
		t.Fatalf("audit write on a 30 ms budget took %s", spent)
	}
	t.Logf("audit SQLite write lock held throughout the attempt, which returned in %s with a 30 ms deadline", spent)
	// SQLite can return BUSY as its rounded busy budget expires just ahead
	// of the context deadline. Cancellation itself is never a database failure.
	if len(failures) > 1 || len(failures) == 1 && failures[0] != "busy" {
		t.Fatalf("unexpected failure classification: %v", failures)
	}
	requireRows(t, path, "SELECT COUNT(*) FROM audit_user_message", [][]any{{int64(0)}})
	if _, err := conn.ExecContext(ctx, "ROLLBACK"); err != nil {
		t.Fatal(err)
	}
	ledger.RecordUserMessage(ctx, UserMessage{At: at, SessionID: "after-release"})
	requireRows(t, path, "SELECT session_id FROM audit_user_message", [][]any{{"after-release"}})
}

func TestCatalogBackfillPreservesWallTimeAtTimezoneTransitions(t *testing.T) {
	pacific, err := time.LoadLocation("America/Los_Angeles")
	if err != nil {
		t.Fatal(err)
	}
	at := time.Date(2026, 3, 9, 0, 0, 0, 0, pacific)
	ledger, path := openLedger(t, at)
	read := func(_ context.Context) (json.RawMessage, error) {
		return json.RawMessage(`{"ts":"2026-11-01T01:30:00","created_at":"2026-11-01T01:30:00-08:00"}`), nil
	}
	candidates := []CatalogCandidate{
		{CatalogSession: CatalogSession{SessionID: "20260308-023000-gap"}, LastInteraction: "2026-03-09T00:00:00", FirstRecord: read},
		{CatalogSession: CatalogSession{SessionID: "archive-gap"}, LastInteraction: "2026-03-08T02:30:00"},
		{CatalogSession: CatalogSession{SessionID: "history-overlap"}, LastInteraction: "2026-11-01T01:30:00-08:00", FirstRecord: read},
		{CatalogSession: CatalogSession{SessionID: "offset"}, LastInteraction: "2026-11-01T01:30:00-08:00"},
		{CatalogSession: CatalogSession{SessionID: "week-date"}, LastInteraction: "2026-W10-3T12:34:56"},
	}
	count, err := ledger.BackfillCatalog(t.Context(), func(yield func(CatalogCandidate, error) bool) {
		for _, candidate := range candidates {
			if !yield(candidate, nil) {
				return
			}
		}
	})
	if err != nil || count != len(candidates) {
		t.Fatalf("backfill = %d, %v", count, err)
	}
	// Epoch values from datetime.fromisoformat(...).timestamp() in the baseline
	// under TZ=America/Los_Angeles. The ID gap uses the same naive local policy.
	requireRows(t, path, "SELECT session_id, created_ts, created_at_ms, created_source FROM session_catalog ORDER BY session_id", [][]any{
		{"20260308-023000-gap", "2026-03-08T02:30:00", int64(1772965800000), "id"},
		{"archive-gap", "2026-03-08T02:30:00", int64(1772965800000), "meta"},
		{"history-overlap", "2026-11-01T01:30:00", time.Date(2026, 11, 1, 8, 30, 0, 0, time.UTC).UnixMilli(), "log"},
		{"offset", "2026-11-01T01:30:00-08:00", time.Date(2026, 11, 1, 9, 30, 0, 0, time.UTC).UnixMilli(), "meta"},
		{"week-date", "2026-03-04T12:34:56", time.Date(2026, 3, 4, 20, 34, 56, 0, time.UTC).UnixMilli(), "meta"},
	})
}

func TestCatalogBackfillSnapshotsReusedCandidateFields(t *testing.T) {
	ledger, path := openLedger(t, time.Now())
	batch := func(yield func(CatalogCandidate, error) bool) {
		var workspace, parent string
		for _, id := range []string{"first", "second"} {
			workspace, parent = "/"+id, id+"-parent"
			if !yield(CatalogCandidate{
				CatalogSession:  CatalogSession{SessionID: id, Workspace: &workspace, ParentSessionID: &parent, ModelID: ptr("")},
				LastInteraction: "2026-03-01",
			}, nil) {
				return
			}
		}
	}
	if count, err := ledger.BackfillCatalog(t.Context(), batch); count != 2 || err != nil {
		t.Fatalf("backfill = %d, %v", count, err)
	}
	requireRows(t, path, "SELECT session_id, workspace, parent_session_id, model_id, template_name FROM session_catalog ORDER BY session_id", [][]any{
		{"first", "/first", "first-parent", "", nil}, {"second", "/second", "second-parent", "", nil},
	})
}

func TestCatalogBackfillReportsCancellationFromLastCandidate(t *testing.T) {
	ledger, path := openLedger(t, time.Now())
	for _, canceledInFirstRecord := range []bool{true, false} {
		ctx, cancel := context.WithCancel(t.Context())
		candidate := CatalogCandidate{CatalogSession: CatalogSession{SessionID: "last"}}
		if canceledInFirstRecord {
			candidate.FirstRecord = func(ctx context.Context) (json.RawMessage, error) {
				cancel()
				return nil, ctx.Err()
			}
		}
		count, err := ledger.BackfillCatalog(ctx, func(yield func(CatalogCandidate, error) bool) {
			if yield(candidate, nil) && !canceledInFirstRecord {
				cancel()
			}
		})
		cancel()
		if count != 0 || !errors.Is(err, context.Canceled) {
			t.Fatalf("backfill = %d, %v (cancel in first record: %v)", count, err, canceledInFirstRecord)
		}
	}
	requireRows(t, path, "SELECT COUNT(*) FROM session_catalog", [][]any{{int64(0)}})
}

func TestUsageCancellationStopsModelProjectionAndDegradedReports(t *testing.T) {
	at := time.Now()
	ledger, _ := openLedger(t, at)
	for _, model := range []string{"first", "second"} {
		ledger.RecordLLMCall(t.Context(), LLMCall{Attribution: Attribution{At: at}, Model: model, PromptTokens: 1})
	}
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	count := 0
	report, err := ledger.Report(ctx, UsageQuery{GroupBy: ptr(ByModel)}, func(_, _ string) *string {
		count++
		cancel()
		return ptr("label")
	})
	if !errors.Is(err, context.Canceled) || count != 1 || report.Rows != nil {
		t.Fatalf("report = %+v, err = %v, label calls = %d", report, err, count)
	}
	degraded := NewLedger(nil, LedgerOptions{})
	report, err = degraded.Report(ctx, UsageQuery{Since: ptr("0001-01-01"), Until: ptr("9999-12-31")}, nil)
	if !errors.Is(err, context.Canceled) || report.Rows != nil {
		t.Fatalf("degraded report rows = %d, err = %v", len(report.Rows), err)
	}
}

func TestCatalogAcceptsPersistedISODateTimeForms(t *testing.T) {
	for _, tc := range []struct {
		input string
		text  string
	}{
		{"20260304T123456,25Z", "2026-03-04T12:34:56.250000+00:00"},
		{"2026W103😀12:34+013012.5", "2026-03-04T12:34:00+01:30:12.500000"},
		{"2026-W10", "2026-03-02T00:00:00"},
		{"2026-03-04T12-05", "2026-03-04T12:00:00-05:00"},
		{"2026-03-04T12:00:00Zextra", ""},
		{"2026-03-04T24:00:00", ""},
		{"2026-03-04T12:00:00+24:00", ""},
		{"2026-W00", ""},
	} {
		got, ok := parseCatalogTime(tc.input, time.UTC)
		if got.text != tc.text || (tc.text != "") != ok {
			t.Errorf("parse %q = %q, %v, want %q", tc.input, got.text, ok, tc.text)
		}
	}
}

func TestDiagnosticWriteBudgetIncludesConnectionLease(t *testing.T) {
	ledger, _ := openLedger(t, time.Now())
	ctx := t.Context()
	outcomes := make(chan string, 8)
	ledger.dbFailure = func(kind string) { outcomes <- kind }
	acquired, release, holderDone := make(chan struct{}), make(chan struct{}), make(chan error, 1)
	go func() {
		holderDone <- ledger.db.WithConn(ctx, sqlite.DiagnosticBusyTimeout, func(*sqlite.Queries) error {
			close(acquired)
			<-release
			return nil
		})
	}()
	defer func() {
		close(release)
		if err := <-holderDone; err != nil {
			t.Error(err)
		}
	}()
	select {
	case <-acquired:
	case err := <-holderDone:
		holderDone <- err
		t.Fatalf("could not acquire test lease: %v", err)
	}
	for _, test := range []struct {
		name  string
		write func(context.Context)
	}{
		{"audit", func(ctx context.Context) {
			ledger.RecordUserMessage(ctx, UserMessage{At: time.Now(), SessionID: "audit"})
		}},
		{"materialize", func(ctx context.Context) { ledger.RecordSessionCreated(ctx, CatalogSession{SessionID: "catalog"}) }},
	} {
		t.Run(test.name, func(t *testing.T) {
			done := make(chan struct{})
			go func() { defer close(done); test.write(ctx) }()
			select {
			case <-done:
			case <-time.After(3 * diagnosticWriteBudget):
				t.Fatal("diagnostic write waited for the occupied connection beyond its budget")
			}
			select {
			case kind := <-outcomes:
				if kind != "busy" {
					t.Errorf("outcome = %q, want busy", kind)
				}
			default:
				t.Error("budget exhaustion was not recorded")
			}
			cancelCtx, cancel := context.WithTimeout(ctx, 30*time.Millisecond)
			test.write(cancelCtx)
			cancel()
			if len(outcomes) != 0 {
				t.Error("caller cancellation was counted as a database error")
			}
		})
	}
}

func TestCatalogLoadsArchiveDetailsOnlyForMissingIDs(t *testing.T) {
	ledger, _ := openLedger(t, time.Now())
	ctx := t.Context()
	ledger.RecordSessionCreated(ctx, CatalogSession{SessionID: "known-archive"})
	loaded := 0
	candidates := func(yield func(CatalogCandidate, error) bool) {
		if !yield(CatalogCandidate{CatalogSession: CatalogSession{SessionID: "known-archive"},
			LoadDetails: func(context.Context) (CatalogSession, string, error) {
				t.Error("known archive metadata was loaded")
				return CatalogSession{}, "", nil
			}}, nil) {
			return
		}
		yield(CatalogCandidate{CatalogSession: CatalogSession{SessionID: "new-archive"},
			LoadDetails: func(context.Context) (CatalogSession, string, error) {
				loaded++
				return CatalogSession{ParentSessionID: ptr("known-archive")}, "2026-01-02T03:04:05", nil
			}}, nil)
	}
	if inserted, err := ledger.BackfillCatalog(ctx, candidates); err != nil || inserted != 1 {
		t.Fatalf("backfill = %d, %v", inserted, err)
	}
	if inserted, err := ledger.BackfillCatalog(ctx, candidates); err != nil || inserted != 0 || loaded != 1 {
		t.Fatalf("repeated backfill = %d, %v, metadata reads = %d", inserted, err, loaded)
	}
	var parent string
	err := ledger.db.WithConn(ctx, sqlite.DiagnosticBusyTimeout, func(q *sqlite.Queries) error {
		return q.QueryRowContext(ctx, `SELECT parent_session_id FROM session_catalog WHERE session_id = 'new-archive'`).Scan(&parent)
	})
	if err != nil || parent != "known-archive" {
		t.Fatalf("archive parent = %q, %v", parent, err)
	}
}
