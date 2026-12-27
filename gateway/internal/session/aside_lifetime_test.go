package session

import (
	"context"
	"errors"
	"reflect"
	"strings"
	"sync"
	"testing"
	"testing/synctest"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

func TestStalledAsideKeepsOwnerUntilSettlementAndCanRetry(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx, cancel := context.WithTimeout(t.Context(), time.Minute)
		defer cancel()
		release := make(chan struct{})
		unblock := sync.OnceFunc(func() { close(release) })
		defer unblock()
		started := make(chan AsideRequest, 1)
		runAside := func(work context.Context, req AsideRequest, delta func(string, string)) (AsideResult, error) {
			if req.Tail.Text() == "retry" {
				delta("text", "ok")
				return AsideResult{Content: "ok", Reasoning: "checked", StopReason: ptr("stop"), CacheExpected: ptr(int64(21))}, nil
			}
			started <- req
			<-work.Done()
			<-release
			delta("text", "late")
			return AsideResult{}, ErrAsideInterrupted
		}
		service, _, root := fileService(t, ctx, Options{RunAside: runAside})
		const id = "aside-cancel"
		seedHistory(t, root, id, `{}`, `{"uuid":"u","role":"user","content":"original"}`)
		initial, events := coverageSubscription(t, ctx, service, id, "reader")
		call := func(text string) error {
			_, err := service.Aside(ctx, id, "question", "btw", conversation.Message{Role: conversation.RoleUser, Content: &text})
			return err
		}
		result := make(chan error, 1)
		go func() { result <- call("first") }()
		req := coverageReceive(t, ctx, started)
		if req.Tail.Text() != "first" || !reflect.DeepEqual(req.History, initial.Messages) {
			t.Fatalf("frozen request: %+v", req)
		}
		nextEvent(t, ctx, events, "aside_started")
		if err := call("retry"); !errors.Is(err, ErrInvalidInput) {
			t.Fatalf("duplicate aside: %v", err)
		}
		if err := service.Interrupt(ctx, id); err != nil {
			t.Fatal(err)
		}
		interrupted := nextEvent(t, ctx, events, "interrupted")
		notice := nextEvent(t, ctx, events, "notice").Data.(map[string]any)
		if notice["level"] != "warning" || !strings.Contains(notice["message"].(string), "remains loaded") {
			t.Fatalf("stalled aside: %v", notice)
		}
		if _, err := service.Release(ctx, id); !errors.Is(err, ErrBusy) || !strings.Contains(err.Error(), "aside in flight") {
			t.Fatalf("release before settlement: %v", err)
		}
		unblock()
		if err := coverageReceive(t, ctx, result); !errors.Is(err, ErrAsideInterrupted) {
			t.Fatal(err)
		}
		failed := nextEvent(t, ctx, events, "aside_failed")
		if failed.RequestID != "question" || failed.Data.(map[string]any)["message"] != "interrupted" {
			t.Fatalf("failed event: %+v", failed)
		}
		if err := call("retry"); err != nil {
			t.Fatal(err)
		}
		nextEvent(t, ctx, events, "aside_started")
		if delta := nextEvent(t, ctx, events, "aside_delta"); delta.Data.(map[string]any)["content"] != "ok" {
			t.Fatalf("retry delta: %+v", delta)
		}
		done := nextEvent(t, ctx, events, "aside_done").Data.(map[string]any)
		if done["content"] != "ok" || done["stop_reason"] != "stop" || done["reasoning_content"] != "checked" ||
			done["cache_expected_tokens"] != int64(21) {
			t.Fatalf("retry result: %v", done)
		}
		service.Unsubscribe(ctx, id, "reader")
		if r, err := service.Release(ctx, id); err != nil || !r.Released {
			t.Fatalf("release: %+v, %v", r, err)
		}
		cold, err := service.Resume(ctx, id, Override{})
		if err != nil || !reflect.DeepEqual(cold.Messages, initial.Messages) || len(cold.Events) != 1 ||
			!reflect.DeepEqual(cold.Events[0], interrupted.Wire()) {
			t.Fatalf("aside leaked into history: %+v, %s, %v", cold.Messages, cold.Events, err)
		}
	})
}
