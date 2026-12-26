package provider

import (
	"bytes"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
)

func TestNonStreamingPayloadWithoutCompletionKeepsUsage(t *testing.T) {
	for _, tc := range []struct {
		protocol Protocol
		body     string
	}{
		{OpenAI, `{"choices":null,"usage":{"prompt_tokens":5},"error":{"message":"missing completion"}}`},
		{Anthropic, `{"content":null,"usage":{"input_tokens":2,"cache_read_input_tokens":3},"error":{"message":"missing completion"}}`},
	} {
		t.Run(string(tc.protocol), func(t *testing.T) {
			var count atomic.Int32
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				count.Add(1)
				w.Header().Set("X-Request-Id", "fixture-request")
				w.Header().Set("Request-Id", "fixture-request")
				_, _ = w.Write([]byte(tc.body))
			}))
			defer upstream.Close()
			var log bytes.Buffer
			config := Config{Protocol: tc.protocol, BaseURL: upstream.URL, MaxRetries: 1,
				Logger: slog.New(slog.NewTextHandler(&log, nil))}
			client, err := New(config)
			if err != nil {
				t.Fatal(err)
			}
			defer client.Close()
			result, err := client.Generate(t.Context(), Call{Model: "fixture"}, nil)
			if err != nil || !result.Final || len(result.Blocks) != 0 || result.Usage.PromptTokens != 5 || count.Load() != 1 {
				t.Fatalf("result=%+v requests=%d error=%v", result, count.Load(), err)
			}
			if !strings.Contains(log.String(), "fixture-request") || !strings.Contains(log.String(), "missing completion") {
				t.Fatalf("empty response diagnostic = %s", &log)
			}
		})
	}
}

func TestToolAttemptIsRecordedWithoutExecutableTool(t *testing.T) {
	for _, tc := range []struct {
		protocol Protocol
		payload  string
		end      string
	}{
		{OpenAI, `{"choices":[{"delta":{"function_call":{"name":"legacy"}}}]}`, ``},
		{Anthropic, `{"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use"}}`, `{"type":"message_stop"}`},
		{Anthropic, `{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","name":"missing_id"}}`, `{"type":"message_stop"}`},
	} {
		acc := new(Accumulator)
		acc.begin(1, tc.protocol, "fixture")
		if _, err := acc.stream(tc.payload); err != nil {
			t.Fatal(err)
		}
		if tc.end == "" {
			acc.finishOpenAI()
		} else if _, err := acc.stream(tc.end); err != nil {
			t.Fatal(err)
		}
		result := acc.Snapshot()
		if !result.Final || !result.ToolAttempted || len(result.Blocks) != 0 || result.Unfinished != 0 {
			t.Fatalf("event %s gave %+v", tc.payload, result)
		}
		acc.begin(2, tc.protocol, "fixture")
		if acc.Snapshot().ToolAttempted {
			t.Fatal("tool attempt crossed a retry boundary")
		}
	}
}

func TestPoolPeekDoesNotPinUnboundProvider(t *testing.T) {
	config := DefaultConfig()
	config.Name, config.Protocol, config.BaseURL = "fixture", Anthropic, "http://127.0.0.1:1"
	config.ExtraBody = []byte(`{"thinking":{"type":"enabled"}}`)
	config.ReasoningEffort = "low"
	pool, err := NewPool([]Config{config})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	if _, ok := pool.Peek("fixture"); ok || len(pool.Inflight()) != 0 {
		t.Fatal("peek exposed an unbound provider")
	}
	if err := pool.Bind("fixture"); err != nil {
		t.Fatal(err)
	}
	if _, err := pool.Reset(nil); err != nil {
		t.Fatal(err)
	}
	got, ok := pool.Peek("fixture")
	if !ok || !got.Thinking || got.ReasoningEffort != "low" || got.MaxRetries != config.MaxRetries || got.MaxRetryDelay != config.MaxRetryDelay {
		t.Fatalf("removed but bound provider options: %+v, present=%v", got, ok)
	}
}
