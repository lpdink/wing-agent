package wake

import (
	"context"
	"fmt"
	"io"
	"log/slog"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

type fakeSessions struct {
	mu       sync.Mutex
	live     map[string]string
	archived map[string]bool
	busy     map[string]bool
	durable  map[string]int
	posts    chan message
	post     func(context.Context, message) error
	runError error
}

type message struct {
	id, content, requestID string
}

func newSessions(ids ...string) *fakeSessions {
	f := &fakeSessions{
		live: make(map[string]string), archived: make(map[string]bool), busy: make(map[string]bool),
		durable: make(map[string]int), posts: make(chan message, 64),
	}
	for _, id := range ids {
		f.live[id] = id
	}
	return f
}

func (f *fakeSessions) ResolveSession(ctx context.Context, id string) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	if canonical := f.live[id]; canonical != "" {
		return canonical, nil
	}
	if f.archived[id] {
		return "", ErrArchived
	}
	return "", ErrNotFound
}

func (f *fakeSessions) EnsureDurable(ctx context.Context, id string) error {
	if _, err := f.ResolveSession(ctx, id); err != nil {
		return err
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	f.durable[id]++
	return nil
}

func (f *fakeSessions) SessionWillRunAgain(_ context.Context, id string) (bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.busy[id], f.runError
}

func (f *fakeSessions) Post(ctx context.Context, id, content, requestID string) error {
	if _, err := f.ResolveSession(ctx, id); err != nil {
		return err
	}
	m := message{id, content, requestID}
	if f.post != nil {
		if err := f.post(ctx, m); err != nil {
			return err
		}
	}
	select {
	case f.posts <- m:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

type testClock struct {
	ms atomic.Int64
}

func (c *testClock) now() time.Time { return time.UnixMilli(c.ms.Load()).UTC() }
func (c *testClock) advance(d time.Duration) {
	c.ms.Add(d.Milliseconds())
}

func openDB(t *testing.T, path string) *sqlite.DB {
	t.Helper()
	db, err := sqlite.Open(t.Context(), path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := db.Close(); err != nil {
			t.Error(err)
		}
	})
	return db
}

func quietOptions(c *testClock) Options {
	return Options{Clock: c.now, Logger: slog.New(slog.NewTextHandler(io.Discard, nil))}
}

func createRequest(s *Service, ctx context.Context, req CreateRequest, by string) (CreateResponse, error) {
	params, err := req.Registration()
	if err != nil {
		return CreateResponse{}, err
	}
	result, err := s.Create(ctx, params, by)
	if err != nil {
		return CreateResponse{}, err
	}
	return CreateResponse{Wake: Project(result.Trigger, s.clock().Location()), Created: result.Created}, nil
}

func create(t *testing.T, s *Service, req CreateRequest) CreateResponse {
	t.Helper()
	response, err := createRequest(s, t.Context(), req, "gateway")
	if err != nil {
		t.Fatal(err)
	}
	return response
}

func timerRequest(target, spec, prompt string) CreateRequest {
	return CreateRequest{Kind: Timer, TargetSessionID: &target, Spec: &spec, Prompt: &prompt}
}

func sessionRequest(source, target string) CreateRequest {
	return CreateRequest{Kind: Session, SourceSessionID: &source, TargetSessionID: &target}
}

func waitFor(t *testing.T, condition func() bool) {
	t.Helper()
	deadline := time.Now().Add(3 * time.Second)
	for !condition() {
		if time.Now().After(deadline) {
			t.Fatal("condition did not settle")
		}
		time.Sleep(time.Millisecond)
	}
}

func waitRow(t *testing.T, s *Service, id int64, predicate func(Trigger) bool) Trigger {
	t.Helper()
	var row Trigger
	waitFor(t, func() bool {
		var err error
		row, err = s.store.get(t.Context(), id)
		if err != nil {
			t.Fatal(err)
		}
		return predicate(row)
	})
	return row
}

func receive(t *testing.T, f *fakeSessions) message {
	t.Helper()
	select {
	case m := <-f.posts:
		if len(m.requestID) != 32 || m.requestID[12] != '4' || !strings.ContainsRune("89ab", rune(m.requestID[16])) {
			t.Fatalf("bad wake request ID %q", m.requestID)
		}
		return m
	case <-time.After(3 * time.Second):
		t.Fatal("wake did not post")
		return message{}
	}
}

func noPost(t *testing.T, f *fakeSessions) {
	t.Helper()
	select {
	case m := <-f.posts:
		t.Fatalf("unexpected post %+v", m)
	default:
	}
}

func stop(t *testing.T, s *Service) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	if err := s.Stop(ctx); err != nil {
		t.Error(err)
	}
}

func TestSQLiteDoneTimerRestartAndCancel(t *testing.T) {
	path := filepath.Join(t.TempDir(), "wing.db")
	db := openDB(t, path)
	clock := &testClock{}
	clock.ms.Store(time.Date(2026, 3, 1, 12, 0, 0, 123000000, time.UTC).UnixMilli())
	ports := newSessions("child", "parent")
	s := New(db, ports, quietOptions(clock))
	s.Start(t.Context())
	t.Cleanup(func() { stop(t, s) })

	done := create(t, s, sessionRequest("child", "parent")).Wake
	s.ObserveTurnResult(TurnResult{SessionID: "child", Subtype: "success", NumTurns: 2, DurationMS: 1200, Result: " patched "})
	m := receive(t, ports)
	if m.id != "parent" || m.content != "[wing] session child finished (subtype=success, turns=2, 1.2s)\n\nLast message:\npatched\n\nInspect:   wing tail child\nContinue:  wing run -r child -p \"...\"" {
		t.Fatalf("done delivery %+v", m)
	}
	r := waitRow(t, s, done.ID, func(t Trigger) bool { return t.State == Done })
	if r.FireCount != 1 || r.LastFireAtMS == nil || r.NextFireAtMS != nil || value(r.RemainingDone) != 0 || value(r.CreatedBy) != "gateway" {
		t.Fatalf("done accounting %+v", r)
	}

	online := create(t, s, timerRequest("parent", "in:1s", "online")).Wake
	clock.advance(time.Second)
	s.notify()
	if m := receive(t, ports); m.content != "[wing] scheduled wake (in:1s, #1)\n\nonline" {
		t.Fatalf("timer delivery %+v", m)
	}
	waitRow(t, s, online.ID, func(t Trigger) bool { return t.State == Done })
	stop(t, s)
	once := create(t, s, timerRequest("parent", "in:1s", "offline")).Wake
	repeat := create(t, s, timerRequest("parent", "every:2s", "repeat")).Wake
	canceled := create(t, s, timerRequest("parent", "in:1s", "skip")).Wake
	for _, expected := range []bool{true, false} {
		if changed, err := s.Cancel(t.Context(), canceled.ID); err != nil || changed != expected {
			t.Fatalf("cancel got (%v, %v), expected %v", changed, err, expected)
		}
	}
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}

	restarted := New(openDB(t, path), ports, quietOptions(clock))
	clock.advance(10 * time.Second)
	restarted.Start(t.Context())
	t.Cleanup(func() { stop(t, restarted) })
	if m := receive(t, ports); m.content != "[wing] scheduled wake (in:1s, #1)\n\noffline" {
		t.Fatalf("restart delivery %+v", m)
	}
	waitRow(t, restarted, once.ID, func(t Trigger) bool { return t.State == Done })
	aligned := clock.now().Add(2 * time.Second).UnixMilli()
	waitRow(t, restarted, repeat.ID, func(t Trigger) bool {
		return t.State == Active && t.FireCount == 0 && value(t.NextFireAtMS) == aligned
	})
	noPost(t, ports)
	clock.advance(2 * time.Second)
	restarted.notify()
	if m := receive(t, ports); m.content != "[wing] scheduled wake (every:2s, #1)\n\nrepeat" {
		t.Fatalf("realigned delivery %+v", m)
	}
	r = waitRow(t, restarted, canceled.ID, func(t Trigger) bool { return t.State == Canceled })
	if r.FireCount != 0 || r.NextFireAtMS != nil {
		t.Fatalf("canceled accounting %+v", r)
	}
	waitRow(t, restarted, repeat.ID, func(t Trigger) bool { return t.FireCount == 1 })
	noPost(t, ports)
}

func execSQL(t *testing.T, db DB, query string, args ...any) {
	t.Helper()
	if err := db.WithTx(t.Context(), 0, func(tx *sqlite.Queries) error {
		_, err := tx.ExecContext(t.Context(), query, args...)
		return err
	}); err != nil {
		t.Fatal(fmt.Errorf("execute test SQL: %w", err))
	}
}
