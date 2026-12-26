package provider_test

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestOutOfRangeUsage(t *testing.T) {
	prompt := "1" + strings.Repeat("0", 308)
	cached := "1" + strings.Repeat("0", 309)
	openAIUsage := fmt.Sprintf(`{"prompt_tokens":%s,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":%s}}`, prompt, cached)
	anthropicUsage := fmt.Sprintf(`{"input_tokens":1,"output_tokens":7,"cache_read_input_tokens":%s,"cache_creation_input_tokens":%s}`, cached, prompt)
	anthropicPrompt := "11" + strings.Repeat("0", 307) + "1"
	for _, test := range []struct {
		name       string
		protocol   provider.Protocol
		stream     bool
		response   []string
		wantPrompt string
	}{
		{"openai compact", provider.OpenAI, false, []string{`{"choices":[{"message":{"content":"<summary>ok</summary>"}}],"usage":` + openAIUsage + `}`}, prompt},
		{"openai stream", provider.OpenAI, true, []string{`{"choices":[{"delta":{"content":"<summary>ok</summary>"}}]}`, `{"choices":[],"usage":` + openAIUsage + `}`, `[DONE]`}, prompt},
		{"anthropic compact", provider.Anthropic, false, []string{`{"content":[{"type":"text","text":"<summary>ok</summary>"}],"usage":` + anthropicUsage + `}`}, anthropicPrompt},
		{"anthropic stream", provider.Anthropic, true, []string{
			`{"type":"message_start","message":{"usage":{"input_tokens":` + prompt + `}}}`,
			`{"type":"content_block_start","index":0,"content_block":{"type":"text"}}`,
			`{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"<summary>ok</summary>"}}`,
			`{"type":"message_delta","usage":` + anthropicUsage + `}`,
			`{"type":"message_stop"}`,
		}, anthropicPrompt},
	} {
		t.Run(test.name, func(t *testing.T) {
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if test.stream {
					writeEvents(w, test.response...)
				} else {
					fmt.Fprint(w, test.response[0])
				}
			}))
			defer upstream.Close()
			client := newClient(t, provider.Config{Protocol: test.protocol, BaseURL: upstream.URL})
			acc := new(provider.Accumulator)
			var emitted *conversation.Usage
			result, err := client.Generate(t.Context(), provider.Call{Stream: test.stream, Accumulator: acc}, func(frame provider.Frame) {
				if frame.Usage != nil && frame.Usage.HasTokenCounts() {
					emitted = frame.Usage
				}
			})
			if err != nil || !result.Final || len(result.Blocks) != 1 || result.Blocks[0].Text != "<summary>ok</summary>" {
				t.Fatalf("failed model call: %+v, error %v", result, err)
			}
			for _, usage := range []*conversation.Usage{emitted, result.Usage, acc.Snapshot().Usage} {
				if usage == nil || usage.PromptTokens != 0 || usage.CachedTokens != 0 || usage.CompletionTokens != 7 || usage.TokensPerSecond <= 0 {
					t.Fatalf("unexpected calculation usage %+v", usage)
				}
				body, err := json.Marshal([]json.Number{usage.PromptTokenCount(), usage.CompletionTokenCount(), usage.CachedTokenCount()})
				if err != nil || string(body) != "["+test.wantPrompt+",7,"+cached+"]" {
					t.Fatalf("exact JSON counts %s error %v", body, err)
				}
			}
		})
	}
}

func TestOversizedCompletionAndOnlyUsageFrame(t *testing.T) {
	// An outlier-only usage frame must survive a later zero-token terminal frame.
	completion := "1" + strings.Repeat("0", 309)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		writeEvents(w, `{"choices":[{"delta":{"content":"ok"}}]}`, `{"usage":{"completion_tokens":`+completion+`}}`, `[DONE]`)
	}))
	defer upstream.Close()
	client := newClient(t, provider.Config{BaseURL: upstream.URL})
	result, err := client.Generate(t.Context(), provider.Call{Stream: true}, nil)
	if err != nil || !result.Final || result.Usage == nil || !result.Usage.HasTokenCounts() || result.Usage.CompletionTokens != 0 || result.Usage.TokensPerSecond != 0 || result.Usage.CompletionTokenCount() != json.Number(completion) {
		t.Fatalf("result %+v error %v", result, err)
	}
}

func TestAnthropicInRangeComponentsCanOverflowInSum(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprint(w, `{"content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":9223372036854775807,"cache_read_input_tokens":100,"cache_creation_input_tokens":1,"output_tokens":7}}`)
	}))
	defer upstream.Close()
	client := newClient(t, provider.Config{Protocol: provider.Anthropic, BaseURL: upstream.URL})
	result, err := client.Generate(t.Context(), provider.Call{}, nil)
	if err != nil || !result.Final || result.Usage == nil || result.Usage.PromptTokens != 0 || result.Usage.PromptTokenCount() != "9223372036854775908" || result.Usage.CachedTokens != 100 || result.Usage.CompletionTokens != 7 {
		t.Fatalf("result %+v error %v", result, err)
	}
}
