package metrics

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"
)

func requireLines(t *testing.T, body string, lines ...string) {
	t.Helper()
	if !strings.HasSuffix(body, "\n") {
		t.Fatal("scrape lacks its terminal newline")
	}
	got := make(map[string]bool)
	for line := range strings.SplitSeq(body, "\n") {
		got[line] = true
	}
	for _, line := range lines {
		if !got[line] {
			t.Errorf("sample missing: %s", line)
		}
	}
}

func TestMetricsUsesBoundedLabelsAndExactTokenAccumulation(t *testing.T) {
	var declared = "known"
	r := New(Options{Identity: func(provider, model string) (string, string) {
		if provider != "probe" {
			return "other", "other"
		}
		if model != declared {
			return "probe", "other"
		}
		return provider, model
	}})
	ctx := t.Context()
	for _, prompt := range []int64{1 << 53, 1, 1, 1, 1, 1<<53 + 1, -1} {
		r.RecordLLMUsage(ctx, LLMUsage{Provider: "probe", Model: "known", PromptTokens: prompt, CompletionTokens: 7,
			Duration: 500 * time.Millisecond, FirstChunk: 200 * time.Millisecond})
		r.RecordCompactionTokens(ctx, "manual", json.Number(strconv.FormatInt(prompt, 10)), "7")
	}
	declared = "current"
	expected := int64(100)
	r.RecordLLMUsage(ctx, LLMUsage{Provider: "probe", Model: "known", PromptTokens: 23, Cached: 11, FirstChunk: time.Second,
		CacheVerdict: "hit", CacheExpected: &expected})
	r.RecordLLMUsage(ctx, LLMUsage{Provider: "not-configured", Model: "caller data", PromptTokens: 3})
	r.RecordLLMFinished("tool_calls")
	r.RecordLLMFinished("arbitrary provider reason")
	r.RecordLLMFailure("transport", "stream_idle", false)
	r.RecordLLMFailure("transport", "stream_idle", true)
	r.RecordLLMFailure("generation", "stream_idle", true)
	r.RecordLLMFailure("generation", "invalid_generation", true)
	r.RecordLLMFailure("caller-stage", "unexpected", true)
	r.RecordTool("external tool", false, nil)
	toolDuration := 200 * time.Millisecond
	r.RecordTool("Bash", true, &toolDuration)
	r.RecordTool("Read", false, &toolDuration)
	r.RecordTurn("success", 3, &toolDuration)
	r.RecordTurn("unsupported", 10, nil)
	r.RecordCompaction("auto", "applied")
	r.RecordCompaction("auto", "cancelled")
	r.RecordEvent("turn_result", 100*time.Microsecond)
	r.RecordEvent("arbitrary event", time.Millisecond)
	r.RecordError("ws", "invalid_frame")
	r.RecordError("ws", "invalid_frame")
	r.RecordError("ws", "arbitrary request")
	r.RecordError("wake", "dispatch_failed")
	sources := Sources{Wake: func() WakeReadout {
		return WakeReadout{Timer: WakeDeliveryReadout{Failed: 1}, Session: WakeDeliveryReadout{Delivered: 3}, Held: 1, DispatchFailed: 2, WriteLost: 4}
	}}
	_ = r.Render(sources)
	body := r.Render(sources)
	requireLines(t, body,
		`# TYPE wing_llm_calls_total counter`,
		`wing_llm_calls_total{provider="probe",model="known"} 7`,
		`wing_llm_tokens_total{provider="probe",model="known",kind="prompt"} 9007199254740996`,
		`wing_llm_tokens_total{provider="probe",model="known",kind="completion"} 49`,
		`wing_compaction_tokens_total{mode="manual",kind="prompt"} 9007199254740996`,
		`wing_compaction_tokens_total{mode="manual",kind="completion"} 49`,
		`wing_llm_calls_total{provider="probe",model="other"} 1`,
		`wing_llm_calls_total{provider="other",model="other"} 1`,
		`wing_llm_first_chunk_seconds_bucket{provider="probe",model="known",le="0.2"} 7`,
		`wing_llm_duration_seconds_bucket{provider="probe",model="known",le="0.1"} 0`,
		`wing_llm_duration_seconds_bucket{provider="probe",model="known",le="0.5"} 7`,
		`wing_llm_duration_seconds_bucket{provider="probe",model="known",le="+Inf"} 7`,
		`wing_llm_duration_seconds_sum{provider="probe",model="known"} 3.5`,
		`wing_llm_duration_seconds_count{provider="probe",model="known"} 7`,
		`wing_llm_first_chunk_seconds_count{provider="probe",model="other"} 1`,
		`wing_llm_stop_reasons_total{reason="tool_calls"} 1`,
		`wing_llm_stop_reasons_total{reason="other"} 1`,
		`wing_llm_retries_total{stage="transport"} 1`,
		`wing_llm_errors_total{class="stream_idle"} 1`,
		`wing_llm_errors_total{class="invalid_generation"} 1`,
		`wing_cache_verdicts_total{verdict="hit"} 1`,
		`wing_llm_cache_expected_tokens_total 100`,
		`wing_llm_tokens_total{provider="probe",model="other",kind="cached"} 11`,
		`wing_tool_calls_total{tool="other",outcome="not_executed"} 1`,
		`wing_tool_calls_total{tool="Bash",outcome="ok"} 1`,
		`wing_tool_calls_total{tool="Read",outcome="error"} 1`,
		`wing_tool_duration_seconds_count{tool="Bash"} 1`,
		`wing_turns_total{subtype="success"} 1`,
		`wing_turn_duration_seconds_count 1`,
		`wing_llm_rounds_per_turn_sum 3`,
		`wing_compactions_total{mode="auto",outcome="applied"} 1`,
		`wing_compactions_total{mode="auto",outcome="cancelled"} 1`,
		`wing_event_bus_events_total{type="turn_result"} 1`,
		`wing_event_bus_events_total{type="other"} 1`,
		`wing_event_bus_fanout_seconds_count 2`,
		`wing_errors_total{component="ws",kind="invalid_frame"} 2`,
		`wing_wake_deliveries_total{kind="timer",outcome="failed"} 1`,
		`wing_wake_held_total 1`,
		`wing_wake_deliveries_total{kind="session",outcome="delivered"} 3`,
		`wing_errors_total{component="wake",kind="dispatch_failed"} 2`,
		`wing_errors_total{component="wake",kind="write_lost"} 4`,
	)
	if count := strings.Count(body, "\n"+`wing_errors_total{component="wake",kind="dispatch_failed"} `); count != 1 {
		t.Errorf("wake dispatch failure appeared %d times", count)
	}
	for _, invalid := range []string{`wing_event_bus_subscriber_errors_total`, `tool="external tool"`, `model="caller data"`, `class="unexpected"`, `kind="arbitrary request"`,
		`wing_llm_duration_seconds_count{provider="probe",model="other"}`, `wing_tool_duration_seconds_count{tool="other"}`, `kind="prompt"} 0`, `wing_errors_total{component="wake",kind="dispatch_failed"} 1`} {
		if strings.Contains(body, invalid) {
			t.Error("unexpected sample:", invalid)
		}
	}
}

func TestEscapeText(t *testing.T) {
	const plain = "Go scheduler delay samples at or above the threshold in seconds"
	var got string
	if n := testing.AllocsPerRun(10, func() { got = escapeText(plain) }); n != 0 || got != plain {
		t.Errorf("plain HELP text = %q, allocations per call = %g", got, n)
	}
	if got := escapeText("\\n\n\\\n\"中文"); got != `\\n\n\\\n"中文` {
		t.Errorf("escaped HELP text = %q", got)
	}
}

func TestMetricsEscapesAndCapsFamilies(t *testing.T) {
	r := New(Options{Version: "v\n\"\\one", Commit: "commit"})
	for i := range MaxSeriesPerFamily + 4 {
		r.Add(LLMCalls, 1, "probe", fmt.Sprint(i))
	}
	r.Add(LLMCalls, 1, "probe", "0")
	r.Add(LLMCalls, 1, "\xff", "invalid")
	body := r.Render(Sources{})
	requireLines(t, body,
		`wing_build_info{version="v\n\"\\one",commit="commit"} 1`,
		`wing_metrics_series_dropped_total{family="wing_llm_calls_total"} 4`,
		`wing_llm_calls_total{provider="probe",model="0"} 2`,
	)
	if count := strings.Count(body, "\nwing_llm_calls_total{"); count != MaxSeriesPerFamily {
		t.Errorf("series = %d", count)
	}
	if strings.Contains(body, `model="invalid"`) || strings.Contains(body, `model="512"`) {
		t.Error("invalid or dropped samples escaped the registry")
	}
}

func TestScrapeSnapshotsAndHTTPFiltering(t *testing.T) {
	home := t.TempDir()
	path := defaultDBPath(home)
	if err := os.MkdirAll(path, 0o700); err != nil {
		t.Fatal(err)
	}
	r := New(Options{Home: home, StartedAt: time.Now().Add(-time.Minute)})
	r.maxLag = 500 * time.Millisecond
	r.RecordHTTP("GET", "/metrics", "/metrics", 200, time.Second)
	r.RecordHTTP("GET", "/api/health", "/api/health", 200, time.Second)
	r.RecordHTTP("GET", "/api/session/who", "/api/session/{id}", 200, 5*time.Millisecond)
	r.RecordHTTP("UNREGISTERED", "/arbitrary", "", 405, time.Millisecond)
	calls := 0
	first := r.Render(Sources{
		SetupMode: true,
		Sessions:  func() (SessionReadout, error) { t.Error("sessions read during setup"); return SessionReadout{}, nil },
		WebSockets: func() (WebSocketReadout, error) {
			calls++
			return WebSocketReadout{}, errors.New("snapshot disappeared")
		},
		Providers: func() (map[string]int, error) { return map[string]int{"probe": 1}, nil },
	})
	if calls != 1 {
		t.Errorf("backlog read %d times", calls)
	}
	requireLines(t, first,
		`wing_gateway_setup_mode 1`, `wing_db_ready 0`, `wing_provider_inflight{provider="probe"} 1`,
		`wing_event_loop_lag_max_seconds 0.5`,
		`wing_http_requests_total{method="GET",route="/api/health",status="200"} 1`,
		`wing_http_requests_total{method="other",route="unmatched",status="405"} 1`,
		`wing_http_request_duration_seconds_bucket{route="/api/session/{id}",le="0.005"} 1`,
		`wing_metrics_collector_errors_total{collector="wing_ws_send_backlog_bytes"} 1`,
		`wing_metrics_collector_errors_total{collector="wing_ws_send_backlog_max_bytes"} 1`,
	)
	for _, absent := range []string{"\nwing_sessions_live{", "\nwing_asks_open ", "\nwing_db_size_bytes ", "\nwing_metrics_scrape_duration_seconds ",
		`route="/metrics"`, `route="/api/session/who"`, `wing_http_request_duration_seconds_count{route="/api/health"}`} {
		if strings.Contains(first, absent) {
			t.Errorf("unexpected sample: %s", absent)
		}
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	for name, contents := range map[string]string{path: "main", path + "-wal": "written"} {
		if err := os.WriteFile(name, []byte(contents), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	second := r.Render(Sources{
		DBReady: true, WebSockets: func() (WebSocketReadout, error) {
			return WebSocketReadout{Clients: 2, BacklogBytes: 5, MaxBacklogBytes: 4}, nil
		},
		Sessions:    func() (SessionReadout, error) { return SessionReadout{Idle: 1, Working: 2, AsksOpen: 3}, nil },
		Subscribers: func() (int, error) { return 4, nil },
		Providers:   func() (map[string]int, error) { return map[string]int{"probe": 0}, nil },
	})
	requireLines(t, second,
		`wing_gateway_setup_mode 0`, `wing_db_ready 1`, `wing_db_size_bytes 11`, `wing_gateway_ws_clients 2`,
		`wing_sessions_live{status="idle"} 1`, `wing_sessions_live{status="working"} 2`, `wing_sessions_live{status="waiting"} 0`,
		`wing_asks_open 3`, `wing_event_bus_subscribers 4`, `wing_provider_inflight{provider="probe"} 0`,
		`wing_ws_send_backlog_bytes 5`, `wing_ws_send_backlog_max_bytes 4`, `wing_event_loop_lag_max_seconds 0`,
	)
	for _, name := range []Metric{ScrapeDuration, ProcessOpenFDs, ProcessCPU, ProcessPeakRSS, ProcessThreads, HostMemoryTotal, HomeDiskTotal} {
		if !strings.Contains(second, "\n"+string(name)+" ") {
			t.Error("missing live readout:", name)
		}
	}
	if !strings.Contains(second, `wing_host_loadavg{period="1m"}`) {
		t.Error("missing host load average")
	}
}

func TestConcurrentUpdatesAndScrapes(t *testing.T) {
	r := New(Options{})
	var work sync.WaitGroup
	for range 8 {
		work.Go(func() {
			for range 25 {
				r.RecordTool("Bash", false, nil)
				r.RecordError("ws", "invalid_frame")
				r.Render(Sources{})
			}
		})
	}
	work.Wait()
	requireLines(t, r.Render(Sources{}),
		`wing_tool_calls_total{tool="Bash",outcome="not_executed"} 200`,
		`wing_errors_total{component="ws",kind="invalid_frame"} 200`,
	)
	independent := New(Options{}).Render(Sources{})
	if strings.Contains(independent, "\nwing_tool_calls_total{") {
		t.Error("a new registry inherited old samples")
	}
}

func TestProviderCollectorsRecoverAndDropOverflow(t *testing.T) {
	r := New(Options{})
	failed := r.Render(Sources{Providers: func() (map[string]int, error) {
		return map[string]int{"valid": 1, "\xff": 2}, nil
	}})
	requireLines(t, failed, `wing_metrics_collector_errors_total{collector="wing_provider_inflight"} 1`)
	if strings.Contains(failed, "\nwing_provider_inflight{") {
		t.Error("failed collector exposed a partial scrape")
	}
	values := make(map[string]int)
	for i := range MaxSeriesPerFamily + 2 {
		values[fmt.Sprintf("provider-%03d", i)] = i
	}
	body := r.Render(Sources{Providers: func() (map[string]int, error) { return values, nil }})
	requireLines(t, body,
		`wing_metrics_series_dropped_total{family="wing_provider_inflight"} 2`,
		`wing_provider_inflight{provider="provider-000"} 0`,
		`wing_provider_inflight{provider="provider-511"} 511`,
	)
	if count := strings.Count(body, "\nwing_provider_inflight{"); count != MaxSeriesPerFamily {
		t.Errorf("provider series = %d", count)
	}
}
