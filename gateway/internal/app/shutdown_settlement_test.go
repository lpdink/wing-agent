package app

import (
	"context"
	"errors"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
)

func TestForcedHTTPShutdownRetainsOwnershipUntilHandlerSettles(t *testing.T) {
	home, sessions := t.TempDir(), t.TempDir()
	core := filepath.Join(home, "core")
	metricsTestConfig(t, filepath.Join(core, "config.yaml"), "")
	drainErr, closeErr := errors.New("drain failed"), errors.New("close failed")
	entered, release, returned := make(chan struct{}), make(chan struct{}), make(chan struct{})
	unblock := sync.OnceFunc(func() { close(release) })
	gateway, err := New(t.Context(), Options{WingHome: home, SessionsPath: sessions, LogOutput: io.Discard,
		Services: func(context.Context, Dependencies) Services {
			return Services{
				Register: func(router *httpapi.Router) {
					router.HandleFunc("GET", "/api/hold", func(_ http.ResponseWriter, r *http.Request) {
						defer close(returned)
						close(entered)
						<-r.Context().Done()
						<-release
					})
				},
				Drain: func(ctx context.Context) error {
					select {
					case <-returned:
					default:
						t.Error("drain raced an accepted request")
					}
					if ctx.Err() == nil {
						t.Error("drain lost the expired grace context")
					}
					return drainErr
				},
				Close: func(ctx context.Context) error {
					if ctx.Err() != nil {
						t.Errorf("cleanup inherited canceled grace: %v", ctx.Err())
					}
					return closeErr
				},
			}
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		unblock()
		join, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if err := gateway.Shutdown(join); !errors.Is(err, drainErr) || !errors.Is(err, closeErr) {
			t.Errorf("rejoined cleanup: %v", err)
		}
	}()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	served := make(chan error, 1)
	go func() { served <- gateway.Serve(listener) }()
	result := make(chan error, 1)
	go func() {
		client := http.Client{Timeout: 5 * time.Second}
		res, err := client.Get("http://" + listener.Addr().String() + "/api/hold")
		if err == nil {
			res.Body.Close()
		}
		result <- err
	}()
	coverageReceive(t, entered)
	grace, cancel := context.WithCancel(t.Context())
	cancel()
	if err := gateway.Shutdown(grace); !errors.Is(err, context.Canceled) {
		t.Fatalf("expired grace: %v", err)
	}
	if err := coverageReceive(t, served); err != nil {
		t.Fatal(err)
	}
	if err := coverageReceive(t, result); !errors.Is(err, io.EOF) && !errors.Is(err, syscall.ECONNRESET) {
		t.Fatalf("expected forced disconnect, got %v", err)
	}
	late := httptest.NewRecorder()
	gateway.serveRequest(late, httptest.NewRequest("GET", "/api/health", nil))
	if late.Code != 503 || !strings.Contains(late.Body.String(), "shutting down") {
		t.Fatalf("late request: %d %s", late.Code, late.Body)
	}
	if other, err := lockInstance(t.TempDir(), sessions); !errors.Is(err, ErrInstanceLocked) {
		if other != nil {
			_ = other.close()
		}
		t.Fatalf("session ownership before settlement: %v", err)
	}
	unblock()
	join, stop := context.WithTimeout(t.Context(), 5*time.Second)
	defer stop()
	if err := gateway.Shutdown(join); !errors.Is(err, drainErr) || !errors.Is(err, closeErr) {
		t.Fatalf("shutdown lost errors: %v", err)
	}
	locks, err := lockInstance(core, sessions)
	if err != nil {
		t.Fatalf("ownership after both callbacks failed: %v", err)
	}
	if err := locks.close(); err != nil {
		t.Fatal(err)
	}
}
