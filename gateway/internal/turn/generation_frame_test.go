package turn

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"slices"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

func TestInterruptCommitsOnlyAcceptedFramesFromTheReturnedAttempt(t *testing.T) {
	for _, tc := range []struct {
		name          string
		resultAttempt int
		empty         bool
		wantPartial   bool
	}{
		{name: "rejected frame", resultAttempt: 1, wantPartial: true},
		{name: "retry before acceptance", resultAttempt: 2},
		{name: "accepted empty array", resultAttempt: 1, empty: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			blocked := make(chan struct{})
			segments := []provider.CacheSegment{{Label: "system:wire", SHA: "fixture"}}
			wantFingerprint := provider.Fingerprint(segments)
			var observations []CacheCall
			runner := New(Dependencies{
				Resolve: func(context.Context, *session.Turn) (Binding, error) { return Binding{Model: "fixture"}, nil },
				Generate: func(ctx context.Context, _ string, _ provider.Call, emit func(provider.Frame)) (provider.Result, error) {
					accepted := []conversation.Block{{Type: conversation.BlockText, Text: "accepted"}}
					usage := &conversation.Usage{PromptTokens: 10, CompletionTokens: 2, CachedTokens: 3}
					emit(provider.Frame{Attempt: 1, Blocks: accepted, Usage: usage, CacheSegments: segments})
					if tc.empty {
						emit(provider.Frame{Attempt: 1, Blocks: []conversation.Block{}})
					}
					late := []conversation.Block{{Type: conversation.BlockText, Text: "late"}}
					lateUsage := &conversation.Usage{PromptTokens: 99, CompletionTokens: 99}
					emit(provider.Frame{Attempt: tc.resultAttempt, Blocks: late, Usage: lateUsage, CacheSegments: []provider.CacheSegment{{Label: "other"}}})
					return provider.Result{Attempt: tc.resultAttempt, Blocks: late, Final: true, Usage: lateUsage}, ctx.Err()
				},
				ObserveCache: func(_ context.Context, call CacheCall) CacheAttribution {
					observations = append(observations, call)
					return CacheAttribution{Verdict: "hit"}
				},
				PublishStream: func(ctx context.Context, active *session.Turn, update StreamUpdate) error {
					if len(update.Blocks) == 1 && update.Blocks[0].Text == "late" {
						close(blocked)
						<-ctx.Done()
						return ctx.Err()
					}
					return active.EmitBlocks(ctx, update.Blocks, update.Events...)
				},
			})
			ctx, s, events := localSession(t, runner.Run, nil)
			if err := s.Post(ctx, session.Input{RequestID: "r1", Content: "begin"}); err != nil {
				t.Fatal(err)
			}
			metrics := awaitEvent(t, ctx, events, "llm_call_metrics").Data.(fields)
			if metrics["cache_verdict"] != "hit" {
				t.Fatalf("attribution missing from live metrics: %+v", metrics)
			}
			select {
			case <-blocked:
			case <-ctx.Done():
				t.Fatal(ctx.Err())
			}
			if err := s.Interrupt(ctx); err != nil {
				t.Fatal(err)
			}
			awaitEvent(t, ctx, events, "interrupted")
			state, err := s.Snapshot(ctx)
			if err != nil || state.Status != "idle" || len(state.Uncommitted) != 0 {
				t.Fatalf("owner did not settle: %+v (%v)", state, err)
			}
			if len(observations) != 1 || observations[0].Purpose != "main" || provider.Fingerprint(observations[0].Segments) != wantFingerprint {
				t.Fatalf("unexpected cache observations: %+v", observations)
			}
			if tc.wantPartial {
				if len(state.Messages) != 2 {
					t.Fatalf("accepted prefix missing: %+v", state.Messages)
				}
				assistant := state.Messages[1]
				if assistant.Text() != "accepted" || assistant.StopReason == nil || *assistant.StopReason != "interrupted" ||
					assistant.Usage == nil || assistant.Usage.PromptTokenCount() != "10" || assistant.Usage.CompletionTokenCount() != "2" {
					t.Fatalf("interrupted assistant = %+v", assistant)
				}
			} else if len(state.Messages) != 1 || state.Messages[0].Role != conversation.RoleUser {
				t.Fatalf("unexpected interrupted assistant in history: %+v", state.Messages)
			}
		})
	}
}

func TestReconnectShowsPendingToolUntilInterrupt(t *testing.T) {
	for _, tc := range []struct {
		protocol provider.Protocol
		chunks   []string
	}{
		{provider.OpenAI, []string{
			`{"choices":[{"delta":{"content":"partial","tool_calls":[{"index":1,"id":"half","function":{"name":"Read","arguments":"{\"path\":"}}]}}]}`,
		}},
		{provider.Anthropic, []string{
			`{"type":"content_block_start","index":0,"content_block":{"type":"text"}}`,
			`{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}`,
			`{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"half","name":"Read"}}`,
			`{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}`,
		}},
	} {
		t.Run(string(tc.protocol), func(t *testing.T) {
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
				w.Header().Set("Content-Type", "text/event-stream")
				for _, chunk := range tc.chunks {
					fmt.Fprintf(w, "data: %s\n\n", chunk)
				}
				w.(http.Flusher).Flush()
				<-req.Context().Done()
			}))
			defer upstream.Close()
			pool, err := provider.NewPool([]provider.Config{{Name: "fixture", Protocol: tc.protocol, BaseURL: upstream.URL}})
			if err != nil {
				t.Fatal(err)
			}
			defer pool.Close()
			runner := New(Dependencies{
				Resolve: func(context.Context, *session.Turn) (Binding, error) {
					return Binding{Provider: "fixture", Model: "fixture"}, nil
				},
				Generate: pool.Generate,
				PublishStream: func(ctx context.Context, active *session.Turn, update StreamUpdate) error {
					pending := make([]session.PendingTool, len(update.Pending))
					for i, tool := range update.Pending {
						pending[i] = session.PendingTool(tool)
					}
					return active.PublishStream(ctx, update.Blocks, pending, update.Events...)
				},
			})
			ctx, s, events := localSession(t, runner.Run, nil)
			if err := s.Post(ctx, session.Input{RequestID: "r1", Content: "begin"}); err != nil {
				t.Fatal(err)
			}
			awaitEvent(t, ctx, events, "tool_call_stream")
			var cut session.Snapshot
			if err := s.Attach(ctx, "reconnect", true, func(state session.Snapshot) bool {
				cut = state
				return true
			}, func(...session.Event) bool { return true }); err != nil {
				t.Fatal(err)
			}
			want := []session.PendingTool{{ID: "half", Name: "Read", ArgsFragment: `{"path":`}}
			if len(cut.Uncommitted) != 1 || cut.Uncommitted[0].Text != "partial" || !slices.Equal(cut.UncommittedTools, want) {
				t.Fatalf("reconnect cut = %+v / %+v", cut.Uncommitted, cut.UncommittedTools)
			}
			if err := s.Interrupt(ctx); err != nil {
				t.Fatal(err)
			}
			awaitEvent(t, ctx, events, "interrupted")
			state, err := s.Snapshot(ctx)
			if err != nil || state.Status != "idle" || len(state.Uncommitted)+len(state.UncommittedTools) != 0 || len(state.Messages) != 2 {
				t.Fatalf("owner did not settle: %+v (%v)", state, err)
			}
			assistant := state.Messages[1]
			if assistant.Text() != "partial" || len(assistant.ToolCalls()) != 0 || assistant.StopReason == nil || *assistant.StopReason != "interrupted" {
				t.Fatalf("interrupted assistant = %+v", assistant)
			}
		})
	}
}
