package provider_test

import (
	"encoding/json"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
)

func TestAnthropicThinkingExactKeys(t *testing.T) {
	const ext = `"z":{"b":1.00000000000000001,"a":[null,1e400]}`
	for _, tc := range []struct {
		name, raw string
		enabled   bool
		override  *bool
		want      string
	}{
		{"lower first", `{"type":"enabled","Type":"disabled","budget_tokens":19}`, true, nil, ""},
		{"lower last", `{"Type":"disabled","type":"enabled","budget_tokens":19}`, true, nil, ""},
		{"extension only", `{"Type":"enabled"}`, false, nil, ""},
		{"null type", `{"TYPE":"enabled","type":null}`, false, nil, ""},
		{"null object", `null`, false, nil, ""},
		{"wrong type", `{"type":1,"Type":"enabled"}`, false, nil, ""},
		{"escaped key", `{"\u0074ype":"enabled","TYPE":{}}`, true, nil, ""},
		{"disabled removes only budget", `{` + ext + `,"budget_tokens":100,"type":"disabled","Type":"enabled","Budget_tokens":2}`, false, nil, `{` + ext + `,"type":"disabled","Type":"enabled","Budget_tokens":2}`},
		{"disable", `{` + ext + `,"type":"enabled","budget_tokens":100,"Type":"disabled","a":1}`, true, new(false), `{` + ext + `,"type":"disabled","Type":"disabled","a":1}`},
		{"enable", `{` + ext + `,"budget_tokens":111,"Type":"enabled","type":"disabled"}`, false, new(true), `{` + ext + `,"budget_tokens":111,"Type":"enabled","type":"enabled"}`},
		{"insert", `{` + ext + `,"Type":"disabled"}`, false, new(true), `{` + ext + `,"Type":"disabled","type":"enabled","budget_tokens":4096}`},
		{"explicit null budget", `{"type":null,"budget_tokens":null}`, false, new(true), `{"type":"enabled","budget_tokens":null}`},
		{"null override", `null`, false, new(false), `{"type":"disabled"}`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cfg := provider.Config{Name: "p", Protocol: provider.Anthropic, BaseURL: "https://example.test", ExtraBody: json.RawMessage(`{"thinking":` + tc.raw + `}`)}
			declared := settings.ProviderConfig{Protocol: string(cfg.Protocol), ExtraBody: cfg.ExtraBody}
			if declared.ConfiguredThinking() != tc.enabled {
				t.Errorf("declared thinking should be %v", tc.enabled)
			}
			pool, err := provider.NewPool([]provider.Config{cfg})
			if err != nil {
				t.Fatal(err)
			}
			defer pool.Close()
			if err := pool.Bind(cfg.Name); err != nil {
				t.Fatal(err)
			}
			checkPool := func() {
				t.Helper()
				if options, ok := pool.Peek(cfg.Name); !ok || options.Thinking != tc.enabled {
					t.Errorf("pool thinking=%v, want %v", options.Thinking, tc.enabled)
				}
			}
			checkPool()
			if _, err := pool.Reset([]provider.Config{cfg}); err != nil {
				t.Fatal(err)
			}
			checkPool()
			client := newClient(t, cfg)
			baseline := prepare(t, client, provider.Call{})
			req := prepare(t, client, provider.Call{Thinking: tc.override})
			var body map[string]json.RawMessage
			if err := json.Unmarshal(req.Body, &body); err != nil {
				t.Fatal(err)
			}
			want := tc.want
			if want == "" {
				want = tc.raw
			}
			if string(body["thinking"]) != want {
				t.Errorf("thinking=%s, want %s", body["thinking"], want)
			}
			enabled := tc.enabled
			if tc.override != nil {
				enabled = *tc.override
			}
			if (req.Headers.Get("anthropic-beta") != "") != enabled || (baseline.Headers.Get("anthropic-beta") != "") != tc.enabled {
				t.Errorf("beta header disagrees with thinking")
			}
			if after := prepare(t, client, provider.Call{}); string(after.Body) != string(baseline.Body) {
				t.Fatal("override mutated client")
			}
		})
	}
}
