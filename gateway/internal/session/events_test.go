package session

import (
	"context"
	"reflect"
	"sync"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestDeferredToolResultEventPublication(t *testing.T) {
	ctx := testContext(t)
	store := historyBarrierStore{storage.NewMemory(), `"role":"user"`, make(chan struct{}), make(chan struct{})}
	release := sync.OnceFunc(func() { close(store.release) })
	defer release()
	config := serviceConfig(t)
	started := make(chan *Turn, 1)
	observed := make(chan Event, 8)
	svc := NewService(ctx, Options{
		File: store, Config: func() *settings.Config { return config },
		Run: func(ctx context.Context, turn *Turn) Result {
			started <- turn
			return Result{Err: turn.CommitInput(ctx)}
		},
		OnEvent: func(e Event) {
			if e.Type == "tool_call_result" || e.Type == "llm_call_finished" {
				delete(e.Wire(), "tool_result")
				observed <- e
			}
		},
	})
	closeLifecycleService(t, svc)
	const id = "tool-publication"
	if _, err := svc.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
		t.Fatal(err)
	}
	watch := serviceWatcher(t, ctx, svc, id, "live")
	if err := svc.Post(ctx, id, Input{RequestID: "request", Content: "run"}); err != nil {
		t.Fatal(err)
	}
	turn := coverageReceive(t, ctx, started)
	waitForBarrier(t, ctx, store.entered, "input append did not start")
	nextEvent(t, ctx, watch, "delivered")
	nextEvent(t, ctx, watch, "user_message_queued")
	// A durable event behind the pending append defers the entire live suffix.
	if err := turn.PublishStream(ctx, nil, nil, Event{Type: "error", Data: "before"}); err != nil {
		t.Fatal(err)
	}
	emit := func(kind string, data any) {
		t.Helper()
		if err := turn.Emit(ctx, kind, data); err != nil {
			t.Fatal(err)
		}
	}
	emit("tool_execution_timing", map[string]any{"tool_call_id": "a", "timing": ToolTiming{Running: true}})
	if snap, err := svc.Get(ctx, id); err != nil || !snap.ToolTimings["a"].Running {
		t.Fatalf("running timing: %+v, %v", snap.ToolTimings, err)
	}
	results := []map[string]any{
		{"tool_call_id": "a", "tool_result": "full <result>"},
		{"tool_call_id": "b", "tool_result": "second", "duration_ms": 0},
		{"tool_call_id": "c", "tool_result": "third", "duration_ms": 17},
	}
	for _, data := range results {
		emit("tool_call_result", data)
		emit("tool_result_turn", map[string]any{"content": data["tool_result"]})
	}
	emit("llm_call_finished", nil)
	if snap, err := svc.Get(ctx, id); err != nil || len(snap.ToolTimings) != 0 || snap.Metadata.Usage.ToolCalls != 0 || len(observed)+len(watch) != 0 {
		t.Fatalf("before commit: timings=%v usage=%+v observed=%d live=%d err=%v", snap.ToolTimings, snap.Metadata.Usage, len(observed), len(watch), err)
	}
	release()
	if prior := nextEvent(t, ctx, watch, "error"); prior.UUID == "" {
		t.Fatal("preceding durable event was not confirmed")
	}
	nextEvent(t, ctx, watch, "tool_execution_timing")
	for _, data := range results {
		live := nextEvent(t, ctx, watch, "tool_call_result")
		audit := nextEvent(t, ctx, observed, "tool_call_result")
		if live.CreatedAt == "" || live.UUID != "" || !live.WillRunAgain || !reflect.DeepEqual(live.Data, data) {
			t.Fatalf("live result: %+v", live)
		}
		want := (Event{Type: "tool_call_result", SessionID: id, RequestID: "request", CreatedAt: live.CreatedAt, Data: data}).Wire()
		if !reflect.DeepEqual(live.Wire(), want) || !reflect.DeepEqual(audit.Wire(), want) {
			t.Fatalf("live=%s audit=%s want=%s", live.Wire(), audit.Wire(), want)
		}
		nextEvent(t, ctx, watch, "tool_result_turn")
	}
	nextEvent(t, ctx, observed, "llm_call_finished")
	nextEvent(t, ctx, watch, "user_message_committed")
	awaitEvent(t, ctx, watch, "done")
	if snap, err := svc.Get(ctx, id); err != nil || snap.Metadata.Usage.ToolCalls != 2 || snap.Metadata.Usage.ToolTimeMS != 17 {
		t.Fatalf("settled usage: %+v, %v", snap.Metadata.Usage, err)
	}
}
