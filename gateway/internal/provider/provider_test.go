package provider_test

import (
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestMinStreams(t *testing.T) {
	for _, test := range []struct {
		protocol provider.Protocol
		path     string
		header   string
		key      string
		stream   string
	}{
		{provider.OpenAI, "/root/v1/chat/completions", "Authorization", "Bearer secret", "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\ndata: [DONE]\n\n"},
		{provider.Anthropic, "/root/v1/messages", "x-api-key", "secret", "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n"},
	} {
		t.Run(string(test.protocol), func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodPost || r.URL.Path != test.path || r.Header.Get(test.header) != test.key {
					t.Errorf("request %s %s, %s=%q", r.Method, r.URL.Path, test.header, r.Header.Get(test.header))
				}
				var body struct {
					Model    string
					Stream   bool
					Messages []struct{ Role string }
				}
				if err := json.NewDecoder(r.Body).Decode(&body); err != nil || body.Model != "model" || !body.Stream || len(body.Messages) != 1 || body.Messages[0].Role != "user" {
					t.Errorf("body %+v, decode error %v", body, err)
				}
				w.Header().Set("Content-Type", "text/event-stream")
				fmt.Fprint(w, test.stream)
			}))
			defer server.Close()
			base := server.URL + "/root/"
			if test.protocol == provider.OpenAI {
				base += "v1/"
			}
			client, err := provider.New(provider.Config{Protocol: test.protocol, BaseURL: base, APIKey: "secret"})
			if err != nil {
				t.Fatal(err)
			}
			text := "question"
			var frames []provider.Frame
			result, err := client.Generate(t.Context(), provider.Call{Model: "model", Stream: true, Messages: []conversation.Message{{Role: conversation.RoleUser, Content: &text}}}, func(frame provider.Frame) { frames = append(frames, frame) })
			if err != nil || !result.Final || len(result.Blocks) != 1 || result.Blocks[0].Text != "hello" {
				t.Fatalf("result %+v, error %v", result, err)
			}
			if len(frames) != 2 || frames[0].Text != "hello" || len(frames[1].Blocks) != 1 {
				t.Fatalf("frames %+v", frames)
			}
		})
	}
}

func TestProviderConfigurationFailureKinds(t *testing.T) {
	for _, tc := range []struct {
		config provider.Config
		kind   string
	}{
		{provider.Config{Protocol: "PRIVATE-PROTOCOL"}, "invalid_protocol"},
		{provider.Config{MaxConnections: -1}, "invalid_limits"},
		{provider.Config{ImageDelivery: "PRIVATE-MODE"}, "invalid_image_delivery"},
		{provider.Config{BaseURL: "file:///PRIVATE-PATH"}, "invalid_base_url"},
		{provider.Config{ExtraBody: json.RawMessage(`{"PRIVATE-KEY":`)}, "invalid_extra_body"},
		{provider.Config{ExtraBody: json.RawMessage(`null`)}, "invalid_extra_body"},
		{provider.Config{UserAgentPreset: "PRIVATE-AGENT"}, "invalid_user_agent"},
	} {
		if tc.config.BaseURL == "" {
			tc.config.BaseURL = "http://127.0.0.1"
		}
		_, err := provider.New(tc.config)
		failure, ok := errors.AsType[*provider.ConfigError](err)
		if !ok || failure.Kind != tc.kind || errors.Unwrap(failure).Error() != err.Error() {
			t.Errorf("want %s with unchanged detail, got %v", tc.kind, err)
		}
	}
}
