package httpapi

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

func testServer(t *testing.T, options Options) (*Server, *httptest.Server) {
	t.Helper()
	s := New(options)
	h := httptest.NewServer(s)
	t.Cleanup(func() {
		s.Close()
		h.Close()
	})
	return s, h
}

func dial(t *testing.T, url string, headers http.Header) *websocket.Conn {
	t.Helper()
	c, res, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(url, "http"), headers)
	if err != nil {
		if res != nil {
			res.Body.Close()
		}
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	c.SetReadDeadline(time.Now().Add(10 * time.Second))
	return c
}

func readWS(t *testing.T, ws *websocket.Conn, dst any) {
	t.Helper()
	kind, data, err := ws.ReadMessage()
	if err != nil || kind != websocket.TextMessage {
		t.Fatalf("text frame: kind=%d err=%v", kind, err)
	}
	if err := json.Unmarshal(data, dst); err != nil {
		t.Fatal(err)
	}
}

func post(t *testing.T, url, id, body string) (int, string) {
	t.Helper()
	r, err := http.NewRequest(http.MethodPost, url, strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	r.Header.Set("Content-Type", "application/json")
	if id != "" {
		r.Header.Set("X-Client-Id", id)
	}
	res, err := (&http.Client{Timeout: 10 * time.Second}).Do(r)
	if err != nil {
		t.Fatal(err)
	}
	defer res.Body.Close()
	data, err := io.ReadAll(res.Body)
	if err != nil {
		t.Fatal(err)
	}
	return res.StatusCode, string(data)
}

type wireSessions struct {
	snapshot string
	posted   chan Message
}

func (s wireSessions) Post(_ context.Context, m Message) error {
	s.posted <- m
	return &Error{Status: 400, Code: "bad_message", Detail: "test rejection"}
}

func (s wireSessions) Subscribe(_ context.Context, c *Client, id string, replay bool, _ []string) error {
	var events []Event
	if replay {
		events = append(events, Event{"sync_session", map[string]string{"type": "sync_session", "session_id": id, "test": s.snapshot}})
	}
	for _, kind := range []string{"session_init", "context_stats", "delivered"} {
		events = append(events, Event{kind, map[string]string{"type": kind, "session_id": id}})
	}
	if !c.Enqueue(events...) {
		return &Error{Status: 503, Detail: "connection unavailable"}
	}
	return nil
}

func (wireSessions) CheckMessageSession(context.Context, string) error { return nil }

func (wireSessions) Unsubscribe(context.Context, *Client, string) {}
func (wireSessions) Disconnect(*Client)                           {}

func TestWebSocketSnapshotOrderAndChunking(t *testing.T) {
	text := strings.Repeat("左🌙\\\"\n\u2028", 690000)
	posted := make(chan Message, 1)
	_, server := testServer(t, Options{Sessions: wireSessions{text, posted}})
	ws := dial(t, server.URL+"/ws?client_id=front", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	if hello.Type != "connected" || hello.ClientID != "front" {
		t.Fatalf("unexpected handshake: %+v", hello)
	}
	if status, body := post(t, server.URL+"/api/session/subscribe", hello.ClientID, `{"session_id":"example"}`); status != 200 || body != `{"ok":true}` {
		t.Fatalf("subscribe %d %s", status, body)
	}
	var reconstructed bytes.Buffer
	var count int
	var chunkID string
	for i := 0; i == 0 || i < count; i++ {
		kind, data, err := ws.ReadMessage()
		if err != nil || kind != websocket.TextMessage || len(data) > SoftFrameBytes {
			t.Fatalf("chunk %d: kind=%d bytes=%d err=%v", i, kind, len(data), err)
		}
		var part chunk
		if err := json.Unmarshal(data, &part); err != nil {
			t.Fatal(err)
		}
		if i == 0 {
			count, chunkID = part.Count, part.ID
		}
		if part.Type != "_chunk" || part.OfType != "sync_session" || count < 2 || part.Count != count || part.Index != i || part.ID == "" || part.ID != chunkID {
			t.Fatalf("unexpected chunk %d: %s/%s index %d count %d", i, part.Type, part.OfType, part.Index, part.Count)
		}
		reconstructed.WriteString(part.Data)
	}
	expected := mustEncode(map[string]string{"type": "sync_session", "session_id": "example", "test": text})
	if !bytes.Equal(reconstructed.Bytes(), expected) {
		t.Fatalf("decoded chunks changed payload: got %d bytes, want %d", reconstructed.Len(), len(expected))
	}
	for _, want := range []string{"session_init", "context_stats", "delivered"} {
		var frame EventHeader
		readWS(t, ws, &frame)
		if frame.Type != want || frame.SessionID != "example" {
			t.Fatalf("want %s for example, got %+v", want, frame)
		}
	}
	if err := ws.WriteMessage(websocket.TextMessage, []byte(`{"session_id":"example","content":"hello","request_id":"request-42"}`)); err != nil {
		t.Fatal(err)
	}
	var rejected ErrorFrame
	readWS(t, ws, &rejected)
	if rejected.Type != "error" || rejected.Status != 400 || rejected.RequestID != "request-42" || rejected.SessionID != "example" || rejected.ErrorCode != "bad_message" {
		t.Fatalf("unexpected reject frame: %+v", rejected)
	}
	got := <-posted
	if got.Content != "hello" || got.Client.ID() != "front" {
		t.Fatalf("unexpected admission: %+v", got)
	}
}

type EventHeader struct {
	Type      string `json:"type"`
	SessionID string `json:"session_id"`
}

func TestPolicyBeforeRoutingAndUpgrade(t *testing.T) {
	p := Policy{AuthEnabled: true, Keys: []APIKey{{"secret", "admin"}}}
	opts := Options{Policy: func() Policy { return p }}
	s := New(opts)
	for _, tc := range []struct {
		path, key string
		status    int
	}{
		{"/api/health", "", 200},
		{"/unregistered?api_key=secret", "", 401},
		{"/api/workspace/read?api_key=secret", "", 422},
		{"/api/workspace/read?api_key=secret", "wrong", 401},
	} {
		r := httptest.NewRequest(http.MethodGet, tc.path, nil)
		if tc.key != "" {
			r.Header.Set("Authorization", "Bearer "+tc.key)
		}
		w := httptest.NewRecorder()
		s.ServeHTTP(w, r)
		if w.Code != tc.status {
			t.Fatalf("%s: status %d, want %d", tc.path, w.Code, tc.status)
		}
	}
	r := httptest.NewRequest(http.MethodOptions, "/api/session/send", nil)
	r.Header.Set("Origin", "http://localhost:8000")
	r.Header.Set("Access-Control-Request-Method", "POST")
	r.Header.Set("Access-Control-Request-Headers", "Authorization, X-Client-Id")
	w := httptest.NewRecorder()
	s.ServeHTTP(w, r)
	if w.Code != 200 || w.Header().Get("Access-Control-Allow-Origin") != "http://localhost:8000" {
		t.Fatalf("preflight: %d %v", w.Code, w.Header())
	}
	_, server := testServer(t, opts)
	for _, suffix := range []string{"/ws", "/ws?api_key=secret&client_id=default"} {
		ws, res, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(server.URL, "http")+suffix, nil)
		if ws != nil {
			ws.Close()
		}
		if err == nil || res == nil || res.StatusCode != 403 {
			t.Fatalf("expected handshake rejection for %s, got err=%v response=%v", suffix, err, res)
		}
		res.Body.Close()
	}
}

func TestWebSocketFailedUpgradeReleasesID(t *testing.T) {
	s, server := testServer(t, Options{})
	request := httptest.NewRequest(http.MethodGet, "/ws?client_id=reused", nil)
	request.Header.Set("Connection", "Upgrade")
	request.Header.Set("Upgrade", "websocket")
	request.Header.Set("Sec-WebSocket-Version", "13")
	request.Header.Set("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
	response := httptest.NewRecorder()
	s.ServeHTTP(response, request)
	if response.Code != http.StatusInternalServerError || !strings.Contains(response.Body.String(), "Internal Server Error") {
		t.Fatalf("non-hijackable upgrade: %d %s", response.Code, response.Body)
	}
	socket := dial(t, server.URL+request.URL.String(), nil)
	var hello ConnectResponse
	readWS(t, socket, &hello)
	if hello.Type != "connected" || hello.ClientID != "reused" {
		t.Fatalf("handshake after failed upgrade: %+v", hello)
	}
}

func TestWebSocketObservesEachMalformedFrame(t *testing.T) {
	observed := make(chan string, 16)
	posted := make(chan Message, 1)
	_, server := testServer(t, Options{
		Sessions:         wireSessions{posted: posted},
		OnWebSocketError: func(kind string) { observed <- kind },
	})
	ws := dial(t, server.URL+"/ws", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	write := func(payload string) {
		t.Helper()
		if err := ws.WriteMessage(websocket.TextMessage, []byte(payload)); err != nil {
			t.Fatal(err)
		}
	}
	write("{")
	for _, tc := range []struct {
		body string
		code int
	}{
		{`{"session_id":"s","content":4}`, 500},
		{`[]`, 500},
		{`null`, 500},
		{`{"session_id":"s","content":"hello","request_id":"!"}`, 400},
		{`{"session_id":"s","content":"hello","media":[null]}`, 500},
		{`{"call_id":"call","result":null}`, 500},
	} {
		write(tc.body)
		var rejected ErrorFrame
		readWS(t, ws, &rejected)
		if rejected.Type != "error" || rejected.Status != tc.code || rejected.SessionID != "" || rejected.RequestID == "" || rejected.RequestID == "!" {
			t.Fatalf("unexpected rejection of %s: %+v", tc.body, rejected)
		}
	}
	write(`{"session_id":"s","content":"\ud800","request_id":"bad-content"}`)
	var rejected ErrorFrame
	readWS(t, ws, &rejected)
	if rejected.Status != 400 || rejected.SessionID != "s" || rejected.RequestID != "bad-content" || rejected.Message != "message content must be UTF-8 encodable (lone surrogates are not valid UTF-8)" {
		t.Fatalf("Unicode rejection lost wire detail or correlation: %+v", rejected)
	}
	write(`{"session_id":"s","content":"hello","request_id":"valid-request"}`)
	rejected = ErrorFrame{}
	readWS(t, ws, &rejected)
	if rejected.Status != 400 || rejected.SessionID != "s" || rejected.RequestID != "valid-request" || rejected.ErrorCode != "bad_message" {
		t.Fatalf("application rejection lost correlation: %+v", rejected)
	}
	if got := <-posted; got.RequestID != "valid-request" || got.Client.ID() != hello.ClientID {
		t.Fatalf("unexpected post: %+v", got)
	}
	if len(observed) != 7 {
		t.Fatalf("observed %d malformed frames, want 7", len(observed))
	}
	for range 7 {
		if kind := <-observed; kind != "invalid_frame" {
			t.Fatalf("unexpected observation %q", kind)
		}
	}
}

func TestWebSocketStatsCountsLiveConnections(t *testing.T) {
	remote := testRemote{attached: make(chan *Client, 1), detached: make(chan *Client, 1)}
	var observed atomic.Int64
	s, server := testServer(t, Options{
		OnWebSocketError: func(string) { observed.Add(1) },
		RemoteTools:      remote,
		Policy: func() Policy {
			return Policy{AuthEnabled: true, Keys: []APIKey{{"admin", "admin"}, {"tool", RoleToolRuntime}}}
		},
	})
	if got := s.WebSocketStats().Clients; got != 0 {
		t.Fatalf("initial clients = %d", got)
	}
	admin := dial(t, server.URL+"/ws?api_key=admin", nil)
	var hello ConnectResponse
	readWS(t, admin, &hello)
	if got := s.WebSocketStats().Clients; got != 1 {
		t.Fatalf("clients after admin upgrade = %d", got)
	}
	host := dial(t, server.URL+"/ws?client_id=host&api_key=tool", nil)
	readWS(t, host, &hello)
	if got := s.WebSocketStats().Clients; got != 2 {
		t.Fatalf("clients with tool runtime = %d", got)
	}
	if err := host.WriteMessage(websocket.TextMessage, []byte(`{"session_id":"s","content":"hello"}`)); err != nil {
		t.Fatal(err)
	}
	var rejected ErrorFrame
	readWS(t, host, &rejected)
	if rejected.Type != "error" || !strings.Contains(rejected.Message, "tool_runtime role") {
		t.Fatalf("unexpected role rejection: %+v", rejected)
	}
	host.Close()
	select {
	case <-remote.detached:
	case <-time.After(5 * time.Second):
		t.Fatal("tool runtime did not detach")
	}
	if got := s.WebSocketStats().Clients; got != 1 || observed.Load() != 0 {
		t.Fatalf("after tool detach: clients=%d malformed frames=%d", got, observed.Load())
	}
	s.Close()
	if got := s.WebSocketStats().Clients; got != 0 {
		t.Fatalf("closing connections still counted: %d", got)
	}
}

type busySessions struct{ wireSessions }

func (busySessions) Post(context.Context, Message) error {
	return &Error{Status: http.StatusConflict, Code: "conflict", Detail: "session is replacing or shutting down its agent"}
}

func TestWebSocketBusyErrorKeepsRequestIdentity(t *testing.T) {
	_, server := testServer(t, Options{Sessions: busySessions{}})
	ws := dial(t, server.URL+"/ws?client_id=front", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	if err := ws.WriteMessage(websocket.TextMessage, []byte(`{"session_id":"busy","request_id":"busy-request","content":"rejected"}`)); err != nil {
		t.Fatal(err)
	}
	var raw json.RawMessage
	readWS(t, ws, &raw)
	var event ErrorFrame
	if err := json.Unmarshal(raw, &event); err != nil {
		t.Fatal(err)
	}
	if event.Type != "error" || event.Status != http.StatusConflict || event.SessionID != "busy" ||
		event.RequestID != "busy-request" || event.ErrorCode != "" {
		t.Fatalf("unexpected busy response: %s", raw)
	}
	t.Logf("busy wire %s", raw)
}
