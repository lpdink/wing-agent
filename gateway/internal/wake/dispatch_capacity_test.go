package wake

import (
	"context"
	"fmt"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestStartupDrainKeepsDoneAndAskBeyondOldBacklogLimit(t *testing.T) {
	ports := newSessions("child", "parent")
	s, db, _ := testService(t, ports)
	watch := create(t, s, sessionRequest("child", "parent")).Wake
	barrier := &startupBarrier{DB: db, entered: make(chan struct{}), release: make(chan struct{})}
	s.store.db = barrier
	s.Start(t.Context())
	await(t, barrier.entered)
	for range 1025 {
		if !s.ObserveAsk(Ask{SessionID: "no-subscription", ToolCallID: "unwatched"}) {
			t.Error("dropped an observed fact while the startup read was blocked")
			break
		}
	}
	if !s.ObserveAsk(Ask{SessionID: "child", ToolCallID: "queued-ask"}) {
		t.Error("dropped the subscribed ask")
	}
	if !s.ObserveTurnResult(TurnResult{SessionID: "child", Result: "queued-done"}) {
		t.Error("dropped the subscribed done")
	}
	close(barrier.release)
	if err := s.Stop(t.Context()); err != nil {
		t.Fatal(err)
	}
	for _, text := range []string{"tool_call_id=queued-ask", "queued-done"} {
		select {
		case m := <-ports.posts:
			if m.id != "parent" || !strings.Contains(m.content, text) {
				t.Fatalf("expected %q in ordered drain, got %+v", text, m)
			}
		default:
			t.Fatalf("missing %q after drain", text)
		}
	}
	noPost(t, ports)
	waitRow(t, s, watch.ID, func(r Trigger) bool { return r.State == Done && r.FireCount == 2 })
}

func TestSlowTargetsDoNotCapIndependentDispatch(t *testing.T) {
	for _, kind := range []string{Session, Timer} {
		t.Run(kind, func(t *testing.T) {
			ports := newSessions("independent-source", "independent-target")
			entered, release := make(chan struct{}, 8), make(chan struct{})
			unblock := sync.OnceFunc(func() { close(release) })
			ports.post = func(ctx context.Context, m message) error {
				if strings.HasPrefix(m.id, "slow-") {
					entered <- struct{}{}
					select {
					case <-release:
					case <-ctx.Done():
						return ctx.Err()
					}
				}
				return nil
			}
			s, _, clock := testService(t, ports)
			defer unblock()
			for i := range cap(entered) {
				source, target := fmt.Sprintf("source-%d", i), fmt.Sprintf("slow-%d", i)
				ports.live[source], ports.live[target] = source, target
				if kind == Timer {
					create(t, s, timerRequest(target, "in:1s", target))
				} else {
					create(t, s, sessionRequest(source, target))
				}
			}
			var independent int64
			if kind == Timer {
				independent = create(t, s, timerRequest("independent-target", "in:2s", "independent")).Wake.ID
			} else {
				independent = create(t, s, sessionRequest("independent-source", "independent-target")).Wake.ID
			}
			s.Start(t.Context())
			if kind == Timer {
				clock.advance(time.Second)
				s.notify()
			} else {
				for i := range cap(entered) {
					s.ObserveTurnResult(TurnResult{SessionID: fmt.Sprintf("source-%d", i)})
				}
			}
			for range cap(entered) {
				await(t, entered)
			}
			if kind == Timer {
				clock.advance(time.Second)
				s.notify()
			} else {
				s.ObserveTurnResult(TurnResult{SessionID: "independent-source"})
			}
			if got := receive(t, ports); got.id != "independent-target" {
				t.Fatalf("expected independent delivery while eight targets are blocked, got %+v", got)
			}
			waitRow(t, s, independent, func(r Trigger) bool { return r.State == Done && r.FireCount == 1 })
			unblock()
			if err := s.Stop(t.Context()); err != nil {
				t.Fatal(err)
			}
			for range cap(entered) {
				receive(t, ports)
			}
			noPost(t, ports)
		})
	}
}
