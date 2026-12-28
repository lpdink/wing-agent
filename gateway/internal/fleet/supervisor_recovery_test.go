package fleet

import (
	"bytes"
	"context"
	"errors"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"
)

func TestRefreshCancellationDuringHealthProbe(t *testing.T) {
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	var probes atomic.Int32
	entered := make(chan struct{})
	disconnected := make(chan struct{})
	remote := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if n := probes.Add(1); n != 1 {
			t.Errorf("health request %d while the first probe should be shared", n)
			return
		}
		close(entered)
		select {
		case <-r.Context().Done():
			close(disconnected)
		case <-ctx.Done():
		}
	}))
	defer remote.Close()
	s := New(t.Context(), quietLog)
	defer s.Close()
	s.sshConfig = filepath.Join(t.TempDir(), "config")
	writeTestFile(t, s.sshConfig, "Host dev\nHostName dev.example\nUser builder\n")
	link := &testTunnel{strings.TrimPrefix(remote.URL, "http://"), make(chan struct{}), make(chan struct{})}
	s.open = func(context.Context, hostSpec, time.Duration) (tunnel, error) { return link, nil }
	config := Config{Enabled: true, ProbeInterval: time.Hour, ConnectTimeout: time.Minute}
	s.Reconcile(config)
	select {
	case <-entered:
	case <-ctx.Done():
		t.Fatal("health probe did not start")
	}
	caller, abandon := context.WithCancel(ctx)
	abandon()
	if err := s.Refresh(caller); !errors.Is(err, context.Canceled) {
		t.Fatalf("abandoned refresh returned %v", err)
	}
	if h := s.Hosts()[0]; h.Status != "connecting" || h.User == nil || *h.User != "builder" {
		t.Fatalf("caller cancelled the shared probe: %+v", h)
	}
	s.Close()
	select {
	case <-link.closed:
	default:
		t.Fatal("shutdown returned before retiring the tunnel")
	}
	select {
	case <-disconnected:
	case <-ctx.Done():
		t.Fatal("shutdown did not cancel the in-flight health request")
	}
	s.Reconcile(config)
	if err := s.Refresh(ctx); !errors.Is(err, errDisconnected) || len(s.Hosts()) != 0 {
		t.Fatalf("closed supervisor accepted work: %v, %+v", err, s.Hosts())
	}
}

func TestSharedRefreshDuringBackoff(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		var logs bytes.Buffer
		parent, stop := context.WithCancel(t.Context())
		defer stop()
		s := New(parent, slog.New(slog.NewTextHandler(&logs, nil)))
		defer s.Close()
		s.sshConfig = filepath.Join(t.TempDir(), "config")
		writeTestFile(t, s.sshConfig, "Host dev\nHostName dev.example\n")
		attempts := 0
		fail := make(chan struct{})
		defer close(fail)
		s.open = func(context.Context, hostSpec, time.Duration) (tunnel, error) {
			attempts++
			if _, ok := <-fail; !ok {
				return nil, context.Canceled
			}
			return nil, context.DeadlineExceeded
		}
		s.Reconcile(Config{Enabled: true, ProbeInterval: time.Minute, ConnectTimeout: time.Second})
		for range failureStreak + 1 {
			fail <- struct{}{}
			synctest.Wait()
		}
		if h := s.Hosts()[0]; h.Error == nil || !strings.Contains(*h.Error, "Timed out") ||
			!strings.Contains(logs.String(), "still unreachable") {
			t.Fatalf("persistent timeouts not reported: %+v, %s", h, logs.String())
		}
		// testing/synctest returns from Wait before advancing to the next timer.
		// Both manual refreshes must start without waiting out a backoff.
		started := time.Now()
		canceled := make(chan error, 1)
		results := make(chan error, 2)
		caller, abandon := context.WithCancel(parent)
		go func() { canceled <- s.Refresh(caller) }()
		for range 2 {
			go func() { results <- s.Refresh(t.Context()) }()
		}
		synctest.Wait()
		abandon()
		synctest.Wait()
		if len(canceled) != 1 || !errors.Is(<-canceled, context.Canceled) {
			t.Fatal("abandoned refresh did not return cancellation")
		}
		if len(results) != 0 || attempts != failureStreak+2 {
			t.Fatalf("refreshes did not share an immediate retry: %d attempts", attempts)
		}
		fail <- struct{}{}
		synctest.Wait()
		if len(results) != 2 || attempts != failureStreak+2 {
			t.Fatalf("shared retry completed %d waiters after %d attempts", len(results), attempts)
		}
		for range 2 {
			if err := <-results; err != nil {
				t.Fatalf("unaffected refresh failed: %v", err)
			}
		}

		go func() { results <- s.Refresh(t.Context()) }()
		synctest.Wait()
		if len(results) != 0 || attempts != failureStreak+3 {
			t.Fatal("next refresh did not wait for a new dial")
		}
		if elapsed := time.Since(started); elapsed != 0 {
			t.Fatalf("manual refreshes consumed %v of virtual time", elapsed)
		}
		stop()
		synctest.Wait()
		if len(results) != 1 || !errors.Is(<-results, context.Canceled) {
			t.Error("parent cancellation did not unblock refresh during dial")
		}
	})
}
