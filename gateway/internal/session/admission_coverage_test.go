package session

import (
	"context"
	"errors"
	"fmt"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func coverageService(t *testing.T, ctx context.Context, opts Options) *Service {
	t.Helper()
	if opts.File == nil {
		store, err := storage.NewFile(t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
		opts.File = store
	}
	if opts.Config == nil {
		config := serviceConfig(t)
		opts.Config = func() *settings.Config { return config }
	}
	service := NewService(ctx, opts)
	t.Cleanup(func() {
		closeContext, cancel := context.WithTimeout(context.Background(), time.Second)
		defer cancel()
		if err := service.Close(closeContext); err != nil {
			t.Error(err)
		}
	})
	return service
}

func coverageSubscription(t *testing.T, ctx context.Context, service *Service, id, client string) (Snapshot, chan Event) {
	t.Helper()
	events := make(chan Event, 64)
	if err := service.Subscribe(ctx, id, client, true, func(batch ...Event) bool {
		for _, event := range batch {
			select {
			case events <- event:
			default:
				return false
			}
		}
		return true
	}); err != nil {
		t.Fatal(err)
	}
	initial := nextEvent(t, ctx, events, "sync_session").Data.(Snapshot)
	nextEvent(t, ctx, events, "session_init")
	nextEvent(t, ctx, events, "context_stats")
	return initial, events
}

func coverageEvent(t *testing.T, ctx context.Context, events <-chan Event, kind string, forbidden ...string) Event {
	t.Helper()
	for {
		select {
		case event := <-events:
			if event.Type == kind {
				return event
			}
			if slices.Contains(forbidden, event.Type) {
				t.Fatalf("unexpected %s before %s: %+v", event.Type, kind, event)
			}
		case <-ctx.Done():
			t.Fatalf("waiting for %s: %v", kind, ctx.Err())
		}
	}
}

func coverageReceive[T any](t *testing.T, ctx context.Context, source <-chan T) T {
	t.Helper()
	select {
	case result := <-source:
		return result
	case <-ctx.Done():
		t.Fatal(ctx.Err())
		var zero T
		return zero
	}
}

func TestCoverageCancelPreparingAndQueuedInput(t *testing.T) {
	for _, operation := range []string{"interrupt", "replace"} {
		t.Run(operation, func(t *testing.T) {
			ctx := testContext(t)
			entered := make(chan struct{})
			canceled := make(chan struct{})
			settle := make(chan struct{})
			service := coverageService(t, ctx, Options{Run: func(runCtx context.Context, turn *Turn) Result {
				if turn.RequestID == "preparing" {
					close(entered)
					<-runCtx.Done()
					close(canceled)
					select {
					case <-settle:
					case <-ctx.Done():
					}
				}
				return Result{Err: turn.CommitInput(runCtx)}
			}})
			id := "cancel-input"
			if _, err := service.Create(ctx, CreateOptions{ID: &id}); err != nil {
				t.Fatal(err)
			}
			post := func(requestID, content string) error {
				return service.Post(ctx, id, Input{RequestID: requestID, Content: content})
			}
			if err := post("preparing", "first"); err != nil {
				t.Fatal(err)
			}
			coverageReceive(t, ctx, entered)
			if err := post("queued", "second"); err != nil {
				t.Fatal(err)
			}
			for _, requestID := range []string{"preparing", "queued"} {
				if err := post(requestID, "duplicate"); !errors.Is(err, ErrDuplicateRequest) {
					t.Fatalf("duplicate %q: %v", requestID, err)
				}
			}
			initial, events := coverageSubscription(t, ctx, service, id, "observer")
			if len(initial.Messages) != 0 || len(initial.Pending) != 2 || initial.Pending[0].RequestID != "preparing" || initial.Pending[1].RequestID != "queued" {
				t.Fatalf("snapshot during preparation: %+v", initial)
			}
			done := make(chan error, 1)
			go func() {
				if operation == "replace" {
					_, err := service.Update(ctx, id, UpdateOptions{Agent: ptr("probe-agent")})
					done <- err
					return
				}
				done <- service.Interrupt(ctx, id)
			}()
			coverageReceive(t, ctx, canceled)
			if operation == "replace" {
				if err := post("during-replacement", "leave out"); !errors.Is(err, ErrBusy) {
					t.Errorf("post during replacement: %v", err)
				}
			}
			close(settle)
			if err := coverageReceive(t, ctx, done); err != nil {
				t.Fatal(err)
			}
			dropped := nextEvent(t, ctx, events, "user_messages_dropped").Data.([]string)
			interrupted := nextEvent(t, ctx, events, "interrupted").Data.([]string)
			if !slices.Equal(dropped, []string{"preparing"}) || !slices.Equal(interrupted, []string{"preparing", "queued"}) {
				t.Fatalf("cancel receipts = %v, %v", dropped, interrupted)
			}
			if operation == "replace" {
				nextEvent(t, ctx, events, "session_state_changed")
			}
			fresh, _ := coverageSubscription(t, ctx, service, id, "reconnect")
			if len(fresh.Messages) != 0 || len(fresh.Pending) != 0 || fresh.Status != "idle" {
				t.Fatalf("snapshot after cancellation: %+v", fresh)
			}
			if err := post("queued", "try again"); err != nil {
				t.Fatal(err)
			}
			commit := coverageEvent(t, ctx, events, "user_message_committed").Data.(InputCommit)
			if commit.Message.Text() != "try again" || !slices.Equal(commit.RequestIDs, []string{"queued"}) {
				t.Fatalf("commit after cancellation: %+v", commit)
			}
			coverageEvent(t, ctx, events, "done", "error")
			if err := post("queued", "duplicate committed request"); !errors.Is(err, ErrDuplicateRequest) {
				t.Fatalf("duplicate after commit: %v", err)
			}
		})
	}
}

func TestCoverageInterruptReportsStalledExecutionAndRecovers(t *testing.T) {
	ctx := testContext(t)
	entered := make(chan struct{})
	finish := make(chan struct{})
	service := coverageService(t, ctx, Options{InterruptWait: 15 * time.Millisecond, Run: func(runCtx context.Context, turn *Turn) Result {
		if turn.RequestID == "stall" {
			close(entered)
			select {
			case <-finish:
			case <-ctx.Done():
			}
		}
		return Result{Err: turn.CommitInput(runCtx)}
	}})
	id := "stalled-worker"
	if _, err := service.Create(ctx, CreateOptions{ID: &id}); err != nil {
		t.Fatal(err)
	}
	_, events := coverageSubscription(t, ctx, service, id, "old")
	if err := service.Post(ctx, id, Input{RequestID: "stall", Content: "ignore cancellation"}); err != nil {
		t.Fatal(err)
	}
	coverageReceive(t, ctx, entered)
	if err := service.Interrupt(ctx, id); err != nil {
		t.Fatal(err)
	}
	notice := coverageEvent(t, ctx, events, "notice", "user_message_committed").Data.(map[string]any)
	text, _ := notice["message"].(string)
	if notice["level"] != "error" || !strings.Contains(strings.ToLower(text), "worker did not stop after cancellation") {
		t.Fatalf("stalled worker notice: %+v", notice)
	}
	nextEvent(t, ctx, events, "interrupted")
	if err := service.Post(ctx, id, Input{RequestID: "later", Content: "resume"}); err != nil {
		t.Fatal(err)
	}
	close(finish)
	commit := coverageEvent(t, ctx, events, "user_message_committed").Data.(InputCommit)
	if commit.Message.Text() != "resume" || !slices.Equal(commit.RequestIDs, []string{"later"}) {
		t.Fatalf("unexpected stale commit or missing successor: %+v", commit)
	}
	coverageEvent(t, ctx, events, "done", "error")
	snap, err := service.Get(ctx, id)
	if err != nil || len(snap.Messages) != 1 || snap.Messages[0].Text() != "resume" {
		t.Fatalf("history after stalled execution: %+v, %v", snap.Messages, err)
	}
}

func TestCoverageRequestIDBoundsAndCommittedRing(t *testing.T) {
	for _, requestID := range []string{"", "non/ascii", "带空格", "with space", strings.Repeat("A", 65)} {
		if err := validateInput(Input{RequestID: requestID}); !errors.Is(err, ErrInvalidInput) || !strings.Contains(err.Error(), "request_id must be 1–64 ASCII") {
			t.Errorf("request ID %q: %v", requestID, err)
		}
	}
	if err := validateInput(Input{RequestID: "prepare_" + strings.Repeat("A", 56)}); err != nil {
		t.Fatal(err)
	}
	queue := newInbox()
	for n := range recentRequestLimit + 1 {
		id := fmt.Sprintf("request-%d", n)
		if err := queue.enqueue(Input{RequestID: id, Content: "text"}); err != nil {
			t.Fatal(err)
		}
		queue.beginBatch()
		queue.commit()
	}
	if err := queue.enqueue(Input{RequestID: "request-1", Content: "duplicate"}); !errors.Is(err, ErrDuplicateRequest) {
		t.Fatalf("committed ID inside ring: %v", err)
	}
	if err := queue.enqueue(Input{RequestID: "request-0", Content: "evicted"}); err != nil {
		t.Fatalf("evicted ID: %v", err)
	}
	other := newInbox()
	if err := other.enqueue(Input{RequestID: "request-1", Content: "separate session"}); err != nil {
		t.Fatalf("separate session: %v", err)
	}
}
