package session

import (
	"context"
	"errors"
	"slices"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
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
