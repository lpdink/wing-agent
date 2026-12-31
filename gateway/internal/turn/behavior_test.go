package turn

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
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

func questionCall(id string) conversation.Block {
	return conversation.Block{Type: conversation.BlockToolUse, ID: id, Name: "AskUserQuestion",
		Input: json.RawMessage(`{"questions":[{"header":"Pick","question":"What do you choose?","options":["yes","no"]}]}`)}
}

func TestToolBatchSteerAndDirectedAsk(t *testing.T) {
	snapshot, _ := fixtureTool(t, "AskUserQuestion")
	var modelCalls atomic.Int32
	outbound := make(chan []conversation.Message, 1)
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{Model: "fixture-model", Tools: snapshot, Steer: true}, nil
		},
		Generate: func(_ context.Context, _ string, call provider.Call, _ func(provider.Frame)) (provider.Result, error) {
			if modelCalls.Add(1) == 1 {
				return provider.Result{Final: true, Blocks: []conversation.Block{questionCall("call-first"), questionCall("call-last")}}, nil
			}
			outbound <- call.Messages
			return provider.Result{Final: true, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "done"}}}, nil
		},
	})
	ctx, s, events := localSession(t, runner.Run, nil)
	if err := s.Post(ctx, session.Input{RequestID: "start", Content: "begin"}); err != nil {
		t.Fatal(err)
	}
	var starts []string
	asks := 0
	for asks < 2 || len(starts) < 2 {
		select {
		case event := <-events:
			switch event.Type {
			case "tool_call":
				starts = append(starts, event.Data.(fields)["tool_call_id"].(string))
			case "ask":
				asks++
			}
		case <-ctx.Done():
			t.Fatalf("tool starts: %v, pending asks: %d (%v)", starts, asks, ctx.Err())
		}
	}
	if !reflect.DeepEqual(starts, []string{"call-first", "call-last"}) {
		t.Fatalf("tool starts did not follow model order: %v", starts)
	}
	for _, input := range []session.Input{
		{RequestID: "queued1", Content: "extra 1", OriginSessionID: "source"},
		{RequestID: "queued2", Content: "extra 2", OriginSessionID: "source"},
		{RequestID: "answer-last", Content: "Pick: yes", ToolCallID: "call-last"},
	} {
		if err := s.Post(ctx, input); err != nil {
			t.Fatal(err)
		}
	}
	settlement := awaitEvent(t, ctx, events, "ask_settled").Data.(session.Answer)
	if settlement.State != "answered" || settlement.Text == nil || *settlement.Text != "Pick: yes" || settlement.Question.ToolCallID != "call-last" {
		t.Fatalf("ask settlement: %+v", settlement)
	}
	last := awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
	if last["tool_call_id"] != "call-last" {
		t.Fatalf("result arrived out of completion order: %+v", last)
	}
	state, err := s.Snapshot(ctx)
	if err != nil || len(state.Messages) != 1 || len(state.Pending) != 2 || modelCalls.Load() != 1 {
		t.Fatalf("partially settled batch advanced history or model: %+v (%v)", state, err)
	}
	if err := s.Post(ctx, session.Input{RequestID: "answer-first", Content: "Pick: no", ToolCallID: "call-first"}); err != nil {
		t.Fatal(err)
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
	if len(messages) != 6 || messages[3].ToolCallID != "call-first" || !strings.Contains(messages[3].Text(), "no") ||
		messages[4].ToolCallID != "call-last" || !strings.Contains(messages[4].Text(), "yes") ||
		messages[5].UUID != commit.Message.UUID || messages[5].Text() != "extra 1\nextra 2" {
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
	snapshot, _ := fixtureTool(t, "AskUserQuestion")
	var rounds int
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{Model: "fixture-model", Tools: snapshot, Steer: true}, nil
		},
		Generate: func(_ context.Context, _ string, call provider.Call, _ func(provider.Frame)) (provider.Result, error) {
			rounds++
			if rounds == 1 {
				return provider.Result{Final: true, Blocks: []conversation.Block{
					questionCall("slow-id"), questionCall("fast-id"),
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
	for range 2 {
		awaitEvent(t, ctx, events, "ask")
	}
	if err := s.Post(ctx, session.Input{RequestID: "r-fast", Content: "completed", ToolCallID: "fast-id"}); err != nil {
		t.Fatal(err)
	}
	live := awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
	if live["tool_call_id"] != "fast-id" || !strings.Contains(live["tool_result"].(string), "completed") {
		t.Fatalf("unexpected result: %+v", live)
	}
	if err := s.Interrupt(ctx); err != nil {
		t.Fatal(err)
	}
	live = awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
	if live["tool_call_id"] != "slow-id" || live["tool_success"] != false || live["duration_ms"] != nil {
		t.Fatalf("unexpected synthetic result: %+v", live)
	}
	stats := awaitEvent(t, ctx, events, "context_stats")
	if stats.RequestID != "r1" {
		t.Fatalf("tool batch statistics lost turn correlation: %+v", stats)
	}
	awaitEvent(t, ctx, events, "interrupted")
	if err := s.Post(ctx, session.Input{RequestID: "r-late", Content: "late", ToolCallID: "slow-id"}); !errors.Is(err, session.ErrInactiveAsk) {
		t.Fatalf("interrupted invocation accepted a late result: %v", err)
	}
	state, err := s.Snapshot(ctx)
	if err != nil || len(state.Messages) != 4 || state.Messages[2].ToolCallID != "slow-id" || !strings.Contains(state.Messages[3].Text(), "completed") {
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

func TestEmptyGenerationExhaustsItsOwnRetryBudget(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, "data: [DONE]\n\n")
	}))
	defer upstream.Close()
	pool, err := provider.NewPool([]provider.Config{{Name: "fixture", BaseURL: upstream.URL}})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	var prepared atomic.Int32
	var retries []provider.Retry
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{Provider: "fixture", Model: "wire-model", GenerationRetry: &RetryPolicy{MaxRetries: 2}}, nil
		},
		Generate: pool.Generate,
		BeforeModel: func(context.Context, *session.Turn) error {
			prepared.Add(1)
			return nil
		},
		ObserveRetry: func(_ context.Context, retry provider.Retry) { retries = append(retries, retry) },
	})
	ctx, s, events := localSession(t, runner.Run, nil)
	if err := s.Post(ctx, session.Input{RequestID: "empty", Content: "finish"}); err != nil {
		t.Fatal(err)
	}
	for attempt := 1; attempt <= 2; attempt++ {
		notice := awaitEvent(t, ctx, events, "notice").Data.(fields)
		if notice["attempt"] != attempt || notice["max_attempts"] != 2 {
			t.Fatalf("wrong retry notice: %+v", notice)
		}
	}
	result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
	state, err := s.Snapshot(ctx)
	if err != nil || result.Subtype != "error_during_execution" || !errors.Is(result.Err, errEmpty) ||
		prepared.Load() != 3 || len(retries) != 3 || len(state.Messages) != 1 {
		t.Fatalf("wrong retry exhaustion: %+v / %+v / %+v (%v)", result, retries, state, err)
	}
	for index, retry := range retries {
		if retry.Stage != "generation" || retry.Attempt != index+1 || retry.Exhausted != (index == 2) {
			t.Errorf("unexpected retry observation: %+v", retry)
		}
	}
}

func TestTransportRetriesDoNotConsumeGenerationBudget(t *testing.T) {
	for _, recover := range []bool{true, false} {
		t.Run(fmt.Sprintf("recover_%t", recover), func(t *testing.T) {
			var requests atomic.Int32
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				if requests.Add(1) == 1 || !recover {
					http.Error(w, "upstream busy", http.StatusServiceUnavailable)
					return
				}
				w.Header().Set("Content-Type", "text/event-stream")
				fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"retained"},"finish_reason":"length"}]}`+"\n\n",
					`data: {"choices":[],"usage":{"prompt_tokens":18,"completion_tokens":2}}`+"\n\n", "data: [DONE]\n\n")
			}))
			defer upstream.Close()
			pool, err := provider.NewPool([]provider.Config{{Name: "fixture", BaseURL: upstream.URL, MaxRetries: 1}})
			if err != nil {
				t.Fatal(err)
			}
			defer pool.Close()
			var retries []provider.Retry
			runner := New(Dependencies{
				Resolve: func(context.Context, *session.Turn) (Binding, error) {
					return Binding{Provider: "fixture", Model: "wire-model", GenerationRetry: &RetryPolicy{}}, nil
				},
				Generate:     pool.Generate,
				ObserveRetry: func(_ context.Context, retry provider.Retry) { retries = append(retries, retry) },
				ObserveCache: func(context.Context, CacheCall) CacheAttribution {
					expected := int64(12)
					return CacheAttribution{Expected: &expected, Verdict: "hit"}
				},
			})
			ctx, s, events := localSession(t, runner.Run, nil)
			if err := s.Post(ctx, session.Input{RequestID: "transient", Content: "finish"}); err != nil {
				t.Fatal(err)
			}
			notice := awaitEvent(t, ctx, events, "notice").Data.(fields)
			if notice["attempt"] != 1 || !strings.HasPrefix(notice["message"].(string), "_generate") {
				t.Fatalf("expected a transport notice: %+v", notice)
			}
			if recover {
				live := awaitEvent(t, ctx, events, "llm_call_metrics").Data.(fields)
				assistant := awaitEvent(t, ctx, events, "assistant_turn").Data.(fields)
				if live["cache_expected_tokens"] != int64(12) || assistant["stop_reason"] != "max_tokens" {
					t.Fatalf("lost cache attribution or exact finish reason: %+v / %+v", live, assistant)
				}
			}
			result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
			if recover {
				if result.Err != nil || result.Rounds != 1 || len(retries) != 1 {
					t.Fatalf("unexpected recovered transport: %+v, retries %+v", result, retries)
				}
			} else if provider.ErrorClass(result.Err) != "http_5xx" || len(retries) != 2 || !retries[1].Exhausted {
				t.Fatalf("unexpected transport failure: %+v, retries %+v", result, retries)
			}
			if requests.Load() != 2 || retries[0].Stage != "transport" || retries[0].Exhausted {
				t.Fatalf("retry budget or stage: requests %d, retries %+v", requests.Load(), retries)
			}
		})
	}
}

func TestInterruptedGenerationBackoffDoesNotRetry(t *testing.T) {
	var attempts atomic.Int32
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{GenerationRetry: &RetryPolicy{MaxRetries: 1, MaxDelay: time.Minute}}, nil
		},
		Generate: func(context.Context, string, provider.Call, func(provider.Frame)) (provider.Result, error) {
			attempts.Add(1)
			return provider.Result{Final: true}, nil
		},
	})
	ctx, s, events := localSession(t, runner.Run, nil)
	if err := s.Post(ctx, session.Input{RequestID: "backoff", Content: "go"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "notice")
	if err := s.Interrupt(ctx); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "interrupted")
	state, err := s.Snapshot(ctx)
	if err != nil || attempts.Load() != 1 || state.Status != "idle" || len(state.Messages) != 1 {
		t.Fatalf("interrupted retry advanced the conversation: %+v (%v)", state, err)
	}
}

func TestPinnedCallNameResolvesConfiguredIdentity(t *testing.T) {
	for _, known := range []bool{false, true} {
		b := Binding{Provider: "retry", Model: "next", IdentifyModel: func(provider, name string) (string, bool) {
			if provider != "retry" || name != "pinned" {
				t.Fatalf("wrong identity: %q/%q", provider, name)
			}
			if known {
				return "retry-id", true
			}
			return "", false
		}}
		b.Invocation.ModelID = "next-id"
		b.pinCallName("pinned")
		want := ""
		if known {
			want = "retry-id"
		}
		if b.Model != "pinned" || b.Invocation.Model != "pinned" || b.Invocation.ModelID != want {
			t.Fatalf("unexpected model %s/%s/%s", b.Model, b.Invocation.Model, b.Invocation.ModelID)
		}
	}
}
