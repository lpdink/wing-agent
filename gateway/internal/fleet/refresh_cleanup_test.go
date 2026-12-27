package fleet

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"
)

type retiringTunnel struct {
	*testTunnel
	release <-chan struct{}
}

func (l retiringTunnel) close() error {
	close(l.closed)
	<-l.release
	return nil
}

type refreshWaiter struct {
	context.Context
	waiting chan struct{}
}

// Refresh selects on Done after registering its wait channel.
func (w refreshWaiter) Done() <-chan struct{} {
	select {
	case w.waiting <- struct{}{}:
	default:
	}
	return w.Context.Done()
}

func startRefresh(t *testing.T, s *Supervisor, ctx context.Context) <-chan error {
	t.Helper()
	wait := refreshWaiter{ctx, make(chan struct{}, 1)}
	result := make(chan error, 1)
	go func() { result <- s.Refresh(wait) }()
	select {
	case <-wait.waiting:
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	return result
}

func TestRefreshDuringTunnelCleanup(t *testing.T) {
	for _, loss := range []string{"proxy", "health", "shutdown"} {
		t.Run(loss, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
			defer cancel()
			var probes atomic.Int32
			var fail atomic.Bool
			remote := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				probes.Add(1)
				if fail.Load() {
					w.WriteHeader(http.StatusServiceUnavailable)
					return
				}
				fmt.Fprint(w, `{"service":"wing-gateway","status":"ok","version":"test","commit":null,"uptime":1}`)
			}))
			defer remote.Close()
			s := New(ctx, quietLog)
			defer s.Close()
			s.sshConfig = filepath.Join(t.TempDir(), "config")
			writeTestFile(t, s.sshConfig, "Host dev\nHostName dev.example\n")
			closing, release := make(chan struct{}), make(chan struct{}, 1)
			defer close(release)
			allowRetry := make(chan struct{})
			first := true
			s.open = func(ctx context.Context, _ hostSpec, _ time.Duration) (tunnel, error) {
				link := &testTunnel{strings.TrimPrefix(remote.URL, "http://"), make(chan struct{}), make(chan struct{})}
				if first {
					first = false
					link.closed = closing
					return retiringTunnel{link, release}, nil
				}
				select {
				case <-allowRetry:
					return link, nil
				case <-ctx.Done():
					return nil, ctx.Err()
				}
			}
			s.Reconcile(Config{Enabled: true, ProbeInterval: time.Hour, ConnectTimeout: time.Second})
			if err := s.Refresh(ctx); err != nil {
				t.Fatal(err)
			}
			_, old := s.Target("dev")
			if old == nil {
				t.Fatal("initial probe failed")
			}
			var failed <-chan error
			if loss == "proxy" {
				s.Lost("dev", old)
			} else {
				fail.Store(true)
				failed = startRefresh(t, s, ctx)
			}
			select {
			case <-closing:
			case <-ctx.Done():
				t.Fatal(ctx.Err())
			}
			if h := s.Hosts()[0]; h.Status != "offline" || h.Health != nil || h.Error == nil {
				t.Fatalf("loss not visible during cleanup: %+v", h)
			}
			select {
			case <-failed:
				t.Fatal("failed probe returned before cleanup")
			default:
			}
			fail.Store(false)
			before := probes.Load()
			a := startRefresh(t, s, ctx)
			if loss == "shutdown" {
				done := make(chan struct{})
				go func() {
					s.Close()
					close(done)
				}()
				for _, result := range []<-chan error{failed, a} {
					if err := <-result; err != nil {
						t.Fatal(err)
					}
				}
				release <- struct{}{}
				<-done
				if probes.Load() != before || len(s.Hosts()) != 0 {
					t.Fatal("shutdown retained or reprobed a retired host")
				}
				return
			}
			b := startRefresh(t, s, ctx)
			caller, stop := context.WithCancel(ctx)
			canceled := startRefresh(t, s, caller)
			stop()
			if err := <-canceled; err != context.Canceled {
				t.Fatalf("canceled waiter: %v", err)
			}
			release <- struct{}{}
			if failed != nil {
				if err := <-failed; err != nil {
					t.Fatal(err)
				}
			}
			close(allowRetry)
			for _, result := range []<-chan error{a, b} {
				if err := <-result; err != nil {
					t.Fatal(err)
				}
				if _, next := s.Target("dev"); next == nil || next == old || probes.Load()-before != 1 {
					t.Fatalf("refresh returned with %d new probes, status %s", probes.Load()-before, s.Hosts()[0].Status)
				}
			}
		})
	}
}

func TestRefreshSkipsBackoffAfterLostTunnelTakesWakeup(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
		defer cancel()
		s := New(ctx, quietLog)
		defer s.Close()
		s.sshConfig = filepath.Join(t.TempDir(), "config")
		writeTestFile(t, s.sshConfig, "Host dev\nHostName dev.example\n")
		retryErr := errors.New("replacement dial failed")
		var consumed time.Time
		var dials atomic.Int32
		failRetry := make(chan struct{})
		s.open = func(ctx context.Context, spec hostSpec, _ time.Duration) (tunnel, error) {
			dial := dials.Add(1)
			if dial > 2 {
				// Hold the automatic retry so even a lost backoff cannot spin the test.
				<-ctx.Done()
				return nil, ctx.Err()
			}
			if dial == 2 {
				if delay := time.Since(consumed); delay != 0 {
					t.Errorf("manual refresh delayed redial by %v", delay)
				}
				select {
				case <-failRetry:
					return nil, retryErr
				case <-ctx.Done():
					return nil, ctx.Err()
				}
			}
			// Model the old loop taking the refresh wakeup after Lost published offline.
			s.mu.Lock()
			h := s.hosts[spec.alias]
			h.setOffline(errDisconnected.Error())
			s.mu.Unlock()
			select {
			case <-h.requested:
				consumed = time.Now()
				return nil, errDisconnected
			case <-ctx.Done():
				return nil, ctx.Err()
			}
		}
		s.Reconcile(Config{Enabled: true, ProbeInterval: time.Hour, ConnectTimeout: time.Second})
		synctest.Wait()
		refresh := startRefresh(t, s, ctx)
		synctest.Wait()
		select {
		case err := <-refresh:
			t.Fatalf("refresh returned before the replacement dial finished: %v", err)
		default:
		}
		close(failRetry)
		if err := <-refresh; err != nil {
			t.Fatal(err)
		}
		if h := s.Hosts()[0]; h.Status != "offline" || h.Error == nil || *h.Error != retryErr.Error() {
			t.Fatalf("refresh did not report the replacement dial: %+v", h)
		}
		// The manual wakeup skipped the first delay. The next backoff is two seconds.
		time.Sleep(2*time.Second - time.Nanosecond)
		synctest.Wait()
		if got := dials.Load(); got != 2 {
			t.Fatalf("got %d dials before automatic retry was due, want 2", got)
		}
		time.Sleep(time.Nanosecond)
		synctest.Wait()
		if got := dials.Load(); got != 3 {
			t.Fatalf("got %d dials at automatic retry, want 3", got)
		}
	})
}
