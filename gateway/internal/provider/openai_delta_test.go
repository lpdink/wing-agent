package provider_test

import (
	"errors"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestOpenAIMalformedToolDeltaStopsBeforeFinalization(t *testing.T) {
	for name, tools := range map[string]string{
		"arguments": `[{"index":0,"function":{"arguments":{"path":"private"}}}]`,
		"container": `{"index":0,"function":{"arguments":"{}"}}`,
	} {
		t.Run(name, func(t *testing.T) {
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				writeEvents(w,
					`{"choices":[{"delta":{"content":"partial","tool_calls":[{"index":0,"id":"pending","function":{"name":"Read"}}]}}]}`,
					`{"choices":[{"delta":{"tool_calls":`+tools+`}}]}`,
					`{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}`, `[DONE]`,
				)
			}))
			defer upstream.Close()
			client := newClient(t, provider.Config{BaseURL: upstream.URL})
			var retry *provider.Retry
			result, err := client.Generate(t.Context(), provider.Call{Stream: true}, func(frame provider.Frame) {
				if frame.Blocks != nil || len(frame.ToolCalls) != 0 {
					t.Errorf("published incomplete attempt: %+v", frame)
				}
				if frame.Retry != nil {
					retry = frame.Retry
				}
			})
			if provider.ErrorClass(err) != "stream_error" {
				t.Fatalf("expected stream error, got %v", err)
			}
			var stream *provider.StreamError
			if !errors.As(err, &stream) {
				t.Fatalf("expected StreamError, got %T", err)
			}
			if stream.Data != nil {
				t.Errorf("local decode error retained %d bytes of the upstream frame", len(stream.Data))
			}
			if err.Error() != "LLM stream error: cannot decode OpenAI choice containing delta.tool_calls" {
				t.Errorf("unexpected stream error: %v", err)
			}
			if result.Final || result.Unfinished != 1 || retry == nil || retry.Stage != "transport" || !retry.Exhausted {
				t.Fatalf("result=%+v retry=%+v", result, retry)
			}
		})
	}
}

func TestOpenAIStreamKeepsNoiseAndArgumentErrorsLocal(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		writeEvents(w,
			`not JSON`, `{"type":"unknown","tool_calls":[{}]}`,
			`{"choices":{}}`, `{"choices":[{"delta":{"role":"assistant"}}]}`,
			`{"choices":[{"delta":{"content":{},"tool_calls":[]}}]}`,
			`{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"bad","function":{"name":"Read","arguments":"{"}},`+
				`{"index":1,"id":"good","function":{"name":"Read","arguments":"{\"path\":\"note\"}"}}]},"finish_reason":"tool_calls"}]}`,
			`[DONE]`,
		)
	}))
	defer upstream.Close()
	client := newClient(t, provider.Config{BaseURL: upstream.URL})
	result, err := client.Generate(t.Context(), provider.Call{Stream: true}, nil)
	if err != nil || !result.Final || len(result.Blocks) != 2 {
		t.Fatalf("result=%+v error=%v", result, err)
	}
	bad, good := result.Blocks[0], result.Blocks[1]
	if bad.ID != "bad" || bad.InputError == nil || good.ID != "good" || good.InputError != nil || string(good.Input) != `{"path":"note"}` {
		t.Fatalf("unexpected tool results: %+v", result.Blocks)
	}
}
