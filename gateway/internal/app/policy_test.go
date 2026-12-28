package app

import (
	"net/http"
	"os"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestPolicyWarningsFollowDiskReloadWithoutChangingLivePermissions(t *testing.T) {
	h := startCoverageGateway(t, "http://127.0.0.1:1/v1", provider.OpenAI, nil)
	path := h.app.path
	original, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	before := h.app.state.Load().config
	reload := func(text []byte, ok bool) any {
		t.Helper()
		if err := os.WriteFile(path, text, 0o600); err != nil {
			t.Fatal(err)
		}
		result := h.json(t, http.MethodPost, "/api/system/reload", nil, "", 200)
		first := result["results"].([]any)[0].(coverageFields)
		if result["ok"] != ok || first["name"] != "config.yaml" || first["ok"] != ok || strings.Contains(string(coverageJSON(t, result)), "private-value") {
			t.Fatalf("reload: %v", result)
		}
		return first["detail"]
	}
	invalid := []byte("hooks: [private-value]\nsafe_command_patterns: [private-value]\nyolo: true\n")
	detail := reload(invalid, false).(string)
	if !strings.Contains(detail, "hooks 已失效") || !strings.Contains(detail, "safe_command_patterns 已失效") || h.app.state.Load().config != before {
		t.Fatalf("invalid reload: %s", detail)
	}
	if detail := reload(original, true); detail != nil || h.app.state.Load().config.Yolo() != before.Yolo() {
		t.Fatalf("repaired reload: %v", detail)
	}
}
