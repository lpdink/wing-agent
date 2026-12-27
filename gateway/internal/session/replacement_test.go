package session

import (
	"context"
	"errors"
	"fmt"
	"reflect"
	"slices"
	"strings"
	"sync"
	"testing"
	"testing/synctest"
	"time"
)

func TestTemplateReplacementSettlesWaiterAndDropsOnlyQueuedInput(t *testing.T) {
	ctx := testContext(t)
	queued := Input{RequestID: "queued", Content: "retry me"}
	finish := make(chan struct{})
	prior := make(chan *Turn, 1)
	service, _, _ := fileService(t, ctx, Options{Run: func(run context.Context, turn *Turn) Result {
		if err := turn.CommitInput(run); err != nil {
			return Result{Err: err}
		}
		want := "first"
		select {
		case <-finish:
			want = queued.RequestID
		default:
		}
		if turn.RequestID != want {
			err := fmt.Errorf("turn request ID = %q, want %q", turn.RequestID, want)
			t.Error(err)
			return Result{Err: err}
		}
		if want == queued.RequestID {
			return Result{}
		}
		_, err := turn.Ask(run, "choice", []byte(`[]`), time.Minute)
		if !errors.Is(err, context.Canceled) {
			t.Errorf("ask settlement: %v", err)
		}
		prior <- turn
		select {
		case <-finish:
		case <-ctx.Done():
		}
		return Result{Err: err}
	}})
	created, err := service.Create(ctx, CreateOptions{Override: Override{
		SystemPrompt: ptr("old prompt"), AppendSystemPrompt: ptr("session instruction"),
	}})
	if err != nil {
		t.Fatal(err)
	}
	id := created.ID
	events := serviceWatcher(t, ctx, service, id, "watch")
	if err := service.Post(ctx, id, Input{RequestID: "first", Content: "first input"}); err != nil {
		t.Fatal(err)
	}
	coverageEvent(t, ctx, events, "ask", "error", "done")
	if err := service.Post(ctx, id, queued); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "user_message_queued")
	if stats, err := service.LiveStats(ctx); err != nil || stats != (LiveStats{Waiting: 1, AsksOpen: 1}) {
		t.Fatalf("before replacement: %+v, %v", stats, err)
	}
	if _, err := service.Release(ctx, id); !errors.Is(err, ErrBusy) || !strings.Contains(err.Error(), "waiting") {
		t.Fatalf("released with a waiter: %v", err)
	}
	switched := make(chan error, 1)
	go func() {
		_, err := service.Update(ctx, id, UpdateOptions{Agent: ptr("probe-agent")})
		switched <- err
	}()
	old := coverageReceive(t, ctx, prior)
	if a := nextEvent(t, ctx, events, "ask_settled").Data.(Answer); a.State != "interrupted" || a.Text != nil {
		t.Fatalf("settlement: %+v", a)
	}
	if _, err := service.Compact(ctx, id, ""); !errors.Is(err, ErrBusy) || !strings.Contains(err.Error(), "shutting down") {
		t.Fatalf("compact during replacement: %v", err)
	}
	if err := service.Post(ctx, id, queued); !errors.Is(err, ErrBusy) {
		t.Fatalf("post during replacement: %v", err)
	}
	if _, err := service.Update(ctx, id, UpdateOptions{Title: ptr("lost update")}); !errors.Is(err, ErrBusy) {
		t.Fatalf("concurrent update: %v", err)
	}
	if _, err := service.Resume(ctx, id, Override{Effort: ptr("low")}); !errors.Is(err, ErrBusy) {
		t.Fatalf("concurrent resume: %v", err)
	}
	before, err := service.Get(ctx, id)
	if err != nil || before.Execution.System.Base != "old prompt" || len(before.Questions)+len(before.Pending) != 0 {
		t.Fatalf("during replacement: %+v, %v", before, err)
	}
	close(finish)
	if err := coverageReceive(t, ctx, switched); err != nil {
		t.Fatal(err)
	}
	interrupt := nextEvent(t, ctx, events, "interrupted")
	if ids := interrupt.Data.([]string); !slices.Equal(ids, []string{queued.RequestID}) {
		t.Fatalf("dropped: %v", ids)
	}
	nextEvent(t, ctx, events, "session_state_changed")
	if _, err := old.Execution(ctx); !errors.Is(err, ErrStaleTurn) {
		t.Fatalf("old execution: %v", err)
	}
	if err := service.Post(ctx, id, queued); err != nil {
		t.Fatal(err)
	}
	coverageEvent(t, ctx, events, "done", "error", "interrupted")
	after, err := service.Get(ctx, id)
	if err != nil || after.Execution.System.Base != "test prompt" ||
		after.Execution.System.Append != "session instruction" || len(after.Messages) != 2 ||
		after.Messages[0].Text() != "first input" || after.Messages[1].Text() != queued.Content ||
		after.Messages[1].ParentUUID != interrupt.UUID {
		t.Fatalf("after replacement: %+v, %v", after, err)
	}
}

func TestCanceledReplacementDoesNotInstallTemplateDuringCompact(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx := testContext(t)
		summarizing := make(chan struct{})
		finish := make(chan struct{})
		release := sync.OnceFunc(func() { close(finish) })
		defer release()
		service, _, root := fileService(t, ctx, Options{
			Config: coverageCompactionConfig(t),
			Summarize: func(work context.Context, _ CompactRequest) (Summary, error) {
				close(summarizing)
				<-work.Done()
				<-finish
				return Summary{Text: "<summary>late</summary>"}, nil
			},
		})
		const id = "cancel-replacement"
		seedHistory(t, root, id, `{"system_prompt":"before"}`, `{"uuid":"u","role":"user","content":"original"}`)
		before, watch := coverageSubscription(t, ctx, service, id, "reader")
		compacted := make(chan error, 1)
		go func() { _, err := service.Compact(ctx, id, ""); compacted <- err }()
		coverageReceive(t, ctx, summarizing)
		changeAgent := UpdateOptions{Agent: ptr("probe-agent"), Title: ptr("changed")}
		start := func() (context.CancelFunc, <-chan error) {
			caller, cancel := context.WithCancel(ctx)
			result := make(chan error, 1)
			go func() { _, err := service.Update(caller, id, changeAgent); result <- err }()
			synctest.Wait()
			return cancel, result
		}
		cancelFirst, first := start()
		defer cancelFirst()
		cancelSecond, second := start()
		cancelSecond()
		if err := coverageReceive(t, ctx, second); !errors.Is(err, context.Canceled) {
			t.Fatalf("queued replacement: %v", err)
		}
		if _, err := service.Update(ctx, id, UpdateOptions{Title: ptr("overtaking")}); !errors.Is(err, ErrBusy) {
			t.Fatalf("replacement lock lost: %v", err)
		}
		cancelFirst()
		if err := coverageReceive(t, ctx, first); !errors.Is(err, context.Canceled) {
			t.Fatalf("cancelled switch: %v", err)
		}
		release()
		if err := coverageReceive(t, ctx, compacted); !errors.Is(err, ErrBusy) {
			t.Fatalf("cancelled summary: %v", err)
		}
		after, err := service.Get(ctx, id)
		if err != nil || after.Execution.System.Base != "before" || after.Metadata.SessionName != nil ||
			!reflect.DeepEqual(after.Messages, before.Messages) || len(watch) != 0 {
			t.Fatalf("abandoned switch or summary published: %+v, %v", after, err)
		}
		retry, err := service.Update(ctx, id, changeAgent)
		if err != nil || value(retry.Metadata.SessionName) != "changed" ||
			retry.Execution.System.Base == "before" || !reflect.DeepEqual(retry.Messages, before.Messages) {
			t.Fatalf("retry: %+v, %v", retry, err)
		}
		nextEvent(t, ctx, watch, "session_state_changed")
	})
}
