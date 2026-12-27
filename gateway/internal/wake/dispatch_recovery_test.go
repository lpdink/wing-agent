package wake

import (
	"context"
	"errors"
	"strings"
	"sync"
	"testing"
	"testing/synctest"
	"time"
)

func TestFanoutRechecksPendingSubscriptionsAndRecoversFromReadFailure(t *testing.T) {
	ports := newSessions("child", "first", "broken", "updated", "last")
	entered, release := make(chan struct{}), make(chan struct{})
	unblock := sync.OnceFunc(func() { close(release) })
	defer unblock()
	ports.post = func(ctx context.Context, m message) error {
		if m.id == "first" && strings.Contains(m.content, "tool_call_id=one") {
			close(entered)
			select {
			case <-release:
			case <-ctx.Done():
				return ctx.Err()
			}
		}
		return nil
	}
	s, db, _ := testService(t, ports)
	create(t, s, sessionRequest("child", "first"))
	broken := create(t, s, sessionRequest("child", "broken")).Wake
	update := sessionRequest("child", "updated")
	old := create(t, s, update).Wake
	create(t, s, sessionRequest("child", "last"))
	s.Start(t.Context())
	s.ObserveAsk(Ask{SessionID: "child", ToolCallID: "one"})
	await(t, entered)
	// The fact has been planned, but only the first delivery has been claimed.
	execSQL(t, db, `UPDATE wake_trigger SET fire_count = 'damaged' WHERE id = ?`, broken.ID)
	update.Prompt = new("new prompt")
	if r := create(t, s, update); r.Created || r.Wake.ID != old.ID {
		t.Fatalf("replaced subscription %+v", r)
	}
	unblock()
	for _, id := range []string{"first", "last"} {
		if m := receive(t, ports); m.id != id || !strings.Contains(m.content, "tool_call_id=one") {
			t.Fatalf("first fanout to %s: %+v", id, m)
		}
	}
	if s.Metrics().DispatchFailed != 1 {
		t.Fatalf("claim failure not reported: %+v", s.Metrics())
	}
	// A failed scan must not dispatch the prefix or turn a refresh into an insert.
	s.ObserveTurnResult(TurnResult{SessionID: "child", Result: "during damage"})
	waitFor(t, func() bool { return s.Metrics().DispatchFailed == 2 })
	if _, err := createRequest(s, t.Context(), sessionRequest("child", "broken"), "gateway"); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("refresh of unreadable row: %v", err)
	}
	execSQL(t, db, `UPDATE wake_trigger SET fire_count = 0 WHERE id = ?`, broken.ID)
	s.ObserveTurnResult(TurnResult{SessionID: "child", Result: "after repair"})
	stop(t, s)
	for _, id := range []string{"first", "broken", "updated", "last"} {
		want := "after repair"
		if id == "updated" {
			want = "new prompt"
		}
		if m := receive(t, ports); m.id != id || !strings.Contains(m.content, want) {
			t.Fatalf("recovery to %s: %+v", id, m)
		}
	}
	noPost(t, ports)
	rows := s.List(t.Context(), true)
	if len(rows) != 4 || s.Metrics().Session != (DeliveryCounts{Delivered: 6}) {
		t.Fatalf("unexpected recovery: %+v, %+v", rows, s.Metrics())
	}
	for _, r := range rows {
		want := int64(2)
		if r.ID == broken.ID || r.ID == old.ID {
			want = 1
		}
		if r.State != Done || r.FireCount != want {
			t.Fatalf("quota after recovery: %+v", r)
		}
	}
}

func TestMatchingResultSettlesParentBeforeUpstreamPostReturns(t *testing.T) {
	ports := newSessions("leaf", "middle", "root")
	entered, release := make(chan struct{}), make(chan struct{})
	unblock := sync.OnceFunc(func() { close(release) })
	defer unblock()
	var request string
	ports.post = func(ctx context.Context, m message) error {
		if m.id == "middle" {
			request = m.requestID
			close(entered)
			select {
			case <-release:
			case <-ctx.Done():
				return ctx.Err()
			}
		}
		return nil
	}
	s, _, _ := testService(t, ports)
	toMiddle := create(t, s, sessionRequest("leaf", "middle")).Wake.ID
	toRoot := create(t, s, sessionRequest("middle", "root")).Wake.ID
	s.Start(t.Context())
	s.ObserveTurnResult(TurnResult{SessionID: "leaf"})
	await(t, entered)
	s.ObserveTurnResult(TurnResult{SessionID: "middle", RequestID: "prior", Result: "too early"})
	waitFor(t, func() bool { return s.Metrics().Held == 1 })
	// A fast target can publish the result of this very request before Post returns.
	s.ObserveTurnResult(TurnResult{SessionID: "middle", RequestID: request, Result: "integrated"})
	if m := receive(t, ports); m.id != "root" || m.originID != "middle" || !strings.Contains(m.content, "integrated") {
		t.Fatalf("wrong parent result: %+v", m)
	}
	unblock()
	stop(t, s)
	if m := receive(t, ports); m.requestID != request || m.originID != "leaf" {
		t.Fatalf("wrong upstream post: %+v", m)
	}
	noPost(t, ports)
	for _, id := range []int64{toMiddle, toRoot} {
		row, err := s.store.get(t.Context(), id)
		if err != nil || row.State != Done || row.FireCount != 1 {
			t.Errorf("wake #%d settlement: %+v, %v", id, row, err)
		}
	}
	if held := s.Metrics().Held; held != 1 {
		t.Errorf("held %d results, want 1", held)
	}
}

func TestTimerScanRetriesWithoutLosingLiveAsksOrCatchingUpMissedTicks(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ports := newSessions("child", "parent")
		s, db, clock := testService(t, ports)
		create(t, s, sessionRequest("child", "parent"))
		timer := create(t, s, timerRequest("parent", "every:1m", "tick")).Wake
		execSQL(t, db, `UPDATE wake_trigger SET next_fire_at_ms = 'damaged' WHERE id = ?`, timer.ID)
		clock.advance(time.Hour)
		// The worker retries on Go time while the injected schedule clock stays frozen.
		retryDue := time.After(time.Second)
		s.Start(t.Context())
		synctest.Wait()
		if failed := s.Metrics().DispatchFailed; failed != 1 {
			t.Fatalf("initial scan failures = %d, want 1", failed)
		}
		s.ObserveAsk(Ask{SessionID: "child", ToolCallID: "live"})
		if m := receive(t, ports); !strings.Contains(m.content, "tool_call_id=live") {
			t.Fatalf("unexpected post during timer outage: %+v", m)
		}
		synctest.Wait()
		execSQL(t, db, `UPDATE wake_trigger SET next_fire_at_ms = ? WHERE id = ?`, clock.now().Add(-time.Hour).UnixMilli(), timer.ID)
		deadline := clock.now().Add(time.Minute).UnixMilli()
		<-retryDue
		synctest.Wait()
		row, err := s.store.get(t.Context(), timer.ID)
		if err != nil || row.State != Active || row.FireCount != 0 || value(row.NextFireAtMS) != deadline {
			t.Fatalf("schedule after retry: state=%s fires=%d next=%d, want active, 0, %d: %v",
				row.State, row.FireCount, value(row.NextFireAtMS), deadline, err)
		}
		noPost(t, ports)
		clock.advance(time.Minute)
		s.notify()
		if m := receive(t, ports); m.content != "[wing] scheduled wake (every:1m, #1)\n\ntick" {
			t.Fatalf("first live tick: %+v", m)
		}
		waitRow(t, s, timer.ID, func(r Trigger) bool {
			return r.FireCount == 1 && value(r.NextFireAtMS) == deadline+60000
		})
	})
}

func TestForcedStopReportsUnsettledAskAndDiscardsQueuedDoneOnRestart(t *testing.T) {
	ports := newSessions("child", "parent")
	entered := make(chan struct{})
	ports.post = func(ctx context.Context, m message) error {
		if strings.Contains(m.content, "tool_call_id=pending") {
			close(entered)
			<-ctx.Done()
			return ctx.Err()
		}
		return nil
	}
	s, _, _ := testService(t, ports)
	id := create(t, s, sessionRequest("child", "parent")).Wake.ID
	s.Start(t.Context())
	s.ObserveAsk(Ask{SessionID: "child", ToolCallID: "pending"})
	await(t, entered)
	if !s.ObserveTurnResult(TurnResult{SessionID: "child", Result: "obsolete"}) {
		t.Fatal("done was refused before shutdown")
	}
	canceled, cancel := context.WithCancel(t.Context())
	cancel()
	if err := s.Stop(canceled); !errors.Is(err, context.Canceled) {
		t.Fatalf("forced stop: %v", err)
	}
	join, release := context.WithTimeout(t.Context(), 3*time.Second)
	defer release()
	if err := s.Stop(join); !errors.Is(err, ErrUnsettled) || !errors.Is(err, context.Canceled) {
		t.Fatalf("lost ask was not reported: %v", err)
	}
	if row, err := s.store.get(t.Context(), id); err != nil || row.State != Active || row.FireCount != 0 || row.LastError != nil {
		t.Fatalf("shutdown consumed the subscription: %+v, %v", row, err)
	}
	s.Start(t.Context())
	s.ObserveTurnResult(TurnResult{SessionID: "child", Result: "new result"})
	stop(t, s)
	if m := receive(t, ports); !strings.Contains(m.content, "new result") {
		t.Fatalf("stale fact replayed after restart: %+v", m)
	}
	noPost(t, ports)
	if row, err := s.store.get(t.Context(), id); err != nil || row.State != Done || row.FireCount != 1 {
		t.Fatalf("wrong restart settlement: %+v, %v", row, err)
	}
}
