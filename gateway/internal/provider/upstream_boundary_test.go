package provider_test

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestTerminalRejectionEndsRetriesAndClosedClientRejectsReuse(t *testing.T) {
	var attempts atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		if attempts.Add(1) == 1 {
			http.Error(w, "warming up", http.StatusServiceUnavailable)
			return
		}
		w.WriteHeader(http.StatusForbidden)
	}))
	defer upstream.Close()
	client := newClient(t, provider.Config{BaseURL: upstream.URL, MaxRetries: 3})
	var retries []provider.Retry
	emit := func(frame provider.Frame) {
		if frame.Retry == nil {
			t.Errorf("unexpected content on failure: %+v", frame)
			return
		}
		retries = append(retries, *frame.Retry)
	}
	call := provider.Call{Stream: true, Model: "fixture"}
	result, err := client.Generate(t.Context(), call, emit)
	var rejection *provider.HTTPError
	if !errors.As(err, &rejection) || rejection.StatusCode != http.StatusForbidden || rejection.Body != "" ||
		provider.ErrorClass(err) != "http_4xx" ||
		!strings.Contains(err.Error(), "<empty body>") || result.Final || result.Attempt != 2 {
		t.Fatalf("result=%+v error=%v", result, err)
	}
	var terminal *provider.HTTPError
	if len(retries) != 2 || retries[0].Exhausted || provider.ErrorClass(retries[0].Err) != "http_5xx" ||
		!retries[1].Exhausted || provider.ErrorClass(retries[1].Err) != "http_4xx" ||
		!errors.As(retries[1].Err, &terminal) || terminal.StatusCode != rejection.StatusCode || terminal.Body != rejection.Body {
		t.Fatalf("retry attribution: %+v", retries)
	}
	client.Close()
	retries = nil
	_, err = client.Generate(t.Context(), call, emit)
	if !errors.Is(err, provider.ErrClosed) || attempts.Load() != 2 || len(retries) != 1 ||
		!retries[0].Exhausted || provider.ErrorClass(retries[0].Err) != "closed" {
		t.Fatalf("closed client: %d requests, retries=%+v err=%v", attempts.Load(), retries, err)
	}
}

func TestDroppedAnthropicToolDoesNotCorruptSignedReplay(t *testing.T) {
	var attempts atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("request-id", "signed-request")
		if attempts.Add(1) == 1 {
			const bad = `{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"Read"}}`
			writeEvents(w, bad, bad, `{"type":"error","error":{"message":"busy"}}`)
			return
		}
		writeEvents(w,
			`{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}`,
			`{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}`,
			`{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signed"}}`,
			`{"type":"content_block_stop","index":0}`,
			`{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","name":"Read"}}`,
			`{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{}"}}`,
			`{"type":"content_block_stop","index":1}`,
			`{"type":"content_block_start","index":2,"content_block":{"type":"text"}}`,
			`{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"answer"}}`,
			`{"type":"content_block_stop","index":2}`,
			`{"type":"message_delta","usage":{"input_tokens":9,"output_tokens":2}}`,
			`{"type":"message_stop"}`)
	}))
	defer upstream.Close()
	var log bytes.Buffer
	client := newClient(t, provider.Config{BaseURL: upstream.URL, Protocol: provider.Anthropic, MaxRetries: 1, Logger: slog.New(slog.NewTextHandler(&log, nil))})
	var thinking string
	result, err := client.Generate(t.Context(), provider.Call{Stream: true}, func(frame provider.Frame) {
		thinking += frame.Thinking
		if len(frame.ToolDeltas)+len(frame.ToolCalls) != 0 {
			t.Errorf("idless tool reached consumer: %+v", frame)
		}
	})
	if err != nil || !result.Final || !result.ToolAttempted || result.Unfinished != 0 ||
		thinking != "plan" || result.Usage == nil || result.Usage.RequestID != "signed-request" {
		t.Fatalf("result=%+v thinking=%q error=%v", result, thinking, err)
	}
	if attempts.Load() != 2 || strings.Count(log.String(), "dropping tool_use block without an id") != 2 ||
		strings.Contains(log.String(), "signed-request") || strings.Contains(log.String(), "Read") {
		t.Fatalf("missing or unsafe drop diagnostic: %s", &log)
	}
	request := prepare(t, client, provider.Call{Messages: []conversation.Message{
		{Role: conversation.RoleAssistant, Blocks: result.Blocks}, {Role: conversation.RoleUser, Content: new("continue")},
	}})
	blocks := decodeBody(t, request)["messages"].([]any)[0].(map[string]any)["content"].([]any)
	if len(blocks) != 2 || blocks[0].(map[string]any)["signature"] != "signed" ||
		blocks[0].(map[string]any)["thinking"] != "plan" || blocks[1].(map[string]any)["text"] != "answer" {
		t.Fatalf("replay: %s", request.Body)
	}
}

func TestInvalidReplayInputCannotPublishPartialAnthropicRequest(t *testing.T) {
	client := newClient(t, provider.Config{BaseURL: "http://127.0.0.1", Protocol: provider.Anthropic})
	call := provider.Call{ProbeCache: true, Messages: []conversation.Message{
		{Role: conversation.RoleUser, Content: new("run")},
		{Role: conversation.RoleAssistant, Blocks: []conversation.Block{
			{Type: conversation.BlockToolUse, Name: "List", ID: "no-args"},
			{Type: conversation.BlockToolUse, Name: "Read", ID: "broken", Input: json.RawMessage(`{"path":`)},
		}},
	}}
	bad, err := client.BuildRequest(t.Context(), call)
	if err == nil || bad.Body != nil || bad.CacheSegments != nil || bad.Headers != nil || bad.URL != "" {
		t.Fatalf("partial request=%+v err=%v", bad, err)
	}
	call.Messages[1].Blocks[1].Input = json.RawMessage(`{"path":"note"}`)
	good := prepare(t, client, call)
	blocks := decodeBody(t, good)["messages"].([]any)[1].(map[string]any)["content"].([]any)
	if len(blocks) != 2 || len(blocks[0].(map[string]any)["input"].(map[string]any)) != 0 ||
		blocks[1].(map[string]any)["input"].(map[string]any)["path"] != "note" {
		t.Fatalf("corrected request=%s", good.Body)
	}
	if segments := good.CacheSegments; len(segments) != 3 || segments[0].Label != "system:wire" ||
		segments[1].Label != "history:-:user" || segments[2].Label != "history:-:assistant" {
		t.Fatalf("corrected cache segments=%+v", segments)
	}
}

func TestRejectedPoolReplacementPreservesEffectiveRequestOptions(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var body map[string]json.RawMessage
		if json.NewDecoder(r.Body).Decode(&body) != nil || string(body["enable_thinking"]) != "0" || string(body["model"]) != `"chosen"` {
			t.Errorf("request after rejected reload: %s", body)
		}
		fmt.Fprint(w, `{"choices":[{"message":{"content":"original"}}]}`)
	}))
	defer upstream.Close()
	original := provider.Config{Name: "p", BaseURL: upstream.URL, ExtraBody: json.RawMessage(`{"enable_thinking":0,"model":"fallback"}`)}
	pool, err := provider.NewPool([]provider.Config{original})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	if err := pool.Bind(original.Name); err != nil {
		t.Fatal(err)
	}
	replacement := original
	replacement.ExtraBody = json.RawMessage(`{"enable_thinking":true}`)
	if _, err := pool.Reset([]provider.Config{replacement, original}); err == nil {
		t.Fatal("accepted duplicate provider names")
	}
	if options, ok := pool.Peek(original.Name); !ok || options.Thinking {
		t.Fatalf("preview after failed reset: %+v visible=%v", options, ok)
	}
	result, err := pool.Generate(t.Context(), original.Name, provider.Call{Model: "chosen"}, nil)
	if err != nil || !result.Final || len(result.Blocks) != 1 || result.Blocks[0].Text != "original" {
		t.Fatalf("original binding: %+v err=%v", result, err)
	}
}
