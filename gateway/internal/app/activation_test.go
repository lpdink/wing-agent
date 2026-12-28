package app

import (
	"context"
	"errors"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
)

func TestSetupRetryRequiresLockedStoreAndStartedServices(t *testing.T) {
	root := t.TempDir()
	sessions := filepath.Join(root, "sessions")
	errCandidate := errors.New("candidate configuration unavailable during startup")
	var starts atomic.Int32
	gateway, err := New(t.Context(), Options{
		WingHome: filepath.Join(root, "home"), SessionsPath: sessions, LogOutput: io.Discard,
		Services: func(ctx context.Context, deps Dependencies) Services {
			services := newServices(ctx, deps)
			start := services.Start
			services.Start = func(ctx context.Context, cfg *settings.Config) error {
				if got := deps.Config(); cfg == nil || got != cfg {
					t.Errorf("Start requires a published candidate: deps.Config() = %p, cfg = %p", got, cfg)
					return errCandidate
				}
				if starts.Add(1) == 1 {
					return errors.New("job startup failed")
				}
				return start(ctx, cfg)
			}
			return services
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	h := coverageGateway{base: serveForTest(t, gateway), client: &http.Client{Timeout: 5 * time.Second}}
	document := coverageFields{
		"providers": []coverageFields{{
			"name": "demo", "base_url": "http://127.0.0.1:1/v1", "api_key": "fake",
			"models": []coverageFields{{"name": "demo"}},
		}},
		"agents": []coverageFields{{"name": "default", "model": "demo"}},
	}
	save := func() coverageFields {
		t.Helper()
		return h.json(t, "POST", "/api/settings/set", coverageFields{"document": document}, "", 200)
	}
	rejected := func(step, detail string) {
		t.Helper()
		saved := save()
		reload := saved["reload"].(coverageFields)
		steps := reload["results"].([]any)
		last := steps[len(steps)-1].(coverageFields)
		if saved["ok"] != true || saved["setup_mode_exited"] != false || reload["ok"] != false ||
			last["ok"] != false || last["name"] != step || !strings.Contains(last["detail"].(string), detail) {
			t.Fatalf("failed activation: %v", saved)
		}
		status := h.json(t, "GET", "/api/settings/status", nil, "", 200)
		if status["setup_mode"] != true || status["valid"] != false || status["fingerprint"] != saved["fingerprint"] ||
			!strings.Contains(string(coverageJSON(t, status["problems"])), detail) {
			t.Fatalf("setup status after %s: %v", step, status)
		}
		h.json(t, "POST", "/api/session/create", coverageFields{"session_id": "blocked"}, "", 503)
	}
	locked := sessions + "-locked"
	if err := os.Rename(sessions, locked); err != nil {
		t.Fatal(err)
	}
	rejected("runtime", sessions)
	if err := os.Mkdir(sessions, 0o700); err != nil {
		t.Fatal(err)
	}
	rejected("runtime", "session storage root changed")
	if starts.Load() != 0 {
		t.Fatal("jobs started against an unlocked directory")
	}
	if err := os.Remove(sessions); err != nil {
		t.Fatalf("unexpected writes to replacement root: %v", err)
	}
	if err := os.Rename(locked, sessions); err != nil {
		t.Fatal(err)
	}
	rejected("background jobs", "job startup failed")
	if receipt := save(); receipt["setup_mode_exited"] != true || starts.Load() != 2 {
		t.Fatalf("retry after restoration: %v, starts=%d", receipt, starts.Load())
	}
	if id := h.create(t, "recovered", coverageFields{}); id != "recovered" {
		t.Fatal(id)
	}
	if _, err := os.Stat(filepath.Join(sessions, "recovered", "metadata.json")); err != nil {
		t.Fatal(err)
	}
}

func TestResourceReloadFailurePublishesNewBindingsAndCanRetry(t *testing.T) {
	upstream, requests := coverageProvider(t, provider.OpenAI, false)
	var attempts atomic.Int32
	h := startCoverageGateway(t, upstream, provider.OpenAI, func(ctx context.Context, deps Dependencies) Services {
		services := newServices(ctx, deps)
		reload := services.ReloadResources
		services.ReloadResources = func(ctx context.Context, cfg *settings.Config) error {
			if attempts.Add(1) == 1 {
				return errors.New("resource scan failed")
			}
			return reload(ctx, cfg)
		}
		return services
	})
	watch := h.socket(t, "settings-reader")
	get := func(path string) coverageFields {
		t.Helper()
		return h.json(t, "GET", "/api/"+path, nil, "", 200)
	}
	current := get("settings/get")
	document := current["values"].(coverageFields)
	agent := document["agents"].([]any)[0].(coverageFields)
	agent["yolo"], agent["tools"] = true, []string{"Read"}
	document["log"] = coverageFields{"level": "TRACE"}
	saved := h.json(t, "POST", "/api/settings/set", coverageFields{"document": document, "base": current["fingerprint"]}, "", 200)
	if saved["ok"] != true || saved["reload"].(coverageFields)["ok"] != false {
		t.Fatalf("partial reload: %v", saved)
	}
	var failures []string
	for _, item := range saved["reload"].(coverageFields)["results"].([]any) {
		step := item.(coverageFields)
		if step["ok"] == false {
			failures = append(failures, step["name"].(string)+": "+step["detail"].(string))
		}
	}
	if !reflect.DeepEqual(failures, []string{"skills & rules: resource scan failed"}) {
		t.Fatalf("reload failures: %v", failures)
	}
	if event := watch.expect(t, "settings_changed", "error"); event["fingerprint"] != saved["fingerprint"] || event["setup_mode_exited"] != false {
		t.Fatalf("change event: %v", event)
	}
	preview := func(body coverageFields) coverageFields {
		t.Helper()
		return h.json(t, "POST", "/api/agent/resolve", body, "", 200)
	}
	if defaults := preview(coverageFields{}); defaults["yolo"] != true || !reflect.DeepEqual(defaults["tools"], []any{"Read"}) {
		t.Fatalf("new defaults: %v", defaults)
	}
	bad := coverageFields{"agent": coverageFields{"tools": []string{"MissingTool"}}}
	if problem := h.json(t, "POST", "/api/agent/resolve", bad, "", 400); !strings.Contains(problem["detail"].(string), "MissingTool") {
		t.Fatalf("missing tool silently dropped: %v", problem)
	}
	override := coverageFields{
		"model_id": "fixture", "tools": []string{}, "yolo": false, "effort": "high",
		"system_prompt": "custom", "append_system_prompt": "more",
	}
	body := coverageFields{"workspace": t.TempDir(), "thinking": false, "agent": override}
	resolved := preview(body)
	if resolved["yolo"] != false || !strings.HasPrefix(resolved["system_prompt"].(string), "custom\n\nmore") || resolved["reasoning_effort"] != "high" {
		t.Fatalf("overrides: %v", resolved)
	}
	id := h.post(t, "create", body)["session_id"].(string)
	info := get("session/info?session_id=" + id)
	for _, key := range []string{
		"template_name", "model_id", "api_url", "thinking", "reasoning_effort", "yolo",
		"tools", "system_prompt", "context_window_tokens", "keep_recent_tokens",
	} {
		if !reflect.DeepEqual(info[key], resolved[key]) {
			t.Errorf("%s: preview=%v actual=%v", key, resolved[key], info[key])
		}
	}
	if retry := h.json(t, "POST", "/api/system/reload", nil, "", 200); retry["ok"] != true || attempts.Load() != 2 {
		t.Fatalf("resource retry: %v", retry)
	}
	h.subscribe(t, watch, id)
	h.post(t, "send", coverageMessage(id, "verify", "after retry"))
	assertCoverageUserTexts(t, coverageReceive(t, requests), "after retry")
	watch.expect(t, "done", "error")
}

func TestUnavailableLogDirectoryLeavesRepairRoutesAndReleasesLocks(t *testing.T) {
	home := t.TempDir()
	core := filepath.Join(home, "core")
	metricsTestConfig(t, filepath.Join(core, "config.yaml"), "")
	logs := filepath.Join(core, "logs")
	if err := os.WriteFile(logs, []byte("occupied"), 0o600); err != nil {
		t.Fatal(err)
	}
	start := func() coverageGateway {
		t.Helper()
		app, err := New(t.Context(), Options{WingHome: home, LogOutput: io.Discard})
		if err != nil {
			t.Fatal(err)
		}
		return coverageGateway{app: app, base: serveForTest(t, app), client: &http.Client{Timeout: 5 * time.Second}}
	}
	broken := start()
	status := broken.json(t, "GET", "/api/settings/status", nil, "", 200)
	if status["setup_mode"] != true || status["valid"] != false || !strings.Contains(string(coverageJSON(t, status["problems"])), logs) {
		t.Fatalf("missing runtime diagnosis: %v", status)
	}
	broken.json(t, "GET", "/api/models", nil, "", 503)
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	if err := broken.app.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(logs); err != nil {
		t.Fatal(err)
	}
	fixed := start()
	current := fixed.json(t, "GET", "/api/settings/status", nil, "", 200)
	if current["valid"] != true || current["fingerprint"] != status["fingerprint"] {
		t.Fatalf("same config after repair: %v", current)
	}
	if id := fixed.create(t, "after-restart", coverageFields{}); id != "after-restart" {
		t.Fatal(id)
	}
}

func TestUnavailableConfigKeepsActiveModelUntilRepair(t *testing.T) {
	upstream, requests := coverageProvider(t, provider.OpenAI, false)
	h := startCoverageGateway(t, upstream, provider.OpenAI, nil)
	get := func(path string) coverageFields {
		t.Helper()
		return h.json(t, "GET", "/api/"+path, nil, "", 200)
	}
	initial := get("settings/get")
	path := h.app.path
	if err := os.Rename(path, path+".saved"); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(path, 0o700); err != nil {
		t.Fatal(err)
	}
	doc, status := get("settings/get"), get("settings/status")
	if status["valid"] != false || status["setup_mode"] != false || len(status["problems"].([]any)) == 0 ||
		!reflect.DeepEqual(status["problems"], doc["problems"]) {
		t.Fatalf("read failure: %v / %v", doc, status)
	}
	if len(doc["values"].(coverageFields)) != 0 || len(doc["secrets"].(coverageFields)) != 0 || doc["fingerprint"] != settings.AbsentFingerprint {
		t.Fatalf("unreadable config exposed stale data: %v", doc)
	}
	if reload := h.json(t, "POST", "/api/system/reload", nil, "", 200); reload["ok"] != false {
		t.Fatalf("unexpected reload: %v", reload)
	}
	h.json(t, "POST", "/api/settings/set", coverageFields{"document": initial["values"]}, "", 500)
	agents := get("agents")
	models := get("models")["providers"].([]any)
	if agents["default_agent"] != "default" || len(models) != 1 || models[0].(coverageFields)["provider"] != "fixture" {
		t.Fatalf("active catalog was lost: %v / %v", agents, models)
	}
	id := h.create(t, "while-unreadable", coverageFields{})
	watcher := h.socket(t, "running")
	h.subscribe(t, watcher, id)
	h.post(t, "send", coverageMessage(id, "prior", "still available"))
	assertCoverageUserTexts(t, coverageReceive(t, requests), "still available")
	watcher.expect(t, "done", "error")
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(path+".saved", path); err != nil {
		t.Fatal(err)
	}
	if repaired := h.json(t, "POST", "/api/system/reload", nil, "", 200); repaired["ok"] != true {
		t.Fatalf("retry: %v", repaired)
	}
	if status := get("settings/status"); status["valid"] != true || status["fingerprint"] != initial["fingerprint"] {
		t.Fatalf("after repair: %v", status)
	}
}

func TestFailedPoolReloadKeepsHealthyClientAndStartupFailureTogether(t *testing.T) {
	old, oldCalls := coverageProvider(t, provider.OpenAI, false)
	replacement, newCalls := coverageProvider(t, provider.OpenAI, false)
	home := t.TempDir()
	path := filepath.Join(home, "core", "config.yaml")
	if err := os.Mkdir(filepath.Dir(path), 0o700); err != nil {
		t.Fatal(err)
	}
	write := func(active, other string) {
		t.Helper()
		doc := coverageFields{
			"providers": []coverageFields{
				{"name": "first", "base_url": active, "api_key": "fake", "models": []coverageFields{{"name": "alpha"}}},
				{"name": "second", "base_url": other, "api_key": "fake", "models": []coverageFields{{"name": "beta"}}},
			},
			"agents": []coverageFields{{"name": "default", "model": "alpha"}},
		}
		if err := os.WriteFile(path, coverageJSON(t, doc), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	const unavailable = "http://127.0.0.1:invalid-port/PRIVATE-PATH"
	write(old, unavailable)
	gateway, err := New(t.Context(), Options{WingHome: home, LogOutput: io.Discard})
	if err != nil {
		t.Fatal(err)
	}
	h := coverageGateway{app: gateway, base: serveForTest(t, gateway), client: &http.Client{Timeout: 5 * time.Second}}
	first := h.create(t, "first-session", coverageFields{})
	second := h.create(t, "second-session", coverageFields{"model_id": "beta"})
	watch := h.socket(t, "reload-reader")
	h.subscribe(t, watch, first)
	h.subscribe(t, watch, second)
	send := func(id, request string, calls <-chan coverageFields, model string) {
		t.Helper()
		h.post(t, "send", coverageMessage(id, request, request))
		watch.expect(t, "done", "error")
		if got := coverageReceive(t, calls); got["model"] != model {
			t.Fatalf("%s used %v", request, got["model"])
		}
	}
	send(first, "before", oldCalls, "alpha")
	write(replacement, unavailable)
	result := h.json(t, "POST", "/api/system/reload", nil, "", 200)
	if result["ok"] != false || !strings.Contains(string(coverageJSON(t, result)), "second") {
		t.Fatalf("failed rebuild: %v", result)
	}
	logs := h.dailyLog(t)
	if strings.Contains(logs, "PRIVATE-PATH") || strings.Count(logs, `"kind"="invalid_base_url"`) != 2 ||
		!strings.Contains(logs, `provider unavailable "provider"="second" "operation"="startup"`) ||
		!strings.Contains(logs, `provider reload failed "provider"="second" "operation"="reload"`) {
		t.Errorf("missing or unsafe provider diagnostics: %s", logs)
	}
	if preview := h.json(t, "POST", "/api/agent/resolve", coverageFields{}, "", 200); preview["api_url"] != old {
		t.Fatalf("preview exposed uncommitted client: %v", preview)
	}
	send(first, "during", oldCalls, "alpha")
	h.post(t, "send", coverageMessage(second, "failed", "unavailable"))
	failure := watch.expect(t, "error", "done")
	if failure["request_id"] != "failed" || !strings.Contains(failure["message"].(string), "InvalidURL") {
		t.Fatalf("lost startup error: %v", failure)
	}
	watch.expect(t, "done")
	if len(newCalls) != 0 {
		t.Fatal("replacement received a call before successful reload")
	}
	write(replacement, replacement)
	if result := h.json(t, "POST", "/api/system/reload", nil, "", 200); result["ok"] != true {
		t.Fatal(result)
	}
	send(second, "recovered", newCalls, "beta")
	send(first, "after", newCalls, "alpha")
}
