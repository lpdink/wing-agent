package provider_test

import (
	"encoding/json"
	"reflect"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestChatEndpointDefaults(t *testing.T) {
	for _, tc := range []struct {
		base                              string
		custom, promptKey, replayThinking bool
	}{
		{"https://api.openai.com/v1", false, true, false},
		{"https://API.OPENAI.COM:443/v1/?tag=one", false, true, false},
		{"https://api.deepseek.com", false, false, true},
		{"https://API.DEEPSEEK.COM/v1/", false, false, true},
		{"https://api.openai.com.example.test/v1", true, true, true},
		{"https://proxy.test/api.deepseek.com", true, true, true},
	} {
		t.Run(tc.base, func(t *testing.T) {
			client := newClient(t, provider.Config{Name: "openai", BaseURL: tc.base})
			call := provider.Call{Model: "chosen", SessionID: "session", Messages: []conversation.Message{
				{Role: conversation.RoleAssistant, Blocks: []conversation.Block{
					{Type: conversation.BlockThinking, Thinking: "thought"},
					{Type: conversation.BlockText, Text: "reply"},
				}},
				{Role: conversation.RoleUser, Content: ptr("next")},
			}}
			assistant := map[string]any{"role": "assistant", "content": "reply"}
			user := map[string]any{"role": "user", "content": "next"}
			want := map[string]any{"model": "chosen", "stream": false, "messages": []any{assistant, user}}
			if tc.replayThinking {
				assistant["reasoning_content"] = "thought"
			}
			if tc.promptKey {
				want["prompt_cache_key"] = "session"
			}
			if tc.custom {
				want["enable_thinking"], want["preserve_thinking"] = true, true
				user["content"] = []any{map[string]any{"type": "text", "text": "next", "cache_control": map[string]any{"type": "ephemeral"}}}
			}
			if got := decodeBody(t, prepare(t, client, call)); !reflect.DeepEqual(got, want) {
				t.Fatalf("got %v, want %v", got, want)
			}
		})
	}
}

func TestChatPresetsKeepExplicitOptions(t *testing.T) {
	for _, base := range []string{"https://api.openai.com/v1", "https://api.deepseek.com"} {
		t.Run(base, func(t *testing.T) {
			client := newClient(t, provider.Config{
				BaseURL: base, ReasoningEffort: "high",
				ExtraBody: json.RawMessage(`{
					"model":"fallback", "enable_thinking":0, "preserve_thinking":false,
					"thinking":{"type":"disabled"}, "prompt_cache_key":"manual"
				}`),
			})
			call := provider.Call{Model: "chosen", Stream: true, SessionID: "session"}
			body := decodeBody(t, prepare(t, client, call))
			if body["model"] != "chosen" || body["enable_thinking"] != json.Number("0") || body["preserve_thinking"] != false ||
				body["prompt_cache_key"] != "manual" || body["reasoning_effort"] != "high" || body["thinking"].(map[string]any)["type"] != "disabled" {
				t.Fatalf("lost explicit option: %v", body)
			}
			call.Thinking, call.ReasoningEffort = ptr(true), ptr("low")
			body = decodeBody(t, prepare(t, client, call))
			if body["enable_thinking"] != json.Number("0") || body["reasoning_effort"] != "low" ||
				body["thinking"].(map[string]any)["type"] != "disabled" || body["preserve_thinking"] != false {
				t.Fatalf("lost explicit thinking or session effort: %v", body)
			}
		})
	}
}

func TestChatThinkingToggle(t *testing.T) {
	for _, tc := range []struct {
		base, extra string
		on, off     map[string]any
	}{
		{"https://API.OPENAI.COM:443/v1", "", map[string]any{}, map[string]any{}},
		{"https://api.deepseek.com/v1", "",
			map[string]any{"thinking": map[string]any{"type": "enabled"}},
			map[string]any{"thinking": map[string]any{"type": "disabled"}}},
		{"https://api.deepseek.com", `{"thinking":null}`, map[string]any{"thinking": nil}, map[string]any{"thinking": nil}},
		{"https://api.openai.com.example.test/v1", `{"enable_thinking":false}`,
			map[string]any{"enable_thinking": true, "preserve_thinking": true},
			map[string]any{"enable_thinking": false, "preserve_thinking": true}},
	} {
		t.Run(tc.base, func(t *testing.T) {
			client := newClient(t, provider.Config{BaseURL: tc.base, ExtraBody: json.RawMessage(tc.extra), ExplicitCacheMode: ptr(false)})
			call := provider.Call{Model: "chosen", SessionID: "session"}
			baseline := prepare(t, client, call)
			for _, enabled := range []bool{true, false} {
				call.Thinking = &enabled
				body := decodeBody(t, prepare(t, client, call))
				delete(body, "model")
				delete(body, "messages")
				delete(body, "stream")
				want := tc.off
				if enabled {
					want = tc.on
				}
				if !reflect.DeepEqual(body, want) {
					t.Errorf("thinking=%v: got %v, want %v", enabled, body, want)
				}
			}
			call.Thinking = nil
			if after := prepare(t, client, call); string(after.Body) != string(baseline.Body) {
				t.Fatal("session toggle changed provider defaults")
			}
		})
	}
}
