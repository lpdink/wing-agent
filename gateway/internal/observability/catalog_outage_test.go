package observability

import (
	"errors"
	"reflect"
	"slices"
	"strings"
	"testing"
	"time"
)

func TestUnreadableCatalogCannotPublishPartialUsageOrLoseOriginalBinding(t *testing.T) {
	ctx := t.Context()
	at := time.Date(2026, 3, 3, 12, 0, 0, 0, time.Local)
	ledger, path := openLedger(t, at)
	var failures []string
	ledger.dbFailure = func(kind string) { failures = append(failures, kind) }
	ledger.RecordSessionCreated(ctx, CatalogSession{SessionID: "child", ParentSessionID: ptr("root"), CreatedAt: "2026-03-02T03:04:05+05:30"})
	ledger.RecordLLMCall(ctx, LLMCall{Attribution: Attribution{At: at, SessionID: ptr("child")}, Model: "m", PromptTokens: 301})
	query := UsageQuery{Since: ptr("all"), GroupBy: ptr(ByOrigin)}
	initial, err := ledger.Report(ctx, query, nil)
	if err != nil || len(initial.Rows) != 2 || initial.Rows[1].Key != "agents" || initial.Rows[1].PromptTokens != 301 {
		t.Fatalf("initial report = %+v, %v", initial, err)
	}
	writeSQL(t, ledger, `ALTER TABLE session_catalog RENAME TO offline`)
	entries := func(yield func(CatalogCandidate, error) bool) {
		for _, id := range []string{"child", "root"} {
			if !yield(CatalogCandidate{CatalogSession: CatalogSession{SessionID: id}, LastInteraction: "2026-03-03"}, nil) {
				return
			}
		}
	}
	if count, err := ledger.BackfillCatalog(ctx, entries); count != 0 || err == nil {
		t.Fatalf("backfill with no catalog = %d, %v", count, err)
	}
	if !slices.Equal(failures, []string{"write_failed"}) {
		t.Fatalf("catalog failures = %v", failures)
	}
	failures = nil
	// The total can be read without the join. Neither that total nor the date may leak into an incomplete breakdown.
	empty, err := ledger.Report(ctx, query, nil)
	if err != nil || empty.Range.DataSince != nil || empty.Totals != (Measures{}) ||
		!reflect.DeepEqual(empty.Rows, []UsageRow{{Key: "me"}, {Key: "agents"}}) {
		t.Fatalf("partial report = %+v, %v", empty, err)
	}
	if !slices.Contains(failures, "write_failed") {
		t.Fatalf("origin lookup failures = %v, want write_failed", failures)
	}
	failures = nil
	query.SessionID = ptr("child")
	scoped, err := ledger.Report(ctx, query, nil)
	if err != nil || !reflect.DeepEqual(scoped, empty) {
		t.Fatalf("unreadable session mistaken for an unknown session: %+v, %v", scoped, err)
	}
	if !slices.Contains(failures, "write_failed") {
		t.Fatalf("missing database failure signals: %v", failures)
	}
	writeSQL(t, ledger, `ALTER TABLE offline RENAME TO session_catalog`)
	if count, err := ledger.BackfillCatalog(ctx, entries); count != 1 || err != nil {
		t.Fatalf("retry = %d, %v", count, err)
	}
	query.SessionID, query.Tree = ptr("root"), true
	if got, err := ledger.Report(ctx, query, nil); err != nil || !reflect.DeepEqual(got, initial) {
		t.Fatalf("restored tree = %+v, %v", got, err)
	}
	requireRows(t, path, `SELECT parent_session_id, created_ts FROM session_catalog WHERE session_id='child'`,
		[][]any{{"root", "2026-03-02T03:04:05+05:30"}})
}

func TestDisabledTelemetrySkipsStorageButStillValidatesUsage(t *testing.T) {
	ctx := t.Context()
	ledger := NewLedger(nil, LedgerOptions{AsyncAudit: true, DatabaseFailure: func(kind string) {
		t.Errorf("disabled storage reported a new failure: %s", kind)
	}})
	ledger.RecordSessionCreated(ctx, CatalogSession{SessionID: "live"})
	ledger.RecordUserMessage(ctx, UserMessage{SessionID: "live", At: time.Now()})
	if err := ledger.EnsureUsageRollup(ctx, true); err != nil {
		t.Fatal(err)
	}
	if count, err := ledger.BackfillCatalog(ctx, func(func(CatalogCandidate, error) bool) {
		t.Error("scanned session histories with nowhere to record them")
	}); count != 0 || err != nil {
		t.Fatalf("disabled catalog = %d, %v", count, err)
	}
	report, err := ledger.Report(ctx, UsageQuery{GroupBy: ptr(BySession), SessionID: ptr("live"), Tree: true}, nil)
	if err != nil || report.Totals != (Measures{}) || !reflect.DeepEqual(report.Rows, []UsageRow{{Key: "live"}}) {
		t.Fatalf("disabled usage tree = %+v, %v", report, err)
	}
	invalid := GroupBy("agent's\\workspace\r\n\t\x1b\u202e\U000e0001")
	_, err = ledger.Report(ctx, UsageQuery{GroupBy: &invalid}, nil)
	if !errors.Is(err, ErrInvalidUsageQuery) || !strings.Contains(err.Error(), `"agent's\\workspace\r\n\t\x1b\u202e\U000e0001"`) {
		t.Fatalf("unsafe error for invalid grouping: %v", err)
	}
	if err := ledger.CloseAudit(ctx); err != nil {
		t.Fatal(err)
	}
}
