package wake

import (
	"context"
	"database/sql"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

type postPort struct {
	*fakeSessions
	postOverride func(context.Context, string, string, string) error
}

func (p postPort) Post(ctx context.Context, id, content, requestID string) error {
	return p.postOverride(ctx, id, content, requestID)
}

func TestShutdownDistinguishesAcceptedAndCanceledPosts(t *testing.T) {
	for _, tc := range []struct {
		name     string
		accepted bool
		state    string
		count    int64
	}{{"accepted", true, Done, 1}, {"canceled", false, Active, 0}} {
		t.Run(tc.name, func(t *testing.T) {
			started := make(chan struct{})
			port := postPort{newSessions("target"), func(ctx context.Context, _, _, _ string) error {
				close(started)
				<-ctx.Done()
				if tc.accepted {
					return nil
				}
				return ctx.Err()
			}}
			s, _, _ := testService(t, port)
			wake := create(t, s, timerRequest("target", "at:2026-02-28", "shutdown")).Wake
			s.Start(t.Context())
			select {
			case <-started:
			case <-time.After(3 * time.Second):
				t.Fatal("delivery did not start")
			}
			stop(t, s)
			r, err := s.store.get(t.Context(), wake.ID)
			if err != nil || r.State != tc.state || r.FireCount != tc.count || s.Metrics().Timer.Failed != 0 {
				t.Fatalf("shutdown accounting %+v, %v", r, err)
			}
		})
	}
}

func TestQueuedUpstreamDoneStillCountsAsWork(t *testing.T) {
	ports := newSessions("leaf", "middle", "parent", "blocker")
	blocked, release := make(chan struct{}), make(chan struct{})
	ports.post = func(ctx context.Context, m message) error {
		if m.id == "blocker" {
			close(blocked)
			select {
			case <-release:
			case <-ctx.Done():
				return ctx.Err()
			}
		}
		return nil
	}
	s, _, _ := testService(t, ports)
	parent := create(t, s, sessionRequest("middle", "parent")).Wake
	create(t, s, sessionRequest("leaf", "middle"))
	create(t, s, timerRequest("blocker", "at:2026-02-28", "barrier"))
	s.Start(t.Context())
	select {
	case <-blocked:
	case <-time.After(3 * time.Second):
		t.Fatal("dispatcher did not reach post barrier")
	}
	s.ObserveTurnResult(TurnResult{SessionID: "middle", Result: "middle before leaf"})
	s.ObserveTurnResult(TurnResult{SessionID: "leaf", Result: "leaf done"})
	close(release)
	if m := receive(t, ports); m.id != "blocker" {
		t.Fatalf("unexpected first post %+v", m)
	}
	if m := receive(t, ports); m.id != "middle" || !strings.Contains(m.content, "leaf done") {
		t.Fatalf("premature parent wake %+v", m)
	}
	if s.Metrics().Held != 1 {
		t.Fatal("middle done was not held for queued upstream delivery")
	}
	s.ObserveTurnResult(TurnResult{SessionID: "middle", Result: "finished after leaf"})
	if m := receive(t, ports); m.id != "parent" || !strings.Contains(m.content, "finished after leaf") {
		t.Fatalf("incorrect final wake %+v", m)
	}
	waitRow(t, s, parent.ID, func(r trigger) bool { return r.State == Done })
}

type durabilityBarrier struct {
	*fakeSessions
	entered, release chan struct{}
}

func (b durabilityBarrier) EnsureDurable(ctx context.Context, id string) error {
	if err := b.fakeSessions.EnsureDurable(ctx, id); err != nil {
		return err
	}
	close(b.entered)
	select {
	case <-b.release:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func TestArchiveRacingRegistrationRevalidatesSession(t *testing.T) {
	b := durabilityBarrier{newSessions("target"), make(chan struct{}), make(chan struct{})}
	s, _, _ := testService(t, b)
	outcome := make(chan error, 1)
	go func() {
		_, err := s.Create(t.Context(), timerRequest("target", "in:1s", "archive race"), "gateway")
		outcome <- err
	}()
	select {
	case <-b.entered:
	case <-time.After(3 * time.Second):
		t.Fatal("registration did not reach materialization barrier")
	}
	b.mu.Lock()
	delete(b.live, "target")
	b.archived["target"] = true
	b.mu.Unlock()
	if count := s.CancelForSession(t.Context(), "target"); count != 0 {
		t.Fatalf("canceled in-flight uncommitted trigger: %d", count)
	}
	close(b.release)
	select {
	case err := <-outcome:
		if !errors.Is(err, ErrNotFound) || !strings.Contains(err.Error(), "is archived") {
			t.Fatalf("archive race registration error %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("registration did not settle")
	}
	if len(s.List(t.Context(), true).Wakes) != 0 {
		t.Fatal("archive race left an armed trigger")
	}
}

func TestExistingV2WakeSurvivesMigrationAndKeepsProvenance(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	legacy, err := sql.Open("sqlite", path)
	if err != nil {
		t.Fatal(err)
	}
	defer legacy.Close()
	for _, migration := range []string{"v1.sql", "v2.sql"} {
		script, err := os.ReadFile(filepath.Join("..", "sqlite", migration))
		if err != nil {
			t.Fatal(err)
		}
		if _, err := legacy.ExecContext(t.Context(), string(script)); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := legacy.ExecContext(t.Context(), `PRAGMA user_version=2;
 INSERT INTO wake_trigger (id, kind, source_session_id, target_session_id, prompt, remaining_done, fire_count, last_fire_at_ms, created_at_ms, created_by)
 VALUES (41, 'session', 'child', 'parent', 'old handoff', 2, 7, 1735000000123, 1735000000000, 'previous gateway');
 INSERT INTO wake_trigger (id, kind, target_session_id, spec, next_fire_at_ms, remaining_done, created_at_ms, prompt)
 VALUES (42, 'timer', 'parent', 'daily:07:00', 1735000001000, NULL, 1735000000000, 'daily');`); err != nil {
		t.Fatal(err)
	}
	if err := legacy.Close(); err != nil {
		t.Fatal(err)
	}
	clock := &testClock{}
	clock.ms.Store(time.Date(2026, 3, 1, 12, 0, 0, 0, time.UTC).UnixMilli())
	ports := newSessions("child", "parent")
	db := openDB(t, path)
	s := New(db, ports, quietOptions(clock))
	s.Start(t.Context())
	t.Cleanup(func() { stop(t, s) })
	aligned := waitRow(t, s, 42, func(r trigger) bool { return value(r.NextFireAtMS) > clock.ms.Load() })
	if aligned.RemainingDone != nil || aligned.FireCount != 0 {
		t.Fatalf("old recurring timer changed quota %+v", aligned)
	}
	created := create(t, s, sessionRequest("child", "parent"))
	if created.Created || created.Wake.ID != 41 || value(created.Wake.LastFireAt) != "2024-12-24T00:26:40.123000" {
		t.Fatalf("old wake projection %+v", created)
	}
	s.ObserveTurnResult(TurnResult{SessionID: "child"})
	if m := receive(t, ports); m.content != "old handoff" {
		t.Fatalf("preexisting prompt delivery %+v", m)
	}
	r := waitRow(t, s, 41, func(r trigger) bool { return r.FireCount == 8 })
	if value(r.CreatedBy) != "previous gateway" || r.CreatedAtMS != 1735000000000 || r.State != Active || value(r.RemainingDone) != 1 {
		t.Fatalf("preexisting row was not preserved %+v", r)
	}
	if err := db.WithConn(t.Context(), 0, func(conn *sqlite.Queries) error {
		var version int
		if err := conn.QueryRowContext(t.Context(), "PRAGMA user_version").Scan(&version); err != nil {
			return err
		}
		if version != 6 {
			t.Errorf("schema version = %d", version)
		}
		return nil
	}); err != nil {
		t.Fatal(err)
	}
}
