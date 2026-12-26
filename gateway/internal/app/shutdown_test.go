package app

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

func TestShutdownJoinsCanceledWakeBeforeClosingItsPorts(t *testing.T) {
	home := t.TempDir()
	core := filepath.Join(home, "core")
	if err := os.Mkdir(core, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(core, "config.yaml"), []byte(validDocument+`}`), 0o600); err != nil {
		t.Fatal(err)
	}
	entered, release := make(chan struct{}), make(chan struct{})
	unblock := sync.OnceFunc(func() { close(release) })
	defer unblock()
	closed := make(chan struct{})
	shortResult := make(chan error, 1)
	var gateway *App
	gateway, err := New(t.Context(), Options{
		WingHome: home, LogOutput: io.Discard,
		Shutdown: func() {
			ctx, cancel := context.WithTimeout(context.Background(), 40*time.Millisecond)
			defer cancel()
			shortResult <- gateway.Shutdown(ctx)
		},
		Services: func(ctx context.Context, deps Dependencies) Services {
			sessions, wakes := newWakeSessionService(ctx, deps, session.Options{
				File: deps.Storage, Config: deps.Config, Logger: deps.Logger,
				Run: func(ctx context.Context, turn *session.Turn) session.Result {
					return session.Result{Err: turn.CommitInput(ctx)}
				},
				ExpandInput: func(input string) (string, error) {
					close(entered)
					<-release
					return input, nil
				},
			})
			transport := &sessionTransport{ctx: ctx, service: sessions}
			return Services{
				Register: func(router *httpapi.Router) {
					transport.register(router)
					wakes.register(router)
				},
				Start: func(ctx context.Context, _ *settings.Config) error {
					wakes.Start(ctx)
					return nil
				},
				Drain: func(ctx context.Context) error { return drainSessionWork(ctx, &sessionJobs{}, wakes) },
				Close: func(ctx context.Context) error {
					close(closed)
					return sessions.Close(ctx)
				},
			}
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	base := serveForTest(t, gateway)
	postShutdownTest(t, base+"/api/session/create", `{"session_id":"target"}`, nil)
	var created struct {
		Wake struct {
			ID int64 `json:"id"`
		} `json:"wake"`
	}
	postShutdownTest(t, base+"/api/wake/create", `{"kind":"timer","target_session_id":"target","spec":"at:2020-01-01T00:00:00","prompt":"probe"}`, &created)
	select {
	case <-entered:
	case <-time.After(5 * time.Second):
		t.Fatal("wake did not enter the admission barrier")
	}
	var receipt struct {
		Status string `json:"status"`
	}
	postShutdownTest(t, base+"/api/shutdown", "", &receipt)
	if receipt.Status != "shutting_down" {
		t.Fatalf("shutdown receipt status %q", receipt.Status)
	}
	select {
	case err := <-shortResult:
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("shutdown did not hit the grace deadline: %v", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("shutdown caller did not return at its deadline")
	}
	select {
	case <-closed:
		t.Fatal("the session registry closed while wake admission was still pending")
	default:
	}
	if err := gateway.db.WithConn(t.Context(), 0, func(q *sqlite.Queries) error {
		var state string
		return q.QueryRowContext(t.Context(), "SELECT state FROM wake_trigger WHERE id = ?", created.Wake.ID).Scan(&state)
	}); err != nil {
		t.Fatalf("SQLite closed before wake settled: %v", err)
	}

	second, err := New(t.Context(), Options{WingHome: home, LogOutput: io.Discard})
	if !errors.Is(err, ErrInstanceLocked) {
		if second != nil {
			_ = second.Shutdown(t.Context())
		}
		t.Fatalf("startup during an accepted write's shutdown: %v", err)
	}

	joining, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	joined := make(chan error, 2)
	go func() { joined <- gateway.Shutdown(joining) }()
	go func() { joined <- gateway.Shutdown(joining) }()
	unblock()
	for range 2 {
		if err := <-joined; err != nil {
			t.Fatalf("join shutdown: %v", err)
		}
	}
	select {
	case <-closed:
	default:
		t.Fatal("shutdown did not close the session registry")
	}
	if _, err := os.Stat(filepath.Join(core, "wing.db-wal")); !os.IsNotExist(err) {
		t.Fatalf("WAL still present after shutdown: %v", err)
	}
	db, err := sqlite.Open(t.Context(), filepath.Join(core, "wing.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	var state string
	var count int
	if err := db.WithConn(t.Context(), 0, func(q *sqlite.Queries) error {
		return q.QueryRowContext(t.Context(), "SELECT state, fire_count FROM wake_trigger WHERE id = ?", created.Wake.ID).Scan(&state, &count)
	}); err != nil {
		t.Fatal(err)
	}
	if state != "done" || count != 1 {
		t.Fatalf("accepted wake settled as %s with fire_count=%d", state, count)
	}
}

func postShutdownTest(t *testing.T, url, body string, dst any) {
	t.Helper()
	client := &http.Client{Timeout: 5 * time.Second, Transport: &http.Transport{DisableKeepAlives: true}}
	response, err := client.Post(url, "application/json", strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusOK {
		data, _ := io.ReadAll(response.Body)
		t.Fatalf("POST %s returned %d: %s", url, response.StatusCode, data)
	}
	if dst != nil {
		if err := json.NewDecoder(response.Body).Decode(dst); err != nil {
			t.Fatal(err)
		}
	}
}

type shutdownListSource struct {
	started chan context.Context
	release chan struct{}
}

func (shutdownListSource) ListRows(context.Context) ([]httpapi.SessionListRow, error) {
	return nil, nil
}

func (s shutdownListSource) ListChanges(ctx context.Context, ids []string) ([]*httpapi.SessionListRow, error) {
	s.started <- ctx
	<-s.release
	return []*httpapi.SessionListRow{{ID: ids[0]}}, nil
}

func TestShutdownJoinsCanceledListReadBeforeDrainingServices(t *testing.T) {
	home := t.TempDir()
	core := filepath.Join(home, "core")
	metricsTestConfig(t, filepath.Join(core, "config.yaml"), "")
	source := shutdownListSource{make(chan context.Context, 1), make(chan struct{})}
	release := sync.OnceFunc(func() { close(source.release) })
	defer release()
	draining, closed := make(chan struct{}), make(chan struct{})
	gateway, err := New(t.Context(), Options{WingHome: home, LogOutput: io.Discard,
		Services: func(context.Context, Dependencies) Services {
			return Services{
				SessionList: source,
				Drain:       func(context.Context) error { close(draining); return nil },
				Close:       func(context.Context) error { close(closed); return nil },
			}
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	h := coverageGateway{base: serveForTest(t, gateway), client: &http.Client{Timeout: 5 * time.Second}}
	conn, _, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(h.base, "http")+"/ws", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	hello := (coverageSocket{conn: conn}).read(t)
	h.json(t, "POST", "/api/session/list/subscribe", coverageFields{
		"generation": 1, "token": hello["session_list_token"],
	}, hello["client_id"].(string), http.StatusOK)
	gateway.wire.SessionChanged("s")
	var read context.Context
	select {
	case read = <-source.started:
	case <-time.After(5 * time.Second):
		t.Fatal("list read did not start")
	}
	short, cancel := context.WithTimeout(t.Context(), 50*time.Millisecond)
	defer cancel()
	if err := gateway.Shutdown(short); !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("shutdown returned with a pending list read: %v", err)
	}
	select {
	case <-read.Done():
	case <-time.After(5 * time.Second):
		t.Fatal("shutdown did not cancel the list read")
	}
	select {
	case <-draining:
		t.Error("services drained before list read exited")
	case <-closed:
		t.Error("services closed before list read exited")
	default:
	}
	if err := gateway.db.WithConn(t.Context(), 0, func(q *sqlite.Queries) error {
		var one int
		return q.QueryRowContext(t.Context(), "SELECT 1").Scan(&one)
	}); err != nil {
		t.Errorf("SQLite unavailable during list read: %v", err)
	}
	if locks, err := lockInstance(core, gateway.sessionsPath); !errors.Is(err, ErrInstanceLocked) {
		if locks != nil {
			_ = locks.close()
		}
		t.Errorf("instance lock during list read: %v", err)
	}
	release()
	join, cancelJoin := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancelJoin()
	if err := gateway.Shutdown(join); err != nil {
		t.Fatal(err)
	}
	select {
	case <-closed:
	default:
		t.Fatal("shutdown did not close services")
	}
}
