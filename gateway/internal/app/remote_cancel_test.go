package app

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func TestRemoteCatalogRemovalCancelsInFlightCall(t *testing.T) {
	registry := tools.NewRegistry()
	adapter := newGatedToolDetach(registry)
	transport := httpapi.New(httpapi.Options{RemoteTools: adapter})
	server := httptest.NewServer(transport)
	t.Cleanup(func() { transport.Close(); server.Close() })
	h := coverageGateway{base: server.URL, client: &http.Client{Timeout: 5 * time.Second}}
	host := h.socket(t, "cancel-host")
	h.json(t, http.MethodPost, "/api/tools/register", coverageFields{
		"tools": []coverageFields{{"name": "Echo"}},
	}, host.id, http.StatusOK)
	binding, ok := registry.Resolve("cancel-host.Echo")
	if !ok {
		t.Fatal("registered binding missing")
	}
	snapshot, err := tools.Bind([]tools.Binding{binding})
	if err != nil {
		t.Fatal(err)
	}
	type outcome struct {
		result tools.Result
		err    error
	}
	results := make(chan outcome, 1)
	go func() {
		result, err := snapshot.Execute(t.Context(), tools.Invocation{}, tools.Call{Name: "Echo"})
		results <- outcome{result, err}
	}()
	call := host.expect(t, "tool_call_request", "error")
	if call["name"] != "Echo" {
		t.Fatalf("call frame: %+v", call)
	}
	h.json(t, http.MethodPost, "/api/tools/register", coverageFields{
		"tools": []coverageFields{},
	}, host.id, http.StatusOK)
	cancel := host.expect(t, "tool_call_cancel", "error")
	if cancel["call_id"] != call["call_id"] {
		t.Fatalf("cancel frame %+v does not match %+v", cancel, call)
	}
	got := coverageReceive(t, results)
	if got.err != nil || got.result.Success || !strings.Contains(got.result.Content, "aborted") {
		t.Fatalf("cancelled call outcome: result=%+v err=%v", got.result, got.err)
	}
}
