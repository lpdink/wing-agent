package session

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/memory"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func dreamService(t *testing.T, ctx context.Context, aside RunAside, run RunDream, events func(Event)) *Service {
	t.Helper()
	store, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	config := serviceConfig(t)
	svc := NewService(ctx, Options{File: store, Config: func() *settings.Config { return config }, RunAside: aside, RunDream: run, OnEvent: events,
		Run: func(ctx context.Context, turn *Turn) Result {
			if err := turn.CommitInput(ctx); err != nil {
				return Result{Err: err}
			}
			if err := turn.Commit(ctx, []conversation.Message{{Role: conversation.RoleAssistant, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "confirmed"}}}}); err != nil {
				return Result{Err: err}
			}
			if err := turn.MainCallCommitted(ctx); err != nil {
				return Result{Err: err}
			}
			if turn.inputs[0].Content == "failed" {
				return Result{Err: errors.New("later call failed")}
			}
			return Result{Text: "confirmed"}
		},
	})
	t.Cleanup(func() {
		if err := svc.Close(context.Background()); err != nil {
			t.Error(err)
		}
	})
	return svc
}

func postDreamTurns(t *testing.T, ctx context.Context, svc *Service, id string, n int, content func(int) string) {
	t.Helper()
	events := make(chan Event, 64)
	if err := svc.Subscribe(ctx, ctx, id, "test", false, []string{"done"}, func(batch ...Event) bool {
		for _, event := range batch {
			if event.Type == "done" {
				events <- event
			}
		}
		return true
	}); err != nil {
		t.Fatal(err)
	}
	for i := range n {
		if err := svc.Post(ctx, id, Input{RequestID: fmt.Sprintf("%s-%d-%s", id, i, content(i)), Content: content(i)}); err != nil {
			t.Fatal(err)
		}
		nextEvent(t, ctx, events, "done")
	}
}

func TestDreamHoldsSlotUntilCancelledProviderExits(t *testing.T) {
	ctx, cancel := context.WithTimeout(t.Context(), 15*time.Second)
	defer cancel()
	started := make(chan AsideRequest, 4)
	cancelled := make(chan struct{})
	release := make(chan struct{})
	openGate := sync.OnceFunc(func() { close(release) })
	notices := make(chan Event, 16)
	settled := make(chan string, 4)
	svc := dreamService(t, ctx, func(ctx context.Context, request AsideRequest, delta func(string, string)) (AsideResult, error) {
		started <- request
		if request.SessionID == "first" {
			<-ctx.Done()
			close(cancelled)
			<-release
			delta("text", "late")
		}
		return AsideResult{Content: "late output"}, nil
	}, func(ctx context.Context, request DreamRequest, generate DreamGenerate, _ func(string, string)) string {
		defer func() { settled <- request.SessionID }()
		result, err := generate(ctx, "Dream tail")
		if request.SessionID == "first" && (!errors.Is(err, ErrAsideInterrupted) || result.Content != "") {
			t.Errorf("cancelled result leaked: %#v, %v", result, err)
		}
		return "empty"
	}, func(event Event) {
		if event.Type == "notice" {
			notices <- event
		}
	})
	t.Cleanup(openGate)
	svc.SetDreamIdle(time.Millisecond)
	for _, id := range []string{"first", "second"} {
		if _, err := svc.Create(ctx, CreateOptions{ID: &id}); err != nil {
			t.Fatal(err)
		}
		postDreamTurns(t, ctx, svc, id, memory.DreamMinimumCalls, func(int) string { return "work" })
		if id == "first" {
			select {
			case first := <-started:
				if first.SessionID != id || first.Purpose != "dream" || first.Tail.Text() != "Dream tail" || len(first.History) != 12 {
					t.Fatalf("frozen prefix: %+v", first)
				}
			case <-ctx.Done():
				t.Fatal(ctx.Err())
			}
		}
	}
	first := svc.owner("first")
	if _, err := first.beginInterrupt(ctx); err != nil {
		t.Fatal(err)
	}
	select {
	case <-cancelled:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	paused := nextEvent(t, ctx, notices, "notice")
	if paused.SessionID != "second" || paused.Data.(map[string]any)["message"] != "记忆整理队列已暂停，正在等待前一批旁路退出。" {
		t.Fatalf("pause: %+v", paused)
	}
	select {
	case request := <-started:
		t.Fatalf("overlapping generation: %s", request.SessionID)
	default:
	}
	openGate()
	resumed := nextEvent(t, ctx, notices, "notice")
	if resumed.SessionID != "second" || resumed.Data.(map[string]any)["message"] != "前一批旁路已退出，记忆整理队列已恢复。" {
		t.Fatalf("resume: %+v", resumed)
	}
	select {
	case second := <-started:
		if second.SessionID != "second" {
			t.Fatal(second.SessionID)
		}
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	for range 2 {
		select {
		case <-settled:
		case <-ctx.Done():
			t.Fatal(ctx.Err())
		}
	}
}

func TestDreamFailedTurnCannotArmIdle(t *testing.T) {
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	admitted := make(chan DreamRequest, 1)
	svc := dreamService(t, ctx, func(context.Context, AsideRequest, func(string, string)) (AsideResult, error) {
		return AsideResult{}, nil
	},
		func(_ context.Context, request DreamRequest, _ DreamGenerate, _ func(string, string)) string {
			admitted <- request
			return "empty"
		}, nil)
	svc.SetDreamIdle(time.Millisecond)
	id := "failed-turn"
	if _, err := svc.Create(ctx, CreateOptions{ID: &id}); err != nil {
		t.Fatal(err)
	}
	postDreamTurns(t, ctx, svc, id, memory.DreamMinimumCalls, func(i int) string {
		if i == memory.DreamMinimumCalls-1 {
			return "failed"
		}
		return "work"
	})
	owner := svc.owner(id)
	if err := change(ctx, owner, func(st *state) error {
		if st.dream.Confirmed != memory.DreamMinimumCalls || !st.dream.idleSince.IsZero() || st.dream.timer != nil || st.dream.flight != nil {
			return fmt.Errorf("failed turn armed idle: %+v", st.dream)
		}
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	postDreamTurns(t, ctx, svc, id, 1, func(int) string { return "recovery" })
	select {
	case request := <-admitted:
		if request.Count != memory.DreamMinimumCalls+1 || request.MessageUUID == "" {
			t.Fatalf("review count: %+v", request)
		}
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
}

func TestDreamDeadlinePublishesBeforeLateProviderSettles(t *testing.T) {
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	gate := make(chan struct{})
	openGate := sync.OnceFunc(func() { close(gate) })
	reported := make(chan struct{})
	events := make(chan Event, 16)
	svc := dreamService(t, ctx, func(ctx context.Context, _ AsideRequest, _ func(string, string)) (AsideResult, error) {
		<-ctx.Done()
		<-gate
		return AsideResult{Content: "discard this"}, nil
	}, nil, func(e Event) {
		if e.Type == "aside_failed" || e.Type == "aside_done" {
			events <- e
		}
	})
	t.Cleanup(openGate)
	id := "timeout"
	if _, err := svc.Create(ctx, CreateOptions{ID: &id}); err != nil {
		t.Fatal(err)
	}
	owner := svc.owner(id)
	flightCtx, stop := context.WithCancel(ctx)
	flight := &dreamFlight{cancel: stop, done: make(chan struct{}), requestID: "test"}
	defer stop()
	if err := change(ctx, owner, func(st *state) error { st.dream.flight = flight; return nil }); err != nil {
		t.Fatal(err)
	}
	type completion struct {
		result AsideResult
		err    error
	}
	finished := make(chan completion, 1)
	go func() {
		aside := asideEvents{owner: owner, requestID: "test", purpose: "dream"}
		result, err := owner.generateDream(flightCtx, flight, aside, AsideRequest{SessionID: id}, func(level, message string) {
			if level != "warning" || message != "记忆整理超时，未保存记录。" {
				t.Errorf("timeout notice: %s %s", level, message)
			}
		}, func() { close(reported) }, 5*time.Millisecond)
		_ = change(context.Background(), owner, func(st *state) error { st.dream.flight = nil; close(flight.done); return nil })
		finished <- completion{result, err}
	}()
	select {
	case <-reported:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	select {
	case event := <-events:
		t.Fatalf("settled before provider exited: %s", event.Type)
	default:
	}
	openGate()
	terminal := nextEvent(t, ctx, events, "aside_failed")
	if terminal.Data.(map[string]any)["message"] != "interrupted" {
		t.Fatalf("terminal: %+v", terminal)
	}
	select {
	case outcome := <-finished:
		if outcome.result.Content != "" || !errors.Is(outcome.err, memory.ErrDreamTimeout) {
			t.Fatalf("late response: %+v", outcome)
		}
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
}
