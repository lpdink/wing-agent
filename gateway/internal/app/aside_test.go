package app

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/cacheledger"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

func TestAsideInterruptDistinguishesGenerationFromCacheAccounting(t *testing.T) {
	var requests atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		switch requests.Add(1) {
		case 1:
			fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"seed answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":5}}`+"\n\ndata: [DONE]\n\n")
		case 2:
			fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"partial"}}]}`+"\n\n")
			w.(http.Flusher).Flush()
			select {
			case <-r.Context().Done():
			case <-t.Context().Done():
			}
		case 3:
			fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"finished answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1200,"completion_tokens":8,"prompt_tokens_details":{"cached_tokens":1000}}}`+"\n\ndata: [DONE]\n\n")
		default:
			t.Errorf("unexpected Provider request")
			w.WriteHeader(http.StatusBadRequest)
		}
	}))
	t.Cleanup(upstream.Close)

	entered, canceled := make(chan struct{}), make(chan struct{})
	var ledger *cacheledger.Ledger
	services := coverageSessionServices(func(deps Dependencies, opts *session.Options) {
		ledger = cacheledger.New(deps.DB, deps.Logger)
		observe := cacheObserver(ledger)
		runner := turn.New(turn.Dependencies{
			Generate: deps.Generate,
			Resolve:  deps.resolveTurn,
			ObserveCache: func(ctx context.Context, call turn.CacheCall) turn.CacheAttribution {
				if call.Purpose == "aside:btw" {
					close(entered)
					<-ctx.Done()
					close(canceled)
				}
				return observe(ctx, call)
			},
		})
		opts.Run = runner.Run
		opts.RunAside = deps.bindAside(runner)
	})
	h := startCoverageGateway(t, upstream.URL, provider.OpenAI, services)
	id := h.create(t, "aside-cancel", coverageFields{})
	watch := h.socket(t, "aside-observer")
	h.subscribe(t, watch, id)
	h.post(t, "send", coverageMessage(id, "seed", "seed"))
	watch.expect(t, "done", "error")
	if report := ledger.Report(t.Context(), id, id, 20); len(report.Calls) != 1 || report.Calls[0].Purpose != "main" {
		t.Fatalf("seed did not establish cache attribution: %+v", report)
	}
	before := h.history(t, id)

	type receipt struct {
		status int
		body   coverageFields
		err    error
	}
	ask := func(requestID string) <-chan receipt {
		out := make(chan receipt, 1)
		req, err := http.NewRequestWithContext(t.Context(), http.MethodPost, h.base+"/api/session/aside",
			bytes.NewReader(coverageJSON(t, coverageMessage(id, requestID, "side question"))))
		if err != nil {
			t.Fatal(err)
		}
		req.Header.Set("Content-Type", "application/json")
		go func() {
			res, err := h.client.Do(req)
			if err != nil {
				out <- receipt{err: err}
				return
			}
			defer res.Body.Close()
			var body coverageFields
			err = json.NewDecoder(res.Body).Decode(&body)
			out <- receipt{res.StatusCode, body, err}
		}()
		return out
	}
	assertCorrelated := func(frame coverageFields, requestID string) {
		t.Helper()
		if frame["session_id"] != id || frame["request_id"] != requestID || frame["purpose"] != "btw" {
			t.Fatalf("frame lost the side question identity: %+v", frame)
		}
	}
	interrupt := func() { h.post(t, "interrupt", coverageFields{"session_id": id}) }

	streaming := ask("during-generation")
	assertCorrelated(watch.expect(t, "aside_started", "aside_done", "aside_failed"), "during-generation")
	assertCorrelated(watch.expect(t, "aside_delta", "aside_done", "aside_failed"), "during-generation")
	interrupt()
	if reply := coverageReceive(t, streaming); reply.err != nil || reply.status != http.StatusConflict {
		t.Fatalf("interrupted generation receipt = %+v", reply)
	}
	failed := watch.expect(t, "aside_failed", "aside_done")
	assertCorrelated(failed, "during-generation")
	if failed["message"] != "interrupted" {
		t.Fatalf("interrupted generation terminal = %+v", failed)
	}

	accounting := ask("during-accounting")
	assertCorrelated(watch.expect(t, "aside_started", "aside_done", "aside_failed"), "during-accounting")
	coverageReceive(t, entered)
	interrupt()
	coverageReceive(t, canceled)
	reply := coverageReceive(t, accounting)
	var terminal coverageFields
	for terminal == nil {
		frame := watch.read(t)
		if frame["type"] == "aside_done" || frame["type"] == "aside_failed" {
			terminal = frame
		}
	}
	assertCorrelated(terminal, "during-accounting")
	if reply.err != nil || reply.status != http.StatusOK || reply.body["content"] != "finished answer" ||
		reply.body["request_id"] != "during-accounting" || reply.body["cache_expected_tokens"] != nil || reply.body["cache_verdict"] != "" || terminal["type"] != "aside_done" {
		t.Fatalf("completed generation lost its answer when cache accounting was interrupted: HTTP %+v, WS %+v", reply, terminal)
	}
	if _, hasExpected := terminal["cache_expected_tokens"]; hasExpected || terminal["content"] != reply.body["content"] || terminal["cache_verdict"] != "" ||
		terminal["prompt_tokens"] != float64(1200) || terminal["completion_tokens"] != float64(8) || terminal["cached_tokens"] != float64(1000) {
		t.Fatalf("completed generation terminal = %+v", terminal)
	}
	h.json(t, http.MethodPost, "/api/session/subscribe", coverageFields{"session_id": id}, watch.id, http.StatusOK)
	watch.expect(t, "sync_session", "aside_done", "aside_failed")
	if report := ledger.Report(t.Context(), id, id, 20); len(report.Calls) != 1 || report.Calls[0].Purpose != "main" {
		t.Fatalf("canceled aside changed the cache window: %+v", report)
	}
	rows := coverageRows(t, h.history(t, id)[len(before):])
	if len(rows) != 2 || rows[0]["type"] != "interrupted" || rows[1]["type"] != "interrupted" || requests.Load() != 3 {
		t.Fatalf("unexpected effects after two interrupts: requests=%d tail=%+v", requests.Load(), rows)
	}
	scrape := string(h.request(t, http.MethodGet, "/metrics", nil, "", "", http.StatusOK))
	for _, outcome := range []string{"success", "cancelled"} {
		line := fmt.Sprintf("\nwing_aside_finished_total{purpose=\"btw\",outcome=%q} 1\n", outcome)
		if !strings.Contains("\n"+scrape, line) {
			t.Fatalf("aside metric missing: %s", line)
		}
	}
}
