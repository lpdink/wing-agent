package httpapi

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

func TestHealthAndMessageWireValidation(t *testing.T) {
	posted := make(chan Message, 4)
	opts := Options{Started: time.Now().Add(-2200 * time.Millisecond), Sessions: wireSessions{posted: posted}}
	s, server := testServer(t, opts)
	res := httptest.NewRecorder()
	s.ServeHTTP(res, httptest.NewRequest("GET", "/api/health", nil))
	var health struct {
		Uptime int64 `json:"uptime"`
	}
	if err := json.Unmarshal(res.Body.Bytes(), &health); err != nil || health.Uptime < 2 {
		t.Fatalf("health cannot decode as integer seconds: %s (%v)", res.Body, err)
	}
	good := `{"session_id":"s","content":"hello","media":[{"id":"x","mime":"image/png","bytes":0,"width":0,"height":0}]}`
	for _, tc := range []struct{ contentType, body string }{
		{"", good}, {"text/plain", good},
		{"application/json", `{"session_id":"s","content":"x","media":[null]}`},
		{"application/json", `{"session_id":"s","content":"x","media":[{"id":"id","mime":"image/png"}]}`},
		{"application/json", strings.Replace(good, `"height":0`, `"height":0,"name":"`+strings.Repeat("界", 256)+`"`, 1)},
	} {
		r := httptest.NewRequest("POST", "/api/session/send", strings.NewReader(tc.body))
		if tc.contentType != "" {
			r.Header.Set("Content-Type", tc.contentType)
		}
		w := httptest.NewRecorder()
		s.ServeHTTP(w, r)
		if w.Code != 422 {
			t.Fatalf("invalid message admitted for %q: %d %s", tc.contentType, w.Code, w.Body)
		}
	}
	ws := dial(t, server.URL+"/ws", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	if err := ws.WriteMessage(websocket.TextMessage, []byte(`{"session_id":"s","content":"x","media":[null]}`)); err != nil {
		t.Fatal(err)
	}
	var frame ErrorFrame
	readWS(t, ws, &frame)
	if frame.Type != "error" || frame.Status != 500 || frame.SessionID != "" {
		t.Fatalf("unexpected media validation frame: %+v", frame)
	}
	if len(posted) != 0 {
		t.Fatal("a bad media shape or content type reached the application")
	}
	for _, contentType := range []string{"application/json; charset=utf-8", "application/vnd.wing+json"} {
		r := httptest.NewRequest("POST", "/api/session/send", strings.NewReader(good))
		r.Header.Set("Content-Type", contentType)
		w := httptest.NewRecorder()
		s.ServeHTTP(w, r)
		select {
		case got := <-posted:
			if len(got.Media) != 1 || got.Media[0].Width != 0 || got.Media[0].ID != "x" || got.Media[0].Name != nil {
				t.Fatalf("media: %+v", got.Media)
			}
		default:
			t.Fatalf("valid %q request did not reach the app: %d %s", contentType, w.Code, w.Body)
		}
	}
}

func TestRegisteredRoutesAndOpenAPIOperations(t *testing.T) {
	mark := func(name string) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			WriteJSON(w, 200, map[string]string{"handler": name})
		})
	}
	s := New(Options{
		Sessions: wireSessions{}, SessionFiles: &uploadProbe{},
		Register: func(r *Router) {
			r.Handle("GET", "/metrics", mark("metrics"))
			r.Handle("POST", "/api/session/archive", mark("archive-write"))
			r.Handle("GET", "/api/session/archive", mark("archive-list"))
			r.Handle("POST", "/api/settings/set", mark("settings"))
			r.Handle("GET", "/api/extra", mark("extra"))
			r.Document("GET", "/api/extra", json.RawMessage(`{
				"operationId":"extra","responses":{"200":{"description":"Extra","content":{
					"application/json":{"schema":{"type":"object","properties":{"handler":{"type":"string"}}}}
				}}}
			}`))
		},
	})
	for _, req := range []struct{ method, path, body string }{
		{"GET", "/metrics", `{"handler":"metrics"}`},
		{"GET", "/api/session/archive", `{"handler":"archive-list"}`},
		{"POST", "/api/session/archive", `{"handler":"archive-write"}`},
		{"POST", "/api/settings/set", `{"handler":"settings"}`},
	} {
		res := httptest.NewRecorder()
		s.ServeHTTP(res, httptest.NewRequest(req.method, req.path, nil))
		if res.Code != 200 || res.Body.String() != req.body {
			t.Fatalf("%s %s: %d %s", req.method, req.path, res.Code, res.Body)
		}
	}
	res := httptest.NewRecorder()
	s.ServeHTTP(res, httptest.NewRequest("GET", "/openapi.json", nil))
	var doc struct {
		Paths map[string]map[string]struct {
			ID         string          `json:"operationId"`
			Parameters json.RawMessage `json:"parameters"`
			Body       json.RawMessage `json:"requestBody"`
			Responses  json.RawMessage `json:"responses"`
		} `json:"paths"`
	}
	if err := json.Unmarshal(res.Body.Bytes(), &doc); err != nil {
		t.Fatal(err)
	}
	send := doc.Paths["/api/session/send"]["post"]
	read := doc.Paths["/api/workspace/read"]["get"]
	files := doc.Paths["/api/session/files"]["post"]
	if !strings.Contains(string(send.Body), "SendMessageRequest") || !strings.Contains(string(send.Responses), "SendMessageResponse") ||
		!strings.Contains(string(read.Parameters), `"name":"path","in":"query","required":true`) ||
		!strings.Contains(string(files.Body), "application/octet-stream") || strings.Contains(string(files.Body), "application/json") ||
		!strings.Contains(string(files.Responses), "FileUploadResponse") ||
		!strings.Contains(string(files.Parameters), `"name":"session_id","in":"query","required":true`) ||
		!strings.Contains(string(doc.Paths["/api/settings/set"]["post"].Body), "SettingsSetRequest") ||
		doc.Paths["/api/extra"]["get"].ID != "extra" || doc.Paths["/metrics"] != nil || doc.Paths["/api/wake/cancel"] != nil {
		t.Fatalf("unexpected OpenAPI operations: send=%+v read=%+v", send, read)
	}
}

type blockedListSource struct {
	started  chan struct{}
	finished chan error
}

func (b blockedListSource) ListRows(context.Context) ([]SessionListRow, error) {
	return []SessionListRow{{ID: "s"}}, nil
}
func (b blockedListSource) ListChanges(ctx context.Context, _ []string) ([]*SessionListRow, error) {
	close(b.started)
	<-ctx.Done()
	b.finished <- ctx.Err()
	return nil, ctx.Err()
}

func TestListProjectionDoesNotHoldConnectionLockAndCancels(t *testing.T) {
	source := blockedListSource{make(chan struct{}), make(chan error, 1)}
	s, server := testServer(t, Options{SessionList: source})
	first := dial(t, server.URL+"/ws", nil)
	var a ConnectResponse
	readWS(t, first, &a)
	subscribe := func(c ConnectResponse) {
		t.Helper()
		status, body := post(t, server.URL+"/api/session/list/subscribe", c.ClientID, fmt.Sprintf(`{"generation":1,"token":%q}`, c.SessionListToken))
		if status != 200 {
			t.Fatalf("subscribe %d %s", status, body)
		}
	}
	subscribe(a)
	s.SessionChanged("s")
	select {
	case <-source.started:
	case <-time.After(time.Second):
		t.Fatal("projection did not start")
	}
	second := dial(t, server.URL+"/ws", nil)
	var b ConnectResponse
	readWS(t, second, &b)
	subscribe(b)
	s.Close()
	select {
	case err := <-source.finished:
		if !errors.Is(err, context.Canceled) {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("projection did not cancel with gateway shutdown")
	}
}
