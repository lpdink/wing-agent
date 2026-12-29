package turn

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func scopedBinding(t *testing.T) Binding {
	t.Helper()
	snapshot, declarations := fixtureTool(t, "Read")
	combined, err := (tools.Snapshot{}).WithScopedTools(snapshot)
	if err != nil {
		t.Fatal(err)
	}
	return Binding{Model: "demo", Tools: combined, Declarations: declarations}
}

func TestScopedProviderFailureDiagnostics(t *testing.T) {
	private := scopedBinding(t)
	var ordinary Binding
	const marker = "private-declaration"
	for _, tc := range []struct {
		err  error
		want []string
	}{
		{&provider.HTTPError{StatusCode: 400, Body: marker}, []string{"http_4xx", "HTTP 400", "schemas"}},
		{&provider.HTTPError{StatusCode: 403, Body: marker}, []string{"HTTP 403", "credentials"}},
		{&provider.HTTPError{StatusCode: 429, Body: marker}, []string{"http_429", "rate limits"}},
		{&provider.StreamError{Message: marker}, []string{"stream_error", "connectivity"}},
		{&provider.TimeoutError{Class: "stream_idle", Duration: time.Second}, []string{"stream_idle", "1s"}},
	} {
		if ordinary.transportDiagnostic(tc.err) != tc.err {
			t.Fatal("changed ordinary provider error")
		}
		got := private.transportDiagnostic(tc.err).Error()
		for _, part := range tc.want {
			if !strings.Contains(got, part) || strings.Contains(got, marker) {
				t.Fatalf("unsafe or incomplete diagnostic: %q", got)
			}
		}
	}
}

func TestScopedRevocationSettlesCardsWithoutCommittingToolMessages(t *testing.T) {
	binding := scopedBinding(t)
	revoked := errors.New("prompt host disconnected")
	generated := false
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			if generated {
				return Binding{}, revoked
			}
			return binding, nil
		},
		Generate: func(_ context.Context, _ string, call provider.Call, _ func(provider.Frame)) (provider.Result, error) {
			if call.ProbeCache || len(call.Tools) != 1 {
				t.Error("missing private declaration or exposed to cache ledger")
			}
			generated = true
			return provider.Result{Final: true, Blocks: []conversation.Block{
				{Type: conversation.BlockToolUse, ID: "a", Name: "Read", Input: json.RawMessage(`{}`)},
				{Type: conversation.BlockToolUse, ID: "b", Name: "Read", Input: json.RawMessage(`{}`)},
			}}, nil
		},
	})
	ctx, owner, events := localSession(t, runner.Run, nil)
	if err := owner.Post(ctx, session.Input{RequestID: "private", Content: "check"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "assistant_turn")
	for _, id := range []string{"a", "b"} {
		result := awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
		receipt := awaitEvent(t, ctx, events, "tool_result_turn").Data.(fields)
		if result["tool_call_id"] != id || result["tool_success"] != false || receipt["tool_use_id"] != id || receipt["is_error"] != true || !strings.Contains(receipt["content"].(string), "not executed") {
			t.Fatalf("missing failed receipt: %v %v", result, receipt)
		}
	}
	if result := awaitEvent(t, ctx, events, "done").Data.(session.Result); !errors.Is(result.Err, revoked) {
		t.Fatalf("lost revocation: %+v", result)
	}
	snapshot, err := owner.Snapshot(ctx)
	if err != nil || len(snapshot.Messages) != 1 || snapshot.Messages[0].Role != conversation.RoleUser {
		t.Fatalf("unexecuted batch became history: %+v %v", snapshot.Messages, err)
	}
}

func TestScopedTransportPreservesWrappedCancellationWithoutEcho(t *testing.T) {
	private := scopedBinding(t)
	for _, cause := range []error{context.Canceled, provider.ErrClosed} {
		for _, err := range []error{fmt.Errorf("private declaration: %w", cause), errors.Join(cause, &provider.StreamError{Message: "private declaration"})} {
			if got := private.transportDiagnostic(err); !errors.Is(got, cause) || strings.Contains(got.Error(), "private declaration") {
				t.Errorf("lost cancellation or echoed upstream detail: %v", got)
			}
		}
	}
}
