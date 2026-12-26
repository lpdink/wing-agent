package app

import (
	"bytes"
	"context"
	"encoding/json"
	"image"
	"image/color"
	"image/png"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

type coverageFields = map[string]any

type coverageGateway struct {
	base, sessions string
	client         *http.Client
}

func startCoverageGateway(t *testing.T, upstream string, protocol provider.Protocol, services func(context.Context, Dependencies) Services) coverageGateway {
	t.Helper()
	return startCoverageGatewayWithWindow(t, upstream, protocol, services, 8192, 1024)
}

func startCoverageGatewayWithWindow(t *testing.T, upstream string, protocol provider.Protocol, services func(context.Context, Dependencies) Services, window, keep int) coverageGateway {
	t.Helper()
	root := t.TempDir()
	home, sessions := filepath.Join(root, "home"), filepath.Join(root, "sessions")
	if err := os.MkdirAll(filepath.Join(home, "core"), 0o700); err != nil {
		t.Fatal(err)
	}
	model := coverageFields{"name": "fixture", "capabilities": coverageFields{"vision": true}, "context_window_tokens": window, "keep_recent_tokens": keep}
	config := coverageFields{
		"providers": []coverageFields{{"name": "fixture", "protocol": protocol, "base_url": upstream, "api_key": "fixture", "models": []coverageFields{model}, "explicit_cache_mode": false, "max_tokens": 128}},
		"agents":    []coverageFields{{"name": "default", "model": "fixture", "system_prompt": "fixture system", "tools": []string{}, "steer": true}},
	}
	if err := os.WriteFile(filepath.Join(home, "core", "config.yaml"), coverageJSON(t, config), 0o600); err != nil {
		t.Fatal(err)
	}
	gateway, err := New(t.Context(), Options{WingHome: home, SessionsPath: sessions, Services: services, LogOutput: io.Discard})
	if err != nil {
		t.Fatal(err)
	}
	h := coverageGateway{base: serveForTest(t, gateway), sessions: sessions, client: &http.Client{Timeout: 25 * time.Second}}
	if reply := h.json(t, http.MethodGet, "/api/health", nil, "", http.StatusOK); reply["setup_mode"] == true {
		t.Fatalf("gateway in setup mode: %+v", reply)
	}
	return h
}

func coverageJSON(t *testing.T, value any) []byte {
	t.Helper()
	data, err := json.Marshal(value)
	if err != nil {
		t.Fatal(err)
	}
	return data
}

func (h coverageGateway) request(t *testing.T, method, path string, data []byte, contentType, client string, statuses ...int) []byte {
	t.Helper()
	r, err := http.NewRequestWithContext(t.Context(), method, h.base+path, bytes.NewReader(data))
	if err != nil {
		t.Fatal(err)
	}
	r.Header.Set("Content-Type", contentType)
	if client != "" {
		r.Header.Set("X-Client-Id", client)
	}
	res, err := h.client.Do(r)
	if err != nil {
		t.Fatal(err)
	}
	defer res.Body.Close()
	body, err := io.ReadAll(res.Body)
	if err != nil || !slices.Contains(statuses, res.StatusCode) {
		t.Fatalf("%s %s = %d, %s, %v; want status in %v", method, path, res.StatusCode, body, err, statuses)
	}
	return body
}

func (h coverageGateway) json(t *testing.T, method, path string, value any, client string, statuses ...int) coverageFields {
	t.Helper()
	body := h.request(t, method, path, coverageJSON(t, value), "application/json", client, statuses...)
	var data coverageFields
	if err := json.Unmarshal(body, &data); err != nil {
		t.Fatalf("decode %s: %v", body, err)
	}
	return data
}

func (h coverageGateway) post(t *testing.T, path string, body coverageFields) coverageFields {
	t.Helper()
	return h.json(t, http.MethodPost, "/api/session/"+path, body, "", http.StatusOK)
}

func (h coverageGateway) create(t *testing.T, id string, override coverageFields) string {
	t.Helper()
	return h.post(t, "create", coverageFields{"session_id": id, "agent": override})["session_id"].(string)
}

func coverageMessage(id, request, text string) coverageFields {
	return coverageFields{"session_id": id, "request_id": request, "content": text}
}

func (h coverageGateway) history(t *testing.T, id string) []byte {
	t.Helper()
	data, err := os.ReadFile(filepath.Join(h.sessions, id, "history.jsonl"))
	if err != nil {
		t.Fatal(err)
	}
	return data
}

func coverageRows(t *testing.T, data []byte) []coverageFields {
	t.Helper()
	var rows []coverageFields
	for _, line := range bytes.Split(bytes.TrimSpace(data), []byte("\n")) {
		var row coverageFields
		if err := json.Unmarshal(line, &row); err != nil {
			t.Fatalf("decode history record %s: %v", line, err)
		}
		rows = append(rows, row)
	}
	return rows
}

type coverageSocket struct {
	conn *websocket.Conn
	id   string
}

func (h coverageGateway) socket(t *testing.T, name string) coverageSocket {
	t.Helper()
	conn, res, err := websocket.DefaultDialer.DialContext(t.Context(), "ws"+strings.TrimPrefix(h.base, "http")+"/ws?client_id="+url.QueryEscape(name), nil)
	if err != nil {
		t.Fatalf("websocket handshake: %v, %v", res, err)
	}
	t.Cleanup(func() { _ = conn.Close() })
	ws := coverageSocket{conn: conn}
	hello := ws.read(t)
	ws.id, _ = hello["client_id"].(string)
	if ws.id != name {
		t.Fatalf("handshake client ID: %v", hello)
	}
	return ws
}

func (s coverageSocket) read(t *testing.T) coverageFields {
	t.Helper()
	if err := s.conn.SetReadDeadline(time.Now().Add(8 * time.Second)); err != nil {
		t.Fatal(err)
	}
	var data coverageFields
	if err := s.conn.ReadJSON(&data); err != nil {
		t.Fatal(err)
	}
	return data
}

func (s coverageSocket) send(t *testing.T, body coverageFields) {
	t.Helper()
	if err := s.conn.WriteJSON(body); err != nil {
		t.Fatal(err)
	}
}

func (s coverageSocket) expect(t *testing.T, kind string, forbidden ...string) coverageFields {
	t.Helper()
	return s.expectWhere(t, kind, func(coverageFields) bool { return true }, forbidden...)
}

func (s coverageSocket) expectWhere(t *testing.T, kind string, match func(coverageFields) bool, forbidden ...string) coverageFields {
	t.Helper()
	for range 80 {
		frame := s.read(t)
		code, _ := frame["type"].(string)
		if code == kind && match(frame) {
			return frame
		}
		if slices.Contains(forbidden, code) {
			t.Fatalf("unexpected %q before %s: %+v", code, kind, frame)
		}
	}
	t.Fatalf("no WebSocket frame of type %q", kind)
	return nil
}

func (h coverageGateway) subscribe(t *testing.T, ws coverageSocket, id string) coverageFields {
	t.Helper()
	h.json(t, http.MethodPost, "/api/session/subscribe", coverageFields{"session_id": id}, ws.id, http.StatusOK)
	return ws.expect(t, "sync_session", "error")
}

func (h coverageGateway) unsubscribe(t *testing.T, ws coverageSocket, id string) {
	t.Helper()
	h.json(t, http.MethodPost, "/api/session/unsubscribe", coverageFields{"session_id": id}, ws.id, http.StatusOK)
}

func coveragePNG(t *testing.T, shade uint8) []byte {
	t.Helper()
	pixel := image.NewGray(image.Rect(0, 0, 1, 1))
	pixel.SetGray(0, 0, color.Gray{Y: shade})
	var data bytes.Buffer
	if err := png.Encode(&data, pixel); err != nil {
		t.Fatal(err)
	}
	return data.Bytes()
}

func (h coverageGateway) upload(t *testing.T, id string, data []byte) coverageFields {
	t.Helper()
	body := h.request(t, http.MethodPost, "/api/session/media?session_id="+url.QueryEscape(id), data, "application/octet-stream", "", http.StatusOK)
	var ref coverageFields
	if err := json.Unmarshal(body, &ref); err != nil {
		t.Fatal(err)
	}
	return ref["media"].(map[string]any)
}

// Use the application session adapter and model binding, injecting only the
// operation that needs an ordering or failure gate for a specific scenario.
func coverageSessionServices(configure func(Dependencies, *session.Options)) func(context.Context, Dependencies) Services {
	return func(ctx context.Context, deps Dependencies) Services {
		runner := turn.New(turn.Dependencies{Generate: deps.Generate, Resolve: deps.resolveTurn})
		opts := session.Options{File: deps.Storage, Config: deps.Config, Tools: deps.Tools, Logger: deps.Logger, Run: runner.Run}
		configure(deps, &opts)
		service := session.NewService(ctx, opts)
		adapter := &sessionTransport{ctx: ctx, service: service, config: deps.Config, keys: make(map[*httpapi.Client]string)}
		return Services{Sessions: adapter, SessionFiles: adapter, Register: adapter.register, Close: service.Close}
	}
}
