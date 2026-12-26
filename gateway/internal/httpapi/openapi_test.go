package httpapi_test

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/app"
)

func TestGatewayServesCompleteOpenAPIDocument(t *testing.T) {
	root := t.TempDir()
	t.Setenv("HOME", root)
	wingHome := filepath.Join(root, "wing")
	core := filepath.Join(wingHome, "core")
	if err := os.MkdirAll(core, 0o700); err != nil {
		t.Fatal(err)
	}
	upstream := httptest.NewServer(http.NotFoundHandler())
	t.Cleanup(upstream.Close)
	config := fmt.Sprintf(`fleet: {enabled: false}
providers:
  - {name: probe, base_url: %q, api_key: fake, models: [{name: demo}]}
agents: [{name: default, model: demo}]
`, upstream.URL)
	if err := os.WriteFile(filepath.Join(core, "config.yaml"), []byte(config), 0o600); err != nil {
		t.Fatal(err)
	}
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = listener.Close() })
	port := listener.Addr().(*net.TCPAddr).Port
	gateway, err := app.New(t.Context(), app.Options{
		WingHome: wingHome, SessionsPath: filepath.Join(root, "sessions"), LogOutput: io.Discard,
		Port: &port, Shutdown: func() {},
	})
	if err != nil {
		t.Fatal(err)
	}
	served := make(chan error, 1)
	go func() { served <- gateway.Serve(listener) }()
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if err := gateway.Shutdown(ctx); err != nil {
			t.Error(err)
		}
		if err := <-served; err != nil {
			t.Error(err)
		}
	})

	client := &http.Client{Timeout: 5 * time.Second, Transport: &http.Transport{}}
	defer client.CloseIdleConnections()
	resp, err := client.Get("http://" + listener.Addr().String() + "/openapi.json")
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET /openapi.json: %s", resp.Status)
	}
	var servedDocument map[string]any
	if err := json.NewDecoder(resp.Body).Decode(&servedDocument); err != nil {
		t.Fatal(err)
	}
	data, err := os.ReadFile("openapi.json")
	if err != nil {
		t.Fatal(err)
	}
	var snapshot map[string]any
	if err := json.Unmarshal(data, &snapshot); err != nil {
		t.Fatal(err)
	}

	for _, pair := range []struct {
		actual, expected map[string]any
		missing          string
	}{
		{servedDocument, snapshot, "missing from the generated Python snapshot"},
		{snapshot, servedDocument, "missing from the Go gateway"},
	} {
		paths, _ := pair.actual["paths"].(map[string]any)
		expectedPaths, _ := pair.expected["paths"].(map[string]any)
		for path, raw := range paths {
			operations, _ := raw.(map[string]any)
			expectedOperations, _ := expectedPaths[path].(map[string]any)
			for method := range operations {
				if _, ok := expectedOperations[method]; !ok {
					t.Errorf("%s %s: %s", strings.ToUpper(method), path, pair.missing)
				}
			}
		}
	}
	if !reflect.DeepEqual(servedDocument, snapshot) && !t.Failed() {
		t.Error("Go /openapi.json differs from the generated Python snapshot; see OPENAPI.md")
	}
}
