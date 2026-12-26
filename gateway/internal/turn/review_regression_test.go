package turn

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

func TestCloseDoesNotCommitProviderBlocksReturnedAfterCancellation(t *testing.T) {
	started := make(chan struct{})
	var confirmed []conversation.Message
	journal := testJournal(func(messages []conversation.Message) error {
		confirmed = append(confirmed, messages...)
		return nil
	})
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) { return Binding{}, nil },
		Generate: func(ctx context.Context, _ string, _ provider.Call, emit func(provider.Frame)) (provider.Result, error) {
			close(started)
			<-ctx.Done()
			blocks := []conversation.Block{{Type: conversation.BlockText, Text: "late after close"},
				{Type: conversation.BlockToolUse, ID: "late", Name: "Read", Input: json.RawMessage(`{}`)}}
			emit(provider.Frame{Attempt: 1, Blocks: blocks})
			return provider.Result{Attempt: 1, Final: true, Blocks: blocks}, ctx.Err()
		},
	})
	ctx, s, _ := localSessionWithJournal(t, runner.Run, nil, journal)
	if err := s.Post(ctx, session.Input{RequestID: "r1", Content: "begin"}); err != nil {
		t.Fatal(err)
	}
	select {
	case <-started:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	if err := s.Close(ctx); err != nil {
		t.Fatal(err)
	}
	if len(confirmed) != 1 || confirmed[0].Role != conversation.RoleUser {
		t.Fatalf("late provider blocks entered the confirmed journal: %+v", confirmed)
	}
}

func TestTransportRetryNoticePreservesInterruptiblePartial(t *testing.T) {
	var requests atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		requests.Add(1)
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, `data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}`+"\n\n",
			`data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"before retry"}}`+"\n\n",
			`data: {"type":"error","error":{"type":"overloaded_error","message":"retry me"}}`+"\n\n")
	}))
	defer upstream.Close()
	pool, err := provider.NewPool([]provider.Config{{Name: "fixture", Protocol: provider.Anthropic, BaseURL: upstream.URL,
		MaxRetries: 1, MaxRetryDelay: time.Minute}})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	runner := New(Dependencies{
		Generate: pool.Generate,
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{Provider: "fixture", Model: "fixture"}, nil
		},
	})
	ctx, s, events := localSession(t, runner.Run, nil)
	if err := s.Post(ctx, session.Input{RequestID: "r1", Content: "begin"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "notice")
	var snapshot session.Snapshot
	if err := s.Attach(ctx, "late", true, func(state session.Snapshot) bool {
		snapshot = state
		return true
	}, func(...session.Event) bool { return true }); err != nil {
		t.Fatal(err)
	}
	if len(snapshot.Uncommitted) != 1 || snapshot.Uncommitted[0].Text != "before retry" {
		t.Fatalf("notice discarded the reconnect cut: %+v", snapshot.Uncommitted)
	}
	if err := s.Interrupt(ctx); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "interrupted")
	snapshot, err = s.Snapshot(ctx)
	if err != nil || requests.Load() != 1 || len(snapshot.Messages) != 2 || snapshot.Messages[1].Text() != "before retry" {
		t.Fatalf("interruption lost the accepted prefix: %+v (%v)", snapshot, err)
	}
}

func TestFailedTruncatedAppendRetainsBilledUsage(t *testing.T) {
	for _, appendErr := range []error{errors.New("journal unavailable"), session.ErrUncertainHistory} {
		t.Run(appendErr.Error(), func(t *testing.T) {
			journal := testJournal(func(messages []conversation.Message) error {
				if messages[0].Role == conversation.RoleAssistant {
					return appendErr
				}
				return nil
			})
			runner := New(Dependencies{
				Resolve: func(context.Context, *session.Turn) (Binding, error) { return Binding{}, nil },
				Generate: func(context.Context, string, provider.Call, func(provider.Frame)) (provider.Result, error) {
					return provider.Result{Final: true, Unfinished: 1, Usage: &conversation.Usage{PromptTokens: 10, CompletionTokens: 5},
						Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "could not save"}}}, nil
				},
			})
			ctx, s, events := localSessionWithJournal(t, runner.Run, nil, journal)
			if err := s.Post(ctx, session.Input{RequestID: "r1", Content: "begin"}); err != nil {
				t.Fatal(err)
			}
			done := awaitEvent(t, ctx, events, "done").Data.(session.Result)
			if !errors.Is(done.Err, appendErr) || done.Rounds != 0 || done.Usage.PromptTokenCount() != "10" || done.Usage.CompletionTokenCount() != "5" {
				t.Fatalf("billing or write failure lost: %+v", done)
			}
		})
	}
}

func TestToolRoundUsageCanExceedInt64(t *testing.T) {
	var attempts int
	var observed bool
	read, _ := fixtureTool(t, "Read")
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) { return Binding{Tools: read}, nil },
		Generate: func(_ context.Context, _ string, _ provider.Call, emit func(provider.Frame)) (provider.Result, error) {
			attempts++
			blocks := []conversation.Block{{Type: conversation.BlockText, Text: "finished"}}
			if attempts == 1 {
				blocks = []conversation.Block{{Type: conversation.BlockToolUse, ID: "first", Name: "Read", Input: json.RawMessage(`{}`)}}
			}
			usage := new(conversation.Usage)
			usage.SetTokenCounts("5000000000000000000", "7", "0")
			emit(provider.Frame{Attempt: 1, Blocks: blocks, Usage: usage, CacheSegments: []provider.CacheSegment{{Label: "system:wire"}}})
			return provider.Result{Attempt: 1, Final: true, Blocks: blocks, Usage: usage}, nil
		},
		ObserveCache: func(context.Context, CacheCall) CacheAttribution {
			observed = true
			return CacheAttribution{}
		},
	})
	ctx, s, events := localSession(t, runner.Run, nil)
	if err := s.Post(ctx, session.Input{RequestID: "r1", Content: "begin"}); err != nil {
		t.Fatal(err)
	}
	done := awaitEvent(t, ctx, events, "done").Data.(session.Result)
	if observed || done.Err != nil || done.Rounds != 2 || done.Usage.PromptTokenCount() != "10000000000000000000" ||
		done.Usage.PromptTokens != 0 || done.Usage.CompletionTokenCount() != "14" {
		t.Fatalf("wrong exact turn total: %+v", done)
	}
}
