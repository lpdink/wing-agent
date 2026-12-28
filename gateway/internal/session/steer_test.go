package session

import (
	"context"
	"errors"
	"reflect"
	"slices"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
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

func TestSteerFailedAppendRestoresBatchBeforeNewInput(t *testing.T) {
	ctx := testContext(t)
	steer, appending, reject := make(chan struct{}), make(chan struct{}), make(chan struct{})
	rejected := errors.New("append rejected")
	var attempts []string
	journal := appendFunc(func(_ context.Context, messages []conversation.Message) error {
		attempts = append(attempts, messages[0].Text())
		if len(attempts) != 2 {
			return nil
		}
		close(appending)
		if err := waitClosed(ctx, reject); err != nil {
			return err
		}
		return rejected
	})
	s := New(ctx, "retry", journal, nil, func(ctx context.Context, turn *Turn) Result {
		if err := turn.CommitInput(ctx); err != nil || turn.RequestID != "A" {
			return Result{Err: err}
		}
		if err := waitClosed(ctx, steer); err != nil {
			return Result{Err: err}
		}
		ok, err := turn.Steer(ctx)
		if ok {
			t.Error("Steer reported a rejected append as committed")
		}
		return Result{Err: err}
	})
	events := observe(t, ctx, s, nil)
	post := func(id string) {
		t.Helper()
		if err := s.Post(ctx, Input{RequestID: id, Content: id}); err != nil {
			t.Fatal(err)
		}
		nextEvent(t, ctx, events, "delivered")
		nextEvent(t, ctx, events, "user_message_queued")
	}
	post("A")
	awaitEvent(t, ctx, events, "turn_started")
	post("B")
	close(steer)
	waitForBarrier(t, ctx, appending, "Steer did not append B")
	post("C")
	close(reject)

	result := nextEvent(t, ctx, events, "turn_result")
	if result.RequestID != "A" || !errors.Is(result.Data.(Result).Err, rejected) {
		t.Fatalf("expected A to report the rejected append, got %+v", result)
	}
	nextEvent(t, ctx, events, "error")
	nextEvent(t, ctx, events, "done")
	commit := nextEvent(t, ctx, events, "user_message_committed")
	if commit.RequestID != "B" || !slices.Equal(commit.Data.(InputCommit).RequestIDs, []string{"B", "C"}) {
		t.Fatalf("successor commit: %+v", commit)
	}
	for _, kind := range []string{"user_message_accepted", "user_message_accepted", "turn_started", "turn_result", "done"} {
		nextEvent(t, ctx, events, kind)
	}
	snap, err := s.Snapshot(ctx)
	if err != nil || snap.Status != "idle" || len(snap.Pending) != 0 || len(snap.Messages) != 2 ||
		snap.Messages[0].Text() != "A" || snap.Messages[1].Text() != "B\nC" {
		t.Fatalf("history after retry: %+v, %v", snap, err)
	}
	if err := s.Close(ctx); err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(attempts, []string{"A", "B", "B\nC"}) || len(events) != 0 {
		t.Fatalf("append attempts = %q, extra events = %d", attempts, len(events))
	}
}

func TestSteerSnapshotKeepsPreparingBatchUntilCommit(t *testing.T) {
	ctx := testContext(t)
	steer, appending, release := make(chan struct{}), make(chan struct{}), make(chan struct{})
	var writes [][]conversation.Message
	journal := appendFunc(func(_ context.Context, messages []conversation.Message) error {
		writes = append(writes, messages)
		if len(writes) == 2 {
			close(appending)
			return waitClosed(ctx, release)
		}
		return nil
	})
	s := New(ctx, "steer-snapshot", journal, nil, func(ctx context.Context, turn *Turn) Result {
		if err := turn.CommitInput(ctx); err != nil {
			return Result{Err: err}
		}
		if err := waitClosed(ctx, steer); err != nil {
			return Result{Err: err}
		}
		ok, err := turn.Steer(ctx)
		if !ok && err == nil {
			t.Error("Steer missed the queued batch")
		}
		return Result{Err: err}
	})
	events := observe(t, ctx, s, nil)
	if err := s.Post(ctx, Input{RequestID: "start", Content: "begin"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "turn_started")
	first := conversation.MediaRef{ID: "left", MIME: "image/png", Bytes: 123, Width: 3, Height: 4}
	second := conversation.MediaRef{ID: "right", MIME: "image/jpeg", Bytes: 456, Width: 5, Height: 6}
	batch := []Input{
		{RequestID: "B", Content: "first", Sender: conversation.SenderUser, Media: []conversation.MediaRef{first}},
		{RequestID: "C", Content: "second", Sender: conversation.SenderUser, Media: []conversation.MediaRef{second}},
	}
	for _, input := range batch {
		if err := s.Post(ctx, input); err != nil {
			t.Fatal(err)
		}
		nextEvent(t, ctx, events, "delivered")
		nextEvent(t, ctx, events, "user_message_queued")
	}
	close(steer)
	waitForBarrier(t, ctx, appending, "Steer did not reach the batch append")

	// Reattach after beginBatch drained the queue but before the journal confirms the merged message.
	var before Snapshot
	joined := observe(t, ctx, s, func(snap Snapshot) { before = snap })
	if !reflect.DeepEqual(before.Pending, batch) {
		t.Fatalf("pending during Steer append = %+v, want %+v", before.Pending, batch)
	}
	if before.Status != "working" || len(before.Messages) != 1 || before.Messages[0].Text() != "begin" || len(events) != 0 {
		t.Fatalf("premature publication: snapshot=%+v, extra events=%d", before, len(events))
	}
	close(release)
	commit := nextEvent(t, ctx, joined, "user_message_committed").Data.(InputCommit)
	if !slices.Equal(commit.RequestIDs, []string{"B", "C"}) || commit.Message.UUID == "" ||
		commit.Message.Text() != "first\nsecond" || !slices.Equal(commit.Message.Media, []conversation.MediaRef{first, second}) {
		t.Fatalf("merged commit: %+v", commit)
	}
	for _, input := range batch {
		if got := nextEvent(t, ctx, joined, "user_message_accepted").Data; !reflect.DeepEqual(got, input) {
			t.Fatalf("accepted input = %+v, want %+v", got, input)
		}
	}
	nextEvent(t, ctx, joined, "turn_result")
	nextEvent(t, ctx, joined, "done")
	after, err := s.Snapshot(ctx)
	if err != nil || after.Status != "idle" || len(after.Pending) != 0 ||
		!reflect.DeepEqual(after.Messages, []conversation.Message{before.Messages[0], commit.Message}) {
		t.Fatalf("after Steer commit: %+v, %v", after, err)
	}
	if err := s.Close(ctx); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(writes, [][]conversation.Message{{before.Messages[0]}, {commit.Message}}) || len(joined) != 0 {
		t.Fatalf("journal = %+v, extra events = %d", writes, len(joined))
	}
}
