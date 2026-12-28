package observability

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"iter"
	"log/slog"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func ptr[T any](value T) *T { return &value }

func openLedger(t *testing.T, now time.Time) (*Ledger, string) {
	t.Helper()
	path := filepath.Join(t.TempDir(), "wing.db")
	db, err := sqlite.Open(t.Context(), path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	return NewLedger(db, LedgerOptions{Now: func() time.Time { return now }}), path
}

func rowsFromDisk(t *testing.T, path, query string) [][]any {
	t.Helper()
	db, err := sql.Open("sqlite", "file:"+path+"?mode=ro")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	rows, err := db.QueryContext(t.Context(), query)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	columns, err := rows.Columns()
	if err != nil {
		t.Fatal(err)
	}
	var out [][]any
	for rows.Next() {
		values := make([]any, len(columns))
		dest := make([]any, len(columns))
		for i := range values {
			dest[i] = &values[i]
		}
		if err := rows.Scan(dest...); err != nil {
			t.Fatal(err)
		}
		out = append(out, values)
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	return out
}

func requireRows(t *testing.T, path, query string, want [][]any) {
	t.Helper()
	if got := rowsFromDisk(t, path, query); !reflect.DeepEqual(got, want) {
		t.Fatalf("%s\ngot: %#v\nwant: %#v", query, got, want)
	}
}

func TestAuditFactsPersistAndPreserveOptionalValues(t *testing.T) {
	at := time.Date(2026, 3, 4, 5, 6, 7, 120000000, time.Local)
	ledger, path := openLedger(t, at.Add(time.Hour))
	ctx := t.Context()
	ids := Attribution{At: at, SessionID: ptr("session"), RequestID: ptr("request")}
	ledger.RecordLLMCall(ctx, LLMCall{Attribution: ids, Model: "probe/model", Provider: ptr("probe"),
		PromptTokens: 100, CompletionTokens: 20, CachedTokens: 40,
		FirstChunkRTMS: ptr(15.5), TokensPerSecond: ptr(122.5), DurationMS: ptr(int64(250)), StopReason: ptr("tool_calls")})
	ledger.RecordLLMCall(ctx, LLMCall{Attribution: Attribution{At: at}, Model: "detached"})
	ledger.RecordToolCall(ctx, ToolCall{Attribution: ids, Name: "Bash", CallID: ptr("tool-1"), Success: true, DurationMS: ptr(int64(0))})
	ledger.RecordToolCall(ctx, ToolCall{Attribution: ids, Name: "Bash", CallID: ptr("tool-2")})
	ledger.RecordCompaction(ctx, Compaction{At: at, SessionID: "session", Model: ptr("probe/model"), OriginalTokens: ptr(int64(200)), CompressedTokens: ptr(int64(12))})
	ledger.RecordCompaction(ctx, Compaction{At: at})
	ledger.RecordUserMessage(ctx, UserMessage{At: at, SessionID: "session", OriginSessionID: ptr("sender")})
	ledger.RecordUserMessage(ctx, UserMessage{At: at})
	stamp := "2026-03-04T05:06:07.120000"
	requireRows(t, path, "SELECT ts_ms, ts, session_id, request_id, model, provider, prompt_tokens, completion_tokens, cached_tokens, first_chunk_rt_ms, tokens_per_sec, duration_ms, stop_reason FROM audit_llm_call ORDER BY id", [][]any{
		{at.UnixMilli(), stamp, "session", "request", "probe/model", "probe", int64(100), int64(20), int64(40), 15.5, 122.5, int64(250), "tool_calls"},
		{at.UnixMilli(), stamp, nil, nil, "detached", nil, int64(0), int64(0), int64(0), nil, nil, nil, nil},
	})
	requireRows(t, path, "SELECT session_id, request_id, tool_name, tool_call_id, success, duration_ms FROM audit_tool_call", [][]any{{"session", "request", "Bash", "tool-1", int64(1), int64(0)}})
	requireRows(t, path, "SELECT session_id, model, original_tokens, compressed_tokens FROM audit_compaction", [][]any{{"session", "probe/model", int64(200), int64(12)}})
	requireRows(t, path, "SELECT ts_ms, ts, session_id, origin_session_id FROM audit_user_message", [][]any{{at.UnixMilli(), stamp, "session", "sender"}})
	if err := ledger.db.Close(); err != nil {
		t.Fatal(err)
	}
	reopened, err := sqlite.Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer reopened.Close()
	report, err := NewLedger(reopened, LedgerOptions{Now: func() time.Time { return at }}).Report(ctx, UsageQuery{Since: ptr("all")}, nil)
	if err != nil || report.Totals != (Measures{Sessions: 1, UserMessages: 1, LLMCalls: 2, ToolCalls: 1, PromptTokens: 100, CompletionTokens: 20, CachedTokens: 40, LLMTimeMS: 250}) {
		t.Fatalf("report after reopen = %+v, %v", report, err)
	}
}

func TestCatalogBackfillUsesFirstRecordAndRetainsOriginalBinding(t *testing.T) {
	day := time.Date(2026, 3, 5, 5, 0, 0, 0, time.Local)
	ledger, path := openLedger(t, day)
	ctx := t.Context()
	ledger.RecordSessionCreated(ctx, CatalogSession{SessionID: "existing", ModelID: ptr("original"), Workspace: ptr("")})
	ledger.RecordSessionCreated(ctx, CatalogSession{SessionID: "existing", ModelID: ptr("replacement"), ParentSessionID: ptr("new-parent")})

	store, err := storage.NewFile(filepath.Join(t.TempDir(), "sessions"))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := store.ClaimID("from-file"); err != nil {
		t.Fatal(err)
	}
	history, err := store.OpenLog("from-file")
	if err != nil {
		t.Fatal(err)
	}
	if result, err := history.AppendBatch([]json.RawMessage{
		json.RawMessage(`{"role":"user","ts":12,"created_at":"2026-03-03T04:05:06.123Z"}`),
		json.RawMessage(`{"role":"assistant","ts":"2026-03-04T05:00:00"}`),
	}); err != nil || result != storage.Committed {
		t.Fatalf("append: %v %v", result, err)
	}
	first := func(context.Context) (json.RawMessage, error) {
		var record json.RawMessage
		err := history.Scan(func(raw json.RawMessage) bool {
			record = raw
			return false
		})
		return record, err
	}
	unexpected := func(context.Context) (json.RawMessage, error) {
		t.Error("first record was read despite an existing binding or an ID timestamp")
		return nil, nil
	}
	candidates := func(yield func(CatalogCandidate, error) bool) {
		yield(CatalogCandidate{}, errors.New("one store unavailable"))
		for _, entry := range []CatalogCandidate{
			{CatalogSession: CatalogSession{SessionID: "existing"}, FirstRecord: unexpected},
			{CatalogSession: CatalogSession{SessionID: "20260301-020304-suffix", ForkedFrom: ptr("existing")}, FirstRecord: unexpected},
			{CatalogSession: CatalogSession{SessionID: "from-file", ParentSessionID: ptr("existing")}, LastInteraction: "2026-02-28T10:00:00", FirstRecord: first},
			{CatalogSession: CatalogSession{SessionID: "archived", TemplateName: ptr("archived-template")}, LastInteraction: "2026-03-04 22:03:02-08:00"},
			{CatalogSession: CatalogSession{SessionID: "unreadable"}, LastInteraction: "2026-02-30", FirstRecord: func(context.Context) (json.RawMessage, error) { return nil, errors.New("bad history") }},
		} {
			if !yield(entry, nil) {
				return
			}
		}
	}
	for _, count := range []int{3, 0} {
		if got, err := ledger.BackfillCatalog(ctx, candidates); err != nil || got != count {
			t.Fatalf("backfill = %d, %v; want %d", got, err, count)
		}
	}
	requireRows(t, path, `SELECT session_id, created_ts, created_source, parent_session_id, forked_from, workspace, template_name, model_id
		FROM session_catalog ORDER BY session_id`, [][]any{
		{"20260301-020304-suffix", "2026-03-01T02:03:04", "id", nil, "existing", nil, nil, nil},
		{"archived", "2026-03-04T22:03:02-08:00", "meta", nil, nil, nil, "archived-template", nil},
		{"existing", "2026-03-05T05:00:00", "create", nil, nil, "", nil, "original"},
		{"from-file", "2026-03-03T04:05:06.123000+00:00", "log", "existing", nil, nil, nil, nil},
	})
	requireRows(t, path, "SELECT COUNT(*) FROM audit_user_message", [][]any{{int64(0)}})
}

func TestCatalogConcurrentBackfillCountsCommittedRows(t *testing.T) {
	ledger, _ := openLedger(t, time.Now())
	ctx := t.Context()
	var ready sync.WaitGroup
	ready.Add(2)
	candidate := CatalogCandidate{CatalogSession: CatalogSession{SessionID: "raced"}, FirstRecord: func(context.Context) (json.RawMessage, error) {
		ready.Done()
		ready.Wait()
		return json.RawMessage(`{"ts":"2026-03-01T00:00:00"}`), nil
	}}
	results := make(chan int, 2)
	for range 2 {
		go func() {
			count, err := ledger.BackfillCatalog(ctx, func(yield func(CatalogCandidate, error) bool) { yield(candidate, nil) })
			if err != nil {
				t.Error(err)
			}
			results <- count
		}()
	}
	if sum := <-results + <-results; sum != 1 {
		t.Fatalf("total inserted = %d; want 1", sum)
	}
}

func TestCatalogFailedBatchCanBeRetried(t *testing.T) {
	ledger, path := openLedger(t, time.Now())
	ctx := t.Context()
	writeSQL(t, ledger, `CREATE TRIGGER fail_catalog BEFORE INSERT ON session_catalog WHEN NEW.session_id = 'second'
		BEGIN SELECT RAISE(ABORT, 'forced'); END`)
	candidates := iter.Seq2[CatalogCandidate, error](func(yield func(CatalogCandidate, error) bool) {
		for _, id := range []string{"first", "second"} {
			if !yield(CatalogCandidate{CatalogSession: CatalogSession{SessionID: id}, LastInteraction: "2026-03-01"}, nil) {
				return
			}
		}
	})
	if count, err := ledger.BackfillCatalog(ctx, candidates); count != 0 || err == nil {
		t.Fatalf("failed batch committed %d rows: %v", count, err)
	}
	requireRows(t, path, "SELECT COUNT(*) FROM session_catalog", [][]any{{int64(0)}})
	writeSQL(t, ledger, "DROP TRIGGER fail_catalog")
	if count, err := ledger.BackfillCatalog(ctx, candidates); count != 2 || err != nil {
		t.Fatalf("retry committed %d rows: %v", count, err)
	}
}

func writeSQL(t *testing.T, ledger *Ledger, query string, args ...any) {
	t.Helper()
	ctx := t.Context()
	if err := ledger.db.WithConn(ctx, 0, func(queries *sqlite.Queries) error {
		_, err := queries.ExecContext(ctx, query, args...)
		return err
	}); err != nil {
		t.Fatal(err)
	}
}

func TestUsageDimensionsMatchPersistedFacts(t *testing.T) {
	at := time.Date(2026, 3, 4, 23, 58, 0, 0, time.Local)
	ledger, _ := openLedger(t, at.AddDate(0, 0, 1))
	ctx := t.Context()
	ledger.RecordSessionCreated(ctx, CatalogSession{SessionID: "root", Workspace: ptr("/repo"), TemplateName: ptr("default")})
	ledger.RecordSessionCreated(ctx, CatalogSession{SessionID: "child", ParentSessionID: ptr("root"), Workspace: ptr("/repo"), TemplateName: ptr("default")})
	ledger.RecordSessionCreated(ctx, CatalogSession{SessionID: "cold", ParentSessionID: ptr("root")})
	for _, item := range []struct {
		id, model string
		amount    int64
	}{{"root", "root-model", 20}, {"child", "child-model", 80}, {"child", "child-model", 100}} {
		ledger.RecordLLMCall(ctx, LLMCall{Attribution: Attribution{At: at, SessionID: ptr(item.id)}, Model: item.model, Provider: ptr("probe"), PromptTokens: item.amount})
	}
	for _, item := range []struct {
		tool    string
		success bool
	}{{"Bash", false}, {"Read", true}} {
		ledger.RecordToolCall(ctx, ToolCall{Attribution: Attribution{At: at, SessionID: ptr("child")}, Name: item.tool, Success: item.success, DurationMS: ptr(int64(2))})
	}
	ledger.RecordUserMessage(ctx, UserMessage{At: at, SessionID: "root"})
	ledger.RecordUserMessage(ctx, UserMessage{At: at, SessionID: "child", OriginSessionID: ptr("root")})
	ledger.RecordCompaction(ctx, Compaction{At: at.AddDate(0, 0, -5), SessionID: "compact-only", OriginalTokens: ptr(int64(500))})
	// Seed a prior writer's wall clock and epoch in different zones. The report
	// must follow the frozen date even when the epoch is on a different day.
	writeSQL(t, ledger, `INSERT INTO audit_llm_call (ts_ms, ts, model, prompt_tokens, duration_ms)
		VALUES (?, '2026-03-04T11:55:00', 'old-model', 7, 1.75)`, at.Add(24*time.Hour).UnixMilli())
	totals := Measures{Sessions: 2, UserMessages: 2, LLMCalls: 4, ToolCalls: 2, ToolErrors: 1, PromptTokens: 207, LLMTimeMS: 1, ToolTimeMS: 4}
	cases := []struct {
		group     GroupBy
		keys      []string
		limit     *int
		truncated bool
		measure   []Measures
	}{
		{ByDay, []string{"2026-03-04", "2026-03-05"}, nil, false, []Measures{totals, {}}},
		{ByTool, []string{"Bash", "Read"}, nil, false, []Measures{{Sessions: 1, ToolCalls: 1, ToolErrors: 1, ToolTimeMS: 2}, {Sessions: 1, ToolCalls: 1, ToolTimeMS: 2}}},
		{ByModel, []string{"probe/child-model"}, ptr(1), true, []Measures{{Sessions: 1, LLMCalls: 2, PromptTokens: 180}}},
		{ByModel, []string{"probe/child-model", "probe/root-model", "/old-model"}, nil, false, []Measures{{Sessions: 1, LLMCalls: 2, PromptTokens: 180}, {Sessions: 1, LLMCalls: 1, PromptTokens: 20}, {LLMCalls: 1, PromptTokens: 7, LLMTimeMS: 1}}},
		{ByOrigin, []string{"me", "agents"}, nil, false, []Measures{{Sessions: 1, UserMessages: 1, LLMCalls: 1, PromptTokens: 20}, {Sessions: 1, UserMessages: 1, LLMCalls: 2, ToolCalls: 2, ToolErrors: 1, PromptTokens: 180, ToolTimeMS: 4}}},
		{ByWorkspace, []string{"/repo"}, nil, false, []Measures{{Sessions: 2, UserMessages: 2, LLMCalls: 3, ToolCalls: 2, ToolErrors: 1, PromptTokens: 200, ToolTimeMS: 4}}},
		{ByAgent, []string{"default"}, nil, false, []Measures{{Sessions: 2, UserMessages: 2, LLMCalls: 3, ToolCalls: 2, ToolErrors: 1, PromptTokens: 200, ToolTimeMS: 4}}},
	}
	for _, tc := range cases {
		t.Run(string(tc.group), func(t *testing.T) {
			query := UsageQuery{GroupBy: ptr(tc.group), Since: ptr(" ALL "), Limit: tc.limit}
			report, err := ledger.Report(ctx, query, func(provider, model string) *string {
				if provider == "probe" && model == "child-model" {
					return ptr("Child display")
				}
				return nil
			})
			if err != nil || report.Totals != totals || report.Truncated != tc.truncated || len(report.Rows) != len(tc.keys) ||
				report.Range.DataSince == nil || *report.Range.DataSince != "2026-03-04" {
				t.Fatalf("report = %+v, %v", report, err)
			}
			for i, row := range report.Rows {
				if row.Key != tc.keys[i] || row.Measures != tc.measure[i] || row.ParentSessionID != nil {
					t.Errorf("row %d = %+v; want %q %+v", i, row, tc.keys[i], tc.measure[i])
				}
				if row.Key == "probe/child-model" && (row.Label == nil || *row.Label != "Child display") {
					t.Errorf("model label: %v", row.Label)
				}
			}
		})
	}
	report, err := ledger.Report(ctx, UsageQuery{GroupBy: ptr(BySession), SessionID: ptr("root"), Since: ptr("all"), Tree: true, Limit: ptr(1)}, nil)
	if err != nil || !report.Truncated || report.Totals.PromptTokens != 200 || len(report.Rows) != 2 ||
		report.Rows[0].Key != "child" || textOrEmpty(report.Rows[0].ParentSessionID) != "root" || report.Rows[1].Key != "root" {
		t.Fatalf("tree report = %+v, %v", report, err)
	}
	writeSQL(t, ledger, "UPDATE session_catalog SET parent_session_id='child' WHERE session_id='root'")
	cycled, err := ledger.Report(ctx, UsageQuery{GroupBy: ptr(BySession), SessionID: ptr("root"), Tree: true}, nil)
	if err != nil || len(cycled.Rows) != 2 || cycled.Totals.PromptTokens != 200 {
		t.Fatalf("tree cycle report = %+v, %v", cycled, err)
	}
	for _, id := range []string{"cold", "root"} {
		cold, err := ledger.Report(ctx, UsageQuery{GroupBy: ptr(BySession), Since: ptr("2026-03-05"), SessionID: ptr(id)}, nil)
		if err != nil || len(cold.Rows) != 1 || cold.Rows[0].Key != id || cold.Rows[0].Measures != (Measures{}) {
			t.Fatalf("inactive scoped anchor = %+v, %v", cold, err)
		}
	}
	for _, id := range []string{"compact-only", "never"} {
		if _, err := ledger.Report(ctx, UsageQuery{SessionID: ptr(id)}, nil); !errors.Is(err, ErrUnknownSession) {
			t.Errorf("unknown session %q error = %v", id, err)
		}
	}
}

func TestUsageDefaultsAndDegradesWithoutFalseNotFound(t *testing.T) {
	at := time.Date(2026, 3, 6, 17, 0, 0, 0, time.Local)
	ledger, _ := openLedger(t, at)
	ctx := t.Context()
	for _, query := range []UsageQuery{
		{GroupBy: ptr(GroupBy("week"))}, {Tree: true}, {Limit: ptr(0)}, {Limit: ptr(201)}, {SessionID: ptr("../other")},
		{Until: ptr("yesterday")}, {Since: ptr("2026-02-29")}, {Since: ptr("2027-01-01")},
	} {
		if _, err := ledger.Report(ctx, query, nil); !errors.Is(err, ErrInvalidUsageQuery) {
			t.Errorf("invalid query %+v: %v", query, err)
		}
	}
	report, err := ledger.Report(ctx, UsageQuery{}, nil)
	if err != nil || len(report.Rows) != 85 || report.Range.Since != "2025-12-12" || report.Range.Until != "2026-03-06" || report.Range.DataSince != nil {
		t.Fatalf("default report = %+v, %v", report.Range, err)
	}
	ledger.RecordUserMessage(ctx, UserMessage{At: at.AddDate(0, 0, 1), SessionID: "future"})
	report, err = ledger.Report(ctx, UsageQuery{Since: ptr("all")}, nil)
	if err != nil || len(report.Rows) != 1 || report.Range.Since != report.Range.Until || textOrEmpty(report.Range.DataSince) != "2026-03-07" || report.Totals.UserMessages != 0 {
		t.Fatalf("all with future data = %+v, %v", report, err)
	}
	if err := ledger.db.Close(); err != nil {
		t.Fatal(err)
	}
	var logs bytes.Buffer
	ledger.log = slog.New(slog.NewTextHandler(&logs, nil))
	var failures []string
	ledger.dbFailure = func(kind string) { failures = append(failures, kind) }
	ledger.RecordUserMessage(ctx, UserMessage{At: at, SessionID: "ignored"})
	query := UsageQuery{Since: ptr("all"), GroupBy: ptr(BySession), SessionID: ptr("unknown")}
	for _, instance := range []*Ledger{ledger, NewLedger(nil, LedgerOptions{Now: func() time.Time { return at }})} {
		report, err = instance.Report(ctx, query, nil)
		data, marshalErr := json.Marshal(report)
		const keys = `"key":"unknown","label":null,"parent_session_id":null,"sessions":0`
		if err != nil || marshalErr != nil || !strings.Contains(string(data), keys) || report.Totals != (Measures{}) || report.Range.DataSince != nil {
			t.Fatalf("degraded response = %s, %v, %v", data, err, marshalErr)
		}
	}
	if strings.Count(logs.String(), "wing.db write failed") != 1 || !reflect.DeepEqual(failures, []string{"write_failed", "usage_rollup_build_failed", "write_failed"}) {
		t.Fatalf("failure kinds %v, logs %s", failures, logs.String())
	}
}

func TestConcurrentAuditAndReport(t *testing.T) {
	at := time.Now()
	ledger, _ := openLedger(t, at)
	ctx := t.Context()
	ledger.dbFailure = func(kind string) { t.Errorf("unexpected database outcome: %s", kind) }
	ledger.RecordLLMCall(ctx, LLMCall{Attribution: Attribution{At: at, SessionID: ptr("session-0")}, Model: "probe"})

	projecting := make(chan struct{})
	projectionReleased := make(chan struct{})
	releaseProjection := sync.OnceFunc(func() { close(projectionReleased) })
	defer releaseProjection()
	type reportResult struct {
		report UsageReport
		err    error
	}
	read := make(chan reportResult, 1)
	go func() {
		report, err := ledger.Report(ctx, UsageQuery{Since: ptr("all"), GroupBy: ptr(ByModel)}, func(_, _ string) *string {
			// Model labels are resolved after the report releases its SQLite lease.
			close(projecting)
			<-projectionReleased
			return nil
		})
		read <- reportResult{report: report, err: err}
	}()
	select {
	case <-projecting:
	case result := <-read:
		t.Fatalf("report finished without reaching model projection: %+v, %v", result.report, result.err)
	}

	const sessions = 20
	for i := range sessions {
		ledger.RecordUserMessage(ctx, UserMessage{At: at, SessionID: fmt.Sprintf("session-%d", i)})
	}
	releaseProjection()
	first := <-read
	if first.err != nil || first.report.Totals.UserMessages != 0 || first.report.Totals.LLMCalls != 1 {
		t.Fatalf("report in flight should retain its prior snapshot: %+v, %v", first.report, first.err)
	}
	report, err := ledger.Report(ctx, UsageQuery{Since: ptr("all")}, nil)
	if err != nil || report.Totals.Sessions != sessions || report.Totals.UserMessages != sessions {
		t.Fatalf("report = %+v, %v", report, err)
	}
}

func TestCatalogBusyLeavesNoPartialInsert(t *testing.T) {
	ledger, path := openLedger(t, time.Now())
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	other, err := sql.Open("sqlite", "file:"+path)
	if err != nil {
		t.Fatal(err)
	}
	defer other.Close()
	conn, err := other.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if _, err := conn.ExecContext(ctx, "BEGIN IMMEDIATE"); err != nil {
		t.Fatal(err)
	}
	var failures []string
	ledger.dbFailure = func(kind string) { failures = append(failures, kind) }
	candidate := CatalogCandidate{CatalogSession: CatalogSession{SessionID: "from-disk"}, LastInteraction: "2026-03-01"}
	entries := func(yield func(CatalogCandidate, error) bool) { yield(candidate, nil) }
	if count, err := ledger.BackfillCatalog(ctx, entries); count != 0 || err == nil || !reflect.DeepEqual(failures, []string{"busy"}) {
		t.Fatalf("backfill under lock = %d, %v, recorded %v", count, err, failures)
	}
	requireRows(t, path, "SELECT COUNT(*) FROM session_catalog", [][]any{{int64(0)}})
	if _, err := conn.ExecContext(ctx, "ROLLBACK"); err != nil {
		t.Fatal(err)
	}
	if count, err := ledger.BackfillCatalog(ctx, entries); count != 1 || err != nil {
		t.Fatalf("backfill after lock = %d, %v", count, err)
	}
}
