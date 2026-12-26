package wake

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

func await(t *testing.T, ch <-chan struct{}) {
	t.Helper()
	select {
	case <-ch:
	case <-time.After(3 * time.Second):
		t.Fatal("barrier not reached")
	}
}

func TestSlowTimerDoesNotBlockIndependentAskTimerOrDrain(t *testing.T) {
	ports := newSessions("child", "parent", "slow", "later")
	entered, release := make(chan struct{}), make(chan struct{})
	ports.post = func(ctx context.Context, m message) error {
		if m.id == "slow" {
			close(entered)
			select {
			case <-release:
			case <-ctx.Done():
				return ctx.Err()
			}
		}
		return nil
	}
	s, _, clock := testService(t, ports)
	slow := create(t, s, timerRequest("slow", "at:2026-02-28", "slow"))
	later := create(t, s, timerRequest("later", "in:1s", "later"))
	watch := create(t, s, sessionRequest("child", "parent"))
	s.Start(t.Context())
	await(t, entered)
	clock.advance(2 * time.Second)
	if !s.ObserveAsk(Ask{SessionID: "child", ToolCallID: "question"}) {
		t.Fatal("ask not accepted")
	}
	got := map[string]bool{receive(t, ports).id: true, receive(t, ports).id: true}
	if !got["parent"] || !got["later"] {
		t.Fatalf("unexpected posts while slow timer was blocked: %v", got)
	}
	if !s.ObserveTurnResult(TurnResult{SessionID: "child", Result: "at shutdown"}) {
		t.Fatal("done not accepted")
	}
	stopped := make(chan error, 1)
	go func() { stopped <- s.Stop(t.Context()) }()
	if m := receive(t, ports); m.id != "parent" || !strings.Contains(m.content, "at shutdown") {
		t.Fatalf("accepted done did not drain %+v", m)
	}
	select {
	case err := <-stopped:
		t.Fatalf("shutdown did not wait for in-flight timer: %v", err)
	default:
	}
	close(release)
	if err := <-stopped; err != nil {
		t.Fatal(err)
	}
	for id, count := range map[int64]int64{slow.Wake.ID: 1, later.Wake.ID: 1, watch.Wake.ID: 2} {
		waitRow(t, s, id, func(r Trigger) bool { return r.State == Done && r.FireCount == count })
	}
	if s.ObserveAsk(Ask{SessionID: "child"}) {
		t.Fatal("observation admitted after shutdown")
	}
}

func TestDeferredParentDoneSurvivesUpstreamFailureOrCancellation(t *testing.T) {
	for _, cancel := range []bool{false, true} {
		t.Run(fmt.Sprint(cancel), func(t *testing.T) {
			ports := newSessions("leaf", "middle", "parent")
			entered, release := make(chan struct{}), make(chan struct{})
			ports.post = func(ctx context.Context, m message) error {
				if m.id != "middle" {
					return nil
				}
				close(entered)
				select {
				case <-release:
					return errors.New("could not accept downstream done")
				case <-ctx.Done():
					return ctx.Err()
				}
			}
			s, _, _ := testService(t, ports)
			parent := create(t, s, sessionRequest("middle", "parent"))
			child := create(t, s, sessionRequest("leaf", "middle"))
			s.Start(t.Context())
			s.observe(observed{source: "middle", kind: Done, envelope: "final middle done"},
				observed{source: "leaf", kind: Done, envelope: "leaf done"})
			await(t, entered)
			noPost(t, ports)
			want := Failed
			if cancel {
				want = Canceled
				if ok, err := s.Cancel(t.Context(), child.Wake.ID); err != nil || !ok {
					t.Fatalf("cancel %v %v", ok, err)
				}
			}
			close(release)
			if m := receive(t, ports); m.id != "parent" || m.content != "final middle done" {
				t.Fatalf("deferred parent notice %+v", m)
			}
			waitRow(t, s, parent.Wake.ID, func(r Trigger) bool { return r.State == Done && r.FireCount == 1 })
			waitRow(t, s, child.Wake.ID, func(r Trigger) bool { return r.State == want && r.FireCount == 0 })
			if got := s.Metrics().Held; got != 1 {
				t.Fatalf("held metrics %d", got)
			}
		})
	}
}

func TestRefreshIsolatedFromOlderSuccessAndFailure(t *testing.T) {
	for _, fails := range []bool{false, true} {
		t.Run(fmt.Sprint(fails), func(t *testing.T) {
			ports := newSessions("child", "parent")
			entered, release := make(chan struct{}), make(chan struct{})
			ports.post = func(ctx context.Context, m message) error {
				if m.content != "old" {
					return nil
				}
				close(entered)
				select {
				case <-release:
					if fails {
						return errors.New("old rejected")
					}
					return nil
				case <-ctx.Done():
					return ctx.Err()
				}
			}
			s, _, _ := testService(t, ports)
			req := sessionRequest("child", "parent")
			req.Prompt, req.Times = new("old"), new(int64(2))
			first := create(t, s, req)
			s.Start(t.Context())
			s.ObserveTurnResult(TurnResult{SessionID: "child"})
			await(t, entered)
			req.Prompt, req.Times = new("new"), new(int64(1))
			updated := create(t, s, req)
			if updated.Created || updated.Wake.ID != first.Wake.ID {
				t.Fatalf("refresh %+v", updated)
			}
			close(release)
			count := int64(0)
			if !fails {
				count = 1
				if m := receive(t, ports); m.content != "old" {
					t.Fatalf("old delivery %+v", m)
				}
			} else {
				waitFor(t, func() bool { return s.Metrics().Session.Failed == 1 })
			}
			waitRow(t, s, first.Wake.ID, func(r Trigger) bool { return r.State == Active && r.FireCount == count && value(r.RemainingDone) == 1 })
			s.ObserveTurnResult(TurnResult{SessionID: "child"})
			if m := receive(t, ports); m.content != "new" {
				t.Fatalf("new delivery %+v", m)
			}
			waitRow(t, s, first.Wake.ID, func(r Trigger) bool { return r.State == Done && r.FireCount == count+1 && r.LastError == nil })
		})
	}
}

type firstReadFailure struct {
	DB
	attempts atomic.Int64
	failed   chan struct{}
}

func (d *firstReadFailure) WithConn(ctx context.Context, busy time.Duration, fn func(*sqlite.Queries) error) error {
	if d.attempts.Add(1) == 1 {
		close(d.failed)
		return errors.New("transient startup read")
	}
	return d.DB.WithConn(ctx, busy, fn)
}

func TestStartupReadRecoversAndObservationsRespectActivationSequence(t *testing.T) {
	ports := newSessions("child", "parent", "marker")
	db := openDB(t, filepath.Join(t.TempDir(), "wing.db"))
	first := &firstReadFailure{DB: db, failed: make(chan struct{})}
	clock := &testClock{}
	clock.ms.Store(time.Date(2026, 3, 1, 12, 0, 0, 0, time.UTC).UnixMilli())
	s := New(first, ports, quietOptions(clock))
	t.Cleanup(func() { stop(t, s) })
	s.Start(t.Context())
	await(t, first.failed)
	if !s.ObserveTurnResult(TurnResult{SessionID: "child", Result: "before registration"}) {
		t.Fatal("source observation was dropped during startup recovery")
	}
	watch := create(t, s, sessionRequest("child", "parent"))
	timer := create(t, s, timerRequest("marker", "at:2026-02-28", "startup recovered"))
	if m := receive(t, ports); m.id != "marker" {
		t.Fatalf("old fact consumed the subscription %+v", m)
	}
	waitRow(t, s, timer.Wake.ID, func(r Trigger) bool { return r.State == Done })
	waitRow(t, s, watch.Wake.ID, func(r Trigger) bool { return r.State == Active && r.FireCount == 0 })
	if ok, err := s.Cancel(t.Context(), watch.Wake.ID); err != nil || !ok {
		t.Fatalf("cancel first registration %v, %v", ok, err)
	}
	s.ObserveTurnResult(TurnResult{SessionID: "child", Result: "before reregistration"})
	watch = create(t, s, sessionRequest("child", "parent"))
	s.ObserveTurnResult(TurnResult{SessionID: "child", Result: "after reregistration"})
	if m := receive(t, ports); m.id != "parent" || !strings.Contains(m.content, "after reregistration") {
		t.Fatalf("activation fence %+v", m)
	}
	waitRow(t, s, watch.Wake.ID, func(r Trigger) bool { return r.State == Done && r.FireCount == 1 })
}

func TestPythonAliasRowsReconcileAndArchiveByCanonicalID(t *testing.T) {
	for _, duplicates := range []bool{false, true} {
		t.Run(fmt.Sprint(duplicates), func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "wing.db")
			script, err := os.ReadFile("testdata/python_alias.sql")
			if err != nil {
				t.Fatal(err)
			}
			old, err := sql.Open("sqlite", path)
			if err != nil {
				t.Fatal(err)
			}
			if _, err := old.ExecContext(t.Context(), string(script)); err != nil {
				old.Close()
				t.Fatal(err)
			}
			if err := old.Close(); err != nil {
				t.Fatal(err)
			}
			db := openDB(t, path)
			wantID, budget, prompt := int64(2), int64(3), "newer handoff"
			if !duplicates {
				execSQL(t, db, "DELETE FROM wake_trigger WHERE id = 2")
				wantID, budget, prompt = 1, 2, "old handoff"
			}
			ports := newSessions("Team-V", "Parent-V")
			ports.live["team-v"], ports.live["parent-v"] = "Team-V", "Parent-V"
			clock := &testClock{}
			clock.ms.Store(1796829220000)
			s := New(db, ports, quietOptions(clock))
			s.Start(t.Context())
			t.Cleanup(func() { stop(t, s) })
			out := create(t, s, sessionRequest("Team-V", "Parent-V"))
			if out.Created || out.Wake.ID != wantID || value(out.Wake.Prompt) != prompt {
				t.Fatalf("legacy refresh %+v", out)
			}
			s.ObserveTurnResult(TurnResult{SessionID: "Team-V"})
			if m := receive(t, ports); m.id != "Parent-V" || m.content != prompt {
				t.Fatalf("legacy wake %+v", m)
			}
			waitRow(t, s, wantID, func(r Trigger) bool {
				return r.FireCount == 1 && value(r.RemainingDone) == budget-1 && value(r.CreatedBy) == "gateway"
			})
			if n := s.CancelForSession(t.Context(), "Parent-V"); n != 2 {
				t.Fatalf("archive canceled %d", n)
			}
			for _, r := range s.List(t.Context(), true) {
				if r.State != Canceled || r.NextFireAtMS != nil {
					t.Fatalf("legacy wake not canceled %+v", r)
				}
			}
		})
	}
}

func TestWireKeysAndFloatInt64Boundary(t *testing.T) {
	var cancel CancelRequest
	if err := json.Unmarshal([]byte(`{"id":1,"ID":2}`), &cancel); err != nil || value(cancel.ID) != 1 {
		t.Fatalf("variant ID changed cancellation: %+v, %v", cancel, err)
	}
	if err := json.Unmarshal([]byte(`{"ID":2}`), &cancel); err != nil || cancel.ID != nil {
		t.Fatalf("variant ID was decoded: %+v, %v", cancel, err)
	}
	var req CreateRequest
	if err := json.Unmarshal([]byte(`{"KIND":"timer","TARGET_SESSION_ID":"parent","PROMPT":"stray"}`), &req); err != nil {
		t.Fatal(err)
	}
	if _, err := req.Registration(); !errors.Is(err, ErrValidation) {
		t.Fatalf("variant create fields accepted: %+v, %v", req, err)
	}
	for _, raw := range []string{`-9223372036854775809.0`, `-9223372036854775808.0`, `9223372036854775807.0`} {
		if err := json.Unmarshal([]byte(`{"id":`+raw+`}`), &cancel); err == nil {
			t.Errorf("accepted out-of-range float %s", raw)
		}
	}
	if err := json.Unmarshal([]byte(`{"id":-9223372036854775808}`), &cancel); err != nil || value(cancel.ID) != -1<<63 {
		t.Fatalf("exact minimum integer rejected %+v, %v", cancel, err)
	}
}

type blockedWrite struct {
	DB
	armed            atomic.Bool
	entered, release chan struct{}
}

func (d *blockedWrite) WithTx(ctx context.Context, busy time.Duration, fn func(*sqlite.Queries) error) error {
	if d.armed.CompareAndSwap(true, false) {
		close(d.entered)
		select {
		case <-d.release:
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	return d.DB.WithTx(ctx, busy, fn)
}

func TestMutationAdmissionHonorsDeadlineAndAcceptedShutdownCanSettle(t *testing.T) {
	ports := newSessions("target")
	enteredPost, releasePost := make(chan struct{}), make(chan struct{})
	ports.post = func(ctx context.Context, _ message) error {
		close(enteredPost)
		select {
		case <-releasePost:
			return nil
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	db := &blockedWrite{DB: openDB(t, filepath.Join(t.TempDir(), "wing.db")), entered: make(chan struct{}), release: make(chan struct{})}
	clock := &testClock{}
	clock.ms.Store(time.Date(2026, 3, 1, 12, 0, 0, 0, time.UTC).UnixMilli())
	s := New(db, ports, quietOptions(clock))
	t.Cleanup(func() { stop(t, s) })
	past := create(t, s, timerRequest("target", "at:2026-02-28", "old")).Wake
	other := create(t, s, timerRequest("target", "in:1d", "future")).Wake
	s.Start(t.Context())
	await(t, enteredPost)
	db.armed.Store(true)
	firstCancel := make(chan error, 1)
	go func() {
		_, err := s.Cancel(t.Context(), other.ID)
		firstCancel <- err
	}()
	await(t, db.entered)
	short, cancel := context.WithTimeout(t.Context(), 40*time.Millisecond)
	defer cancel()
	if ok, err := s.Cancel(short, past.ID); ok || !errors.Is(err, context.DeadlineExceeded) || s.Metrics().WriteLost != 0 {
		t.Fatalf("waiting cancel reported write loss or ignored deadline: %v, %v", ok, err)
	}
	stopped := make(chan error, 1)
	go func() { stopped <- s.Stop(t.Context()) }()
	waitFor(t, func() bool {
		s.mu.Lock()
		defer s.mu.Unlock()
		return s.run != nil && s.run.stopping
	})
	close(releasePost)
	waitFor(t, func() bool { return s.Metrics().Timer.Delivered == 1 })
	close(db.release)
	if err := <-firstCancel; err != nil {
		t.Fatal(err)
	}
	if err := <-stopped; err != nil {
		t.Fatal(err)
	}
	waitRow(t, s, past.ID, func(r Trigger) bool { return r.State == Done && r.FireCount == 1 })
	waitRow(t, s, other.ID, func(r Trigger) bool { return r.State == Canceled })
}

func TestClosingAdmissionKeepsTimerRecoverableAndLostSettlementIsReported(t *testing.T) {
	for _, closing := range []bool{true, false} {
		t.Run(fmt.Sprint(closing), func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "wing.db")
			db := openDB(t, path)
			clock := &testClock{}
			clock.ms.Store(time.Date(2026, 3, 1, 12, 0, 0, 0, time.UTC).UnixMilli())
			entered, release := make(chan struct{}), make(chan struct{})
			ports := postPort{newSessions("target"), func(ctx context.Context, _, _, _ string) error {
				close(entered)
				select {
				case <-release:
					if closing {
						return ErrClosing
					}
					return nil
				case <-ctx.Done():
					return ctx.Err()
				}
			}}
			s := New(db, ports, quietOptions(clock))
			r := create(t, s, timerRequest("target", "at:2026-02-28", "recoverable")).Wake
			if !closing {
				execSQL(t, db, `CREATE TRIGGER lose_settlement BEFORE UPDATE OF fire_count ON wake_trigger
 BEGIN SELECT RAISE(ABORT, 'write lost'); END`)
			}
			s.Start(t.Context())
			await(t, entered)
			stopped := make(chan error, 1)
			go func() { stopped <- s.Stop(t.Context()) }()
			waitFor(t, func() bool {
				s.mu.Lock()
				defer s.mu.Unlock()
				return s.run != nil && s.run.stopping
			})
			close(release)
			if err := <-stopped; closing && err != nil || !closing && !errors.Is(err, ErrUnsettled) {
				t.Fatalf("shutdown did not distinguish unapplied admission from lost settlement: %v", err)
			}
			waitRow(t, s, r.ID, func(r Trigger) bool { return r.State == Active && r.FireCount == 0 && r.NextFireAtMS != nil })
			if !closing {
				execSQL(t, db, "DROP TRIGGER lose_settlement")
			}
			if err := db.Close(); err != nil {
				t.Fatal(err)
			}
			live := newSessions("target")
			restarted := New(openDB(t, path), live, quietOptions(clock))
			t.Cleanup(func() { stop(t, restarted) })
			restarted.Start(t.Context())
			if m := receive(t, live); !strings.HasSuffix(m.content, "recoverable") {
				t.Fatalf("restart post %+v", m)
			}
			waitRow(t, restarted, r.ID, func(r Trigger) bool { return r.State == Done && r.FireCount == 1 })
		})
	}
}

func TestIndependentFanoutPreservesSameTriggerFIFO(t *testing.T) {
	ports := newSessions("child", "first", "second")
	entered, release := make(chan struct{}), make(chan struct{})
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
	s, _, _ := testService(t, ports)
	create(t, s, sessionRequest("child", "first"))
	create(t, s, sessionRequest("child", "second"))
	s.Start(t.Context())
	s.ObserveAsk(Ask{SessionID: "child", ToolCallID: "one"})
	await(t, entered)
	s.ObserveAsk(Ask{SessionID: "child", ToolCallID: "two"})
	close(release)
	seen := make(map[string]int)
	for range 4 {
		m := receive(t, ports)
		want := "one"
		if seen[m.id] == 1 {
			want = "two"
		}
		if !strings.Contains(m.content, "tool_call_id="+want) {
			t.Fatalf("unordered post %s, expected %s", m.content, want)
		}
		seen[m.id]++
	}
	if seen["first"] != 2 || seen["second"] != 2 {
		t.Fatalf("fanout missing: %v", seen)
	}
}

type startupBarrier struct {
	DB
	first            atomic.Bool
	entered, release chan struct{}
}

func (d *startupBarrier) WithConn(ctx context.Context, busy time.Duration, fn func(*sqlite.Queries) error) error {
	if d.first.CompareAndSwap(false, true) {
		close(d.entered)
		select {
		case <-d.release:
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	return d.DB.WithConn(ctx, busy, fn)
}

func TestLiveBacklogReportsOverloadAndReleasesAdmissionCredits(t *testing.T) {
	db := &startupBarrier{
		DB: openDB(t, filepath.Join(t.TempDir(), "wing.db")), entered: make(chan struct{}), release: make(chan struct{}),
	}
	s := New(db, newSessions("child"), quietOptions(&testClock{}))
	t.Cleanup(func() { stop(t, s) })
	s.Start(t.Context())
	await(t, db.entered)
	facts := make([]observed, maxLiveFacts)
	for i := range facts {
		facts[i] = observed{source: "child", kind: "ask"}
	}
	if !s.observe(facts...) || s.ObserveAsk(Ask{SessionID: "child"}) {
		t.Fatal("observation backlog did not enforce admission limit")
	}
	close(db.release)
	waitFor(t, func() bool {
		s.mu.Lock()
		defer s.mu.Unlock()
		return s.run != nil && s.run.facts == 0
	})
	if s.Metrics().DispatchFailed != 1 || !s.ObserveAsk(Ask{SessionID: "child"}) {
		t.Fatal("overload report or admission recovery was lost")
	}
}

func TestRecoveryBatchesDoNotFireMissedRecurringTimers(t *testing.T) {
	ports := newSessions("parent")
	s, _, clock := testService(t, ports)
	var ids []int64
	for i := range maxTimerDispatch + 1 {
		wake := create(t, s, timerRequest("parent", "every:1s", fmt.Sprintf("recurring %d", i))).Wake
		ids = append(ids, wake.ID)
	}
	clock.advance(time.Hour)
	s.Start(t.Context())
	for _, id := range ids {
		waitRow(t, s, id, func(r Trigger) bool {
			return r.State == Active && r.FireCount == 0 && value(r.NextFireAtMS) == clock.now().Add(time.Second).UnixMilli()
		})
	}
	noPost(t, ports)
}

func TestShutdownWithUnreadyStorageReportsAdmittedFacts(t *testing.T) {
	db := &startupBarrier{
		DB: openDB(t, filepath.Join(t.TempDir(), "wing.db")), entered: make(chan struct{}), release: make(chan struct{}),
	}
	s := New(db, newSessions("child"), quietOptions(&testClock{}))
	s.Start(t.Context())
	await(t, db.entered)
	if !s.ObserveTurnResult(TurnResult{SessionID: "child"}) {
		t.Fatal("startup admission closed too early")
	}
	deadline, cancel := context.WithTimeout(t.Context(), 20*time.Millisecond)
	defer cancel()
	if err := s.Stop(deadline); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("startup must honor the shutdown deadline, got %v", err)
	}
	if err := s.Stop(t.Context()); !errors.Is(err, ErrUnsettled) {
		t.Fatalf("startup shutdown silently lost an admitted fact: %v", err)
	}
}
