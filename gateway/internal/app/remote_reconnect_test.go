package app

import (
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

type gatedToolDetach struct {
	*remoteTools
	entered, proceed chan struct{}
	gated            atomic.Bool
}

func (r *gatedToolDetach) Detach(client *httpapi.Client) {
	if client.ID() == "reused" && r.gated.CompareAndSwap(false, true) {
		close(r.entered)
		<-r.proceed
	}
	r.remoteTools.Detach(client)
}

func newGatedToolDetach(registry *tools.Registry) *gatedToolDetach {
	return &gatedToolDetach{
		remoteTools: &remoteTools{
			remote: tools.NewRemote(registry, nil),
			log:    slog.New(slog.NewTextHandler(io.Discard, nil)),
			hosts:  make(map[*httpapi.Client]*tools.Host),
		},
		entered: make(chan struct{}),
		proceed: make(chan struct{}),
	}
}

func TestRemoteToolsReconnectAfterDetach(t *testing.T) {
	registry := tools.NewRegistry()
	adapter := newGatedToolDetach(registry)
	transport := httpapi.New(httpapi.Options{RemoteTools: adapter})
	server := httptest.NewServer(transport)
	t.Cleanup(func() { transport.Close(); server.Close() })
	release := sync.OnceFunc(func() { close(adapter.proceed) })
	defer release()
	h := coverageGateway{base: server.URL, client: &http.Client{Timeout: 5 * time.Second}}
	register := func() tools.Snapshot {
		t.Helper()
		response := h.json(t, http.MethodPost, "/api/tools/register", coverageFields{
			"tools": []coverageFields{{"name": "Echo"}},
		}, "reused", http.StatusOK)
		const ref = "reused.Echo"
		if response["ok"] != true || !reflect.DeepEqual(response["registered"], []any{ref}) {
			t.Fatalf("register: %+v", response)
		}
		binding, ok := registry.Resolve(ref)
		if !ok {
			t.Fatal("registered binding missing")
		}
		snapshot, err := tools.Bind([]tools.Binding{binding})
		if err != nil {
			t.Fatal(err)
		}
		return snapshot
	}
	type callOutcome struct {
		tools.Result
		err error
	}
	startCall := func(ws coverageSocket, snapshot tools.Snapshot) (string, <-chan callOutcome) {
		t.Helper()
		outcome := make(chan callOutcome, 1)
		go func() {
			result, err := snapshot.Execute(t.Context(), tools.Invocation{}, tools.Call{Name: "Echo", Arguments: []byte(`{"text":"hello"}`)})
			outcome <- callOutcome{result, err}
		}()
		frame := ws.read(t)
		id, _ := frame["call_id"].(string)
		if frame["type"] != "tool_call_request" || id == "" || frame["name"] != "Echo" ||
			!reflect.DeepEqual(frame["arguments"], coverageFields{"text": "hello"}) {
			t.Fatalf("call frame: %+v", frame)
		}
		return id, outcome
	}

	old := h.socket(t, "reused")
	client := transport.Client(old.id)
	oldCall, settled := startCall(old, register())
	if err := old.conn.Close(); err != nil {
		t.Fatal(err)
	}
	coverageReceive(t, adapter.entered)

	dialer := websocket.Dialer{HandshakeTimeout: 5 * time.Second}
	premature, response, err := dialer.DialContext(t.Context(), "ws"+strings.TrimPrefix(h.base, "http")+"/ws?client_id=reused", nil)
	if premature != nil {
		_ = premature.Close()
	}
	if response != nil {
		_ = response.Body.Close()
	}
	if err == nil || response == nil || response.StatusCode != http.StatusForbidden {
		t.Fatalf("same ID during tool detachment: response=%v error=%v, want HTTP 403", response, err)
	}
	delayed := h.socket(t, "other")
	if _, ok := registry.Resolve("reused.Echo"); !ok {
		t.Fatal("old host was withdrawn before the detach gate opened")
	}
	release()
	coverageReceive(t, client.Detached())
	got := coverageReceive(t, settled)
	// The disconnect can win while the sender is still acknowledging the wire write.
	if got.err != nil || got.Success || (!strings.Contains(got.Content, "aborted: connection closed") &&
		!strings.Contains(got.Content, "connection error: WebSocket disconnected")) {
		t.Fatalf("old call outcome: %+v", got)
	}
	if _, ok := registry.Resolve("reused.Echo"); ok {
		t.Fatal("detached host still has a registered tool")
	}

	next := h.socket(t, "reused")
	newCall, completed := startCall(next, register())
	if newCall == oldCall {
		t.Fatal("replacement reused the old call ID")
	}
	next.send(t, coverageFields{"type": "tool_call_result", "call_id": oldCall, "result": "late"})
	next.send(t, coverageFields{"type": "tool_call_result", "call_id": newCall, "result": "fresh"})
	if got := coverageReceive(t, completed); got.err != nil || !got.Success || got.Content != "fresh" {
		t.Fatalf("replacement call outcome: %+v", got)
	}

	// The delayed connection never registered while the replacement was online.
	nextClient := transport.Client(next.id)
	if err := next.conn.Close(); err != nil {
		t.Fatal(err)
	}
	coverageReceive(t, nextClient.Detached())
	stale := h.json(t, http.MethodPost, "/api/tools/register", coverageFields{
		"host_id": "reused", "tools": []coverageFields{{"name": "Echo"}},
	}, delayed.id, http.StatusConflict)
	if stale["error"] != "tool_host_superseded" || len(registry.List()) != 0 {
		t.Fatalf("late first registration: %v, catalog: %v", stale, registry.List())
	}
}
