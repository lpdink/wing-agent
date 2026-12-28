package app

import (
	"net/http"
	"net/url"
	"reflect"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestRewindBroadcastsSameBranchTargetsAsHTTP(t *testing.T) {
	upstream, requests := coverageProvider(t, provider.OpenAI, false)
	gateway := startCoverageGateway(t, upstream, provider.OpenAI, nil)
	id := gateway.create(t, "branch-targets", coverageFields{})
	client := gateway.socket(t, "branch-targets-reader")
	gateway.subscribe(t, client, id)
	gateway.post(t, "send", coverageMessage(id, "initial", "ordinary user target"))
	assertCoverageUserTexts(t, coverageReceive(t, requests), "ordinary user target")
	client.expect(t, "done", "error")

	path := "/api/session/branches?session_id=" + url.QueryEscape(id)
	response := gateway.json(t, http.MethodGet, path, nil, "", http.StatusOK)
	targets, ok := response["targets"].([]any)
	if !ok || len(targets) != 2 {
		t.Fatalf("HTTP branch targets: %v", response)
	}
	ordinary, ok := targets[0].(map[string]any)
	if !ok {
		t.Fatalf("ordinary branch target: %v", targets[0])
	}
	uuid, _ := ordinary["uuid"].(string)
	want := []any{
		coverageFields{"uuid": uuid, "content": "ordinary user target", "role": "user"},
		coverageFields{"uuid": "current", "content": "(current)", "role": "user"},
	}
	if uuid == "" || uuid == "current" || !reflect.DeepEqual(targets, want) {
		t.Fatalf("HTTP branch targets: got %v, want %v", targets, want)
	}

	gateway.post(t, "rewind", coverageFields{"session_id": id, "target_uuid": "current"})
	rewind := client.expect(t, "sync_session", "branch_targets", "error")
	for _, key := range []string{"agent", "name"} {
		if _, exists := rewind[key]; exists {
			t.Errorf("rewind sync_session contains %q: %v", key, rewind)
		}
	}
	frame := client.expect(t, "branch_targets", "error")
	if frame["session_id"] != id || !reflect.DeepEqual(frame["targets"], want) {
		t.Fatalf("WS branch targets: got %v, want %v", frame, want)
	}

	reconnected := gateway.socket(t, "branch-targets-reconnected")
	replay := gateway.subscribe(t, reconnected, id)
	if replay["agent"] == nil || replay["name"] != "ordinary user target" || !reflect.DeepEqual(replay["messages"], rewind["messages"]) {
		t.Fatalf("subscription snapshot after rewind: %v", replay)
	}
}
