package app

import (
	"context"
	"encoding/json"
	"net/http"
	"reflect"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

func TestCoverageRequestIDsAcrossTransportsAndAgentReplacement(t *testing.T) {
	upstream, requests := coverageProvider(t, provider.OpenAI, false)
	preparing, release := make(chan struct{}), make(chan struct{})
	announcePreparing := sync.OnceFunc(func() { close(preparing) })
	services := coverageSessionServices(func(_ Dependencies, opts *session.Options) {
		run := opts.Run
		opts.Run = func(ctx context.Context, active *session.Turn) session.Result {
			if active.RequestID == "prepare_"+strings.Repeat("a", 56) && active.SessionID() == "id-coverage" {
				announcePreparing()
				select {
				case <-release:
				case <-ctx.Done():
					return session.Result{Err: ctx.Err()}
				}
			}
			return run(ctx, active)
		}
	})
	h := startCoverageGateway(t, upstream, provider.OpenAI, services)
	id := h.create(t, "id-coverage", coverageFields{})
	listener, sender := h.socket(t, "id-listener"), h.socket(t, "id-sender")
	h.subscribe(t, listener, id)
	postError := func(msg coverageFields) coverageFields {
		return h.json(t, http.MethodPost, "/api/session/send", msg, "", http.StatusBadRequest)
	}
	missing := coverageMessage("id-missing", "", "reject me")
	response := h.json(t, http.MethodPost, "/api/session/send", missing, "", http.StatusNotFound)
	if response["error"] != "not_found" || response["detail"] != "session not found" {
		t.Fatalf("HTTP must resolve the session before rejecting the request ID: %+v", response)
	}
	sender.send(t, missing)
	frame := sender.expect(t, "error")
	generated, _ := frame["request_id"].(string)
	if frame["status_code"] != float64(http.StatusBadRequest) || frame["session_id"] != nil ||
		generated == "" || !strings.HasPrefix(frame["message"].(string), "request_id must be") {
		t.Fatalf("WS must reject the request ID before associating it with the session: %+v", frame)
	}
	for _, invalid := range []string{"", "non/ascii", "带空格", "with space", strings.Repeat("a", 65)} {
		msg := coverageMessage(id, invalid, "reject me")
		if frame := postError(msg); !strings.HasPrefix(frame["detail"].(string), "request_id must be") {
			t.Fatalf("HTTP invalid request ID: %+v", frame)
		}
		sender.send(t, msg)
		frame := sender.expect(t, "error")
		if frame["request_id"] == invalid || !strings.HasPrefix(frame["message"].(string), "request_id must be") || frame["status_code"] != float64(400) {
			t.Fatalf("WS invalid request ID: %+v", frame)
		}
	}
	const duplicate = "request_id already used in this session"
	rejectDuplicate := func(request string) {
		t.Helper()
		msg := coverageMessage(id, request, "duplicate input")
		response := postError(msg)
		if response["error"] != "bad_request" || response["detail"] != duplicate {
			t.Fatalf("HTTP duplicate: %+v", response)
		}
		sender.send(t, msg)
		frame := sender.expect(t, "error")
		if frame["status_code"] != float64(http.StatusBadRequest) || frame["error_code"] != nil ||
			frame["request_id"] != request || frame["session_id"] != id || frame["message"] != duplicate {
			t.Fatalf("WS duplicate correlation for %q: %+v", request, frame)
		}
	}
	preparingID := "prepare_" + strings.Repeat("a", 56)
	if response := h.post(t, "send", coverageMessage(id, preparingID, "first")); response["request_id"] != preparingID {
		t.Fatalf("HTTP send receipt: %+v", response)
	}
	coverageReceive(t, preparing)
	rejectDuplicate(preparingID)
	sender.send(t, coverageMessage(id, "queued-01", "next"))
	for _, expected := range []string{preparingID, "queued-01"} {
		if frame := listener.expect(t, "user_message_queued", "turn_started", "user_message_committed", "error"); frame["origin_request_id"] != expected {
			t.Fatalf("queued receipt: %+v", frame)
		}
	}
	rejectDuplicate("queued-01")
	close(release)
	for _, requestID := range []string{preparingID, "queued-01"} {
		if frame := listener.expect(t, "user_message_committed", "user_message_queued", "error"); !reflect.DeepEqual(frame["origin_request_ids"], []any{requestID}) {
			t.Fatalf("commit receipt: %+v", frame)
		}
		listener.expect(t, "done", "error")
	}
	coverageReceive(t, requests)
	assertCoverageUserTexts(t, coverageReceive(t, requests), "first", "next")
	h.post(t, "update", coverageFields{"session_id": id, "agent": "default", "model_id": "fixture"})
	rejectDuplicate(preparingID)
	rejectDuplicate("queued-01")
	other := h.create(t, "id-other", coverageFields{})
	h.subscribe(t, sender, other)
	sender.send(t, coverageMessage(other, preparingID, "a separate session"))
	sender.expect(t, "done", "error")
	assertCoverageUserTexts(t, coverageReceive(t, requests), "a separate session")
}

func TestCoverageStalledWorkerUpdatesPublicMetricsAndRecovers(t *testing.T) {
	upstream, requests := coverageProvider(t, provider.OpenAI, false)
	preparing, release := make(chan struct{}), make(chan struct{})
	services := coverageSessionServices(func(deps Dependencies, opts *session.Options) {
		run := opts.Run
		opts.InterruptWait = 15 * time.Millisecond
		opts.OnWorkerStall = func(string) { deps.Metrics.registry.RecordError("worker", "undead") }
		opts.Run = func(ctx context.Context, active *session.Turn) session.Result {
			if active.RequestID == "stall" {
				close(preparing)
				select {
				case <-release:
				case <-t.Context().Done():
				}
				return session.Result{Err: ctx.Err()}
			}
			return run(ctx, active)
		}
	})
	h := startCoverageGateway(t, upstream, provider.OpenAI, services)
	id := h.create(t, "stalled-worker", coverageFields{})
	listener := h.socket(t, "stalled-listener")
	h.subscribe(t, listener, id)
	listener.send(t, coverageMessage(id, "stall", "this must neither persist nor reach the Provider"))
	coverageReceive(t, preparing)
	h.post(t, "interrupt", coverageFields{"session_id": id})
	notice := listener.expect(t, "notice", "user_message_committed", "turn_started", "error")
	if notice["level"] != "error" || !strings.Contains(strings.ToLower(notice["message"].(string)), "worker did not stop after cancellation") {
		t.Fatalf("stalled worker notice: %+v", notice)
	}
	const metric = `wing_errors_total{component="worker",kind="undead"} 1`
	readMetrics := func() string { return string(h.request(t, http.MethodGet, "/metrics", nil, "", "", 200)) }
	if scrape := readMetrics(); !strings.Contains("\n"+scrape, "\n"+metric+"\n") || len(requests) != 0 {
		t.Fatalf("stalled worker metric or Provider count: %d\n%s", len(requests), scrape)
	}
	listener.expect(t, "interrupted", "user_message_committed", "turn_started")
	close(release)
	h.post(t, "send", coverageMessage(id, "later", "resume after release"))
	if receipt := listener.expect(t, "user_message_committed", "error"); !reflect.DeepEqual(receipt["origin_request_ids"], []any{"later"}) {
		t.Fatalf("successor committed stale input: %+v", receipt)
	}
	listener.expect(t, "done", "error")
	assertCoverageUserTexts(t, coverageReceive(t, requests), "resume after release")
	if strings.Contains(string(h.history(t, id)), "must neither persist") || len(requests) != 0 || !strings.Contains("\n"+readMetrics(), "\n"+metric+"\n") {
		t.Fatal("stalled input leaked into history or changed the once-only counter")
	}
}

func assertCoverageUserTexts(t *testing.T, request coverageFields, want ...string) {
	t.Helper()
	var got []string
	for _, raw := range request["messages"].([]any) {
		message := raw.(map[string]any)
		if message["role"] == "user" {
			text, _ := message["content"].(string)
			got = append(got, text)
		}
	}
	if !reflect.DeepEqual(got, want) {
		body, _ := json.Marshal(request)
		t.Fatalf("Provider user messages %q, want %q, payload=%s", got, want, body)
	}
}
