package provider_test

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestPoolKeepsLeaseAcrossResetAndRetry(t *testing.T) {
	var oldRequests atomic.Int32
	old := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer old" {
			t.Errorf("old endpoint got %q", r.Header.Get("Authorization"))
		}
		if oldRequests.Add(1) == 1 {
			http.Error(w, "retry", 503)
			return
		}
		writeEvents(w, `{"choices":[{"delta":{"content":"old"}}]}`)
	}))
	defer old.Close()
	fresh := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer new" {
			t.Errorf("new endpoint got %q", r.Header.Get("Authorization"))
		}
		writeEvents(w, `{"choices":[{"delta":{"content":"new"}}]}`)
	}))
	defer fresh.Close()
	pool, err := provider.NewPool([]provider.Config{{Name: "p", BaseURL: old.URL, APIKey: "old", MaxRetries: 1}, {Name: "unused", BaseURL: old.URL}})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	if got := pool.Inflight(); len(got) != 0 {
		t.Fatalf("initial counts %v", got)
	}
	call := provider.Call{Stream: true}
	cfg := provider.Config{Name: "p", BaseURL: fresh.URL, APIKey: "new"}
	oldResult, err := pool.Generate(t.Context(), "p", call, func(frame provider.Frame) {
		if frame.Retry == nil {
			return
		}
		if _, err := pool.Reset([]provider.Config{cfg, {Name: "invalid", BaseURL: "invalid"}}); err == nil {
			t.Error("invalid reload succeeded")
		}
		if got := pool.Inflight(); !reflect.DeepEqual(got, map[string]int{"p": 1}) {
			t.Errorf("in-flight after failed reload %v", got)
		}
		if count, err := pool.Reset([]provider.Config{cfg}); count != 1 || err != nil {
			t.Errorf("reload count=%d err=%v", count, err)
		}
		if _, err := pool.Generate(t.Context(), "unused", call, nil); err == nil {
			t.Error("unbound removed provider is visible")
		}
		newResult, err := pool.Generate(t.Context(), "p", call, func(frame provider.Frame) {
			if got := pool.Inflight()["p"]; got != 2 {
				t.Errorf("in-flight count %d", got)
			}
		})
		if err != nil || !newResult.Final || len(newResult.Blocks) != 1 || newResult.Blocks[0].Text != "new" {
			t.Errorf("new result %+v err=%v", newResult, err)
		}
	})
	if err != nil || !oldResult.Final || oldResult.Attempt != 2 || len(oldResult.Blocks) != 1 || oldResult.Blocks[0].Text != "old" || oldRequests.Load() != 2 || pool.Inflight()["p"] != 0 {
		t.Fatalf("old result %+v in-flight %+v requests=%d err=%v", oldResult, pool.Inflight(), oldRequests.Load(), err)
	}
	if count, err := pool.Reset(nil); count != 0 || err != nil {
		t.Fatalf("remove configured provider count=%d err=%v", count, err)
	}
	if kept, err := pool.Generate(t.Context(), "p", call, nil); err != nil || !kept.Final || kept.Blocks[0].Text != "new" {
		t.Fatalf("bound provider %+v error %v", kept, err)
	}
}

func TestPoolClosesDrainingAndCurrentCalls(t *testing.T) {
	released := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		writeEvents(w, `{"choices":[{"delta":{"content":"partial"}}]}`)
		w.(http.Flusher).Flush()
		select {
		case <-r.Context().Done():
		case <-released:
		}
	}))
	defer upstream.Close()
	defer close(released)
	config := provider.Config{Name: "p", BaseURL: upstream.URL}
	pool, err := provider.NewPool([]provider.Config{config})
	if err != nil {
		t.Fatal(err)
	}
	defer pool.Close()
	ready := make(chan struct{}, 2)
	results := make(chan error, 2)
	begin := func() {
		go func() {
			result, err := pool.Generate(t.Context(), "p", provider.Call{Stream: true}, func(frame provider.Frame) {
				if frame.Text != "" {
					ready <- struct{}{}
				}
			})
			if result.Final || len(result.Blocks) != 1 || result.Blocks[0].Text != "partial" {
				results <- fmt.Errorf("bad partial result: %+v", result)
				return
			}
			results <- err
		}()
		select {
		case <-ready:
		case <-time.After(time.Second):
			t.Fatal("upstream did not start")
		}
	}
	begin()
	if _, err := pool.Reset([]provider.Config{config}); err != nil {
		t.Fatal(err)
	}
	begin()
	pool.Close()
	for range 2 {
		select {
		case err := <-results:
			if !errors.Is(err, provider.ErrClosed) {
				t.Errorf("cancellation error %v", err)
			}
		case <-time.After(time.Second):
			t.Fatal("provider did not cancel active call")
		}
	}
}

func TestConnectionWaitCountsTowardHeaderTimeout(t *testing.T) {
	started := make(chan struct{})
	release := make(chan struct{})
	var requests atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		io.Copy(io.Discard, r.Body)
		if requests.Add(1) != 1 {
			t.Error("connection limit allowed a queued request upstream")
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		w.(http.Flusher).Flush()
		close(started)
		select {
		case <-release:
		case <-r.Context().Done():
		}
	}))
	defer upstream.Close()
	defer close(release)
	client := newClient(t, provider.Config{BaseURL: upstream.URL, MaxConnections: 1, TimeoutFirstChunk: 200 * time.Millisecond})
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	first := make(chan error, 1)
	go func() {
		_, err := client.Generate(ctx, provider.Call{Stream: true}, nil)
		first <- err
	}()
	select {
	case <-started:
	case <-time.After(time.Second):
		t.Fatal("first request did not open its stream")
	}
	result, err := client.Generate(t.Context(), provider.Call{Stream: true}, nil)
	if provider.ErrorClass(err) != "header_timeout" || result.Final || requests.Load() != 1 {
		t.Fatalf("result %+v count=%d err=%v", result, requests.Load(), err)
	}
	cancel()
	if err := <-first; !errors.Is(err, context.Canceled) {
		t.Errorf("first cancellation %v", err)
	}
}
