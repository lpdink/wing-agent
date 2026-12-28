package cacheledger

import (
	"bytes"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/provider/cache"
)

func TestAnthropicVersionScopesCacheLedger(t *testing.T) {
	t.Setenv("no_proxy", "*")
	ledger := testLedger(t)
	for _, protocol := range []provider.Protocol{provider.Anthropic, provider.OpenAI} {
		t.Run(string(protocol), func(t *testing.T) {
			call := Call{SessionID: string(protocol), Purpose: "main", Model: "model", Provider: "p", Prompt: 1000}
			var original []byte
			for i, step := range []struct{ version, key string }{
				{"", "first"},
				{"2023-06-01", "second"},
				{"2023-01-01", "second"},
				{"2023-01-01", "third"},
			} {
				cfg := provider.Config{
					Name: call.Provider, Protocol: protocol, BaseURL: "https://example.test",
					AnthropicVersion: step.version, APIKey: step.key,
				}
				client, err := provider.New(cfg)
				if err != nil {
					t.Fatal(err)
				}
				request, err := client.BuildRequest(t.Context(), provider.Call{Model: call.Model, ProbeCache: true,
					Messages: []conversation.Message{{Role: conversation.RoleUser, Content: new("same")}}})
				client.Close()
				if err != nil {
					t.Fatal(err)
				}
				if i == 0 {
					original = request.Body
				}
				if !bytes.Equal(request.Body, original) {
					t.Fatal("version or key changed the request body")
				}
				wantVersion := ""
				if protocol == provider.Anthropic {
					wantVersion = step.version
					if step.version == "" {
						wantVersion = "2023-06-01"
					}
				}
				if got := request.Headers.Get("anthropic-version"); got != wantVersion {
					t.Fatalf("header = %q, want %q", got, wantVersion)
				}
				call.Segments = request.CacheSegments
				want, label := hit, ""
				call.Cached = 1000
				if i == 0 {
					want, call.Cached = cold, 0
				}
				if i == 2 && protocol == provider.Anthropic {
					want, label, call.Cached = prefixBroken, cache.SystemWire, 0
				}
				got := ledger.Record(t.Context(), call)
				t.Logf("version=%q fp=%s verdict=%s", wantVersion, cache.Fingerprint(call.Segments), got.Verdict)
				if got.Verdict != want || got.Diverged != label || (got.Expected != nil) != (want == hit) || got.Expected != nil && *got.Expected != 1000 {
					t.Errorf("call %d: %+v, want %s at %q", i, got, want, label)
				}
			}
			report := ledger.Report(t.Context(), call.SessionID, call.SessionID, 4)
			rows := report.Calls
			if len(rows) != 4 || rows[0].Fingerprint != rows[1].Fingerprint || rows[2].Fingerprint != rows[3].Fingerprint {
				t.Fatalf("same version was unstable: %+v", rows)
			}
			if protocol == provider.Anthropic {
				if rows[1].Fingerprint == rows[2].Fingerprint || rows[1].Expected != nil || len(report.Forks) != 1 || report.Forks[0].Label != cache.SystemWire {
					t.Fatalf("cross-version credit: %+v", report)
				}
			} else if rows[1].Fingerprint != rows[2].Fingerprint || len(report.Forks) != 0 {
				t.Fatalf("OpenAI prefix changed: %+v", report)
			}
		})
	}
}
