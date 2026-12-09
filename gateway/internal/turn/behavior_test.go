package turn

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func TestTruncatedGenerationRetriesWithConfirmedTextAndFreshBinding(t *testing.T) {
	var attempts atomic.Int32
	var continued atomic.Bool
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		if attempts.Add(1) == 1 {
			if req.Header.Get("Authorization") != "Bearer initial" {
				t.Error("initial model request used the wrong provider binding")
			}
			fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"continue this","tool_calls":[{"index":0,"function":{"name":"Read","arguments":"{"}}]},"finish_reason":"length"}]}`+"\n\n",
				`data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}`+"\n\n", "data: [DONE]\n\n")
			return
		}
		var body struct {
			Model    string
			Messages []map[string]any
		}
		if err := json.NewDecoder(req.Body).Decode(&body); err != nil {
			t.Error(err)
			return
		}
		last := body.Messages[len(body.Messages)-1]
		continued.Store(req.Header.Get("Authorization") == "Bearer fresh" && body.Model == "fixed-model" &&
			last["role"] == "assistant" && last["tool_calls"] == nil && last["content"] == "continue this")
		fixtureSSE(w, provider.OpenAI, false)
	}))
	defer upstream.Close()
	disabled := false
	pool, err := provider.NewPool([]provider.Config{
		{Name: "initial", BaseURL: upstream.URL, APIKey: "initial", ExplicitCacheMode: &disabled},
		{Name: "fresh", BaseURL: upstream.URL, APIKey: "fresh", ExplicitCacheMode: &disabled},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	observed := make(chan CacheCall, 2)
	runner := New(Dependencies{Generate: pool.Generate,
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			binding := Binding{Model: "fixed-model", Provider: "initial", GenerationRetry: &RetryPolicy{MaxRetries: 1}}
			if attempts.Load() > 0 {
				binding.Provider, binding.Model = "fresh", "next-round-model"
			}
			return binding, nil
		},
		ObserveCache: func(_ context.Context, call CacheCall) CacheAttribution {
			observed <- call
			return CacheAttribution{Verdict: "cold"}
		},
	})
	ctx, s, events := localSession(t, runner.Run, nil)
	if err := s.Post(ctx, session.Input{RequestID: "retry", Content: "test retry"}); err != nil {
		t.Fatal(err)
	}
	first := awaitEvent(t, ctx, events, "llm_call_metrics").Data.(fields)
	if first["cache_verdict"] != "cold" || first["provider"] != "initial" {
		t.Fatalf("initial metrics: %+v", first)
	}
	awaitEvent(t, ctx, events, "notice")
	result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
	state, err := s.Snapshot(ctx)
	if err != nil || result.Err != nil || result.Text != "done" || result.Rounds != 1 || result.Usage.CompletionTokens != 7 ||
		!continued.Load() || attempts.Load() != 2 || len(state.Messages) != 3 || len(observed) != 2 {
		t.Fatalf("turn result %+v, history %+v, attempts %d, observations %d (%v)", result, state, attempts.Load(), len(observed), err)
	}
	for _, name := range []string{"initial", "fresh"} {
		call := <-observed
		if call.Purpose != "main" || call.Model != "fixed-model" || call.Provider != name || call.SessionID != "turn-fixture" || len(call.Segments) == 0 {
			t.Errorf("invalid cache observation: %+v", call)
		}
	}
}

type requestQueue chan tools.RemoteRequest

func (q requestQueue) SendToolCall(ctx context.Context, request tools.RemoteRequest) error {
	select {
	case q <- request:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func TestToolBatchSteerAndDirectedAsk(t *testing.T) {
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	requests := make(requestQueue, 2)
	remote := tools.NewRemote(registry, nil)
	host, err := remote.Attach("fixture", requests)
	if err != nil {
		t.Fatal(err)
	}
	defer remote.Drop(host, "test cleanup")
	refs, err := remote.RegisterBatch("fixture", []tools.Spec{{Name: "first"}, {Name: "last"}})
	if err != nil {
		t.Fatal(err)
	}
	bindings, _ := registry.ResolveRefs(append(refs, "AskUserQuestion"))
	snapshot, err := tools.Bind(bindings)
	if err != nil {
		t.Fatal(err)
	}
	var modelCalls atomic.Int32
	outbound := make(chan []conversation.Message, 1)
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{Model: "fixture-model", Tools: snapshot, Steer: true}, nil
		},
		Generate: func(_ context.Context, _ string, call provider.Call, _ func(provider.Frame)) (provider.Result, error) {
			if modelCalls.Add(1) == 1 {
				return provider.Result{Final: true, Blocks: []conversation.Block{
					{Type: conversation.BlockToolUse, ID: "call-first", Name: "first", Input: json.RawMessage(`{}`)},
					{Type: conversation.BlockToolUse, ID: "call-ask", Name: "AskUserQuestion", Input: json.RawMessage(`{"questions":[{"header":"Pick","question":"What do you choose?","options":["yes","no"]}]}`)},
					{Type: conversation.BlockToolUse, ID: "call-last", Name: "last", Input: json.RawMessage(`{}`)},
				}}, nil
			}
			outbound <- call.Messages
			return provider.Result{Final: true, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "done"}}}, nil
		},
	})
	ctx, s, events := localSession(t, runner.Run, nil)
	if err := s.Post(ctx, session.Input{RequestID: "start", Content: "begin"}); err != nil {
		t.Fatal(err)
	}
	ask := awaitEvent(t, ctx, events, "ask").Data.(session.Question)
	ids := make(map[string]string)
	for range 2 {
		select {
		case call := <-requests:
			ids[call.Name] = call.CallID
		case <-ctx.Done():
			t.Fatal(ctx.Err())
		}
	}
	for _, input := range []session.Input{
		{RequestID: "queued1", Content: "extra 1", OriginSessionID: "source"},
		{RequestID: "queued2", Content: "extra 2", OriginSessionID: "source"},
		{RequestID: "answer", Content: "Pick: yes", ToolCallID: ask.ToolCallID},
	} {
		if err := s.Post(ctx, input); err != nil {
			t.Fatal(err)
		}
	}
	settlement := awaitEvent(t, ctx, events, "ask_settled").Data.(session.Answer)
	if settlement.State != "answered" || settlement.Text == nil || *settlement.Text != "Pick: yes" {
		t.Fatalf("ask settlement: %+v", settlement)
	}
	if !remote.Resolve(host, ids["last"], "last result", false) {
		t.Fatal("last call was not pending")
	}
	for {
		result := awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
		if result["tool_call_id"] == "call-last" {
			break
		}
	}
	state, err := s.Snapshot(ctx)
	if err != nil || len(state.Messages) != 1 || len(state.Pending) != 2 || modelCalls.Load() != 1 {
		t.Fatalf("partially settled batch advanced history or model: %+v (%v)", state, err)
	}
	if !remote.Resolve(host, ids["first"], "first result", false) {
		t.Fatal("first call was not pending")
	}
	commit := awaitEvent(t, ctx, events, "user_message_committed").Data.(session.InputCommit)
	if !reflect.DeepEqual(commit.RequestIDs, []string{"queued1", "queued2"}) || commit.Message.OriginSessionID != "source" {
		t.Fatalf("steer commit: %+v", commit)
	}
	result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
	if result.Err != nil || result.Rounds != 2 || result.Text != "done" || len(outbound) != 1 {
		t.Fatalf("turn did not settle: %+v", result)
	}
	messages := <-outbound
	if len(messages) != 7 || messages[3].ToolCallID != "call-first" || messages[4].ToolCallID != "call-ask" ||
		!strings.Contains(messages[4].Text(), "yes") || messages[5].ToolCallID != "call-last" || messages[6].UUID != commit.Message.UUID ||
		messages[6].Text() != "extra 1\nextra 2" {
		t.Fatalf("follow-up model received incorrect tool/steer order: %+v", messages)
	}
}

func TestZeroTurnBudgetCommitsInputWithoutCallingProvider(t *testing.T) {
	limit := 0
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) { return Binding{MaxTurns: &limit}, nil },
		Generate: func(context.Context, string, provider.Call, func(provider.Frame)) (provider.Result, error) {
			t.Error("provider called with zero turns")
			return provider.Result{}, nil
		},
	})
	ctx, s, events := localSession(t, runner.Run, nil)
	if err := s.Post(ctx, session.Input{RequestID: "limit", Content: "record me"}); err != nil {
		t.Fatal(err)
	}
	result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
	state, err := s.Snapshot(ctx)
	if err != nil || result.Subtype != "error_max_turns" || result.Rounds != 0 || len(state.Messages) != 1 || state.Messages[0].Text() != "record me" {
		t.Fatalf("unexpected max-turn result %+v and history %+v (%v)", result, state, err)
	}
}

func TestToolInterruptKeepsCompletedResultAndRejectsLateReply(t *testing.T) {
	registry := tools.NewRegistry()
	requests := make(requestQueue, 2)
	remote := tools.NewRemote(registry, nil)
	host, err := remote.Attach("fixture", requests)
	if err != nil {
		t.Fatal(err)
	}
	defer remote.Drop(host, "test cleanup")
	refs, err := remote.RegisterBatch("fixture", []tools.Spec{{Name: "slow"}, {Name: "fast"}})
	if err != nil {
		t.Fatal(err)
	}
	bindings, _ := registry.ResolveRefs(refs)
	snapshot, err := tools.Bind(bindings)
	if err != nil {
		t.Fatal(err)
	}
	var rounds int
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{Model: "fixture-model", Tools: snapshot, Steer: true}, nil
		},
		Generate: func(_ context.Context, _ string, call provider.Call, _ func(provider.Frame)) (provider.Result, error) {
			rounds++
			if rounds == 1 {
				return provider.Result{Final: true, Blocks: []conversation.Block{
					{Type: conversation.BlockToolUse, ID: "slow-id", Name: "slow", Input: json.RawMessage(`{}`)},
					{Type: conversation.BlockToolUse, ID: "fast-id", Name: "fast", Input: json.RawMessage(`{}`)},
				}}, nil
			}
			if len(call.Messages) != 6 || call.Messages[3].ToolCallID != "slow-id" || call.Messages[4].ToolCallID != "fast-id" {
				t.Errorf("follow-up window lost ordered tool pair: %+v", call.Messages)
			}
			return provider.Result{Final: true, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "recovered"}}}, nil
		},
	})
	ctx, s, events := localSession(t, runner.Run, nil)
	if err := s.Post(ctx, session.Input{RequestID: "r1", Content: "begin"}); err != nil {
		t.Fatal(err)
	}
	ids := make(map[string]string)
	for range 2 {
		select {
		case call := <-requests:
			ids[call.Name] = call.CallID
		case <-ctx.Done():
			t.Fatal(ctx.Err())
		}
	}
	if !remote.Resolve(host, ids["fast"], "completed", false) {
		t.Fatal("fast call was not pending")
	}
	live := awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
	if live["tool_call_id"] != "fast-id" || live["tool_result"] != "completed" {
		t.Fatalf("unexpected result: %+v", live)
	}
	if err := s.Interrupt(ctx); err != nil {
		t.Fatal(err)
	}
	live = awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
	if live["tool_call_id"] != "slow-id" || live["tool_success"] != false || live["duration_ms"] != nil {
		t.Fatalf("unexpected synthetic result: %+v", live)
	}
	awaitEvent(t, ctx, events, "interrupted")
	if remote.Resolve(host, ids["slow"], "late", false) {
		t.Fatal("interrupted invocation accepted a late result")
	}
	state, err := s.Snapshot(ctx)
	if err != nil || len(state.Messages) != 4 || state.Messages[2].ToolCallID != "slow-id" || state.Messages[3].Text() != "completed" {
		t.Fatalf("invalid canceled tool batch: %+v (%v)", state, err)
	}
	if err := s.Post(ctx, session.Input{RequestID: "r2", Content: "next"}); err != nil {
		t.Fatal(err)
	}
	result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
	if result.Err != nil || result.Rounds != 1 || result.Text != "recovered" {
		t.Fatalf("follow-up turn failed: %+v", result)
	}
}
