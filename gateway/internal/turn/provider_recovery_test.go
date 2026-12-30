package turn

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func TestAsideDiscardsTruncatedAnswerAndAttributesOnlyCompletedCall(t *testing.T) {
	t.Setenv("no_proxy", "*")
	var requests atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		if requests.Add(1) == 1 {
			fmt.Fprint(w, `data: {"type":"message_start","message":{"usage":{"input_tokens":99}}}`+"\n\n",
				`data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}`+"\n\n",
				`data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"cut"}}`+"\n\n")
			return
		}
		for _, event := range []string{
			`{"type":"message_start","message":{"usage":{"input_tokens":10}}}`,
			`{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}`,
			`{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}`,
			`{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signature"}}`,
			`{"type":"content_block_stop","index":0}`,
			`{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}`,
			`{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"reading"}}`,
			`{"type":"content_block_stop","index":1}`,
			`{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"read-1","name":"Read","input":{}}}`,
			`{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"note.txt\"}"}}`,
			`{"type":"content_block_stop","index":2}`,
			`{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}`,
			`{"type":"message_stop"}`,
		} {
			fmt.Fprintf(w, "data: %s\n\n", event)
		}
	}))
	defer upstream.Close()
	pool, err := provider.NewPool([]provider.Config{{Name: "fixture", Protocol: provider.Anthropic, BaseURL: upstream.URL}})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	var ledger []CacheCall
	runner := New(Dependencies{Generate: pool.Generate, ObserveCache: func(_ context.Context, call CacheCall) CacheAttribution {
		ledger = append(ledger, call)
		return CacheAttribution{Verdict: "cold"}
	}})
	binding := Binding{Model: "test", Provider: "fixture"}
	request := session.AsideRequest{SessionID: "s", Purpose: "check", Tail: conversation.Message{Role: conversation.RoleUser, Content: new("question")}}
	var deltas []string
	onDelta := func(kind, text string) { deltas = append(deltas, kind+":"+text) }
	partial, err := runner.Aside(t.Context(), request, binding, onDelta)
	if !errors.Is(err, errNoFinal) || partial.Content != "" || len(ledger) != 0 || !reflect.DeepEqual(deltas, []string{"text:cut"}) {
		t.Fatalf("partial %+v, deltas %v, cache %v, err %v", partial, deltas, ledger, err)
	}
	deltas = nil
	answer, err := runner.Aside(t.Context(), request, binding, onDelta)
	if err != nil || answer.Content != "reading" || answer.Reasoning != "plan" ||
		!reflect.DeepEqual(deltas, []string{"reasoning:plan", "text:reading"}) ||
		!answer.ToolAttempted || !reflect.DeepEqual(answer.ToolsIgnored, []string{"Read"}) {
		t.Fatalf("answer %+v, deltas %v, err %v", answer, deltas, err)
	}
	if len(ledger) != 1 || ledger[0].Purpose != "aside:check" || ledger[0].SessionID != "s" ||
		ledger[0].Usage.PromptTokens != 10 || ledger[0].Usage.CompletionTokens != 2 ||
		answer.Usage.PromptTokens != 10 || answer.Usage.CompletionTokens != 2 || answer.CacheVerdict != "cold" {
		t.Fatalf("cache %+v, answer %+v", ledger, answer)
	}
}

func TestSummaryRejectsIncompleteResponseAndReportsProviderFailures(t *testing.T) {
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	failure := &provider.HTTPError{StatusCode: 403}
	var attempts int
	var retries []provider.Retry
	var failures []ModelFailure
	runner := New(Dependencies{
		LogFailure: func(_ context.Context, f ModelFailure) { failures = append(failures, f) },
		Generate: func(_ context.Context, _ string, _ provider.Call, emit func(provider.Frame)) (provider.Result, error) {
			attempts++
			switch attempts {
			case 1:
				emit(provider.Frame{Retry: &provider.Retry{Stage: "transport", Attempt: 1, Exhausted: true, Err: failure}})
				return provider.Result{}, failure
			case 2:
				return provider.Result{Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "<summary>unfinished</summary>"}}}, nil
			default:
				cancel()
				return provider.Result{}, context.Canceled
			}
		},
		ObserveRetry: func(_ context.Context, retry provider.Retry) { retries = append(retries, retry) },
	})
	failed, err := runner.Summarize(ctx, CompactRequest{})
	if !errors.Is(err, failure) || failed.Generation != "provider_error" ||
		len(retries) != 1 || !retries[0].Exhausted || retries[0].Err != failure {
		t.Fatalf("failure %+v retries %+v err %v", failed, retries, err)
	}
	partial, err := runner.Summarize(ctx, CompactRequest{})
	if !errors.Is(err, session.ErrInvalidInput) || partial.Text != "" || partial.Generation != "no_response" {
		t.Fatalf("partial summary %+v err %v", partial, err)
	}
	stopped, err := runner.Summarize(ctx, CompactRequest{})
	if !errors.Is(err, context.Canceled) || stopped.Generation != "cancelled" || len(retries) != 1 {
		t.Fatalf("cancelled summary %+v retries %+v err %v", stopped, retries, err)
	}
	if len(failures) != 2 || failures[0].Stage != "transport" || failures[0].Err != failure || failures[1].Stage != "generation" {
		t.Fatalf("duplicate, missing or cancelled summary diagnostics: %+v", failures)
	}
}

func TestSummaryDeadlineDiscardsLateTransportStatus(t *testing.T) {
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Millisecond)
	defer cancel()
	var failures []ModelFailure
	runner := New(Dependencies{
		Generate: func(ctx context.Context, _ string, _ provider.Call, _ func(provider.Frame)) (provider.Result, error) {
			<-ctx.Done()
			return provider.Result{Attempt: 2}, &provider.HTTPError{StatusCode: 503}
		},
		LogFailure: func(_ context.Context, f ModelFailure) { failures = append(failures, f) },
	})
	result, err := runner.Summarize(ctx, CompactRequest{})
	if err != context.DeadlineExceeded || result.Generation != "cancelled" || len(failures) != 1 ||
		failures[0].Err != context.DeadlineExceeded || failures[0].Attempt != 2 || failures[0].Retrying {
		t.Fatalf("result=%+v err=%v failures=%+v", result, err, failures)
	}
}

type failingDiffStore struct {
	*storage.MemoryStore
	onDiff func(tools.Diff)
}

type failingDiffLog struct {
	storage.MessageLog
	onDiff func(tools.Diff)
}

func (store failingDiffStore) OpenLog(id string) (storage.MessageLog, error) {
	log, err := store.MemoryStore.OpenLog(id)
	return failingDiffLog{log, store.onDiff}, err
}

func (log failingDiffLog) AppendBatch(records []json.RawMessage) (storage.WriteResult, error) {
	for _, raw := range records {
		var record struct {
			Type string
			tools.Diff
		}
		if json.Unmarshal(raw, &record) == nil && record.Type == "diff_content" {
			log.onDiff(record.Diff)
			return storage.NotCommitted, errors.New("diff log unavailable")
		}
	}
	return log.MessageLog.AppendBatch(records)
}

func TestDiffPersistenceFailureWarnsWithoutRetryingSuccessfulWrite(t *testing.T) {
	workspace := t.TempDir()
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	const callID = "unsafe\nlabel"
	var rounds, receipts atomic.Int32
	var creationSeen atomic.Bool
	store := failingDiffStore{storage.NewMemory(), func(diff tools.Diff) {
		// A log retry repeats the creation diff. A second Write sees the existing file.
		if diff.CallID != callID || diff.Path != filepath.Join(workspace, "note") || diff.NewText != "saved" || diff.OldText != nil {
			t.Errorf("expected only the initial file creation, got %+v", diff)
			return
		}
		creationSeen.Store(true)
	}}
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{Model: "fixture", Invocation: tools.Invocation{CWD: workspace, Yolo: true}}, nil
		},
		Generate: func(_ context.Context, _ string, call provider.Call, _ func(provider.Frame)) (provider.Result, error) {
			if rounds.Add(1) == 1 {
				return provider.Result{Final: true, Blocks: []conversation.Block{{
					Type: conversation.BlockToolUse, ID: callID, Name: "Write",
					Input: json.RawMessage(`{"path":"note","content":"saved"}`),
				}}}, nil
			}
			last := call.Messages[len(call.Messages)-1]
			if last.ToolCallID != callID || last.ToolSuccess == nil || !*last.ToolSuccess {
				t.Errorf("successful write lost on replay: %+v", last)
			}
			return provider.Result{Final: true, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "done"}}}, nil
		},
	})
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	events := make(chan session.Event, 32)
	svc := session.NewService(ctx, session.Options{
		File: store, Tools: registry,
		Config: func() *settings.Config { return &settings.Config{} },
		Run:    runner.Run,
		OnEvent: func(event session.Event) {
			switch event.Type {
			case "diff_content":
				t.Error("unconfirmed diff published")
			case "tool_call_result":
				receipt := event.Data.(fields)
				if receipt["tool_call_id"] != callID || receipt["tool_success"] != true {
					t.Errorf("unexpected write receipt: %+v", receipt)
				}
				receipts.Add(1)
			case "notice", "done":
				select {
				case events <- event:
				default:
					t.Error("too many tool notifications")
				}
			}
		},
	})
	defer func() {
		if err := svc.Close(ctx); err != nil {
			t.Error(err)
		}
	}()
	snap, err := svc.Create(ctx, session.CreateOptions{Override: session.Override{Tools: &[]string{"Write"}}})
	if err != nil {
		t.Fatal(err)
	}
	if err := svc.Post(ctx, snap.ID, session.Input{RequestID: "write", Content: "save"}); err != nil {
		t.Fatal(err)
	}
	notice := awaitEvent(t, ctx, events, "notice").Data.(fields)
	message := notice["message"].(string)
	if notice["level"] != "warning" || !strings.Contains(message, "Write (#1)") ||
		!strings.Contains(message, "保存失败") || strings.Contains(message, callID) {
		t.Fatalf("warning %+v", notice)
	}
	awaitEvent(t, ctx, events, "done")
	if !creationSeen.Load() || receipts.Load() != 1 {
		t.Fatalf("creation diff seen=%t, tool receipts=%d", creationSeen.Load(), receipts.Load())
	}
	settled, err := svc.Get(ctx, snap.ID)
	if err != nil || len(settled.Messages) != 4 || settled.Messages[3].Text() != "done" {
		t.Fatalf("write round did not settle: %+v err=%v", settled.Messages, err)
	}
	data, err := os.ReadFile(filepath.Join(workspace, "note"))
	if err != nil || string(data) != "saved" || rounds.Load() != 2 {
		t.Fatalf("file=%q rounds=%d err=%v", data, rounds.Load(), err)
	}
}

func TestInterruptedToolReceiptWaitsForConfirmedAppend(t *testing.T) {
	journal := testJournal(func(batch []conversation.Message) error {
		if len(batch) == 0 {
			t.Error("empty journal batch")
			return session.ErrUncertainHistory
		}
		if batch[0].Role == conversation.RoleUser {
			return nil
		}
		if len(batch) != 2 || batch[1].ToolCallID != "closed" || batch[1].ToolSuccess == nil || *batch[1].ToolSuccess {
			t.Errorf("interrupted batch %+v", batch)
		}
		return session.ErrUncertainHistory
	})
	ready := make(chan struct{})
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) { return Binding{}, nil },
		Generate: func(ctx context.Context, _ string, _ provider.Call, emit func(provider.Frame)) (provider.Result, error) {
			emit(provider.Frame{Attempt: 1, Blocks: []conversation.Block{{
				Type: conversation.BlockToolUse, ID: "closed", Name: "Read", Input: json.RawMessage(`{}`),
			}}})
			close(ready)
			<-ctx.Done()
			return provider.Result{Attempt: 1}, ctx.Err()
		},
	})
	ctx, owner, events := localSessionWithJournal(t, runner.Run, nil, journal)
	if err := owner.Post(ctx, session.Input{RequestID: "r1", Content: "read"}); err != nil {
		t.Fatal(err)
	}
	select {
	case <-ready:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	if err := owner.Interrupt(ctx); err != nil {
		t.Fatal(err)
	}
	for {
		select {
		case e := <-events:
			switch e.Type {
			case "tool_call_result", "tool_result_turn":
				t.Fatalf("unconfirmed interruption receipt: %+v", e)
			case "session_history_refreshed":
				snapshot := e.Data.(session.Snapshot)
				if len(snapshot.Messages) != 1 || snapshot.Messages[0].Role != conversation.RoleUser || len(snapshot.Uncommitted) != 0 {
					t.Fatalf("unconfirmed batch in snapshot: %+v", snapshot)
				}
				return
			}
		case <-ctx.Done():
			t.Fatal("missing history refresh after uncertain append")
		}
	}
}

func TestGenerationRetryStopsWhenProjectionResetFails(t *testing.T) {
	resetErr := errors.New("could not clear live draft")
	var calls atomic.Int32
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{GenerationRetry: &RetryPolicy{MaxRetries: 1}}, nil
		},
		Generate: func(_ context.Context, _ string, call provider.Call, emit func(provider.Frame)) (provider.Result, error) {
			if calls.Add(1) == 1 {
				emit(provider.Frame{Attempt: 1, Text: "draft"})
				return provider.Result{Attempt: 1}, nil
			}
			for _, msg := range call.Messages {
				if msg.Role == conversation.RoleAssistant {
					t.Errorf("replayed unfinished generation: %+v", msg)
				}
			}
			return provider.Result{Final: true, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "fresh"}}}, nil
		},
		PublishStream: func(ctx context.Context, active *session.Turn, update StreamUpdate) error {
			if len(update.Events) == 0 {
				return resetErr
			}
			return active.EmitBlocks(ctx, update.Blocks, update.Events...)
		},
		ObserveRetry: func(context.Context, provider.Retry) { t.Error("retry scheduled after failed reset") },
	})
	ctx, owner, events := localSession(t, runner.Run, nil)
	if err := owner.Post(ctx, session.Input{RequestID: "r1", Content: "start"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "text")
	failed := awaitEvent(t, ctx, events, "done").Data.(session.Result)
	if !errors.Is(failed.Err, resetErr) || calls.Load() != 1 {
		t.Fatalf("failed reset: %+v, calls=%d", failed, calls.Load())
	}
	if err := owner.Post(ctx, session.Input{RequestID: "r2", Content: "continue"}); err != nil {
		t.Fatal(err)
	}
	result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
	if result.Err != nil || result.Text != "fresh" || calls.Load() != 2 {
		t.Fatalf("next turn: %+v, calls=%d", result, calls.Load())
	}
}
