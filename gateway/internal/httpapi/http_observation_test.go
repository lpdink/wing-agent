package httpapi

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/terminal"
)

func TestHTTPObservationUsesDispatchRouteAndAuthorizationReason(t *testing.T) {
	for _, tc := range []struct {
		name, method, url, key string
		host, peer             string
		setup, preflight       bool
		origin                 string
		status                 int
		route, reason, body    string
	}{
		{name: "health", method: "GET", url: "/api/health", status: 200, route: "/api/health"},
		{name: "route response", method: "POST", url: "/api/example", key: "admin", status: 422, route: "/api/example", body: `{"error":"validation_error","detail":"invalid example"}`},
		{name: "wrong method", method: "GET", url: "/api/example", key: "admin", status: 405, route: "/api/example", body: `{"error":"method_not_allowed","detail":"Method Not Allowed"}`},
		{name: "unknown", method: "GET", url: "/private/unknown?q=value", key: "admin", status: 404, route: "unmatched"},
		{name: "redirect", method: "GET", url: "/api/health/", key: "admin", status: 307, route: "unmatched"},
		{name: "missing key", method: "POST", url: "/api/example", status: 401, route: "unmatched", reason: "missing_key", body: `{"error":"unauthorized","detail":"Invalid or missing API key"}`},
		{name: "invalid key", method: "POST", url: "/api/example", key: "bad", status: 401, route: "unmatched", reason: "invalid_key", body: `{"error":"unauthorized","detail":"Invalid or missing API key"}`},
		{name: "wrong role", method: "POST", url: "/api/example", key: "tool", status: 403, route: "unmatched", reason: "role_forbidden", body: `{"error":"forbidden","detail":"Role not permitted to access this endpoint"}`},
		{name: "preflight accepted", method: "OPTIONS", url: "/api/example", preflight: true, origin: "http://localhost:4444", status: 200, route: "unmatched", body: "OK"},
		{name: "preflight rejected", method: "OPTIONS", url: "/api/example", preflight: true, origin: "https://external.example", status: 400, route: "unmatched", body: "Disallowed CORS origin"},
		{name: "setup peer", method: "GET", url: "/api/health", setup: true, peer: "192.0.2.42:12345", status: 403, route: "unmatched", reason: "setup_non_loopback"},
		{name: "setup bind", method: "GET", url: "/api/health", setup: true, host: "0.0.0.0", status: 403, route: "unmatched", reason: "setup_non_loopback_bind"},
		{name: "setup guard", method: "POST", url: "/api/example", setup: true, status: 503, route: "unmatched", body: `{"error":"setup_mode","detail":"repair"}`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var calls, rejects int
			var gotMethod, gotPath, gotRoute, gotReason string
			var gotStatus int
			var gotDuration time.Duration
			s := New(Options{
				Host: tc.host,
				Policy: func() Policy {
					return Policy{AuthEnabled: true, Setup: tc.setup, SetupDetail: "repair", Keys: []APIKey{{"admin", "admin"}, {"tool", RoleToolRuntime}}}
				},
				Register: func(router *Router) {
					router.HandleFunc("POST", "/api/example", func(w http.ResponseWriter, r *http.Request) {
						WriteError(w, &Error{Status: 422, Detail: "invalid example"})
					})
				},
				OnHTTPRequest: func(method, path, route string, status int, elapsed time.Duration) {
					calls++
					gotMethod, gotPath, gotRoute, gotStatus, gotDuration = method, path, route, status, elapsed
				},
				OnAuthRejection: func(reason string) {
					rejects++
					gotReason = reason
				},
			})
			req := httptest.NewRequest(tc.method, tc.url, nil)
			req.RemoteAddr = "127.0.0.1:12345"
			if tc.peer != "" {
				req.RemoteAddr = tc.peer
			}
			if tc.key != "" {
				req.Header.Set("X-API-Key", tc.key)
			}
			if tc.preflight {
				req.Header.Set("Origin", tc.origin)
				req.Header.Set("Access-Control-Request-Method", "POST")
			}
			res := httptest.NewRecorder()
			s.ServeHTTP(res, req)
			if res.Code != tc.status || tc.body != "" && res.Body.String() != tc.body {
				t.Fatalf("response = %d %q", res.Code, res.Body)
			}
			if calls != 1 || gotMethod != tc.method || gotPath != req.URL.Path || gotRoute != tc.route || gotStatus != tc.status || gotDuration < 0 {
				t.Fatalf("HTTP observation = %d calls, %s %s %s %d %v", calls, gotMethod, gotPath, gotRoute, gotStatus, gotDuration)
			}
			wantDenials := 0
			if tc.reason != "" {
				wantDenials = 1
			}
			if rejects != wantDenials || gotReason != tc.reason {
				t.Fatalf("auth observation = %d calls, %q", rejects, gotReason)
			}
		})
	}
}

func TestHTTPObservationPreservesFlushAndFinalStatus(t *testing.T) {
	statuses := make(chan int, 2)
	_, server := testServer(t, Options{
		Register: func(router *Router) {
			router.HandleFunc("GET", "/api/stream", func(w http.ResponseWriter, r *http.Request) {
				w.WriteHeader(http.StatusEarlyHints)
				if err := http.NewResponseController(w).SetReadDeadline(time.Now().Add(time.Second)); err != nil {
					t.Error(err)
				}
				flusher, ok := w.(http.Flusher)
				if !ok {
					t.Error("observed writer lost flush support")
					return
				}
				flusher.Flush()
				_, _ = fmt.Fprint(w, "streamed")
			})
			router.HandleFunc("GET", "/api/empty", func(http.ResponseWriter, *http.Request) {})
		},
		OnHTTPRequest: func(_, _, _ string, status int, _ time.Duration) { statuses <- status },
	})
	for endpoint, want := range map[string]string{"/api/stream": "streamed", "/api/empty": ""} {
		res, err := server.Client().Get(server.URL + endpoint)
		if err != nil {
			t.Fatal(err)
		}
		body, err := io.ReadAll(res.Body)
		res.Body.Close()
		if err != nil || res.StatusCode != 200 || string(body) != want {
			t.Fatalf("%s returned %d %q (%v)", endpoint, res.StatusCode, body, err)
		}
		select {
		case status := <-statuses:
			if status != 200 {
				t.Fatalf("%s observed %d", endpoint, status)
			}
		case <-time.After(5 * time.Second):
			t.Fatal("stream completion was not observed")
		}
	}
}

func TestHTTPObservationLeavesBothUpgradesOnRawWriter(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("WING_HOME", home)
	terminals := terminal.New(nil)
	t.Cleanup(terminals.Shutdown)
	paths := make(chan string, 8)
	s := New(Options{Terminals: terminals, OnHTTPRequest: func(_, path, _ string, _ int, _ time.Duration) { paths <- path }})
	finished := make(chan string, 2)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.ServeHTTP(w, r)
		if isUpgrade(r) {
			finished <- r.URL.Path
		}
	}))
	t.Cleanup(func() {
		s.Close()
		server.Close()
	})
	status, body := post(t, server.URL+"/api/terminal/create", "", `{"cols":80,"rows":24,"shell":"/bin/sh"}`)
	var result struct {
		Terminal terminal.Info `json:"terminal"`
	}
	if err := json.Unmarshal([]byte(body), &result); err != nil || status != 200 || result.Terminal.ID == "" {
		t.Fatalf("create terminal: %d %s (%v)", status, body, err)
	}
	ws := dial(t, server.URL+"/ws", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	if hello.Type != "connected" {
		t.Fatalf("unexpected /ws hello: %+v", hello)
	}
	term := dial(t, server.URL+"/ws/term?cols=80&rows=24&id="+result.Terminal.ID, nil)
	var attached terminal.Attachment
	readWS(t, term, &attached)
	kind, replay, err := term.ReadMessage()
	if err != nil || kind != websocket.BinaryMessage || !strings.HasPrefix(string(replay), "\x1b[0m\x1b[2J\x1b[H") {
		t.Fatalf("PTY replay kind=%d data=%q (%v)", kind, replay, err)
	}
	ws.Close()
	term.Close()
	for range 2 {
		select {
		case <-finished:
		case <-time.After(5 * time.Second):
			t.Fatal("upgrade handler did not finish")
		}
	}
	select {
	case got := <-paths:
		if got != "/api/terminal/create" || len(paths) != 0 {
			t.Fatalf("unexpected HTTP observation during upgrades: %q (%d more)", got, len(paths))
		}
	default:
		t.Fatal("terminal create was not observed")
	}
}
