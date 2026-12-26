package wake

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func testService(t *testing.T, ports SessionPorts) (*Service, DB, *testClock) {
	t.Helper()
	clock := &testClock{}
	clock.ms.Store(time.Date(2026, 3, 1, 12, 0, 0, 0, time.UTC).UnixMilli())
	db := openDB(t, filepath.Join(t.TempDir(), "wing.db"))
	s := New(db, ports, quietOptions(clock))
	t.Cleanup(func() { stop(t, s) })
	return s, db, clock
}

func TestAskAndRefreshKeepIntentAndAccounting(t *testing.T) {
	ports := newSessions("child", "parent")
	s, _, _ := testService(t, ports)
	r := sessionRequest("child", "parent")
	r.OnEvents, r.Times = new(" ASK , Done,ask "), new(int64(2))
	created := create(t, s, r)
	if !created.Created || created.Wake.OnEvents != "done,ask" {
		t.Fatalf("create %+v", created)
	}
	s.Start(t.Context())
	s.ObserveAsk(Ask{SessionID: "child", ToolCallID: "call-1", Questions: []Question{{
		ID: "color", Header: " Color ", Question: " Which color? ", Options: []Option{{"red"}, {""}, {" blue "}},
	}, {ID: "size", Question: "Size?", Options: []Option{{"L"}}}}})
	first := receive(t, ports)
	if first.content != "[wing] session child is waiting for your answer (tool_call_id=call-1)\n\nQuestion:\n- [Color] Which color?  (red / blue)\n- Size?  (L)\n\nAnswer: wing run -r child --tool-call-id call-1 -p \"<header>: <answer>  # 每题一行\"" {
		t.Fatalf("ask delivery %q", first.content)
	}
	row := waitRow(t, s, created.Wake.ID, func(r Trigger) bool { return r.FireCount == 1 })
	if row.State != Active || value(row.RemainingDone) != 2 {
		t.Fatalf("ask consumed budget %+v", row)
	}

	r.Prompt, r.Times = new("  use $child literally\n"), nil
	again := create(t, s, r)
	if again.Created || again.Wake.ID != created.Wake.ID || again.Wake.FireCount != 1 || value(again.Wake.Prompt) != *r.Prompt {
		t.Fatalf("refresh %+v", again)
	}
	implicit := create(t, s, sessionRequest("child", "parent"))
	if implicit.Created || implicit.Wake.ID != again.Wake.ID || value(implicit.Wake.Prompt) != *r.Prompt {
		t.Fatalf("implicit refresh %+v", implicit)
	}
	for wantCount := int64(2); wantCount <= 3; wantCount++ {
		s.ObserveTurnResult(TurnResult{SessionID: "child", Subtype: "error_max_turns"})
		m := receive(t, ports)
		if m.content != *r.Prompt || m.requestID == first.requestID {
			t.Fatalf("custom delivery %+v", m)
		}
		waitRow(t, s, created.Wake.ID, func(r Trigger) bool { return r.FireCount == wantCount })
	}
	if len(ProjectList(s.List(t.Context(), false), s.clock().Location()).Wakes) != 0 || ProjectList(s.List(t.Context(), true), s.clock().Location()).Wakes[0].State != Done || s.Metrics().Session.Delivered != 3 {
		t.Fatal("terminal session trigger is still armed or has incorrect metrics")
	}
}

func TestQuiescenceFollowsDoneEdgesAndIgnoresTimersAndAskEdges(t *testing.T) {
	ports := newSessions("leaf", "child", "middle", "parent", "ask-only")
	ports.busy["leaf"] = true
	ports.busy["ask-only"] = true
	s, _, _ := testService(t, ports)
	watch := create(t, s, sessionRequest("middle", "parent")).Wake
	create(t, s, sessionRequest("child", "middle"))
	create(t, s, sessionRequest("leaf", "child"))
	cycle := sessionRequest("middle", "child")
	cycle.OnEvents = new("done")
	create(t, s, cycle)
	r := sessionRequest("ask-only", "middle")
	r.OnEvents = new("ask")
	create(t, s, r)
	create(t, s, timerRequest("middle", "every:1d", "heartbeat"))
	s.Start(t.Context())

	s.ObserveTurnResult(TurnResult{SessionID: "middle", Result: "dispatched work"})
	waitFor(t, func() bool { return s.Metrics().Held == 1 })
	noPost(t, ports)
	s.ObserveAsk(Ask{SessionID: "middle", ToolCallID: "ask", Questions: []Question{{ID: "one", Question: "Ship it?"}}})
	if m := receive(t, ports); m.id != "parent" || !strings.Contains(m.content, `-p "one: <answer>"`) {
		t.Fatalf("ask bypassed incorrectly: %+v", m)
	}
	waitRow(t, s, watch.ID, func(r Trigger) bool { return r.FireCount == 1 })
	ports.mu.Lock()
	ports.busy["leaf"] = false
	ports.mu.Unlock()

	s.ObserveTurnResult(TurnResult{SessionID: "middle", Result: "queued successor", WillRunAgain: true})
	waitFor(t, func() bool { return s.Metrics().Held == 2 })
	noPost(t, ports)
	s.ObserveTurnResult(TurnResult{SessionID: "middle", Result: "fully settled"})
	if m := receive(t, ports); m.id != "parent" || !strings.Contains(m.content, "Last message:\nfully settled") {
		t.Fatalf("settled delivery %+v", m)
	}
	if m := receive(t, ports); m.id != "child" {
		t.Fatalf("cycle-side delivery %+v", m)
	}
	waitRow(t, s, watch.ID, func(r Trigger) bool { return r.State == Done && r.FireCount == 2 })
}

func TestQuiescenceReadFailureStillDeliversAndTruncates(t *testing.T) {
	ports := newSessions("child", "parent")
	ports.runError = errors.New("run state unreadable")
	s, _, _ := testService(t, ports)
	create(t, s, sessionRequest("child", "parent"))
	s.Start(t.Context())
	long := strings.Repeat("龙", 2004)
	s.ObserveTurnResult(TurnResult{SessionID: "child", Subtype: "error_during_execution", Result: long})
	m := receive(t, ports)
	if !strings.Contains(m.content, "Last message:\n"+strings.Repeat("龙", 2000)+"…\n") || strings.Contains(m.content, long) {
		t.Fatalf("incorrect truncation of %d bytes", len(m.content))
	}
}

func TestVanishedAndArchivedTargetsFailAfterRestart(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	db := openDB(t, path)
	clock := &testClock{}
	ports := newSessions("memory", "cold", "live")
	s := New(db, ports, quietOptions(clock))
	ghost := create(t, s, timerRequest("memory", "in:1s", "gone")).Wake
	archived := create(t, s, timerRequest("cold", "in:1s", "archived")).Wake
	live := create(t, s, timerRequest("live", "in:1s", "okay")).Wake
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	ports = newSessions("live")
	ports.archived["cold"] = true
	clock.advance(time.Minute)
	s = New(openDB(t, path), ports, quietOptions(clock))
	s.Start(t.Context())
	t.Cleanup(func() { stop(t, s) })
	if m := receive(t, ports); m.id != "live" {
		t.Fatalf("unexpected recovered post %+v", m)
	}
	for _, tc := range []struct {
		id   int64
		text string
	}{{ghost.ID, "LookupError"}, {archived.ID, "target session cold is archived (restore it to resume wake-ups)"}} {
		r := waitRow(t, s, tc.id, func(r Trigger) bool { return r.State == Failed })
		if r.FireCount != 0 || r.NextFireAtMS != nil || r.LastFireAtMS != nil || !strings.Contains(value(r.LastError), tc.text) {
			t.Fatalf("failure row %+v", r)
		}
	}
	waitRow(t, s, live.ID, func(r Trigger) bool { return r.State == Done })
	if got := s.Metrics().Timer; got != (DeliveryCounts{Delivered: 1, Failed: 2}) {
		t.Fatalf("timer metrics %+v", got)
	}
	noPost(t, ports)
}

func TestLostTimerWriteStallsUntilReopen(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	db := openDB(t, path)
	clock := &testClock{}
	ports := newSessions("parent")
	s := New(db, ports, quietOptions(clock))
	lost := create(t, s, timerRequest("parent", "in:1s", "unconfirmed")).Wake
	next := create(t, s, timerRequest("parent", "in:2s", "next")).Wake
	execSQL(t, db, fmt.Sprintf(`CREATE TRIGGER lose_timer_write BEFORE UPDATE ON wake_trigger
 WHEN OLD.id = %d BEGIN SELECT RAISE(IGNORE); END`, lost.ID))
	s.Start(t.Context())
	t.Cleanup(func() { stop(t, s) })
	clock.advance(time.Second)
	s.notify()
	if m := receive(t, ports); !strings.HasSuffix(m.content, "unconfirmed") {
		t.Fatalf("first delivery %+v", m)
	}
	waitFor(t, func() bool { return s.Metrics().WriteLost == 1 })
	clock.advance(time.Second)
	s.notify()
	if m := receive(t, ports); !strings.HasSuffix(m.content, "next") {
		t.Fatalf("stalled timer fired again: %+v", m)
	}
	waitRow(t, s, next.ID, func(r Trigger) bool { return r.State == Done })
	waitRow(t, s, lost.ID, func(r Trigger) bool { return r.State == Active && r.FireCount == 0 })
	stop(t, s)
	execSQL(t, db, "DROP TRIGGER lose_timer_write")
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	restarted := New(openDB(t, path), ports, quietOptions(clock))
	restarted.Start(t.Context())
	t.Cleanup(func() { stop(t, restarted) })
	if m := receive(t, ports); !strings.HasSuffix(m.content, "unconfirmed") {
		t.Fatalf("recovered delivery %+v", m)
	}
	waitRow(t, restarted, lost.ID, func(r Trigger) bool { return r.State == Done && r.FireCount == 1 })
	noPost(t, ports)
}

func TestStalledSessionIsExcludedFromReverseGraphAndRefreshRearms(t *testing.T) {
	ports := newSessions("child", "middle", "parent")
	s, db, _ := testService(t, ports)
	lost := create(t, s, sessionRequest("child", "middle")).Wake
	up := create(t, s, sessionRequest("middle", "parent")).Wake
	execSQL(t, db, fmt.Sprintf(`CREATE TRIGGER lose_session_write BEFORE UPDATE OF fire_count ON wake_trigger
 WHEN OLD.id = %d BEGIN SELECT RAISE(ABORT, 'disk write failed'); END`, lost.ID))
	s.Start(t.Context())
	s.ObserveAsk(Ask{SessionID: "child", ToolCallID: "one"})
	if m := receive(t, ports); m.id != "middle" {
		t.Fatalf("ask delivered to %q", m.id)
	}
	waitFor(t, func() bool { return s.Metrics().WriteLost == 1 })
	ports.mu.Lock()
	ports.busy["child"] = true
	ports.mu.Unlock()
	s.ObserveAsk(Ask{SessionID: "child", ToolCallID: "stalled"})
	s.ObserveTurnResult(TurnResult{SessionID: "middle"})
	if m := receive(t, ports); m.id != "parent" {
		t.Fatalf("stalled subscription still firing: %+v", m)
	}
	waitRow(t, s, up.ID, func(r Trigger) bool { return r.State == Done })
	noPost(t, ports)
	execSQL(t, db, "DROP TRIGGER lose_session_write")
	again := create(t, s, sessionRequest("child", "middle"))
	if again.Created || again.Wake.ID != lost.ID {
		t.Fatalf("stalled refresh %+v", again)
	}
	s.ObserveAsk(Ask{SessionID: "child", ToolCallID: "rearmed"})
	if m := receive(t, ports); m.id != "middle" || !strings.Contains(m.content, "tool_call_id=rearmed") {
		t.Fatalf("rearmed delivery %+v", m)
	}
	waitRow(t, s, lost.ID, func(r Trigger) bool { return r.FireCount == 1 && r.State == Active })
}

func TestConcurrentCancelWinsOverInFlightSettlement(t *testing.T) {
	ports := newSessions("child", "middle", "parent")
	entered, release := make(chan struct{}), make(chan struct{})
	ports.post = func(ctx context.Context, m message) error {
		if m.id == "middle" {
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
	inFlight := create(t, s, sessionRequest("child", "middle")).Wake
	queued := create(t, s, sessionRequest("child", "parent")).Wake
	marker := create(t, s, sessionRequest("middle", "parent")).Wake
	s.Start(t.Context())
	s.ObserveTurnResult(TurnResult{SessionID: "child"})
	select {
	case <-entered:
	case <-time.After(3 * time.Second):
		t.Fatal("post was never claimed")
	}
	for _, id := range []int64{inFlight.ID, queued.ID} {
		if ok, err := s.Cancel(t.Context(), id); err != nil || !ok {
			t.Fatalf("cancel %d: %v, %v", id, ok, err)
		}
	}
	close(release)
	m := receive(t, ports)
	if m.id != "middle" {
		t.Fatalf("the in-flight post should finish, got %+v", m)
	}
	s.ObserveTurnResult(TurnResult{SessionID: "middle", RequestID: m.requestID, Result: "marker"})
	if m := receive(t, ports); !strings.Contains(m.content, "marker") {
		t.Fatalf("unclaimed post escaped cancellation %+v", m)
	}
	waitRow(t, s, marker.ID, func(r Trigger) bool { return r.State == Done })
	for _, id := range []int64{inFlight.ID, queued.ID} {
		waitRow(t, s, id, func(r Trigger) bool { return r.State == Canceled && r.FireCount == 0 })
	}
	if s.Metrics().WriteLost != 0 {
		t.Fatal("canceled in-flight row was reported as a lost write")
	}
}

func TestArchiveCancelsBothSidesOrReportsWriteLoss(t *testing.T) {
	ports := newSessions("child", "parent", "archive")
	ports.live["ALIAS"] = "archive"
	s, db, _ := testService(t, ports)
	out := create(t, s, sessionRequest("ALIAS", "parent")).Wake
	in := create(t, s, sessionRequest("child", "ALIAS")).Wake
	timer := create(t, s, timerRequest("ALIAS", "in:1d", "timer")).Wake
	if value(out.SourceSessionID) != "archive" || in.TargetSessionID != "archive" || timer.TargetSessionID != "archive" {
		t.Fatal("canonical session IDs were not used")
	}
	execSQL(t, db, fmt.Sprintf(`CREATE TRIGGER lose_cancel BEFORE UPDATE OF state ON wake_trigger
 WHEN OLD.id = %d BEGIN SELECT RAISE(IGNORE); END`, timer.ID))
	if ok, err := s.Cancel(t.Context(), timer.ID); ok || !errors.Is(err, ErrUnavailable) {
		t.Fatalf("lost cancel: %v, %v", ok, err)
	}
	if n := s.CancelForSession(t.Context(), "archive"); n != 0 || len(ProjectList(s.List(t.Context(), false), s.clock().Location()).Wakes) != 3 || s.Metrics().WriteLost != 2 {
		t.Fatalf("archive falsely confirmed cancellation of %d rows", n)
	}
	execSQL(t, db, "DROP TRIGGER lose_cancel")
	if n := s.CancelForSession(t.Context(), "archive"); n != 3 {
		t.Fatalf("archive canceled %d wakes", n)
	}
	for _, r := range ProjectList(s.List(t.Context(), true), s.clock().Location()).Wakes {
		if r.State != Canceled || r.NextFireAt != nil || r.FireCount != 0 {
			t.Fatalf("archive row %+v", r)
		}
	}
	if ok, err := s.Cancel(t.Context(), 999); ok || !errors.Is(err, ErrNotFound) {
		t.Fatalf("missing ID: %v, %v", ok, err)
	}
}

func TestConcurrentRegistrationsLeaveOneSubscription(t *testing.T) {
	ports := newSessions("child", "parent")
	s, _, _ := testService(t, ports)
	const count = 16
	var wg sync.WaitGroup
	results := make(chan CreateResponse, count)
	for range count {
		wg.Go(func() {
			result, err := createRequest(s, t.Context(), sessionRequest("child", "parent"), "gateway")
			if err != nil {
				t.Error(err)
				return
			}
			results <- result
		})
	}
	wg.Wait()
	close(results)
	var inserted int
	for r := range results {
		if r.Created {
			inserted++
		}
		if r.Wake.ID != 1 {
			t.Errorf("unexpected wake ID %d", r.Wake.ID)
		}
	}
	if inserted != 1 || len(ProjectList(s.List(t.Context(), true), s.clock().Location()).Wakes) != 1 {
		t.Fatalf("created %d subscriptions", inserted)
	}
}

func TestUnavailableReturnsEmptyArrayAndLogs(t *testing.T) {
	var logs bytes.Buffer
	s := New(nil, newSessions("target"), Options{Logger: slog.New(slog.NewTextHandler(&logs, nil))})
	s.Start(t.Context())
	waitFor(t, func() bool {
		s.mu.Lock()
		defer s.mu.Unlock()
		return s.run == nil
	})
	if !strings.Contains(logs.String(), "wake disabled") {
		t.Fatalf("unavailable startup logs %q", logs.String())
	}
	if _, err := createRequest(s, t.Context(), timerRequest("target", "in:1s", "x"), "gateway"); !errors.Is(err, ErrUnavailable) || !strings.Contains(err.Error(), "wing.db") {
		t.Fatalf("unavailable create %v", err)
	}
	if ok, err := s.Cancel(t.Context(), 1); ok || !errors.Is(err, ErrUnavailable) {
		t.Fatalf("unavailable cancel %v, %v", ok, err)
	}
	for _, all := range []bool{false, true} {
		body, err := json.Marshal(ProjectList(s.List(t.Context(), all), s.clock().Location()))
		if string(body) != `{"wakes":[]}` || err != nil {
			t.Fatalf("unavailable list %s, %v", body, err)
		}
	}
}

func TestWakeWireAndValidation(t *testing.T) {
	ports := newSessions("target", "source")
	ports.archived["archived"] = true
	s, _, _ := testService(t, ports)
	cases := []struct {
		label, input, detail string
		kind                 error
	}{
		{"bad kind", `{"kind":"bogus","target_session_id":"target"}`, "kind", ErrValidation},
		{"missing target", `{"kind":"session"}`, "target_session_id", ErrValidation},
		{"missing source", `{"kind":"session","target_session_id":"target"}`, "requires source_session_id", ErrInvalid},
		{"self", `{"kind":"session","target_session_id":"target","source_session_id":"target"}`, "must differ", ErrInvalid},
		{"archived target", `{"kind":"timer","target_session_id":"archived"}`, "is archived", ErrNotFound},
		{"missing target", `{"kind":"timer","target_session_id":"missing"}`, "not found", ErrNotFound},
		{"bad event", `{"kind":"timer","target_session_id":"target","on_events":"done,error"}`, "unknown on_events", ErrInvalid},
		{"missing prompt", `{"kind":"timer","target_session_id":"target","spec":"in:5s"}`, "requires a prompt", ErrInvalid},
		{"timer source", `{"kind":"timer","target_session_id":"target","source_session_id":"source","spec":"in:5s","prompt":"x"}`, "does not take source_session_id", ErrInvalid},
		{"timer spec", `{"kind":"timer","target_session_id":"target","spec":"  ","prompt":"x"}`, "requires a spec", ErrInvalid},
		{"blank target", `{"kind":"timer","target_session_id":" "}`, "target_session_id is required", ErrInvalid},
		{"one shot quota", `{"kind":"timer","target_session_id":"target","spec":"in:5s","prompt":"x","times":2.0}`, "only applies to recurring", ErrInvalid},
		{"negative quota", `{"kind":"timer","target_session_id":"target","spec":"every:5s","prompt":"x","times":-1}`, "times must be >= 1", ErrInvalid},
	}
	for _, tc := range cases {
		t.Run(tc.label, func(t *testing.T) {
			var req CreateRequest
			if err := json.Unmarshal([]byte(tc.input), &req); err != nil {
				t.Fatal(err)
			}
			if _, err := createRequest(s, t.Context(), req, "gateway"); !errors.Is(err, tc.kind) || !strings.Contains(err.Error(), tc.detail) {
				t.Fatalf("invalid request error %v", err)
			}
		})
	}
	if len(ports.durable) != 0 || len(ProjectList(s.List(t.Context(), true), s.clock().Location()).Wakes) != 0 {
		t.Fatal("invalid request left durable state")
	}
	var req CreateRequest
	if err := json.Unmarshal([]byte(`{"kind":"timer","target_session_id":"target","spec":"every:90m","prompt":"x","times":" +02.00 "}`), &req); err != nil || value(req.Times) != 2 {
		t.Fatalf("decode create %+v, %v", req, err)
	}
	result := create(t, s, req)
	body, err := json.Marshal(result)
	want := `{"wake":{"id":1,"kind":"timer","target_session_id":"target","source_session_id":null,"on_events":"done,ask","spec":"every:1h30m","prompt":"x","state":"active","fire_count":0,"last_fire_at":null,"last_error":null,"created_at":"2026-03-01T12:00:00","next_fire_at":"2026-03-01T13:30:00"},"created":true}`
	if err != nil || string(body) != want {
		t.Fatalf("wire shape %s, %v", body, err)
	}
	for _, raw := range []string{`1.5`, `"many"`, `"0x20"`, `[1]`, `9223372036854775808`} {
		var cancel CancelRequest
		if err := json.Unmarshal([]byte(`{"id":`+raw+`}`), &cancel); err == nil {
			t.Errorf("accepted invalid integer %s", raw)
		}
	}
	var cancel CancelRequest
	if err := json.Unmarshal([]byte(`{"id":1e0}`), &cancel); err != nil || value(cancel.ID) != 1 {
		t.Fatalf("decode cancel %+v, %v", cancel, err)
	}
	if ok, err := ParseAll("YeS"); err != nil || !ok {
		t.Fatalf("parse all true %v, %v", ok, err)
	}
	if ok, err := ParseAll("off"); err != nil || ok {
		t.Fatalf("parse all false %v, %v", ok, err)
	}
	if _, err := ParseAll(""); !errors.Is(err, ErrValidation) {
		t.Fatalf("empty all %v", err)
	}
}
