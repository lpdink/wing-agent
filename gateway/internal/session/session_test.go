package session

import (
	"context"
	"encoding/json"
	"errors"
	"slices"

	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

type appendFunc func(context.Context, []conversation.Message) error

func (f appendFunc) Append(ctx context.Context, messages []conversation.Message) error {
	return f(ctx, messages)
}

func testContext(t *testing.T) context.Context {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	t.Cleanup(cancel)
	return ctx
}

func observe(t *testing.T, ctx context.Context, s *Session, inspect func(Snapshot)) chan Event {
	t.Helper()
	events := make(chan Event, 50)
	err := s.Attach(ctx, ctx, "observer", true, func(snapshot Snapshot) bool {
		if inspect != nil {
			inspect(snapshot)
		}
		return true
	}, func(batch ...Event) bool {
		for _, event := range batch {
			select {
			case events <- event:
			default:
				return false
			}
		}
		return true
	})
	if err != nil {
		t.Fatal(err)
	}
	return events
}

func nextEvent(t *testing.T, ctx context.Context, events <-chan Event, want string) Event {
	t.Helper()
	select {
	case event := <-events:
		if event.Type != want {
			t.Fatalf("event = %q, want %q", event.Type, want)
		}
		return event
	case <-ctx.Done():
		t.Fatalf("waiting for %q: %v", want, ctx.Err())
		return Event{}
	}
}

func TestSubscriberSeesConfirmedPrefixBeforeCommit(t *testing.T) {
	ctx := testContext(t)
	entered := make(chan struct{})
	allowWrite := make(chan struct{})
	journal := appendFunc(func(context.Context, []conversation.Message) error {
		close(entered)
		select {
		case <-allowWrite:
			return nil
		case <-ctx.Done():
			return ctx.Err()
		}
	})
	s := New(ctx, "s", journal, nil, func(ctx context.Context, turn *Turn) Result {
		return Result{Err: turn.CommitInput(ctx)}
	})
	if err := s.Post(ctx, Input{RequestID: "first", Content: "hello"}); err != nil {
		t.Fatal(err)
	}
	select {
	case <-entered:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	var snapshot Snapshot
	events := observe(t, ctx, s, func(value Snapshot) { snapshot = value })
	if len(snapshot.Messages) != 0 || len(snapshot.Pending) != 1 || snapshot.Status != "working" {
		t.Fatalf("unexpected snapshot: %+v", snapshot)
	}
	close(allowWrite)
	committed := nextEvent(t, ctx, events, "user_message_committed").Data.(InputCommit)
	if committed.Message.UUID == "" || len(committed.RequestIDs) != 1 || committed.RequestIDs[0] != "first" {
		t.Fatalf("unexpected commit: %+v", committed)
	}
	for _, kind := range []string{"user_message_accepted", "turn_started", "turn_result", "done"} {
		nextEvent(t, ctx, events, kind)
	}
	after, err := s.Snapshot(ctx)
	if err != nil || len(after.Messages) != 1 || after.Messages[0].UUID != committed.Message.UUID {
		t.Fatalf("after commit: %+v, %v", after, err)
	}
	if err := s.Post(ctx, Input{RequestID: "first", Content: "duplicate"}); !errors.Is(err, ErrDuplicateRequest) {
		t.Fatalf("duplicate result: %v", err)
	}
	if err := s.Close(ctx); err != nil {
		t.Fatal(err)
	}
}

func TestDirectedAnswerSettlesExactlyOnceAndStaysOutOfHistory(t *testing.T) {
	ctx := testContext(t)
	journal := appendFunc(func(context.Context, []conversation.Message) error { return nil })
	s := New(ctx, "s", journal, nil, func(ctx context.Context, turn *Turn) Result {
		if err := turn.CommitInput(ctx); err != nil {
			return Result{Err: err}
		}
		answer, err := turn.Ask(ctx, "call", json.RawMessage(`[{"id":"question","question":"Choose"}]`), time.Minute)
		return Result{Text: answer, Err: err}
	})
	events := observe(t, ctx, s, nil)
	if err := s.Post(ctx, Input{RequestID: "first", Content: "hello"}); err != nil {
		t.Fatal(err)
	}
	for _, kind := range []string{"delivered", "user_message_queued", "user_message_committed", "user_message_accepted", "turn_started", "ask"} {
		nextEvent(t, ctx, events, kind)
	}
	waiting, err := s.Snapshot(ctx)
	if err != nil || waiting.Status != "waiting" || len(waiting.Questions) != 1 {
		t.Fatalf("while waiting: %+v, %v", waiting, err)
	}
	answer := Input{RequestID: "answer", ToolCallID: "call", Content: "Question: choice"}
	if err := s.Post(ctx, answer); err != nil {
		t.Fatal(err)
	}
	nextEvent(t, ctx, events, "delivered")
	settled := nextEvent(t, ctx, events, "ask_settled").Data.(Answer)
	if settled.State != "answered" || settled.Text == nil || *settled.Text != answer.Content {
		t.Fatalf("settlement: %+v", settled)
	}
	if err := s.Post(ctx, answer); !errors.Is(err, ErrInactiveAsk) {
		t.Fatalf("repeated answer accepted: %v", err)
	}
	nextEvent(t, ctx, events, "turn_result")
	nextEvent(t, ctx, events, "done")
	finished, err := s.Snapshot(ctx)
	if err != nil || len(finished.Questions) != 0 || len(finished.Messages) != 1 || finished.Status != "idle" {
		t.Fatalf("after answer: %+v, %v", finished, err)
	}
}

func TestUncertainHistoryRefreshesAfterFailureWithoutClaimingDrop(t *testing.T) {
	ctx := testContext(t)
	journal := appendFunc(func(context.Context, []conversation.Message) error { return ErrUncertainHistory })
	s := New(ctx, "s", journal, nil, func(ctx context.Context, turn *Turn) Result {
		return Result{Err: turn.CommitInput(ctx)}
	})
	first := observe(t, ctx, s, nil)
	second := make(chan Event, 10)
	if err := s.Attach(ctx, ctx, "other", true, func(Snapshot) bool { return true }, func(batch ...Event) bool {
		for _, event := range batch {
			second <- event
		}
		return true
	}); err != nil {
		t.Fatal(err)
	}
	if err := s.Post(ctx, Input{RequestID: "first", Content: "uncertain"}); err != nil {
		t.Fatal(err)
	}
	for _, client := range []chan Event{first, second} {
		for _, kind := range []string{"delivered", "user_message_queued", "turn_result", "error", "done"} {
			nextEvent(t, ctx, client, kind)
		}
		refresh := nextEvent(t, ctx, client, "session_history_refreshed").Data.(Snapshot)
		if len(refresh.Messages) != 0 || len(refresh.Pending) != 0 || refresh.Status != "idle" {
			t.Fatalf("unexpected refresh: %+v", refresh)
		}
	}
}

func TestPublishStreamKeepsSnapshotCutAndClearsOnRetryAndInterrupt(t *testing.T) {
	ctx := testContext(t)
	journal := appendFunc(func(context.Context, []conversation.Message) error { return nil })
	active := make(chan *Turn, 1)
	interrupted := make(chan struct{})
	finish := make(chan struct{})
	s := New(ctx, "stream", journal, nil, func(turnContext context.Context, turn *Turn) Result {
		if err := turn.CommitInput(turnContext); err != nil {
			return Result{Err: err}
		}
		active <- turn
		<-turnContext.Done()
		close(interrupted)
		<-finish
		return Result{Err: turnContext.Err()}
	})
	defer close(finish)
	events := observe(t, ctx, s, nil)
	if err := s.Post(ctx, Input{RequestID: "stream", Content: "start"}); err != nil {
		t.Fatal(err)
	}
	for _, kind := range []string{"delivered", "user_message_queued", "user_message_committed", "user_message_accepted", "turn_started"} {
		nextEvent(t, ctx, events, kind)
	}
	turn := <-active
	blocks := []conversation.Block{{Type: conversation.BlockText, Text: "checking"}}
	pending := []PendingTool{{ID: "part", Name: "Bash", ArgsFragment: `{"comm`}}
	frame := Event{Type: "tool_call_stream", Data: map[string]any{"tool_call_id": "part", "tool_name": "Bash", "args_fragment": `{"comm`}}
	if err := turn.PublishStream(ctx, blocks, pending, frame); err != nil {
		t.Fatal(err)
	}
	got := nextEvent(t, ctx, events, "tool_call_stream")
	if got.SessionID != "stream" || got.RequestID != "stream" {
		t.Fatalf("missing event correlation: %+v", got)
	}
	cut, err := s.Snapshot(ctx)
	if err != nil || len(cut.Uncommitted) != 1 || cut.Uncommitted[0].Text != "checking" || !slices.Equal(cut.UncommittedTools, pending) {
		t.Fatalf("inconsistent midstream cut: %+v, %v", cut, err)
	}
	checkCleared := func() {
		t.Helper()
		cut, err := s.Snapshot(ctx)
		if err != nil || len(cut.Uncommitted) != 0 || len(cut.UncommittedTools) != 0 {
			t.Fatalf("stream fields survived reset: %+v, %v", cut, err)
		}
	}
	if err := turn.PublishStream(ctx, nil, nil, Event{Type: "notice", Data: "retry"}); err != nil {
		t.Fatal(err)
	}
	nextEvent(t, ctx, events, "notice")
	checkCleared()
	if err := turn.PublishStream(ctx, blocks, pending, frame); err != nil {
		t.Fatal(err)
	}
	go func() { _ = s.Interrupt(ctx) }()
	select {
	case <-interrupted:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	checkCleared()
	if err := turn.PublishStream(ctx, blocks, pending, frame); !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled execution accepted new stream state: %v", err)
	}
}

func TestReportContextStatsAfterCanceledTurnUsesConfirmedHistory(t *testing.T) {
	ctx := testContext(t)
	journal := appendFunc(func(context.Context, []conversation.Message) error { return nil })
	const assistantStamp = "2026-01-01T12:34:56.123456"
	const id = "stats-after-cancel"
	s := New(ctx, id, journal, nil, func(ctx context.Context, active *Turn) Result {
		if err := active.CommitInput(ctx); err != nil {
			return Result{Err: err}
		}
		<-ctx.Done()
		settlement := context.WithoutCancel(ctx)
		message := conversation.Message{Role: conversation.RoleAssistant, Timestamp: assistantStamp,
			Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "partial"}}}
		if err := active.Commit(settlement, []conversation.Message{message}); err != nil {
			return Result{Err: err}
		}
		return Result{Err: active.ReportContextStats(settlement)}
	})
	events := observe(t, ctx, s, nil)
	if err := s.Post(ctx, Input{RequestID: "one", Content: "first"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "turn_started")
	if err := s.Interrupt(ctx); err != nil {
		t.Fatal(err)
	}
	stats := nextEvent(t, ctx, events, "context_stats").Wire()
	if string(stats["message_count"]) != "2" {
		t.Fatalf("stats did not include committed partial: %+v", stats)
	}
	nextEvent(t, ctx, events, "interrupted")
	snapshot, err := s.Snapshot(ctx)
	if err != nil || len(snapshot.Messages) != 2 || snapshot.Messages[1].Timestamp != assistantStamp {
		t.Fatalf("append changed the assistant timestamp: %+v, %v", snapshot, err)
	}
}
