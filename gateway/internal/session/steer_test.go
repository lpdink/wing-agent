package session

import (
	"context"
	"errors"
	"reflect"
	"slices"
	"testing"
)

func TestInterruptedTurnCannotSteerSuccessor(t *testing.T) {
	t.Run("live_caller", func(t *testing.T) { testInterruptedSteer(t, false) })
	t.Run("turn_context", func(t *testing.T) { testInterruptedSteer(t, true) })
}

func testInterruptedSteer(t *testing.T, useTurnContext bool) {
	t.Helper()
	ctx := testContext(t)
	steer := make(chan struct{})
	service, _, _ := fileService(t, ctx, Options{Run: func(turnCtx context.Context, turn *Turn) Result {
		if err := turn.CommitInput(turnCtx); err != nil || turn.RequestID != "A" {
			return Result{Err: err}
		}
		select {
		case <-steer:
		case <-ctx.Done():
			return Result{Err: ctx.Err()}
		}
		if !errors.Is(turnCtx.Err(), context.Canceled) || ctx.Err() != nil {
			t.Errorf("before Steer: turn = %v, caller = %v", turnCtx.Err(), ctx.Err())
		}
		// A live caller forces owner admission even though the turn is canceled.
		caller := ctx
		if useTurnContext {
			caller = turnCtx
		}
		ok, err := turn.Steer(caller)
		if ok || !errors.Is(err, context.Canceled) {
			t.Errorf("interrupted A steered B: %v, %v", ok, err)
		}
		return Result{Err: err}
	}})
	const id = "steer-interrupt"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err != nil {
		t.Fatal(err)
	}
	first := serviceWatcher(t, ctx, service, id, "first")
	second := serviceWatcher(t, ctx, service, id, "second")
	want := func(request, kind string) Event {
		t.Helper()
		a := nextEvent(t, ctx, first, kind)
		b := nextEvent(t, ctx, second, kind)
		if a.RequestID != request || !reflect.DeepEqual(a.Wire(), b.Wire()) {
			t.Fatalf("want %s for %s on both subscriptions, got %+v and %+v", kind, request, a, b)
		}
		return a
	}
	post := func(request string) {
		t.Helper()
		if err := service.Post(ctx, id, Input{RequestID: request, Content: request}); err != nil {
			t.Fatal(err)
		}
		want(request, "delivered")
		want(request, "user_message_queued")
	}
	started := func(request string) string {
		t.Helper()
		commit := want(request, "user_message_committed").Data.(InputCommit)
		if !slices.Equal(commit.RequestIDs, []string{request}) || commit.Message.Text() != request || commit.Message.UUID == "" {
			t.Fatalf("commit for %s: %+v", request, commit)
		}
		want(request, "user_message_accepted")
		want(request, "turn_started")
		return commit.Message.UUID
	}

	post("A")
	a := started("A")
	owner := service.owner(id)
	receipt, err := owner.beginInterrupt(ctx)
	if err != nil {
		t.Fatal(err)
	}
	post("B")
	close(steer)
	if err := owner.waitInterrupt(ctx, receipt); err != nil {
		t.Fatal(err)
	}
	interrupted := want("A", "interrupted")
	if dropped := interrupted.Data.([]string); len(dropped) != 0 {
		t.Fatalf("A dropped %v", dropped)
	}
	b := started("B")
	want("B", "turn_result")
	want("B", "done")

	service.Unsubscribe(ctx, id, "first")
	service.Unsubscribe(ctx, id, "second")
	if len(first) != 0 || len(second) != 0 {
		t.Fatalf("extra events after B completed: %d and %d", len(first), len(second))
	}
	if result, err := service.Release(ctx, id); err != nil || !result.Released {
		t.Fatalf("release: %+v, %v", result, err)
	}
	cold, err := service.Resume(ctx, id, Override{})
	if err != nil || len(cold.Messages) != 2 || cold.Messages[0].UUID != a || cold.Messages[0].Text() != "A" ||
		cold.Messages[1].UUID != b || cold.Messages[1].Text() != "B" {
		t.Fatalf("cold history, want A (%s) then B (%s): %+v, %v", a, b, cold.Messages, err)
	}
	if interrupted.UUID == "" || cold.Messages[1].ParentUUID != interrupted.UUID {
		t.Fatalf("B follows %q in history, want A's interrupt %q", cold.Messages[1].ParentUUID, interrupted.UUID)
	}
}

func TestSteerCallerCanceledAfterAdmission(t *testing.T) {
	ctx := testContext(t)
	caller, cancel := context.WithCancel(ctx)
	defer cancel()
	s := &Session{operations: make(chan operation)}
	turn := &Turn{session: s, context: ctx}
	st := state{active: turn, inbox: newInbox()}
	if err := st.inbox.enqueue(Input{RequestID: "B", Content: "B"}); err != nil {
		t.Fatal(err)
	}
	// Separate acceptance of the command from execution of the owner closure.
	go func() {
		select {
		case apply := <-s.operations:
			cancel()
			apply(&st)
		case <-ctx.Done():
		}
	}()
	ok, err := turn.Steer(caller)
	if ok || !errors.Is(err, context.Canceled) || len(st.inbox.preparing) != 0 || len(st.inbox.queued) != 1 {
		t.Fatalf("Steer = %v, %v; preparing = %v, queued = %v", ok, err, st.inbox.preparing, st.inbox.queued)
	}
}
