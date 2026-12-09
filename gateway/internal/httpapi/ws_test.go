package httpapi

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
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

func (s wireSessions) Subscribe(_ context.Context, c *Client, id string, replay bool) error {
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
		{"/api/workspace/read?api_key=secret", "", 404},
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
