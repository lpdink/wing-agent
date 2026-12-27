package app

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestSessionSweepRecoversWhenTheLockedVolumeReturns(t *testing.T) {
	home := t.TempDir()
	path := filepath.Join(home, "core", "config.yaml")
	const config = `,"memory":{"index_history":true},"sessions":{
        "eviction":{"enabled":%t,"idle_ttl_seconds":0.001,"sweep_interval_seconds":0.02},
        "archive":{"idle_days":1,"startup_delay_seconds":0,"sweep_interval_seconds":0.05}
    }`
	metricsTestConfig(t, path, fmt.Sprintf(config, false))
	volume := filepath.Join(t.TempDir(), "volume")
	sessions := filepath.Join(volume, "sessions")
	mountFailure := func(ctx context.Context, deps Dependencies) Services {
		old := storage.Metadata{Tags: []string{"review"}, LastInteraction: new("2001-01-01T00:00:00")}
		if err := deps.Storage.SaveMetadata("old", old); err != nil {
			t.Fatal(err)
		}
		services := newServices(ctx, deps)
		start := services.Start
		services.Start = func(ctx context.Context, cfg *settings.Config) error {
			// The startup check has passed. Fail the initial reads without losing the original lock.
			if err := os.Rename(volume, volume+".offline"); err != nil {
				return err
			}
			if err := os.WriteFile(volume, nil, 0o600); err != nil {
				return err
			}
			return start(ctx, cfg)
		}
		return services
	}
	gateway, err := New(t.Context(), Options{
		WingHome: home, SessionsPath: sessions, LogOutput: io.Discard, Services: mountFailure,
	})
	if err != nil {
		t.Fatal(err)
	}
	h := coverageGateway{app: gateway, base: serveForTest(t, gateway), sessions: sessions, client: &http.Client{Timeout: 5 * time.Second}}
	waitFor := func(name string, ready func() bool) {
		t.Helper()
		ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
		defer cancel()
		tick := time.NewTicker(10 * time.Millisecond)
		defer tick.Stop()
		for {
			if ready() {
				return
			}
			select {
			case <-ctx.Done():
				t.Fatalf("timed out waiting for %s", name)
			case <-tick.C:
			}
		}
	}
	waitFor("both startup failures", func() bool {
		text := string(h.request(t, "GET", "/metrics", nil, "", "", 200))
		for _, job := range []string{"memory-trace", "session-archive"} {
			prefix := `wing_background_job_failures_total{job="` + job + `"} `
			if !strings.Contains(text, prefix) || strings.Contains(text, prefix+"0\n") {
				return false
			}
		}
		return true
	})
	got := h.json(t, "GET", "/api/session/archive", nil, "", 500)
	if got["error"] != "internal_error" || strings.Contains(got["detail"].(string), volume) {
		t.Fatal(got)
	}
	page := h.json(t, "POST", "/api/memory/list", coverageFields{}, "", 200)
	if !strings.Contains(fmt.Sprint(page["warnings"]), "无法扫描历史") {
		t.Fatalf("missing trace warning: %v", page)
	}
	if err := os.Remove(volume); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(volume+".offline", volume); err != nil {
		t.Fatal(err)
	}
	waitFor("automatic archive after volume recovery", func() bool {
		entries := h.json(t, "GET", "/api/session/archive", nil, "", 200)["sessions"].([]any)
		return len(entries) == 1 && entries[0].(coverageFields)["id"] == "old"
	})
	pinned := h.create(t, "pinned", coverageFields{})
	watcher := h.socket(t, "pin")
	h.subscribe(t, watcher, pinned)
	cold := h.create(t, "eligible", coverageFields{})
	reloadEviction := func(enabled bool) {
		t.Helper()
		metricsTestConfig(t, path, fmt.Sprintf(config, enabled))
		if got := h.json(t, "POST", "/api/system/reload", coverageFields{}, "", 200); got["ok"] != true {
			t.Fatal(got)
		}
	}
	reloadEviction(true)
	waitFor("idle eviction after reload", func() bool {
		return strings.Contains(string(h.request(t, "GET", "/metrics", nil, "", "", 200)), `wing_sessions_evicted_total{reason="idle"} 1`+"\n")
	})
	if got := h.json(t, "GET", "/api/session/status?session_id="+pinned, nil, "", 200); got["status"] != "idle" {
		t.Fatal(got)
	}
	if got := h.json(t, "GET", "/api/session/status?session_id="+cold, nil, "", 404); got["error"] != "not_found" {
		t.Fatal(got)
	}
	// A sweep that read the old configuration must finish before hydration and attachment.
	reloadEviction(false)
	lastSweep := func() string {
		return backgroundSuccessSample(string(h.request(t, "GET", "/metrics", nil, "", "", 200)))
	}
	before := lastSweep()
	waitFor("eviction sweep completion after disabling eviction", func() bool {
		after := lastSweep()
		return after != "" && after != before
	})
	if frame := h.subscribe(t, watcher, cold); frame["session_id"] != cold {
		t.Fatal(frame)
	}
}
