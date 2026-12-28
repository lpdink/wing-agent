package httpapi

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/fleet"
)

// The fake master owns the control file. The forward command waits for the
// test upstream to listen on the requested loopback address before succeeding.
func fleetRelay(t *testing.T, upstream http.Handler) (*fleet.Supervisor, *httptest.Server) {
	t.Helper()
	root := t.TempDir()
	t.Setenv("HOME", root)
	t.Setenv("PATH", root)
	if err := os.Mkdir(filepath.Join(root, ".ssh"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, ".ssh/config"), []byte("Host dev\nHostName dev.example\n"), 0600); err != nil {
		t.Fatal(err)
	}
	const ssh = `#!/bin/sh
if [ "$1" = -N ]; then
    : > "$5"
    exec /bin/sleep 60
fi
printf '%s\n' "${8%:127.0.0.1:*}" > "$HOME/address"
read -r status < "$HOME/ready"
[ "$status" = ready ]
`
	if err := os.WriteFile(filepath.Join(root, "ssh"), []byte(ssh), 0700); err != nil {
		t.Fatal(err)
	}
	address := filepath.Join(root, "address")
	readyPath := filepath.Join(root, "ready")
	if err := syscall.Mkfifo(readyPath, 0600); err != nil {
		t.Fatal(err)
	}
	ready, err := os.OpenFile(readyPath, os.O_RDWR|syscall.O_NONBLOCK, 0)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ready.Close() })
	supervisor := fleet.New(t.Context(), slog.Default())
	t.Cleanup(supervisor.Close)
	supervisor.Reconcile(fleet.Config{Enabled: true, RemotePort: 4321, ProbeInterval: time.Hour, ConnectTimeout: 5 * time.Second,
		Hosts: map[string]fleet.HostConfig{"dev": {APIKey: "remote"}}})
	// Darwin FIFOs do not support read deadlines. Consume each complete address
	// before acknowledging it, so a bind retry cannot reuse the previous port.
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	ticker := time.NewTicker(5 * time.Millisecond)
	defer ticker.Stop()
	var listener net.Listener
	for listener == nil {
		select {
		case <-ctx.Done():
			t.Fatal("timed out waiting for fake SSH forward address")
		case <-ticker.C:
		}
		data, err := os.ReadFile(address)
		if err != nil && !errors.Is(err, os.ErrNotExist) {
			t.Fatal(err)
		}
		addr, complete := strings.CutSuffix(string(data), "\n")
		if !complete {
			continue
		}
		if err := os.Remove(address); err != nil {
			t.Fatal(err)
		}
		listener, err = net.Listen("tcp4", addr)
		if errors.Is(err, syscall.EADDRINUSE) {
			if _, err := fmt.Fprintln(ready, "busy"); err != nil {
				t.Fatal(err)
			}
		} else if err != nil {
			t.Fatal(err)
		}
	}
	mux := http.NewServeMux()
	upstreamServer := New(Options{Version: "upstream"})
	t.Cleanup(upstreamServer.Close)
	mux.Handle("/api/health", upstreamServer)
	mux.Handle("/", upstream)
	remote := &http.Server{Handler: mux}
	t.Cleanup(func() { remote.Close() })
	go remote.Serve(listener)
	if _, err := fmt.Fprintln(ready, "ready"); err != nil {
		t.Fatal(err)
	}
	_, hub := testServer(t, Options{Fleet: supervisor, Version: "hub", Commit: "local", Origins: []string{"https://ui.example"}})
	status, body := post(t, hub.URL+"/api/fleet/refresh", "", "")
	var result struct{ Hosts []fleet.Host }
	if status != 200 || json.Unmarshal([]byte(body), &result) != nil || len(result.Hosts) != 2 ||
		result.Hosts[0].Health == nil || result.Hosts[0].Health.Version != "hub" || result.Hosts[1].Health == nil ||
		result.Hosts[1].Health.Version != "upstream" || result.Hosts[1].Status != "online" {
		t.Fatalf("refresh: %d %s", status, body)
	}
	return supervisor, hub
}

func TestFleetRelayAbortsPartialResponseAndRetiresTarget(t *testing.T) {
	supervisor, hub := fleetRelay(t, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer remote" {
			http.Error(w, "missing remote key", http.StatusUnauthorized)
			return
		}
		w.Header().Set("Access-Control-Allow-Origin", "*")
		w.Header().Set("Access-Control-Expose-Headers", "X-Upstream")
		if r.URL.Path == "/redirect" {
			w.Header().Set("Location", "http://"+r.Host)
			w.WriteHeader(http.StatusTemporaryRedirect)
			return
		}
		fmt.Fprint(w, "partial")
		w.(http.Flusher).Flush()
		panic(http.ErrAbortHandler)
	}))
	client := hub.Client()
	client.Timeout = 5 * time.Second
	client.CheckRedirect = func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }
	request, err := http.NewRequest(http.MethodHead, hub.URL+"/m/dev/redirect", nil)
	if err != nil {
		t.Fatal(err)
	}
	request.Header.Set("Origin", "https://ui.example")
	redirect, err := client.Do(request)
	if err != nil {
		t.Fatal(err)
	}
	redirect.Body.Close()
	h := redirect.Header
	if redirect.StatusCode != 307 || h.Get("Location") != "/m/dev/" ||
		len(h.Values("Access-Control-Allow-Origin")) != 1 || h.Get("Access-Control-Allow-Origin") != "https://ui.example" ||
		len(h.Values("Access-Control-Expose-Headers")) != 1 || !strings.Contains(h.Get("Access-Control-Expose-Headers"), "Content-Range") {
		t.Fatalf("hub redirect and CORS: %d %v", redirect.StatusCode, h)
	}
	_, target := supervisor.Target("dev")
	response, err := client.Get(hub.URL + "/m/dev/download")
	if err != nil {
		t.Fatal(err)
	}
	body, err := io.ReadAll(response.Body)
	response.Body.Close()
	if response.StatusCode != 200 || string(body) != "partial" || !errors.Is(err, io.ErrUnexpectedEOF) {
		t.Fatalf("truncated response = %d %q, %v", response.StatusCode, body, err)
	}
	if target == nil || target.Context().Err() == nil {
		t.Fatal("truncated download left its tunnel active")
	}
	ctx, cancel := fleetRequestContext(httptest.NewRequest("GET", "/m/dev/download", nil), target)
	defer cancel()
	if !errors.Is(ctx.Err(), context.Canceled) {
		t.Fatal("request that retained a stale target could still dial")
	}
	if status, body := post(t, hub.URL+"/m/dev/download", "", ""); status != 502 || !strings.Contains(body, "fleet_host_offline") {
		t.Fatalf("offline request = %d %s", status, body)
	}
	supervisor.Close()
	if status, body := post(t, hub.URL+"/api/fleet/refresh", "", ""); status != 503 || !strings.Contains(body, "shutting down") {
		t.Fatalf("closed refresh = %d %s", status, body)
	}
}

func TestFleetWebSocketNegotiationAndDisconnect(t *testing.T) {
	supervisor, hub := fleetRelay(t, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Has("reject") {
			http.Error(w, "unavailable", http.StatusTooManyRequests)
			return
		}
		protocol := "events.v2"
		if r.URL.Query().Has("invalid") {
			protocol = "unoffered"
		}
		if r.Header.Get("Authorization") != "Bearer remote" {
			http.Error(w, "missing remote key", http.StatusUnauthorized)
			return
		}
		var accept websocket.Upgrader
		ws, err := accept.Upgrade(w, r, http.Header{"Sec-WebSocket-Protocol": {protocol}})
		if err != nil {
			t.Error(err)
			return
		}
		defer ws.Close()
		if r.URL.Query().Has("empty-close") {
			if err := ws.WriteMessage(websocket.CloseMessage, nil); err != nil {
				t.Error(err)
			}
			return
		}
		ws.SetReadDeadline(time.Now().Add(5 * time.Second))
		kind, payload, err := ws.ReadMessage()
		if err == nil {
			if err := ws.WriteMessage(kind, payload); err != nil {
				t.Error(err)
			}
		}
	}))
	url := "ws" + strings.TrimPrefix(hub.URL, "http") + "/m/dev/ws"
	dialer := websocket.Dialer{Subprotocols: []string{"events.v1", "events.v2"}, HandshakeTimeout: 5 * time.Second}
	rejected := func(query string, status int, code string) {
		t.Helper()
		ws, response, err := dialer.DialContext(t.Context(), url+query, nil)
		if ws != nil {
			ws.Close()
		}
		if !errors.Is(err, websocket.ErrBadHandshake) || response == nil {
			t.Fatalf("%s: %v", query, err)
		}
		defer response.Body.Close()
		var result struct{ Error string }
		if response.StatusCode != status || json.NewDecoder(response.Body).Decode(&result) != nil || result.Error != code {
			t.Fatalf("%s: status %d, error %q", query, response.StatusCode, result.Error)
		}
	}
	rejected("?reject", 429, "fleet_upstream_rejected")
	ws, _, err := dialer.DialContext(t.Context(), url, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer ws.Close()
	ws.SetReadDeadline(time.Now().Add(5 * time.Second))
	if ws.Subprotocol() != "events.v2" {
		t.Fatalf("subprotocol = %q", ws.Subprotocol())
	}
	if err := ws.WriteMessage(websocket.BinaryMessage, []byte("\x00\xff")); err != nil {
		t.Fatal(err)
	}
	if kind, body, err := ws.ReadMessage(); err != nil || kind != websocket.BinaryMessage || string(body) != "\x00\xff" {
		t.Fatalf("binary relay: %d %q %v", kind, body, err)
	}
	if _, _, err := ws.ReadMessage(); !websocket.IsCloseError(err, websocket.CloseInternalServerErr) {
		t.Fatalf("remote disconnect = %v", err)
	}
	empty, _, err := dialer.DialContext(t.Context(), url+"?empty-close", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer empty.Close()
	empty.SetReadDeadline(time.Now().Add(5 * time.Second))
	if _, _, err := empty.ReadMessage(); !websocket.IsCloseError(err, websocket.CloseNormalClosure) {
		t.Fatalf("remote close without status = %v", err)
	}
	rejected("?invalid", 502, "fleet_host_offline")
	if known, target := supervisor.Target("dev"); !known || target != nil {
		t.Fatal("invalid upstream negotiation did not retire the connection")
	}
}
