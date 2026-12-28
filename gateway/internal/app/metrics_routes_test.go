package app

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/observability"
	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
	"github.com/lpdink/wing-agent/gateway/internal/wake"
)

func TestMetricsAndUsageRoutes(t *testing.T) {
	path := filepath.Join(t.TempDir(), "core", "config.yaml")
	gateway := &App{ctx: t.Context(), path: path, logger: slog.New(slog.DiscardHandler), version: "test"}
	gateway.setSetup(nil)
	observer := gateway.newMetrics(time.Now(), "revision", nil)
	subscriberReads := 0
	observer.eventSubscribers = func() int {
		subscriberReads++
		return 1
	}
	wire := httpapi.New(httpapi.Options{
		Policy: func() httpapi.Policy { return gateway.state.Load().policy }, Register: observer.register,
	})
	call := func(path, key string) *httptest.ResponseRecorder {
		r := httptest.NewRequest(http.MethodGet, path, nil)
		r.RemoteAddr = "127.0.0.1:9040"
		r.Header.Set("X-API-Key", key)
		w := httptest.NewRecorder()
		wire.ServeHTTP(w, r)
		return w
	}
	w := call("/metrics", "")
	if w.Code != 200 || w.Header().Get("Content-Type") != metrics.ContentType ||
		!strings.Contains(w.Body.String(), "wing_gateway_setup_mode 1\n") ||
		!strings.Contains(w.Body.String(), "wing_event_bus_subscribers 1\n") || subscriberReads != 1 {
		t.Fatalf("setup scrape returned %d: %s", w.Code, w.Body)
	}
	if got := call("/api/usage", ""); got.Code != 503 {
		t.Fatalf("setup usage returned %d: %s", got.Code, got.Body)
	}
	cfg := metricsTestConfig(t, path, `,"gateway":{"auth":{"enabled":true,"keys":[{"key":"admin"},{"key":"tool","role":"tool_runtime"}]}}`)
	gateway.state.Store(&state{config: cfg, policy: httpapi.Policy{AuthEnabled: true, Keys: []httpapi.APIKey{
		{Key: "admin"}, {Key: "tool", Role: httpapi.RoleToolRuntime},
	}}})
	for _, item := range []struct {
		path, key string
		status    int
	}{
		{"/metrics", "", 401}, {"/metrics", "tool", 403}, {"/metrics", "admin", 200},
		{"/api/usage?tree=no&limit=10&limit=2", "admin", 200},
		{"/api/usage?tree=t", "admin", 400}, {"/api/usage?tree=bogus", "admin", 422},
		{"/api/usage?limit=0", "admin", 422}, {"/api/usage?limit=201", "admin", 422},
		{"/api/usage?limit=%2B1_0.000", "admin", 200}, {"/api/usage?limit=1.0_0", "admin", 422},
		{"/api/usage?limit=200.000000000000000000001", "admin", 422},
		{"/api/usage?group_by=", "admin", 400}, {"/api/usage?since=", "admin", 400},
	} {
		if got := call(item.path, item.key); got.Code != item.status {
			t.Errorf("%s with key %q returned %d: %s", item.path, item.key, got.Code, got.Body)
		}
	}
	for _, item := range []struct {
		query  string
		status int
		detail string
	}{
		{"limit=1;2", 422, "Input should be a valid integer, unable to parse string as an integer"},
		{"limit=1%3B2", 422, "Input should be a valid integer, unable to parse string as an integer"},
		{"limit=%GG", 422, "Input should be a valid integer, unable to parse string as an integer"},
		{"tree=broken&limit=0", 422, "Input should be a valid boolean, unable to interpret input; Input should be greater than or equal to 1"},
		{"group_by=bad;tree=false", 400, "bad;tree=false"},
	} {
		response := call("/api/usage?"+item.query, "admin")
		var body httpapi.Error
		err := json.Unmarshal(response.Body.Bytes(), &body)
		if response.Code != item.status || err != nil || !strings.Contains(body.Detail, item.detail) {
			t.Errorf("query %q returned %d: %s (%v)", item.query, response.Code, response.Body, err)
		}
	}
	cfg = metricsTestConfig(t, path, `,"gateway":{"metrics":{"enabled":false}}`)
	gateway.state.Store(&state{config: cfg})
	if got := call("/metrics", ""); got.Code != 404 || !strings.Contains(got.Body.String(), `"not_found"`) {
		t.Fatalf("disabled scrape returned %d: %s", got.Code, got.Body)
	}
}

func metricsTestConfig(t *testing.T, path, extra string) *settings.Config {
	t.Helper()
	var document map[string]any
	if err := json.Unmarshal([]byte(validDocument+extra+`}`), &document); err != nil {
		t.Fatal(err)
	}
	result, err := settings.NewStore(path).Save(document, nil)
	if err != nil || !result.OK {
		t.Fatalf("save config: %+v, %v", result, err)
	}
	return result.Config
}

func TestMetricsEventAuditPrecedesScrapeAndUsage(t *testing.T) {
	core := t.TempDir()
	db, err := sqlite.Open(t.Context(), filepath.Join(core, "wing.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	path := filepath.Join(core, "config.yaml")
	gateway := &App{ctx: t.Context(), path: path, logger: slog.New(slog.NewTextHandler(io.Discard, nil)), db: db}
	gateway.state.Store(&state{config: metricsTestConfig(t, path, "")})
	observer := gateway.newMetrics(time.Now(), "", nil)
	t.Cleanup(func() { _ = observer.close(context.Background()) })
	publish := func(kind string, data any) {
		observer.onEvent(session.Event{Type: kind, SessionID: "session-a", RequestID: "request-a", Data: data})
	}
	publish("user_message_accepted", map[string]any{"sender": "user"})
	publish("user_message_accepted", map[string]any{"sender": "agent", "origin_session_id": "parent-a"})
	publish("ask_settled", session.Answer{State: "cancelled", Input: &session.Input{
		Sender: conversation.SenderAgent, OriginSessionID: "caller", ToolCallID: "directed-reply",
	}})
	publish("ask_settled", session.Answer{State: "expired"})
	observer.observeTerminalReaped("idle")
	observer.wakeMetrics = func() wake.Metrics { return wake.Metrics{CyclesRejected: 2} }
	publish("llm_call_metrics", map[string]any{"provider": "demo", "model": "demo", "prompt_tokens": int64(1 << 53), "completion_tokens": 7})
	publish("llm_call_metrics", map[string]any{"provider": "demo", "model": "retired", "prompt_tokens": 3})
	publish("tool_call_result", map[string]any{"tool_name": "Bash", "tool_success": true, "duration_ms": 0})
	publish("tool_call_result", map[string]any{"tool_name": "Bash"})
	publish("turn_result", session.Result{Rounds: 2})
	observer.onEvent(session.Event{Type: "compact_done", SessionID: "session-a", Data: map[string]any{
		"original_tokens": json.Number("1" + strings.Repeat("0", 309)), "compressed_tokens": 7,
	}})

	wire := httpapi.New(httpapi.Options{Register: observer.register})
	out := httptest.NewRecorder()
	wire.ServeHTTP(out, httptest.NewRequest(http.MethodGet, "/api/usage?group_by=session", nil))
	var report observability.UsageReport
	if err := json.Unmarshal(out.Body.Bytes(), &report); out.Code != 200 || err != nil {
		t.Fatalf("usage returned %d: %s (%v)", out.Code, out.Body, err)
	}
	if got, want := report.Totals, (observability.Measures{Sessions: 1, UserMessages: 2, HumanMessages: 1, LLMCalls: 2, ToolCalls: 1, PromptTokens: (1 << 53) + 3, CompletionTokens: 7}); got != want {
		t.Fatalf("totals = %+v, want %+v", got, want)
	}
	err = db.WithConn(t.Context(), sqlite.DiagnosticBusyTimeout, func(queries *sqlite.Queries) error {
		var original sql.NullInt64
		var compressed int64
		if err := queries.QueryRowContext(t.Context(), "SELECT original_tokens, compressed_tokens FROM audit_compaction").Scan(&original, &compressed); err != nil {
			return err
		}
		if original.Valid || compressed != 7 {
			t.Errorf("compaction audit tokens = (%+v, %d), want (NULL, 7)", original, compressed)
		}
		var directed, auditMessages int
		if err := queries.QueryRowContext(t.Context(), `SELECT count(*) FROM audit_user_message
			WHERE tool_call_id = 'directed-reply' AND sender_kind = 'agent' AND origin_session_id = 'caller'`).Scan(&directed); err != nil {
			return err
		}
		if err := queries.QueryRowContext(t.Context(), `SELECT count(*) FROM audit_user_message`).Scan(&auditMessages); err != nil {
			return err
		}
		if directed != 1 || auditMessages != 3 {
			t.Errorf("audit directed replies %d, total rows %d", directed, auditMessages)
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	out = httptest.NewRecorder()
	wire.ServeHTTP(out, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	for _, row := range []string{
		`wing_llm_tokens_total{provider="demo",model="demo",kind="prompt"} 9007199254740992`,
		`wing_llm_calls_total{provider="demo",model="other"} 1`,
		`wing_tool_calls_total{tool="Bash",outcome="not_executed"} 1`,
		`wing_tool_calls_total{tool="Bash",outcome="ok"} 1`,
		`wing_event_bus_events_total{type="turn_result"} 1`,
		`wing_user_messages_total 2`,
		`wing_wake_cycles_rejected_total 2`,
		`wing_terminals_reaped_total{reason="idle"} 1`,
	} {
		if !strings.Contains(out.Body.String(), "\n"+row+"\n") {
			t.Errorf("missing %s", row)
		}
	}
}

func TestMetricsRecordBackgroundJobCompletion(t *testing.T) {
	gateway := &App{ctx: t.Context(), logger: slog.New(slog.DiscardHandler)}
	observer := gateway.newMetrics(time.Now(), "", nil)
	const job = "session-eviction"
	started := time.Now().Add(-time.Second)
	observer.observeBackgroundJob(t.Context(), job, started, nil)
	first := backgroundSuccessSample(observer.registry.Render(metrics.Sources{}))
	if first == "" {
		t.Fatal("successful job did not publish its completion time")
	}
	observer.observeBackgroundJob(t.Context(), job, started, errors.New("scan failed"))
	canceled, cancel := context.WithCancel(t.Context())
	cancel()
	observer.observeBackgroundJob(canceled, job, started, nil)
	scrape := observer.registry.Render(metrics.Sources{})
	if got := backgroundSuccessSample(scrape); got != first {
		t.Errorf("unsuccessful runs replaced completion reading %q with %q", first, got)
	}
	if !strings.Contains(scrape, `wing_background_job_failures_total{job="session-eviction"} 1`+"\n") ||
		!strings.Contains(scrape, `wing_background_job_duration_seconds{job="session-eviction"} `) {
		t.Errorf("job duration or failure count missing: %s", scrape)
	}
}

func backgroundSuccessSample(scrape string) string {
	const prefix = `wing_background_job_last_success_timestamp_seconds{job="session-eviction"} `
	for line := range strings.SplitSeq(scrape, "\n") {
		if value, ok := strings.CutPrefix(line, prefix); ok {
			return value
		}
	}
	return ""
}

func TestDatabaseMaintenanceResumesAnInterruptedTruncate(t *testing.T) {
	ctx := t.Context()
	core := t.TempDir()
	path := filepath.Join(core, "wing.db")
	db, err := sqlite.Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	gateway := &App{ctx: ctx, path: filepath.Join(core, "config.yaml"), db: db, logger: slog.New(slog.DiscardHandler)}
	observer := gateway.newMetrics(time.Now(), "", nil)
	defer observer.close(context.Background())
	observer.ledger.RecordUserMessage(ctx, observability.UserMessage{SessionID: "saved", At: time.Now()})
	if _, err := observer.ledger.Report(ctx, observability.UsageQuery{}, nil); err != nil {
		t.Fatal(err)
	}
	observer.rebuildUsageRollup(ctx)
	observer.reclaimDatabase(ctx)
	if err := db.WithConn(ctx, 0, func(q *sqlite.Queries) error {
		_, err := q.ExecContext(ctx, `CREATE TABLE bloat (x BLOB);
			BEGIN;
			WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<70)
			INSERT INTO bloat SELECT zeroblob(1048576) FROM n;
			COMMIT; DROP TABLE bloat;
			PRAGMA wal_checkpoint(TRUNCATE);`)
		return err
	}); err != nil {
		t.Fatal(err)
	}
	peer, err := sql.Open("sqlite", path)
	if err != nil {
		t.Fatal(err)
	}
	defer peer.Close()
	reader, err := peer.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Rollback()
	var id string
	if err := reader.QueryRowContext(ctx, "SELECT session_id FROM audit_user_message").Scan(&id); err != nil || id != "saved" {
		t.Fatalf("held snapshot session %q: %v", id, err)
	}
	observer.reclaimDatabase(ctx)
	body := observer.registry.Render(metrics.Sources{})
	for _, sample := range []string{
		`wing_errors_total{component="db",kind="busy"} 1`,
		`wing_background_job_failures_total{job="db-reclaim"} 1`,
		`wing_background_job_last_success_timestamp_seconds{job="usage-rollup"}`,
	} {
		if !strings.Contains(body, sample) {
			t.Errorf("missing %s", sample)
		}
	}
	if err := reader.Rollback(); err != nil {
		t.Fatal(err)
	}
	result, err := db.ReclaimFreePages(ctx)
	if err != nil || result == nil || result.BytesBefore < 70<<20 || result.BytesAfter >= 1<<20 || result.FreePagesBefore != 0 {
		t.Fatalf("checkpoint-only reclaim: %+v, %v", result, err)
	}
	result, err = db.ReclaimFreePages(ctx)
	if err != nil || result != nil {
		t.Fatalf("repeat reclaim: %+v, %v", result, err)
	}
	report, err := observer.ledger.Report(ctx, observability.UsageQuery{}, nil)
	if err != nil || report.Totals.UserMessages != 1 {
		t.Fatalf("usage after reclaim: %+v, %v", report.Totals, err)
	}
}

func TestRegisteredArchiveMethodsAndRouteMetrics(t *testing.T) {
	home := t.TempDir()
	metricsTestConfig(t, filepath.Join(home, "core", "config.yaml"), "")
	gateway, err := New(t.Context(), Options{WingHome: home, LogOutput: io.Discard})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := gateway.Shutdown(t.Context()); err != nil {
			t.Error(err)
		}
	}()
	call := func(method, path string) *httptest.ResponseRecorder {
		w := httptest.NewRecorder()
		gateway.wire.ServeHTTP(w, httptest.NewRequest(method, path, nil))
		return w
	}
	const path = "/api/session/archive"
	if w := call("GET", path); w.Code != 200 || w.Body.String() != `{"sessions":[]}` {
		t.Errorf("archive listing: %d %s", w.Code, w.Body)
	}
	if w := call("POST", path); w.Code != 422 {
		t.Errorf("missing archive body: %d %s", w.Code, w.Body)
	}
	if w := call("PUT", path); w.Code != 405 || w.Header().Get("Allow") != "POST, GET" {
		t.Errorf("archive methods: %d %v", w.Code, w.Header())
	}
	if w := call("POST", path+"/?q=1"); w.Code != 307 || w.Header().Get("Location") != path+"?q=1" {
		t.Errorf("archive redirect: %d %v", w.Code, w.Header())
	}
	scrape := call("GET", "/metrics").Body.String()
	for _, sample := range []string{
		`wing_http_requests_total{method="GET",route="/api/session/archive",status="200"} 1`,
		`wing_http_requests_total{method="POST",route="/api/session/archive",status="422"} 1`,
		`wing_http_requests_total{method="PUT",route="/api/session/archive",status="405"} 1`,
		`wing_http_requests_total{method="POST",route="unmatched",status="307"} 1`,
	} {
		if !strings.Contains(scrape, sample+"\n") {
			t.Errorf("missing %s", sample)
		}
	}
}

func TestCompactFailureDiagnosticsExcludeProviderPayloads(t *testing.T) {
	const marker = "private-provider-marker"
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("X-Request-Id", marker)
		_, _ = io.WriteString(w, `{"choices":null,"error":{"message":"`+marker+`"}}`)
	}))
	defer upstream.Close()
	h := startCoverageGateway(t, upstream.URL, provider.OpenAI, nil)
	id := h.create(t, "empty-summary", coverageFields{})
	h.json(t, "POST", "/api/session/compact", coverageFields{"session_id": id}, "", http.StatusBadRequest)
	text := h.dailyLog(t)
	if strings.Count(text, "Model call failed") != 1 || !strings.Contains(text, `"class"="invalid_generation"`) ||
		strings.Contains(text, marker) || strings.Contains(text, upstream.URL) {
		t.Fatal("missing, repeated or unsafe compact failure diagnostic")
	}
}

func (h coverageGateway) dailyLog(t *testing.T) string {
	t.Helper()
	paths, err := filepath.Glob(filepath.Join(filepath.Dir(h.app.path), "logs", "wing_*.log"))
	if err != nil {
		t.Fatal(err)
	}
	var logs strings.Builder
	for _, path := range paths {
		data, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		logs.Write(data)
	}
	return logs.String()
}

func TestAnthropicDropDiagnosticIsBoundedAndPrivate(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("request-id", "PRIVATE-HEADER")
		w.Header().Set("Content-Type", "text/event-stream")
		for i := range 2 {
			fmt.Fprintf(w, "data: "+`{"type":"content_block_start","index":%d,"content_block":{"type":"tool_use","name":"PRIVATE-QUESTION"}}`+"\n\n", i)
		}
		fmt.Fprint(w, "data: "+`{"type":"message_stop"}`+"\n\n")
	}))
	defer upstream.Close()
	h := startCoverageGateway(t, upstream.URL, provider.Anthropic, nil)
	id := h.create(t, "malformed", coverageFields{})
	h.json(t, "POST", "/api/session/aside", coverageMessage(id, "side", "PRIVATE-QUESTION"), "", 500)
	text := h.dailyLog(t)
	if strings.Contains(text, "PRIVATE-") || strings.Count(text, "dropping tool_use block without an id") != 1 || strings.Count(text, "Model call failed") != 1 {
		t.Fatalf("unexpected diagnostics:\n%s", text)
	}
}

func TestCompactDeadlineDuringProviderBackoff(t *testing.T) {
	for _, timeout := range []bool{true, false} {
		t.Run(fmt.Sprintf("timeout=%t", timeout), func(t *testing.T) {
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				http.Error(w, "busy", http.StatusServiceUnavailable)
			}))
			defer upstream.Close()
			h := startCoverageGateway(t, upstream.URL, provider.OpenAI, nil)
			id := h.create(t, "slow", coverageFields{})
			ctx, cancel := context.WithTimeout(t.Context(), time.Second)
			defer cancel()
			req := httptest.NewRequestWithContext(ctx, "POST", "/api/session/compact", strings.NewReader(`{"session_id":"`+id+`"}`))
			req.Header.Set("Content-Type", "application/json")
			req.RemoteAddr = "127.0.0.1:9999"
			response := httptest.NewRecorder()
			done := make(chan struct{})
			go func() { defer close(done); h.app.wire.ServeHTTP(response, req) }()
			deadline := time.Now().Add(5 * time.Second)
			for !strings.Contains(h.dailyLog(t), "Model call retry") {
				if time.Now().After(deadline) {
					t.Fatal("no retry observed")
				}
				time.Sleep(10 * time.Millisecond)
			}
			status, failures := 504, 1
			if !timeout {
				cancel()
				status, failures = 409, 0
			}
			<-done
			if response.Code != status {
				t.Fatalf("response=%d %s", response.Code, response.Body.String())
			}
			for !strings.Contains(string(h.request(t, "GET", "/metrics", nil, "", "", 200)), `wing_compactions_total{mode="manual",outcome="cancelled"} 1`) {
				if time.Now().After(deadline) {
					t.Fatal("compact not settled")
				}
				time.Sleep(10 * time.Millisecond)
			}
			text := h.dailyLog(t)
			if strings.Count(text, "Model call retry") != 1 || strings.Count(text, "Model call failed") != failures {
				t.Fatalf("wrong failure count:\n%s", text)
			}
			for line := range strings.SplitSeq(text, "\n") {
				if !strings.Contains(line, "Model call failed") {
					continue
				}
				if !strings.Contains(line, `"class"="compact_timeout"`) || strings.Contains(line, `"status"=`) ||
					!strings.Contains(line, `"operation"="compact"`) || !strings.Contains(line, "[slow]") {
					t.Fatal(line)
				}
			}
		})
	}
}
