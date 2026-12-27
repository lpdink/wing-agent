package httpapi

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestCanceledQueuedToolCallDoesNotReachHost(t *testing.T) {
	s, server, gate := gatedServer(t, Options{})
	ws := dial(t, server.URL+"/ws?client_id=editor", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	host := s.Client(hello.ClientID)
	gate.armed.Store(true)
	if !host.Enqueue(Event{"notice", map[string]string{"type": "notice"}}) {
		t.Fatal("notice rejected")
	}
	gate.waitStart(t)
	// With the writer blocked, the next wake after draining the notice is the RPC enqueue.
	select {
	case <-host.wake:
	default:
	}
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	obsolete, stop := context.WithCancel(ctx)
	defer stop()
	dispatched := make(chan error, 1)
	go func() { dispatched <- host.SendToolCall(obsolete, ToolCallRequest{CallID: "old", Name: "save"}) }()
	select {
	case <-host.wake:
		stop()
	case <-ctx.Done():
		t.Fatal("dispatch did not enter queue")
	}
	select {
	case err := <-dispatched:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("queued cancellation: %v", err)
		}
	case <-ctx.Done():
		t.Fatal("dispatch waited for blocked writer")
	}
	gate.unblock()
	var first EventHeader
	readWS(t, ws, &first)
	if first.Type != "notice" {
		t.Fatalf("first frame: %+v", first)
	}
	if err := host.SendToolCall(ctx, ToolCallRequest{CallID: "new", Name: "save"}); err != nil {
		t.Fatal(err)
	}
	var request ToolCallRequest
	readWS(t, ws, &request)
	if request.CallID != "new" || request.Name != "save" {
		t.Fatalf("stale call reached host: %+v", request)
	}
}

func TestFailedToolWriteReleasesIDBeforeHostReconnects(t *testing.T) {
	s := New(Options{})
	server := httptest.NewUnstartedServer(s)
	connections := make(chan *net.TCPConn, 2)
	server.Config.ConnState = func(conn net.Conn, state http.ConnState) {
		if state == http.StateHijacked {
			connections <- conn.(*net.TCPConn)
		}
	}
	server.Start()
	t.Cleanup(func() { s.Close(); server.Close() })
	address := server.URL + "/ws?client_id=editor"
	ws := dial(t, address, nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	old := s.Client(hello.ClientID)
	// Leave the reader connected so only the next server write can trigger detach.
	select {
	case conn := <-connections:
		if err := conn.CloseWrite(); err != nil {
			t.Fatal(err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("missing upgraded connection")
	}
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	if err := old.SendToolCall(ctx, ToolCallRequest{CallID: "failed", Name: "save"}); !errors.Is(err, errDisconnected) {
		t.Fatalf("failed write acknowledged: %v", err)
	}
	select {
	case <-old.Detached():
	case <-ctx.Done():
		t.Fatal("failed writer retained host")
	}
	if stats := s.WebSocketStats(); stats.Clients != 0 || stats.RecycledSendFailed != 1 || stats.RecycledWriteTimeout != 0 {
		t.Fatalf("writer failure accounting: %+v", stats)
	}
	next := dial(t, address, nil)
	readWS(t, next, &hello)
	if err := s.Client(hello.ClientID).SendToolCall(ctx, ToolCallRequest{CallID: "fresh", Name: "save"}); err != nil {
		t.Fatal(err)
	}
	var frame ToolCallRequest
	readWS(t, next, &frame)
	if frame.CallID != "fresh" {
		t.Fatalf("unexpected call after reconnect: %+v", frame)
	}
}

func TestRemoteRegistrationRejectsPartialSchemaBeforeDispatch(t *testing.T) {
	remote := testRemote{
		attached: make(chan *Client, 1), detached: make(chan *Client, 1),
		registered: make(chan []RemoteToolSpec, 2),
	}
	s, server := testServer(t, Options{RemoteTools: remote})
	ws := dial(t, server.URL+"/ws?client_id=files", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	route := server.URL + "/api/tools/register"
	const prefix = `{"tools":[{"name":"list"},{"name":"read file",`
	const suffix = `"llm_name":"read_file","params":[{"name":"paths","type":"array","items":"string","required":true}]}]}`
	for _, body := range []string{
		prefix + `"params":[]}]}`,
		prefix + strings.Replace(suffix, `"string"`, `"unknown"`, 1),
		prefix + strings.Replace(suffix, `true`, `"perhaps"`, 1),
	} {
		if code, data := post(t, route, hello.ClientID, body); code != 422 || len(remote.registered) != 0 {
			t.Fatalf("partial registration: %d %s", code, data)
		}
	}
	if code, data := post(t, route, "", prefix+suffix); code != 400 ||
		!strings.Contains(data, "X-Client-Id") || len(remote.registered) != 0 {
		t.Fatalf("missing host: %d %s", code, data)
	}
	if code, data := post(t, route, hello.ClientID, prefix+suffix); code != 200 || len(remote.registered) != 1 {
		t.Fatalf("registration: %d %s", code, data)
	}
	specs := <-remote.registered
	if len(specs) != 2 || specs[1].LLMName == nil || *specs[1].LLMName != "read_file" || specs[1].Name != "read file" {
		t.Fatalf("tool aliases: %+v", specs)
	}
	host := s.Client(hello.ClientID)
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	call := ToolCallRequest{CallID: "one", Name: specs[1].Name, Arguments: json.RawMessage(`{"paths":`)}
	if err := host.SendToolCall(ctx, call); err == nil {
		t.Fatal("incomplete arguments accepted")
	}
	call.Arguments = json.RawMessage(`{"paths":["a"]}`)
	if err := host.SendToolCall(ctx, call); err != nil {
		t.Fatal(err)
	}
	var got ToolCallRequest
	readWS(t, ws, &got)
	if got.Name != call.Name || got.CallID != call.CallID || string(got.Arguments) != string(call.Arguments) {
		t.Fatalf("retry: %+v", got)
	}
}

func TestListEncodingFailureResetsOnlyOlderSnapshot(t *testing.T) {
	started, resume := make(chan struct{}), make(chan struct{})
	signalStart := sync.OnceFunc(func() { close(started) })
	s, server := testServer(t, Options{SessionList: listChangesFunc(func(ids []string) ([]*SessionListRow, error) {
		if ids[0] == "bad" {
			signalStart()
			<-resume
			return []*SessionListRow{{ID: "bad", SortTime: math.NaN()}}, nil
		}
		return []*SessionListRow{{ID: ids[0]}}, nil
	})})
	first, second := dial(t, server.URL+"/ws", nil), dial(t, server.URL+"/ws", nil)
	subscribe := func(hello ConnectResponse, generation int) {
		t.Helper()
		body := fmt.Sprintf(`{"generation":%d,"token":%q}`, generation, hello.SessionListToken)
		if code, reply := post(t, server.URL+"/api/session/list/subscribe", hello.ClientID, body); code != 200 {
			t.Fatalf("snapshot: %d %s", code, reply)
		}
	}
	var a, b ConnectResponse
	readWS(t, first, &a)
	readWS(t, second, &b)
	subscribe(a, 1)
	s.SessionChanged("bad")
	func() {
		defer close(resume)
		select {
		case <-started:
			subscribe(b, 2)
		case <-time.After(5 * time.Second):
			t.Fatal("projection did not start")
		}
	}()
	var reset SessionListReset
	readWS(t, first, &reset)
	if reset != (SessionListReset{"session_list_reset", 1, 1}) {
		t.Fatalf("expected reset for older snapshot: %+v", reset)
	}
	s.SessionChanged("new")
	var frame SessionListChanged
	readWS(t, second, &frame)
	if frame.Type != "session_list_changed" || frame.Generation != 2 || frame.Seq != 1 ||
		len(frame.Upsert) != 1 || frame.Upsert[0].ID != "new" {
		t.Fatalf("expected fresh delta on newer snapshot: %+v", frame)
	}
}

func TestCanceledListRefreshDoesNotReplaceLiveGeneration(t *testing.T) {
	source := &testListSource{row: &SessionListRow{ID: "original"}}
	s, server := testServer(t, Options{SessionList: source})
	ws := dial(t, server.URL+"/ws", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	const route = "/api/session/list/subscribe"
	request := func(ctx context.Context, client, body string) *httptest.ResponseRecorder {
		r := httptest.NewRequestWithContext(ctx, "POST", route, strings.NewReader(body))
		r.Header.Set("Content-Type", "application/json")
		if client != "" {
			r.Header.Set("X-Client-Id", client)
		}
		w := httptest.NewRecorder()
		s.ServeHTTP(w, r)
		return w
	}
	body := func(gen int) string { return fmt.Sprintf(`{"generation":%d,"token":%q}`, gen, hello.SessionListToken) }
	if w := request(t.Context(), hello.ClientID, body(1)); w.Code != 200 {
		t.Fatalf("subscribe: %s", w.Body)
	}
	requireJSONTransportError(t, request(t.Context(), "", body(2)), 400, "missing X-Client-Id header")
	if w := request(t.Context(), hello.ClientID, `{"generation":"2"}`); w.Code != 422 {
		t.Fatalf("bad generation: %d %s", w.Code, w.Body)
	}
	source.mu.Lock()
	source.row = nil
	source.mu.Unlock()
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if w := request(ctx, hello.ClientID, body(2)); w.Code < 400 {
		t.Fatalf("canceled snapshot published: %d %s", w.Code, w.Body)
	}
	s.SessionChanged("original")
	var frame SessionListChanged
	readWS(t, ws, &frame)
	if frame.Generation != 1 || frame.Seq != 1 || len(frame.Remove) != 1 || frame.Remove[0] != "original" {
		t.Fatalf("removal on retained subscription: %+v", frame)
	}
	if w := request(t.Context(), hello.ClientID, body(2)); w.Code != 200 {
		t.Fatalf("generation retry: %d %s", w.Code, w.Body)
	}
}
