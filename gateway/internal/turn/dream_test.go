package turn

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

func TestMainCallCommitRequiresFinalAttemptConfirmation(t *testing.T) {
	var requests atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		var delta string
		switch requests.Add(1) {
		case 1:
			delta = `{"choices":[{"delta":{"content":"partial"},"finish_reason":"stop"}]}` + "\n\ndata: " + `{"error":{"message":"retry"}}`
		case 2:
			delta = `{"choices":[{"delta":{"content":"missing stop"}}]}`
		case 3:
			delta = `{"choices":[{"delta":{"content":"legacy","function_call":{"name":"hidden"}},"finish_reason":"stop"}]}`
		case 4:
			delta = `{"choices":[{"delta":{"content":"confirmed"},"finish_reason":"stop"}]}`
		}
		fmt.Fprint(w, "data: ", delta, "\n\ndata: [DONE]\n\n")
	}))
	defer upstream.Close()
	pool, err := provider.NewPool([]provider.Config{{Name: "fixture", BaseURL: upstream.URL, MaxRetries: 1}})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	var committed atomic.Int32
	runner := New(Dependencies{
		Generate: pool.Generate,
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{Provider: "fixture", Model: "fixture"}, nil
		},
		MainCallCommitted: func(ctx context.Context, active *session.Turn) {
			history, err := active.History(ctx)
			if err != nil || len(history) == 0 || history[len(history)-1].Text() != "confirmed" {
				t.Errorf("confirmation before the assistant append: %+v (%v)", history, err)
			}
			committed.Add(1)
		},
	})
	ctx, owner, events := localSession(t, runner.Run, nil)
	for i, text := range []string{"missing stop", "legacy", "confirmed"} {
		if err := owner.Post(ctx, session.Input{RequestID: fmt.Sprint(i), Content: "begin"}); err != nil {
			t.Fatal(err)
		}
		result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
		if result.Err != nil || result.Text != text {
			t.Fatalf("wrong turn result: %+v", result)
		}
	}
	if requests.Load() != 4 || committed.Load() != 1 {
		t.Fatalf("requests=%d qualified commits=%d", requests.Load(), committed.Load())
	}
}

func TestDreamAsideDetectsToolAttemptsLostOnTransportRetry(t *testing.T) {
	var requests atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		if requests.Add(1) == 1 {
			fmt.Fprint(w, `data: {"choices":[{"delta":{"function_call":{"name":"hidden"}}}]}`+"\n\n",
				`data: {"error":{"message":"retry"}}`+"\n\n")
			return
		}
		fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"[]"},"finish_reason":"stop"}]}`+"\n\ndata: [DONE]\n\n")
	}))
	defer upstream.Close()
	pool, err := provider.NewPool([]provider.Config{{Name: "fixture", BaseURL: upstream.URL, MaxRetries: 1}})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	runner := New(Dependencies{Generate: pool.Generate})
	request := session.AsideRequest{Purpose: "dream", Tail: conversation.Message{Role: conversation.RoleUser}}
	result, err := runner.Aside(t.Context(), request, Binding{Provider: "fixture", Model: "fixture"}, nil)
	if err != nil || result.Content != "[]" || !result.ToolAttempted || len(result.ToolsIgnored) != 0 || requests.Load() != 2 {
		t.Fatalf("Dream result %+v, requests=%d error=%v", result, requests.Load(), err)
	}
}
