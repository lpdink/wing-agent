package session

import (
	"context"
	"errors"
	"os"
	"reflect"
	"sync"
	"testing"
	"testing/synctest"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestFailedResubscribeKeepsOriginalWatcherThroughPostRetry(t *testing.T) {
	ctx := testContext(t)
	file, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	store := &rejectCreationStore{Backend: file}
	service := coverageService(t, ctx, Options{
		File: store,
		Run:  func(ctx context.Context, turn *Turn) Result { return Result{Err: turn.CommitInput(ctx)} },
	})
	created, err := service.Create(ctx, CreateOptions{})
	if err != nil {
		t.Fatal(err)
	}
	id := created.ID
	_, watch := coverageSubscription(t, ctx, service, id, "reader")
	disconnected, cancel := context.WithCancel(ctx)
	cancel()
	unexpected := func(...Event) bool {
		t.Error("replayed to disconnected subscriber")
		return true
	}
	if err := service.Subscribe(ctx, disconnected, id, "reader", true, nil, unexpected); !errors.Is(err, ErrInvalidInput) {
		t.Fatalf("disconnected: %v", err)
	}
	reject := func(...Event) bool { return false }
	if err := service.Subscribe(ctx, ctx, id, "reader", true, nil, reject); !errors.Is(err, ErrInvalidInput) {
		t.Fatalf("rejected replay: %v", err)
	}
	input := Input{RequestID: "retry", Content: "persist once"}
	// The owner rejects the first Post before enqueueing. Only the retry can start a turn.
	store.fail = true
	if err := service.Post(ctx, id, input); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("failed post: %v", err)
	}
	nextEvent(t, ctx, watch, "delivered")
	before, err := service.Get(ctx, id)
	if err != nil || before.Status != "idle" || len(before.Pending)+len(before.Messages) != 0 ||
		before.Metadata.SessionName != nil {
		t.Fatalf("failed post became visible: %+v, %v", before, err)
	}
	store.fail = false
	if err := service.Post(ctx, id, input); err != nil {
		t.Fatal(err)
	}
	nextEvent(t, ctx, watch, "delivered")
	nextEvent(t, ctx, watch, "user_message_queued")
	commit := nextEvent(t, ctx, watch, "user_message_committed").Data.(InputCommit)
	coverageEvent(t, ctx, watch, "done", "error", "user_message_committed")
	lifetime, disconnect := context.WithCancel(ctx)
	defer disconnect()
	var replay Snapshot
	if err := service.Subscribe(ctx, lifetime, id, "reader", true, []string{"branch_targets"}, func(batch ...Event) bool {
		if batch[0].Type == "sync_session" {
			replay = batch[0].Data.(Snapshot)
		}
		return true
	}); err != nil {
		t.Fatal(err)
	}
	if len(replay.Messages) != 1 || replay.Messages[0].UUID != commit.Message.UUID || len(replay.Pending) != 0 {
		t.Fatalf("replay: %+v", replay)
	}
	if _, err := service.Release(ctx, id); !errors.Is(err, ErrBusy) {
		t.Fatalf("release with active subscription: %v", err)
	}
	disconnect()
	if r, err := service.Release(ctx, id); err != nil || !r.Released {
		t.Fatalf("release after disconnect: %+v, %v", r, err)
	}
	cold, err := service.Resume(ctx, id, Override{})
	if err != nil || !reflect.DeepEqual(cold.Replay, replay.Replay) {
		t.Fatalf("cold replay: %+v, %v", cold.Replay, err)
	}
}

func TestCloseRejectsLateSubscriptionDuringColdHydration(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx := testContext(t)
		root := t.TempDir()
		file, err := storage.NewFile(root)
		if err != nil {
			t.Fatal(err)
		}
		const id = "hydrating"
		seedHistory(t, root, id, `{}`, `{"role":"user","uuid":"u","content":"confirmed"}`)
		store := &registryRaceStore{
			Backend: file, canonical: id, loading: make(chan struct{}),
			finishLoad: make(chan struct{}), duplicateLoad: make(chan struct{}),
		}
		store.blockLoad.Store(true)
		finish := sync.OnceFunc(func() { close(store.finishLoad) })
		defer finish()
		service := coverageService(t, ctx, Options{File: store})
		subscribe := func(key string) <-chan error {
			result := make(chan error, 1)
			go func() {
				result <- service.Subscribe(ctx, ctx, id, key, true, nil, func(...Event) bool {
					t.Error("published after shutdown")
					return true
				})
			}()
			return result
		}
		first := subscribe("first")
		coverageReceive(t, ctx, store.loading)
		waiting := subscribe("waiting")
		synctest.Wait()
		timeout, cancel := context.WithTimeout(ctx, time.Second)
		defer cancel()
		if err := service.Close(timeout); !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("close before hydration settled: %v", err)
		}
		if err := coverageReceive(t, ctx, waiting); !errors.Is(err, ErrClosed) {
			t.Fatalf("second subscriber: %v", err)
		}
		closed := make(chan error, 1)
		go func() { closed <- service.Close(ctx) }()
		synctest.Wait()
		select {
		case err := <-closed:
			t.Fatalf("close retry overtook hydration: %v", err)
		default:
		}
		finish()
		if err := coverageReceive(t, ctx, first); !errors.Is(err, ErrClosed) {
			t.Fatalf("hydrating subscriber: %v", err)
		}
		if err := coverageReceive(t, ctx, closed); err != nil {
			t.Fatal(err)
		}
		if store.loads.Load() != 1 || service.owner(id) != nil {
			t.Fatal("late subscriber installed an owner or repeated hydration")
		}
		reopened := coverageService(t, ctx, Options{File: file})
		snap, _ := coverageSubscription(t, ctx, reopened, id, "fresh")
		if len(snap.Messages) != 1 || snap.Messages[0].UUID != "u" {
			t.Fatalf("cold replay: %+v", snap.Messages)
		}
	})
}
