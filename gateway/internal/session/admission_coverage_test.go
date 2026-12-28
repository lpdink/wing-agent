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
	if err := service.Subscribe(ctx, ctx, id, client, true, nil, func(batch ...Event) bool {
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
