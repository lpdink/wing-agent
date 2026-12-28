package turn

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

func TestSummaryUsesSameModelBindingAndTextOnlyWindow(t *testing.T) {
	requests := make(chan map[string]json.RawMessage, 2)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		var body map[string]json.RawMessage
		if err := json.NewDecoder(req.Body).Decode(&body); err != nil {
			t.Error(err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		requests <- body
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprint(w, `{"choices":[{"message":{"role":"assistant","content":"<summary>Context retained</summary>"},"finish_reason":"stop"}],"usage":{"prompt_tokens":25,"completion_tokens":7}}`)
	}))
	defer upstream.Close()
	pool, err := provider.NewPool([]provider.Config{{Name: "fixture", BaseURL: upstream.URL}})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	observed := make(chan CacheCall, 2)
	runner := New(Dependencies{Generate: pool.Generate, ObserveCache: func(_ context.Context, call CacheCall) CacheAttribution {
		observed <- call
		return CacheAttribution{}
	}})
	window := conversation.Message{UUID: "u1", Role: conversation.RoleUser, OriginSessionID: "source",
		Media: []conversation.MediaRef{{ID: "image", MIME: "image/png", Bytes: 20, Width: 1, Height: 1}}}
	work := conversation.NewChain([]conversation.Node{{Message: &window}}).PlanManualCompact()
	thinking, effort := false, "low"
	resources := conversation.Resources{Rules: []conversation.RuleFile{{
		Source: conversation.ResourceSource{Path: "/fixture/rules.md", Mtime: "2026-12-08T00:00:00"}, Content: "rules",
	}}}
	request := CompactRequest{SessionID: "compact-fixture", Work: work, Instruction: "  preserve exact facts  ", Binding: Binding{
		Model: "wire-model", Provider: "fixture", Thinking: &thinking, Effort: &effort,
		System: resources.SystemPrompt("base", "append"), SystemCache: resources.CacheParts("base", "append"),
		Media: provider.MediaAccess{Read: func(context.Context, string) ([]byte, error) {
			t.Error("compaction accessed image bytes")
			return nil, nil
		}},
	}}
	for _, instruction := range []string{"  preserve exact facts  ", ""} {
		request.Instruction = instruction
		result, err := runner.Summarize(t.Context(), request)
		if err != nil || result.Usage == nil || result.Usage.PromptTokens != 25 || result.Text != "<summary>Context retained</summary>" {
			t.Fatalf("summarize with instruction %q: %+v (%v)", instruction, result, err)
		}
		body := <-requests
		for key, want := range map[string]string{"model": `"wire-model"`, "prompt_cache_key": `"compact-fixture"`, "stream": "false", "enable_thinking": "false", "reasoning_effort": `"low"`, "stream_options": ""} {
			if got := string(body[key]); got != want {
				t.Errorf("summary request %s = %s, want %s", key, got, want)
			}
		}
		messages := string(body["messages"])
		if !strings.Contains(messages, `[wing] comes from wing session: source\n\n[image message]`) ||
			!strings.Contains(messages, `base\n\nappend`) || strings.Contains(messages, `image_url`) ||
			strings.Contains(messages, "preserve exact facts") != (instruction != "") {
			t.Fatalf("wrong compact request: %s", messages)
		}
		observation := <-observed
		segments := observation.Segments
		if observation.Purpose != "compact" || observation.Provider != "fixture" || len(segments) < 4 || segments[0].Label != "system:base" || segments[1].Label != "system:append" || segments[2].Label != "rules:/fixture/rules.md" || segments[2].Src == nil || segments[2].Src.MTime == nil ||
			*segments[2].Src.MTime != "2026-12-08T00:00:00" || segments[3].Label != "system:wire" {
			t.Fatalf("wrong summary cache observation: %+v", observation)
		}
	}
}

func TestMalformedSummaryRetainsUsageForMetrics(t *testing.T) {
	usage := conversation.Usage{PromptTokens: 1<<53 + 1, CompletionTokens: 4}
	response := provider.Result{Final: true, Usage: &usage,
		Blocks:        []conversation.Block{{Type: conversation.BlockText, Text: "missing summary tags"}},
		CacheSegments: []provider.CacheSegment{{Label: "system:wire"}},
	}
	runner := New(Dependencies{
		Generate: func(context.Context, string, provider.Call, func(provider.Frame)) (provider.Result, error) {
			return response, nil
		},
		ObserveCache: func(context.Context, CacheCall) CacheAttribution {
			t.Error("malformed summary entered the cache ledger")
			return CacheAttribution{}
		},
	})
	got, err := runner.Summarize(t.Context(), CompactRequest{})
	if !errors.Is(err, session.ErrInvalidInput) || got.Text != "missing summary tags" || got.Usage != &usage ||
		got.Generation != "missing_tags" || got.OutputFormat != "missing_tags" {
		t.Fatalf("session must receive the failed summary and its cost: %+v (%v)", got, err)
	}
}

func TestCompactGenerationFormats(t *testing.T) {
	for _, tc := range []struct {
		text string
		tool bool
		want string
	}{
		{"  <summary>body</summary>\n", false, "valid"},
		{"no tags", true, "missing_tags"},
		{"<summary><modified-files></modified-files></summary>", true, "empty_summary"},
		{"<summary>copy<read-files /></summary>", true, "tool_attempted"},
		{"<summary>copy<read-files /></summary>", false, "noncanonical"},
		{"<summary>first</summary><summary>second</summary>", false, "noncanonical"},
	} {
		runner := New(Dependencies{Generate: func(context.Context, string, provider.Call, func(provider.Frame)) (provider.Result, error) {
			return provider.Result{Final: true, ToolAttempted: tc.tool, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: tc.text}}}, nil
		}})
		result, err := runner.Summarize(t.Context(), CompactRequest{})
		if result.OutputFormat != tc.want || (err != nil) != (tc.want == "missing_tags") {
			t.Errorf("summarize(%q, %t) = %+v, %v; want output format %q", tc.text, tc.tool, result, err, tc.want)
		}
	}
}
