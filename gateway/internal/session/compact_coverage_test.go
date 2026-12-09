package session

import (
	"context"
	"errors"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func coverageCompactionConfig(t *testing.T) func() *settings.Config {
	t.Helper()
	cfg, issues := settings.Validate(map[string]any{
		"providers": []any{map[string]any{"name": "probe", "base_url": "http://127.0.0.1:9", "api_key": "test", "models": []any{
			map[string]any{"name": "compact-model", "context_window_tokens": 96, "keep_recent_tokens": 64},
		}}},
		"agents": []any{map[string]any{"name": "probe-agent", "model": "compact-model", "tools": []any{}}},
	})
	if cfg == nil {
		t.Fatalf("invalid configuration: %v", issues)
	}
	return func() *settings.Config { return cfg }
}

func TestCoverageCompactionRefreshLeavesQueuedInputAddressable(t *testing.T) {
	ctx := testContext(t)
	store, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	preparing := make(chan struct{})
	commit := make(chan struct{})
	summaries := make(chan CompactRequest, 2)
	service := coverageService(t, ctx, Options{
		File: store, Config: coverageCompactionConfig(t),
		Run: func(runCtx context.Context, turn *Turn) Result {
			if turn.RequestID == "delta" {
				close(preparing)
				select {
				case <-commit:
				case <-runCtx.Done():
					return Result{Err: runCtx.Err()}
				}
			}
			if err := turn.CommitInput(runCtx); err != nil {
				return Result{Err: err}
			}
			if turn.RequestID == "original" {
				if err := turn.Commit(runCtx, []conversation.Message{{Role: conversation.RoleAssistant, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "seed answer with enough details to start a background compaction"}}}}); err != nil {
					return Result{Err: err}
				}
				if err := turn.PrepareContext(runCtx); err != nil {
					return Result{Err: err}
				}
				// Model the successful main response headers that authorize the summary.
				return Result{Err: turn.StartPreparedCompaction(runCtx)}
			}
			return Result{Text: turn.RequestID}
		},
		Summarize: func(_ context.Context, req CompactRequest) (Summary, error) {
			summaries <- req
			return Summary{Text: "<summary>retained seed facts</summary>", Usage: conversation.Usage{PromptTokens: 40, CompletionTokens: 12}}, nil
		},
	})
	id := "compaction"
	if _, err := service.Create(ctx, CreateOptions{ID: &id}); err != nil {
		t.Fatal(err)
	}
	_, events := coverageSubscription(t, ctx, service, id, "pre-compaction")
	if err := service.Post(ctx, id, Input{RequestID: "original", Content: "seed request with enough context to trigger a background summary"}); err != nil {
		t.Fatal(err)
	}
	coverageEvent(t, ctx, events, "done", "error")
	if req := coverageReceive(t, ctx, summaries); req.Mode != "auto" || req.RequestID != "original" || req.SessionID != id {
		t.Fatalf("background summary request: %+v", req)
	}
	log, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	defer log.Seal()
	ticker := time.NewTicker(time.Millisecond)
	defer ticker.Stop()
	for {
		pending, err := log.ReadAux(conversation.PendingCompactKey)
		if err != nil {
			t.Fatal(err)
		}
		if len(pending) > 0 {
			break
		}
		coverageReceive(t, ctx, ticker.C)
	}
	text := strings.Repeat("new material to cross the compaction threshold; ", 8)
	if err := service.Post(ctx, id, Input{RequestID: "delta", Content: text}); err != nil {
		t.Fatal(err)
	}
	coverageReceive(t, ctx, preparing)
	if err := service.Post(ctx, id, Input{RequestID: "queued", Content: "still queued"}); err != nil {
		t.Fatal(err)
	}
	close(commit)
	fresh := coverageEvent(t, ctx, events, "session_history_refreshed", "sync_session", "error").Data.(Snapshot)
	if len(fresh.Messages) != 2 || !strings.Contains(fresh.Messages[0].Text(), "retained seed facts") || fresh.Messages[1].Text() != text ||
		len(fresh.Pending) != 1 || fresh.Pending[0].RequestID != "queued" || fresh.Pending[0].Content != "still queued" {
		t.Fatalf("refresh after replacing chain: %+v", fresh)
	}
	if done := coverageEvent(t, ctx, events, "done", "sync_session", "error"); done.RequestID != "delta" {
		t.Fatalf("unexpected first completion: %+v", done)
	}
	accepted := coverageEvent(t, ctx, events, "user_message_accepted", "sync_session", "error").Data.(Input)
	if accepted.RequestID != "queued" {
		t.Fatalf("queued input lost its request ID: %+v", accepted)
	}
	if done := coverageEvent(t, ctx, events, "done", "sync_session", "error"); done.RequestID != "queued" || done.Data.(Result).Text != "queued" {
		t.Fatalf("unexpected queued completion: %+v", done)
	}
	if pending, err := log.ReadAux(conversation.PendingCompactKey); err != nil || len(pending) != 0 {
		t.Fatalf("committed compaction left pending state: %s, %v", pending, err)
	}
}

func TestCoverageManualCompactionGuardsAndCancellation(t *testing.T) {
	ctx := testContext(t)
	entered := make(chan CompactRequest, 1)
	service := coverageService(t, ctx, Options{
		Config: coverageCompactionConfig(t),
		Run:    func(ctx context.Context, turn *Turn) Result { return Result{Err: turn.CommitInput(ctx)} },
		Summarize: func(ctx context.Context, req CompactRequest) (Summary, error) {
			if req.Instruction == "invalid summary" {
				return Summary{Text: "missing summary tags"}, nil
			}
			entered <- req
			<-ctx.Done()
			return Summary{}, ctx.Err()
		},
	})
	id := "manual-compaction"
	if _, err := service.Create(ctx, CreateOptions{ID: &id}); err != nil {
		t.Fatal(err)
	}
	_, events := coverageSubscription(t, ctx, service, id, "listener")
	if err := service.Post(ctx, id, Input{RequestID: "seed", Content: "keep this message"}); err != nil {
		t.Fatal(err)
	}
	coverageEvent(t, ctx, events, "done", "error")
	before, err := service.Get(ctx, id)
	if err != nil || len(before.Messages) != 1 {
		t.Fatalf("seed history: %+v, %v", before.Messages, err)
	}
	result := make(chan error, 1)
	go func() {
		_, err := service.Compact(ctx, id, "retain exact identifiers")
		result <- err
	}()
	if req := coverageReceive(t, ctx, entered); req.Mode != "manual" || req.Instruction != "retain exact identifiers" {
		t.Fatalf("manual summary request: %+v", req)
	}
	if _, err := service.Compact(ctx, id, "already busy"); !errors.Is(err, ErrBusy) || !strings.Contains(err.Error(), "already in progress") {
		t.Fatalf("concurrent compaction: %v", err)
	}
	if _, err := service.Release(ctx, id); !errors.Is(err, ErrBusy) || !strings.Contains(err.Error(), "compacting") {
		t.Fatalf("release during compaction: %v", err)
	}
	if _, err := service.Rewind(ctx, id, "current"); !errors.Is(err, ErrBusy) {
		t.Fatalf("rewind during compaction: %v", err)
	}
	if err := service.Post(ctx, id, Input{RequestID: "queued", Content: "discard during interrupt"}); err != nil {
		t.Fatal(err)
	}
	if err := service.Interrupt(ctx, id); err != nil {
		t.Fatal(err)
	}
	if ids := coverageEvent(t, ctx, events, "interrupted", "user_message_committed").Data.([]string); !slices.Equal(ids, []string{"queued"}) {
		t.Fatalf("interrupt receipt for queued input: %+v", ids)
	}
	if err := coverageReceive(t, ctx, result); !errors.Is(err, ErrBusy) || !strings.Contains(err.Error(), "compaction interrupted") {
		t.Fatalf("compaction result after interrupt: %v", err)
	}
	if _, err := service.Compact(ctx, id, "invalid summary"); !errors.Is(err, ErrInvalidInput) || !strings.Contains(err.Error(), "extract summary") {
		t.Fatalf("invalid summary result: %v", err)
	}
	after, err := service.Get(ctx, id)
	if err != nil || len(after.Messages) != 1 || after.Messages[0].UUID != before.Messages[0].UUID || len(after.Pending) != 0 {
		t.Fatalf("failed compaction changed confirmed history: %+v, %v", after, err)
	}
}
