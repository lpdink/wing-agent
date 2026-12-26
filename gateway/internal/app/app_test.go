package app

import (
	"context"
	"errors"
	"io"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
)

const validDocument = `{"providers":[{"name":"demo","base_url":"http://127.0.0.1:1/v1","api_key":"fake","models":[{"name":"demo"}]}],"agents":[{"name":"default","model":"demo"}]`

func TestRepairSerializesAuthorizationAndUsesServiceLifetime(t *testing.T) {
	process, cancel := context.WithCancel(t.Context())
	defer cancel()
	started := make(chan context.Context, 1)
	allowStart := make(chan struct{})
	gateway, err := New(process, Options{WingHome: t.TempDir(), LogOutput: io.Discard,
		Services: func(context.Context, Dependencies) Services {
			return Services{Start: func(ctx context.Context, _ *settings.Config) error {
				started <- ctx
				<-allowStart
				return nil
			}}
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	base := serveForTest(t, gateway)
	first := make(chan int, 1)
	second := make(chan int, 1)
	locked := validDocument + `,"gateway":{"auth":{"enabled":true,"keys":[{"key":"new-key"}]}}}`
	go postSettings(base, locked, first)
	var serviceContext context.Context
	select {
	case serviceContext = <-started:
	case response := <-first:
		close(allowStart)
		t.Fatalf("repair never started, status %d", response)
	case <-time.After(3 * time.Second):
		close(allowStart)
		t.Fatal("repair never started")
	}
	go postSettings(base, validDocument+`}`, second)
	close(allowStart)
	if status := <-first; status != http.StatusOK {
		t.Fatalf("repair status %d", status)
	}
	if status := <-second; status != http.StatusUnauthorized {
		t.Fatalf("keyless write after repair returned %d", status)
	}
	if serviceContext != process || serviceContext.Err() != nil {
		t.Fatal("service did not receive the live process context")
	}
}

func postSettings(base, document string, result chan<- int) {
	client := &http.Client{Timeout: 5 * time.Second, Transport: &http.Transport{DisableKeepAlives: true}}
	response, err := client.Post(base+"/api/settings/set", "application/json", strings.NewReader(`{"document":`+document+`}`))
	if err != nil {
		result <- 0
		return
	}
	defer response.Body.Close()
	_, _ = io.Copy(io.Discard, response.Body)
	result <- response.StatusCode
}

func TestShutdownDrainsWebSocketBeforeClosingServices(t *testing.T) {
	home := t.TempDir()
	config := filepath.Join(home, "core", "config.yaml")
	if err := os.MkdirAll(filepath.Dir(config), 0o700); err != nil {
		t.Fatal(err)
	}
	// JSON is a subset of the supported YAML input.
	if err := os.WriteFile(config, []byte(validDocument+`}`), 0o600); err != nil {
		t.Fatal(err)
	}
	disconnecting := make(chan struct{})
	allowDisconnect := make(chan struct{})
	closed := make(chan struct{})
	gateway, err := New(t.Context(), Options{WingHome: home, LogOutput: io.Discard,
		Services: func(context.Context, Dependencies) Services {
			return Services{
				Sessions: disconnectingSessions{disconnecting, allowDisconnect},
				Close: func(context.Context) error {
					close(closed)
					return nil
				},
			}
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	// This test calls Shutdown itself to observe its service ordering.
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	go gateway.Serve(listener)
	conn, _, err := websocket.DefaultDialer.Dial("ws://"+listener.Addr().String()+"/ws", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if _, _, err := conn.ReadMessage(); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	shutdown := make(chan error, 1)
	go func() { shutdown <- gateway.Shutdown(ctx) }()
	select {
	case <-disconnecting:
	case <-ctx.Done():
		close(allowDisconnect)
		t.Fatal("WebSocket handler did not reach disconnect")
	}
	select {
	case <-closed:
		t.Error("services closed while WebSocket disconnect was still running")
	case <-time.After(50 * time.Millisecond):
	}
	close(allowDisconnect)
	if err := <-shutdown; err != nil {
		t.Fatal(err)
	}
	select {
	case <-closed:
	default:
		t.Error("services were not closed")
	}
}

func serveForTest(t *testing.T, gateway *App) string {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if err := gateway.Shutdown(ctx); err != nil {
			t.Error(err)
		}
	})
	go gateway.Serve(listener)
	return "http://" + listener.Addr().String()
}

type disconnectingSessions struct {
	started, proceed chan struct{}
}

func (disconnectingSessions) Post(context.Context, httpapi.Message) error       { return nil }
func (disconnectingSessions) CheckMessageSession(context.Context, string) error { return nil }
func (disconnectingSessions) Subscribe(context.Context, *httpapi.Client, string, bool, []string) error {
	return nil
}
func (disconnectingSessions) Unsubscribe(context.Context, *httpapi.Client, string) {}
func (s disconnectingSessions) Disconnect(*httpapi.Client) {
	close(s.started)
	<-s.proceed
}

func TestInstanceOwnershipFollowsAliases(t *testing.T) {
	root := t.TempDir()
	core, alias := filepath.Join(root, "core"), filepath.Join(root, "alias")
	first, err := lockInstance(core, filepath.Join(core, "sessions"))
	if err != nil {
		t.Fatal(err)
	}
	defer first.close()
	if err := os.Symlink(core, alias); err != nil {
		t.Fatal(err)
	}
	if second, err := lockInstance(alias, filepath.Join(alias, "sessions")); !errors.Is(err, ErrInstanceLocked) {
		if second != nil {
			_ = second.close()
		}
		t.Fatalf("alias should contend on the original lock, got %v", err)
	}
	if err := first.close(); err != nil {
		t.Fatal(err)
	}
	second, err := lockInstance(alias, filepath.Join(alias, "sessions"))
	if err != nil {
		t.Fatal(err)
	}
	if err := second.close(); err != nil {
		t.Fatal(err)
	}
}

func TestDefaultSessionsAliasUsesOnlyCoreLock(t *testing.T) {
	root := t.TempDir()
	core := filepath.Join(root, "core")
	sessions := filepath.Join(core, "sessions")
	if err := os.MkdirAll(sessions, 0o700); err != nil {
		t.Fatal(err)
	}
	alias := filepath.Join(root, "alias")
	if err := os.Symlink(sessions, alias); err != nil {
		t.Fatal(err)
	}
	locks, err := lockInstance(core, alias)
	if err != nil {
		t.Fatal(err)
	}
	defer locks.close()
	if _, err := os.Stat(filepath.Join(sessions, sessionsLockName)); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("the default store should be covered by the core lock: %v", err)
	}
}

func TestLockFileCannotTruncateSymlinkTarget(t *testing.T) {
	root := t.TempDir()
	victim := filepath.Join(root, "untouched")
	if err := os.WriteFile(victim, []byte("keep"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(victim, filepath.Join(root, coreLockName)); err != nil {
		t.Fatal(err)
	}
	if file, err := lockFile(root, coreLockName); err == nil {
		_ = file.Close()
		t.Fatal("acquired an instance lock through a symlink")
	}
	if content, err := os.ReadFile(victim); err != nil || string(content) != "keep" {
		t.Fatalf("symlink target contents %q: %v", content, err)
	}
}
