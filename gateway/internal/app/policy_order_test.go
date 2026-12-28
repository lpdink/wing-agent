package app

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestPolicyProviderRequestsKeepExactOptionsThroughReload(t *testing.T) {
	captured := make(chan map[string]json.RawMessage, 8)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var body map[string]json.RawMessage
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Error(err)
			w.WriteHeader(400)
			return
		}
		captured <- body
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"reply"},"finish_reason":"stop"}]}`+"\n\ndata: [DONE]\n\n")
	}))
	defer upstream.Close()
	root := t.TempDir()
	path := filepath.Join(root, "core", "config.yaml")
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		t.Fatal(err)
	}
	const numbers = `[1.0e-500,1.0e+500,0.12345678901234567891,0.12345678901234567892]`
	const schema = `{"properties":{"z":{"oneOf":[{"z":true,"a":false}]},"a":` + numbers + `}}`
	const reordered = `{"properties":{"a":` + numbers + `,"z":{"oneOf":[{"z":true,"a":false}]}}}`
	write := func(thinking string) {
		t.Helper()
		text := fmt.Sprintf(`providers:
  - name: demo
    api_key: fixture-secret
    base_url: %s
    models: [{name: demo}]
    extra_body:
      enable_thinking: %s
      schema: %s
agents: [{name: main, model: demo}]
`, upstream.URL, thinking, schema)
		if err := os.WriteFile(path, []byte(text), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	write("1.0e-500")
	gateway, err := New(t.Context(), Options{WingHome: root, LogOutput: io.Discard})
	if err != nil {
		t.Fatal(err)
	}
	h := coverageGateway{app: gateway, base: serveForTest(t, gateway), client: &http.Client{Timeout: 5 * time.Second}}
	id := h.create(t, "precision", coverageFields{})
	ws := h.socket(t, "settings")
	h.subscribe(t, ws, id)
	check := func(label, thinking, want string) {
		t.Helper()
		p := gateway.state.Load().config.Values().Providers[0]
		if !p.ConfiguredThinking() {
			t.Fatal("nonzero thinking disabled")
		}
		ws.send(t, coverageMessage(id, label, label))
		ws.expect(t, "done", "error")
		body := coverageReceive(t, captured)
		if string(body["schema"]) != want || string(body["enable_thinking"]) != thinking {
			t.Fatalf("%s: schema=%s thinking=%s", label, body["schema"], body["enable_thinking"])
		}
	}
	reload := func() {
		t.Helper()
		if result := h.json(t, "POST", "/api/system/reload", nil, "", 200); result["ok"] != true {
			t.Fatal(result)
		}
	}
	check("boot", "1.0e-500", schema)
	write("1.0e+500")
	reload()
	check("reload", "1.0e+500", schema)
	var view struct {
		Values      json.RawMessage `json:"values"`
		Fingerprint string          `json:"fingerprint"`
	}
	raw := h.request(t, "GET", "/api/settings/get", nil, "", "", 200)
	if err := json.Unmarshal(raw, &view); err != nil || strings.Contains(string(raw), "fixture-secret") || !strings.Contains(string(view.Values), schema) {
		t.Fatalf("masked view lost order or exposed secret: %v", err)
	}
	updated := strings.Replace(string(view.Values), schema, reordered, 1)
	result := h.json(t, "POST", "/api/settings/set", coverageFields{"base": view.Fingerprint, "document": json.RawMessage(updated)}, "", 200)
	if result["ok"] != true || result["reload"].(coverageFields)["ok"] != true || string(coverageJSON(t, result["changed"])) != `["providers[0].extra_body"]` {
		t.Fatal(result)
	}
	check("edited", "1.0e+500", reordered)
	reload()
	check("reloaded", "1.0e+500", reordered)
}
