package wake

import (
	"context"
	"encoding/json"
	"errors"
	"math"
	"strings"
	"testing"
	"time"
)

type resolvingSessions struct {
	*fakeSessions
	resolve func(context.Context, string) (string, error)
}

func (p resolvingSessions) ResolveSession(ctx context.Context, id string) (string, error) {
	return p.resolve(ctx, id)
}

func TestAliasRecoveryRollsBackBeforeRefreshingCanonicalSubscription(t *testing.T) {
	seed, db, clock := testService(t, newSessions("Child", "child", "parent", "Parent"))
	older := create(t, seed, sessionRequest("Child", "parent")).Wake
	latest := sessionRequest("child", "Parent")
	latest.Prompt = new("last intent")
	newer := create(t, seed, latest).Wake
	ports := newSessions("Child", "Parent")
	ports.live["child"], ports.live["parent"] = "Child", "Parent"
	unavailable := "child"
	s := New(db, resolvingSessions{ports, func(ctx context.Context, id string) (string, error) {
		if id == unavailable {
			return "", errors.New("session index unavailable")
		}
		return ports.ResolveSession(ctx, id)
	}}, quietOptions(clock))
	req := sessionRequest("Child", "Parent")
	checkUnchanged := func() {
		t.Helper()
		if _, err := createRequest(s, t.Context(), req, "gateway"); !errors.Is(err, ErrUnavailable) {
			t.Fatalf("refresh during alias recovery: %v", err)
		}
		rows := s.List(t.Context(), true)
		if len(rows) != 2 || rows[0].State != Active || rows[1].State != Active ||
			value(rows[0].SourceSessionID) != "child" || rows[1].TargetSessionID != "parent" {
			t.Fatalf("partial alias reconciliation: %+v", rows)
		}
	}
	checkUnchanged()
	unavailable = ""
	// The newer row is normalized first. Aborting the older update must undo both.
	execSQL(t, db, `CREATE TRIGGER reject_alias BEFORE UPDATE OF target_session_id ON wake_trigger
 WHEN OLD.target_session_id = 'parent' BEGIN SELECT RAISE(ABORT, 'cannot rewrite alias'); END`)
	checkUnchanged()
	execSQL(t, db, "DROP TRIGGER reject_alias")
	if r := create(t, s, req); r.Created || r.Wake.ID != newer.ID || value(r.Wake.Prompt) != "last intent" {
		t.Fatalf("wrong subscription retained: %+v", r)
	}
	if row, err := s.store.get(t.Context(), older.ID); err != nil || row.State != Canceled {
		t.Fatalf("duplicate survived recovery: %+v, %v", row, err)
	}
	s.Start(t.Context())
	s.ObserveTurnResult(TurnResult{SessionID: "Child"})
	stop(t, s)
	if m := receive(t, ports); m.id != "Parent" || m.content != "last intent" || m.originID != "Child" {
		t.Fatalf("wrong canonical delivery: %+v", m)
	}
	noPost(t, ports)
}

func TestArchiveOfSourceBetweenResolutionAndRegistrationRejectsStaleEdge(t *testing.T) {
	ports := newSessions("child", "parent")
	ports.live["alias"], ports.live["PARENT"] = "child", "parent"
	barrier := resolutionBarrier{ports, make(chan struct{}), make(chan struct{})}
	s, _, _ := testService(t, resolvingSessions{ports, func(ctx context.Context, id string) (string, error) {
		if id == "alias" {
			return barrier.ResolveSession(ctx, id)
		}
		return ports.ResolveSession(ctx, id)
	}})
	if _, err := createRequest(s, t.Context(), sessionRequest("PARENT", "parent"), "gateway"); !errors.Is(err, ErrInvalid) {
		t.Fatalf("self-subscription via alias: %v", err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 3*time.Second)
	defer cancel()
	outcome := make(chan error, 1)
	go func() {
		_, err := createRequest(s, ctx, sessionRequest("alias", "parent"), "gateway")
		outcome <- err
	}()
	await(t, barrier.entered)
	ports.mu.Lock()
	delete(ports.live, "child")
	delete(ports.live, "alias")
	ports.archived["child"] = true
	ports.mu.Unlock()
	if n := s.CancelForSession(ctx, "child"); n != 0 {
		t.Fatalf("canceled %d uncommitted wakes", n)
	}
	close(barrier.release)
	if err := <-outcome; !errors.Is(err, ErrNotFound) || !strings.Contains(err.Error(), "source_session_id 'child' is archived") {
		t.Fatalf("stale registration: %v", err)
	}
	if rows := s.List(t.Context(), true); len(rows) != 0 {
		t.Fatalf("stale subscription persisted: %+v", rows)
	}
}

func TestGuardedRefreshCannotDowngradeAnArmedCycle(t *testing.T) {
	s, _, _ := testService(t, newSessions("child", "parent"))
	create(t, s, sessionRequest("parent", "child"))
	original := create(t, s, sessionRequest("child", "parent")).Wake
	var req CreateRequest
	const refresh = `{"kind":"session","source_session_id":"child","target_session_id":"parent","prompt":"stale","cycle_guard":`
	if err := json.Unmarshal([]byte(refresh+`"invalid"}`), &req); err == nil {
		t.Fatal("invalid guard silently disabled cycle detection")
	}
	for _, guard := range []string{`"yes"`, `1`, `true`} {
		if err := json.Unmarshal([]byte(refresh+guard+`}`), &req); err != nil {
			t.Fatal(err)
		}
		if _, err := createRequest(s, t.Context(), req, "gateway"); !errors.Is(err, ErrCycle) {
			t.Fatalf("cycle refresh with guard %s: %v", guard, err)
		}
	}
	if row, err := s.store.get(t.Context(), original.ID); err != nil || row.Prompt != nil || row.State != Active {
		t.Fatalf("guarded refresh changed armed subscription: %+v, %v", row, err)
	}
}

func TestOverflowingDeadlineDoesNotWrapIntoImmediateRepeat(t *testing.T) {
	ports := newSessions("parent")
	s, _, clock := testService(t, ports)
	clock.ms.Store(math.MaxInt64 - 1500)
	if _, err := createRequest(s, t.Context(), timerRequest("parent", "every:2s", "overflow"), "gateway"); !errors.Is(err, ErrInvalid) {
		t.Fatalf("unrepresentable first deadline: %v", err)
	}
	timer := create(t, s, timerRequest("parent", "every:1s", "last tick")).Wake
	clock.advance(time.Second)
	s.Start(t.Context())
	row := waitRow(t, s, timer.ID, func(r Trigger) bool { return r.State == Failed })
	if row.NextFireAtMS != nil || row.FireCount != 0 || !strings.Contains(value(row.LastError), "duration is too large") {
		t.Fatalf("unrepresentable next deadline: %+v", row)
	}
	noPost(t, ports)
}
