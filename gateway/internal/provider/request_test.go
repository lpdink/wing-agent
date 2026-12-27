package provider_test

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"reflect"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/media"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func ptr[T any](v T) *T { return &v }

func decodeBody(t *testing.T, prepared provider.PreparedRequest) map[string]any {
	t.Helper()
	var body map[string]any
	decoder := json.NewDecoder(bytes.NewReader(prepared.Body))
	decoder.UseNumber()
	if err := decoder.Decode(&body); err != nil {
		t.Fatal(err)
	}
	return body
}

func prepare(t *testing.T, client *provider.Min, call provider.Call) provider.PreparedRequest {
	t.Helper()
	prepared, err := client.BuildRequest(t.Context(), call)
	if err != nil {
		t.Fatal(err)
	}
	return prepared
}

func TestOpenAICacheSegmentsMatchPython(t *testing.T) {
	client := newClient(t, provider.Config{
		BaseURL: "https://example.test/tenant%2Fid/v1/", APIKey: "secret", UserAgentPreset: "qwen-code",
		ReasoningEffort: "medium",
		ExtraBody:       json.RawMessage(`{"model":"ignored","enable_thinking":false,"prompt_cache_key":"fallback","custom":{"precise":9007199254740993}}`),
	})
	call := provider.Call{
		Model: "model", Stream: true, SessionID: "session", Thinking: ptr(true), ReasoningEffort: ptr("high"),
		Tools: []json.RawMessage{json.RawMessage(`{"type":"function","function":{"name":"Read","description":"desc","parameters":{"type":"object","properties":{"z":{"const":9007199254740993},"a":{"const":1.0}}}}}`)},
		Messages: []conversation.Message{
			{Role: conversation.RoleSystem, Content: ptr("rules")},
			{Role: conversation.RoleAssistant, UUID: "assistant", Blocks: []conversation.Block{
				{Type: conversation.BlockThinking, Thinking: "thought"},
				{Type: conversation.BlockText, Text: "assistant"},
				{Type: conversation.BlockToolUse, ID: "a", Name: "Read", Input: json.RawMessage(`{"z":"<&>\u2028\u2029","a":[9007199254740993,1.0,1e-5],"b":{"y":true,"x":"中"}}`)},
			}},
			{Role: conversation.RoleTool, UUID: "tool", ToolCallID: "a", Content: ptr("out")},
			{Role: conversation.RoleUser, UUID: "user", OriginSessionID: "123", Content: ptr("next")},
		},
	}
	off := prepare(t, client, call)
	call.ProbeCache = true
	call.CacheParts = []provider.CacheSegment{provider.TextSegment("system:base", "规则<&>\u2028", nil)}
	on := prepare(t, client, call)
	if !bytes.Equal(off.Body, on.Body) || off.CacheSegments != nil || on.URL != "https://example.test/tenant%2Fid/v1/chat/completions" || on.Headers.Get("Authorization") != "Bearer secret" || on.Headers.Get("X-DashScope-AuthType") != "qwen-oauth" || !strings.HasPrefix(on.Headers.Get("User-Agent"), "QwenCode/0.14.3 ") {
		t.Fatalf("projection changed with probe or lost headers: %+v", on.Headers)
	}
	want := []provider.CacheSegment{
		{Label: "system:base", SHA: "65ea09d44d769332", Chars: 6},
		{Label: "system:wire", SHA: "81ba7114940598ae", Chars: 37},
		{Label: "tools:Read", SHA: "ceff3a6a8f22195e", Chars: 162},
		{Label: "history:assistant:assistant", SHA: "5746d2bb0e61e24e", Chars: 251},
		{Label: "history:tool:tool", SHA: "d1fdd54a37ed1b04", Chars: 50},
		{Label: "history:user:user", SHA: "ada55ad66635e4a9", Chars: 71},
	}
	if !reflect.DeepEqual(on.CacheSegments, want) || provider.Fingerprint(on.CacheSegments) != "cac4da014075241e" {
		t.Fatalf("segments = %+v, fingerprint=%s", on.CacheSegments, provider.Fingerprint(on.CacheSegments))
	}
	body := decodeBody(t, on)
	if body["model"] != "model" || body["enable_thinking"] != true || body["preserve_thinking"] != true || body["reasoning_effort"] != "high" || body["prompt_cache_key"] != "session" || body["custom"].(map[string]any)["precise"] != json.Number("9007199254740993") {
		t.Fatalf("body %s", on.Body)
	}
	messages := body["messages"].([]any)
	assistant := messages[1].(map[string]any)
	arguments := assistant["tool_calls"].([]any)[0].(map[string]any)["function"].(map[string]any)["arguments"]
	if arguments != "{\"z\": \"<&>\u2028\u2029\", \"a\": [9007199254740993, 1.0, 1e-05], \"b\": {\"y\": true, \"x\": \"中\"}}" {
		t.Errorf("arguments %q", arguments)
	}
	call.Messages = append(call.Messages, conversation.Message{Role: conversation.RoleUser, Content: ptr("another")})
	longer := prepare(t, client, call)
	if !reflect.DeepEqual(longer.CacheSegments[:len(want)], want) {
		t.Fatalf("moving marker changed a history segment: %+v", longer.CacheSegments)
	}
}

func TestRequestOptionPresenceAndAnthropicReplay(t *testing.T) {
	client := newClient(t, provider.Config{
		Protocol: provider.Anthropic, BaseURL: "https://example.test/root", APIKey: "key", AnthropicVersion: "custom", MaxTokens: 7000,
		ExtraBody: json.RawMessage(`{"thinking":{"type":"enabled","budget_tokens":1666,"extension":true},"tools":[{"name":"fallback"}],"stream_options":null}`),
	})
	messages := []conversation.Message{
		{Role: conversation.RoleSystem, Content: ptr("one")},
		{Role: conversation.RoleSystem, Content: ptr("")},
		{Role: conversation.RoleSystem, Content: ptr("two")},
		{Role: conversation.RoleAssistant, Blocks: []conversation.Block{{Type: conversation.BlockThinking, Thinking: " "}}},
		{Role: conversation.RoleAssistant, UUID: "a", Blocks: []conversation.Block{
			{Type: conversation.BlockThinking, Signature: ptr("uno\n✓")},
			{Type: conversation.BlockThinking, Redacted: true, Signature: ptr("==/opaque")},
			{Type: conversation.BlockThinking, Thinking: "unsigned"},
			{Type: conversation.BlockToolUse, Name: "Read", ID: "id", Input: json.RawMessage(`{"z":1.0,"a":9007199254740993}`)},
		}},
		{Role: conversation.RoleAssistant, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "following"}}},
		{Role: conversation.RoleTool, Content: ptr("result"), ToolCallID: "id", ToolSuccess: ptr(false)},
		{Role: conversation.RoleUser, Content: ptr("steer"), OriginSessionID: "origin"},
	}
	call := provider.Call{Model: "m", Messages: messages, Thinking: ptr(false), SessionID: "ignored", ReasoningEffort: ptr("ignored"), ProbeCache: true}
	req := prepare(t, client, call)
	body := decodeBody(t, req)
	if req.URL != "https://example.test/root/v1/messages" || req.Headers.Get("x-api-key") != "key" || req.Headers.Get("anthropic-version") != "custom" || req.Headers.Get("User-Agent") != "python-httpx/0.29.0" || req.Headers.Get("anthropic-beta") != "" || body["max_tokens"] != json.Number("7000") {
		t.Fatalf("request metadata %+v", req.Headers)
	}
	if _, ok := body["prompt_cache_key"]; ok {
		t.Fatal("unexpected OpenAI session key")
	}
	thinking := body["thinking"].(map[string]any)
	if _, ok := thinking["budget_tokens"]; ok || thinking["type"] != "disabled" || thinking["extension"] != true || body["tools"].([]any)[0].(map[string]any)["name"] != "fallback" || body["stream_options"] != nil {
		t.Fatalf("body %s", req.Body)
	}
	wire := body["messages"].([]any)
	assistant := wire[0].(map[string]any)["content"].([]any)
	user := wire[1].(map[string]any)["content"].([]any)
	if len(wire) != 2 || len(assistant) != 5 || len(user) != 2 || assistant[0].(map[string]any)["signature"] != "uno\n✓" || assistant[1].(map[string]any)["data"] != "==/opaque" || assistant[2].(map[string]any)["signature"] != "" || assistant[4].(map[string]any)["text"] != "following" || user[0].(map[string]any)["tool_use_id"] != "id" || user[1].(map[string]any)["text"] != "[wing] comes from wing session: origin\n\nsteer" || user[1].(map[string]any)["cache_control"] == nil {
		t.Fatalf("messages %s", req.Body)
	}
	if system := body["system"].([]any)[0].(map[string]any); system["text"] != "one\n\ntwo" || system["cache_control"] == nil || len(req.CacheSegments) != 5 {
		t.Fatalf("system or history invalid %s %+v", req.Body, req.CacheSegments)
	}
	call.Thinking = ptr(true)
	call.Tools = []json.RawMessage{json.RawMessage(`{"type":"function","function":{"name":"Edit"}}`), json.RawMessage(`{"type":"function","function":{"name":"Read","parameters":{"properties":{"z":{"example":9007199254740993},"a":{"example":1.0}}}}}`)}
	enabled := prepare(t, client, call)
	body = decodeBody(t, enabled)
	if enabled.Headers.Get("anthropic-beta") != "interleaved-thinking-2025-05-14" || body["thinking"].(map[string]any)["budget_tokens"] != json.Number("1666") || !bytes.Contains(enabled.Body, []byte(`"properties":{"z":{"example":9007199254740993},"a":{"example":1.0}}`)) || enabled.CacheSegments[1].Label != "tools:Edit" || enabled.CacheSegments[2].Label != "tools:Read" {
		t.Fatalf("enabled body %s", enabled.Body)
	}
	uncached := newClient(t, provider.Config{Protocol: provider.Anthropic, BaseURL: "https://example.test", ExplicitCacheMode: ptr(false)})
	body = decodeBody(t, prepare(t, uncached, call))
	if body["system"] != "one\n\ntwo" || body["thinking"].(map[string]any)["budget_tokens"] != json.Number("4096") {
		t.Fatalf("body %+v", body)
	}
}

func TestMediaProjectionAndProbeIsolation(t *testing.T) {
	ref := conversation.MediaRef{ID: "one", MIME: "image/png", Bytes: 3}
	missing := conversation.MediaRef{ID: "missing", MIME: "image/gif", Bytes: 3}
	const guide = "Images read by the preceding tool results are attached below."
	for _, test := range []struct {
		protocol provider.Protocol
		delivery provider.ImageDelivery
		followup bool
	}{
		{provider.OpenAI, "", true}, {provider.OpenAI, provider.Inline, false},
		{provider.Anthropic, "", false}, {provider.Anthropic, provider.Followup, true},
	} {
		t.Run(string(test.protocol)+string(test.delivery), func(t *testing.T) {
			client := newClient(t, provider.Config{Protocol: test.protocol, BaseURL: "https://example.test", ImageDelivery: test.delivery})
			reads := map[string]int{}
			call := provider.Call{Vision: true, ProbeCache: true,
				Messages: []conversation.Message{
					{Role: conversation.RoleSystem, Content: ptr("sys"), Media: []conversation.MediaRef{{ID: "ignored"}}},
					{Role: conversation.RoleTool, UUID: "one", Content: ptr("first"), ToolCallID: "a", Media: []conversation.MediaRef{ref, missing}},
					{Role: conversation.RoleTool, UUID: "two", Content: ptr("second"), ToolCallID: "b", Media: []conversation.MediaRef{ref, missing}},
					{Role: conversation.RoleUser, UUID: "three", Media: []conversation.MediaRef{ref}},
				},
				Media: provider.MediaAccess{Read: func(_ context.Context, id string) ([]byte, error) {
					reads[id]++
					if id == ref.ID {
						return []byte{1, 2, 3}, nil
					}
					return nil, errors.New("missing")
				}},
			}
			req := prepare(t, client, call)
			body := string(req.Body)
			if !reflect.DeepEqual(reads, map[string]int{"one": 1, "missing": 1}) || strings.Count(body, "AQID") != 3 || strings.Count(body, "stored image bytes could not be read") != 2 || strings.Contains(body, guide) != test.followup || strings.Count(body, "cache_control") != 0 && test.protocol == provider.OpenAI {
				t.Fatalf("reads %v body %s", reads, body)
			}
			wire := decodeBody(t, req)["messages"].([]any)
			if test.protocol == provider.Anthropic {
				content := wire[0].(map[string]any)["content"].([]any)
				tool := content[0].(map[string]any)
				if tool["tool_use_id"] != "a" || content[1].(map[string]any)["tool_use_id"] != "b" || test.followup && content[2].(map[string]any)["text"] != guide || !test.followup && tool["content"].([]any)[1].(map[string]any)["type"] != "image" {
					t.Fatalf("Anthropic body %s", req.Body)
				}
			} else if test.followup {
				if len(wire) != 5 || wire[2].(map[string]any)["tool_call_id"] != "b" || wire[3].(map[string]any)["content"].([]any)[0].(map[string]any)["text"] != guide {
					t.Fatalf("OpenAI followup %s", req.Body)
				}
			} else if len(wire) != 4 || wire[1].(map[string]any)["content"].([]any)[1].(map[string]any)["type"] != "image_url" {
				t.Fatalf("OpenAI inline %s", req.Body)
			}
			if len(req.CacheSegments) != 4 || req.CacheSegments[1].Label != "history:one:tool" || req.CacheSegments[3].Label != "history:three:user" {
				t.Fatalf("segments %+v", req.CacheSegments)
			}
			call.ProbeCache = false
			if unobserved := prepare(t, client, call); !bytes.Equal(unobserved.Body, req.Body) {
				t.Fatal("probe changed the request body")
			}
			call.Vision = false
			call.Media.Read = func(context.Context, string) ([]byte, error) { t.Error("unexpected image read"); return nil, nil }
			call.Media.Path = func(_ context.Context, id string) (string, error) {
				if id != ref.ID {
					t.Fatalf("unexpected path lookup %q", id)
				}
				return "/tmp/media/one", nil
			}
			if withPath := prepare(t, client, call); !strings.Contains(string(withPath.Body), "saved at /tmp/media/one") {
				t.Fatal("missing on-disk placeholder")
			}
			call.Media.Path = nil
			if memory := prepare(t, client, call); !strings.Contains(string(memory.Body), "kept in the session") {
				t.Fatal("missing memory placeholder")
			}
		})
	}
}

func TestMediaBudgetAppliedBeforeReads(t *testing.T) {
	client := newClient(t, provider.Config{BaseURL: "https://example.test", ImageMaxBytes: ptr(int64(3))})
	policy := media.Policy{RequestBudgetBytes: 4, EvictQuantumBytes: 4}
	call := provider.Call{Vision: true, MediaPolicy: &policy, Messages: []conversation.Message{{Role: conversation.RoleUser, Media: []conversation.MediaRef{
		{ID: "big", Bytes: 4}, {ID: "old", Bytes: 3}, {ID: "new", Bytes: 3, MIME: "image/png"},
	}}}, Media: provider.MediaAccess{Read: func(_ context.Context, id string) ([]byte, error) {
		if id != "new" {
			t.Errorf("unexpected image read for %q", id)
		}
		return []byte{1, 2, 3}, nil
	}}}
	body := string(prepare(t, client, call).Body)
	if !strings.Contains(body, "per-image size limit") || !strings.Contains(body, "still in the session") || !strings.Contains(body, "AQID") || strings.Count(body, "cache_control") != 1 {
		t.Fatalf("body %s", body)
	}
}

func TestToolReplayPreservesExactDecimals(t *testing.T) {
	for _, protocol := range []provider.Protocol{provider.OpenAI, provider.Anthropic} {
		t.Run(string(protocol), func(t *testing.T) {
			client := newClient(t, provider.Config{Protocol: protocol, BaseURL: "https://example.test"})
			call := provider.Call{ProbeCache: true, Messages: []conversation.Message{
				{Role: conversation.RoleAssistant, UUID: "assistant", Blocks: []conversation.Block{
					{Type: conversation.BlockToolUse, ID: "call", Name: "Read", Input: json.RawMessage(`{"z":9007199254740993.0,"a":1.234567890123456789e1,"c":1e-5,"b":-0.0}`)},
				}},
			}}
			prepared := prepare(t, client, call)
			body := decodeBody(t, prepared)
			msg := body["messages"].([]any)[0].(map[string]any)
			if protocol == provider.OpenAI {
				tool := msg["tool_calls"].([]any)[0].(map[string]any)["function"].(map[string]any)
				if tool["arguments"] != `{"z": 9007199254740993.0, "a": 1.234567890123456789e1, "c": 1e-05, "b": -0.0}` {
					t.Errorf("OpenAI arguments %s", tool["arguments"])
				}
			} else {
				input := msg["content"].([]any)[0].(map[string]any)["input"].(map[string]any)
				if input["z"] != json.Number("9007199254740993.0") || input["a"] != json.Number("1.234567890123456789e1") {
					t.Errorf("Anthropic input %+v", input)
				}
			}
			if len(prepared.CacheSegments) != 2 || prepared.CacheSegments[1].Label != "history:assistant:assistant" {
				t.Errorf("cache segments %+v", prepared.CacheSegments)
			}
		})
	}
}

func TestPreparedCacheSourcesAreIndependent(t *testing.T) {
	client := newClient(t, provider.Config{BaseURL: "https://example.test"})
	source := &provider.CacheSource{Path: "/rule", Size: ptr(int64(2)), MTime: ptr("t1")}
	call := provider.Call{ProbeCache: true, CacheParts: []provider.CacheSegment{provider.TextSegment("rules:/rule", "text", source)}}
	prepared := prepare(t, client, call)
	*prepared.CacheSegments[0].Src.Size = 7
	*prepared.CacheSegments[0].Src.MTime = "t2"
	prepared.CacheSegments[0].Src.Path = "/other"
	if *source.Size != 2 || *source.MTime != "t1" || source.Path != "/rule" {
		t.Fatalf("input source changed: %+v", source)
	}
}

func TestOpenCodeUserAgentPreset(t *testing.T) {
	client := newClient(t, provider.Config{BaseURL: "https://example.test", UserAgentPreset: "opencode"})
	request := prepare(t, client, provider.Call{})
	if !strings.HasPrefix(request.Headers.Get("User-Agent"), "opencode/1.3.17 (") || request.Headers.Get("X-DashScope-AuthType") != "" {
		t.Fatalf("headers %+v", request.Headers)
	}
	if _, err := provider.New(provider.Config{BaseURL: "https://example.test", UserAgentPreset: "unknown"}); err == nil {
		t.Fatal("unknown preset was accepted")
	}
}

func TestCanceledMediaProjectionDiscardsPartialRequest(t *testing.T) {
	client := newClient(t, provider.Config{BaseURL: "https://example.test"})
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	var reads []string
	call := provider.Call{Vision: true, ProbeCache: true, Media: provider.MediaAccess{Read: func(_ context.Context, id string) ([]byte, error) {
		reads = append(reads, id)
		cancel()
		return nil, context.Canceled
	}}}
	for _, id := range []string{"first", "next"} {
		call.Messages = append(call.Messages, conversation.Message{Role: conversation.RoleUser, Media: []conversation.MediaRef{{ID: id, MIME: "image/png", Bytes: 3}}})
	}
	request, err := client.BuildRequest(ctx, call)
	if !errors.Is(err, context.Canceled) || !reflect.DeepEqual(reads, []string{"first"}) || request.Body != nil || request.CacheSegments != nil {
		t.Fatalf("reads %v request %+v err %v", reads, request, err)
	}
}

func TestToolDeclarationFailureLeavesNoRequestOrCachePrefix(t *testing.T) {
	client := newClient(t, provider.Config{Protocol: provider.Anthropic, BaseURL: "https://example.test"})
	call := provider.Call{ProbeCache: true, Tools: []json.RawMessage{json.RawMessage(`{"function":{"name":"Read"}}`), nil}}
	for _, bad := range []string{`{"type":"function"}`, `{"function":`} {
		call.Tools[1] = json.RawMessage(bad)
		request, err := client.BuildRequest(t.Context(), call)
		if err == nil || !strings.Contains(err.Error(), "tool declaration 1") || request.Body != nil || request.CacheSegments != nil {
			t.Fatalf("partial request %+v err %v", request, err)
		}
	}
	call.Tools = call.Tools[:1]
	valid := prepare(t, client, call)
	if len(valid.CacheSegments) != 2 || valid.CacheSegments[1].Label != "tools:Read" {
		t.Fatalf("corrected request cache %+v", valid.CacheSegments)
	}
}
