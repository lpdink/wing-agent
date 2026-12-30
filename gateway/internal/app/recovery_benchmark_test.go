package app

import (
	"bufio"
	"context"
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

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func writeHTTPRecoveryFixture(b *testing.B, root, id string) (int64, int) {
	b.Helper()
	dir := filepath.Join(root, id)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		b.Fatal(err)
	}
	metadata := `{"session_name":"http-recovery","last_turn_end":"2026-06-01T12:00:00","last_turn_subtype":"success"}`
	if err := os.WriteFile(filepath.Join(dir, "metadata.json"), []byte(metadata), 0o600); err != nil {
		b.Fatal(err)
	}
	file, err := os.Create(filepath.Join(dir, "history.jsonl"))
	if err != nil {
		b.Fatal(err)
	}
	writer := bufio.NewWriterSize(file, 256<<10)
	var total int64
	write := func(line string) {
		n, err := writer.WriteString(line + "\n")
		if err != nil {
			b.Fatal(err)
		}
		total += int64(n)
	}
	const oldRows = 30000
	oldPad := strings.Repeat("o", 1698)
	parent := ""
	oldLast := ""
	for i := range oldRows {
		uuid := fmt.Sprintf("old-%06d", i)
		parentField := ""
		if parent != "" {
			parentField = `,"parent_uuid":"` + parent + `"`
		}
		if i%2 == 0 {
			write(`{"role":"user","uuid":"` + uuid + `"` + parentField + `,"content":"` + oldPad + `"}`)
		} else {
			write(`{"role":"assistant","uuid":"` + uuid + `"` + parentField + `,"content_blocks":[{"type":"text","text":"` + oldPad + `"}]}`)
		}
		parent, oldLast = uuid, uuid
	}
	write(`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"` + oldLast + `","content":"[Compact] prior history"}`)
	const tailRows = 816
	messages := 1
	parent = "summary"
	pads := [4]string{strings.Repeat("u", 1700), strings.Repeat("c", 1800), strings.Repeat("t", 2300), strings.Repeat("a", 1800)}
	for i := range tailRows {
		kind := i % 6
		uuid := fmt.Sprintf("tail-%06d", i)
		parentField := ""
		if parent != "" {
			parentField = `,"parent_uuid":"` + parent + `"`
		}
		callID := fmt.Sprintf("tail-call-%06d", i)
		switch kind {
		case 0:
			write(`{"role":"user","uuid":"` + uuid + `"` + parentField + `,"content":"` + pads[0] + `"}`)
			messages++
		case 1:
			write(`{"role":"assistant","uuid":"` + uuid + `"` + parentField + `,"content_blocks":[{"type":"text","text":"` + pads[1] +
				`"},{"type":"tool_use","id":"` + callID + `","name":"Read","input":{}}]}`)
			messages++
		case 2:
			prevCall := fmt.Sprintf("tail-call-%06d", i-1)
			write(`{"role":"tool","uuid":"` + uuid + `"` + parentField + `,"tool_call_id":"` + prevCall + `","tool_success":true,"content":"` + pads[2] + `"}`)
			messages++
		case 3:
			write(`{"role":"assistant","uuid":"` + uuid + `"` + parentField + `,"content_blocks":[{"type":"text","text":"` + pads[3] + `"}]}`)
			messages++
		case 4:
			write(`{"role":"event","type":"done","uuid":"` + uuid + `"` + parentField + `,"ts":"2026-06-01T12:00:00"}`)
		case 5:
			write(`{"role":"event","type":"turn_result","subtype":"success","uuid":"` + uuid + `"` + parentField + `,"ts":"2026-06-01T12:00:00"}`)
		}
		parent = uuid
	}
	if err := writer.Flush(); err != nil {
		b.Fatal(err)
	}
	if err := file.Close(); err != nil {
		b.Fatal(err)
	}
	stat, err := os.Stat(filepath.Join(dir, "history.jsonl"))
	if err != nil || stat.Size() != total {
		b.Fatalf("fixture size %d, %v", stat.Size(), err)
	}
	return total, messages
}

func BenchmarkHTTPResumeRecovery(b *testing.B) {
	root := b.TempDir()
	const id = "http-recovery"
	fixtureBytes, messages := writeHTTPRecoveryFixture(b, root, id)
	store, err := storage.NewFile(root)
	if err != nil {
		b.Fatal(err)
	}
	config, problems := settings.Validate(coverageFields{
		"providers": []any{coverageFields{
			"name": "fixture", "base_url": "http://127.0.0.1:1/v1", "api_key": "fixture",
			"models": []any{coverageFields{"name": "fixture"}},
		}},
		"agents": []any{coverageFields{"name": "default", "model": "fixture"}},
	})
	if config == nil {
		b.Fatalf("settings: %v", problems)
	}
	ctx := b.Context()
	service := session.NewService(ctx, session.Options{File: store, Config: func() *settings.Config { return config }})
	transport := &sessionTransport{ctx: ctx, service: service, config: func() *settings.Config { return config }}
	wire := httpapi.New(httpapi.Options{Sessions: transport, SessionList: transport, Register: func(router *httpapi.Router) {
		transport.register(router)
	}})
	server := httptest.NewServer(wire)
	b.Cleanup(func() {
		server.Close()
		wire.Close()
		if err := service.Close(context.Background()); err != nil {
			b.Error(err)
		}
	})
	client := &http.Client{Timeout: 30 * time.Second}
	call := func(path string) {
		body, err := json.Marshal(map[string]string{"session_id": id})
		if err != nil {
			b.Fatal(err)
		}
		request, err := http.NewRequestWithContext(ctx, http.MethodPost, server.URL+path, strings.NewReader(string(body)))
		if err != nil {
			b.Fatal(err)
		}
		request.Header.Set("Content-Type", "application/json")
		response, err := client.Do(request)
		if err != nil {
			b.Fatal(err)
		}
		defer response.Body.Close()
		data, err := io.ReadAll(response.Body)
		if err != nil || response.StatusCode != http.StatusOK {
			b.Fatalf("%s: %d %s, %v", path, response.StatusCode, data, err)
		}
	}
	call("/api/session/resume")
	if _, err := service.Release(ctx, id); err != nil {
		b.Fatal(err)
	}
	b.ReportAllocs()
	b.ResetTimer()
	for b.Loop() {
		call("/api/session/resume")
		b.StopTimer()
		if _, err := service.Release(ctx, id); err != nil {
			b.Fatal(err)
		}
		b.StartTimer()
	}
	b.StopTimer()
	b.ReportMetric(float64(fixtureBytes)/(1<<20), "fixture-MiB")
	b.ReportMetric(float64(messages), "window-messages")
}
