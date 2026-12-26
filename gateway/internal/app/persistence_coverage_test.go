package app

import (
	"bytes"
	"encoding/base64"
	"net/http"
	"net/url"
	"reflect"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestCoverageForkAndColdResumeKeepActualProviderPrefix(t *testing.T) {
	upstream, requests := coverageProvider(t, provider.OpenAI, false)
	h := startCoverageGateway(t, upstream, provider.OpenAI, nil)
	const appendPrompt = "first line\n第二行"
	parent := h.create(t, "append-parent", coverageFields{"append_system_prompt": appendPrompt, "tools": []string{"Read"}, "effort": "low"})
	h.post(t, "update", coverageFields{"session_id": parent, "thinking": false})
	image := coveragePNG(t, 11)
	ref := h.upload(t, parent, image)
	observer := h.socket(t, "persistence-reader")
	h.subscribe(t, observer, parent)
	seed := coverageMessage(parent, "seed", "retain this image")
	seed["media"] = []coverageFields{ref}
	h.post(t, "send", seed)
	original := coverageReceive(t, requests)
	observer.expect(t, "done", "error")
	h.unsubscribe(t, observer, parent)
	confirmed := h.history(t, parent)
	child := h.post(t, "fork", coverageFields{"source_session_id": parent, "target_uuid": "current"})["session_id"].(string)
	h.subscribe(t, observer, child)
	observer.send(t, coverageMessage(child, "warm", "child before release"))
	warm := coverageReceive(t, requests)
	observer.expect(t, "done", "error")
	h.unsubscribe(t, observer, child)
	if h.post(t, "release", coverageFields{"session_id": child})["released"] != true {
		t.Fatal("child was not released")
	}
	h.post(t, "resume", coverageFields{"session_id": child})
	refPath := "/api/session/media?session_id=" + url.QueryEscape(child) + "&media_id=" + url.QueryEscape(ref["id"].(string))
	if got := h.request(t, http.MethodGet, refPath, nil, "", "", 200); !bytes.Equal(got, image) {
		t.Fatalf("hydrated media = %x, want %x", got, image)
	}
	h.subscribe(t, observer, child)
	h.post(t, "send", coverageMessage(child, "cold", "child after resume"))
	cold := coverageReceive(t, requests)
	observer.expect(t, "done", "error")
	if got := h.history(t, parent); !bytes.Equal(got, confirmed) {
		t.Fatal("forked conversations changed the settled parent history")
	}
	parentMessages, warmMessages, coldMessages := original["messages"].([]any), warm["messages"].([]any), cold["messages"].([]any)
	if len(parentMessages) != 2 || len(warmMessages) != 4 || len(coldMessages) != 6 ||
		!reflect.DeepEqual(parentMessages, warmMessages[:2]) || !reflect.DeepEqual(warmMessages, coldMessages[:4]) {
		t.Fatalf("Provider prefix changed: parent=%v warm=%v cold=%v", parentMessages, warmMessages, coldMessages)
	}
	if parentMessages[0].(map[string]any)["content"] != "fixture system\n\n"+appendPrompt {
		t.Fatalf("Provider system prompt changed: %v", parentMessages[0])
	}
	imageURL := parentMessages[1].(map[string]any)["content"].([]any)[1].(map[string]any)["image_url"].(map[string]any)["url"]
	if imageURL != "data:image/png;base64,"+base64.StdEncoding.EncodeToString(image) {
		t.Fatalf("Provider image content: %v", imageURL)
	}
	if tools, ok := original["tools"].([]any); !ok || len(tools) != 1 || tools[0].(map[string]any)["function"].(map[string]any)["name"] != "Read" {
		t.Fatalf("Provider tools: %v", original["tools"])
	}
	if original["enable_thinking"] != false || original["reasoning_effort"] != "low" {
		t.Fatalf("Provider switches: %v", original)
	}
	for _, next := range []coverageFields{warm, cold} {
		for key, value := range original {
			if key != "messages" && key != "prompt_cache_key" && !reflect.DeepEqual(value, next[key]) {
				t.Fatalf("Provider field %s changed: parent=%v child=%v", key, value, next[key])
			}
		}
	}
}
