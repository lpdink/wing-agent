package app

import (
	"bytes"
	"context"
	"fmt"
	"net/http"
	"sync"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

func TestDisconnectDoesNotVisitUnsubscribedOwner(t *testing.T) {
	upstream, _ := coverageProvider(t, provider.OpenAI, false)
	entered, unblock := make(chan struct{}), make(chan struct{})
	releaseOwner := sync.OnceFunc(func() { close(unblock) })
	services := coverageSessionServices(func(_ Dependencies, opts *session.Options) {
		opts.ExpandInput = func(text string) (string, error) {
			if text == "hold-owner" {
				close(entered)
				<-unblock
			}
			return text, nil
		}
	})
	h := startCoverageGateway(t, upstream, provider.OpenAI, services)
	defer releaseOwner()
	busy := h.create(t, "blocked-owner", coverageFields{})
	watched := h.create(t, "watched-owner", coverageFields{})
	ws := h.socket(t, "only-watches-one")
	for _, kinds := range [][]string{{"done"}, {}} {
		h.json(t, http.MethodPost, "/api/session/subscribe", coverageFields{"session_id": watched, "kinds": kinds, "replay": false}, ws.id, http.StatusOK)
		ws.expect(t, "context_stats")
	}
	post := make(chan error, 1)
	body := coverageJSON(t, coverageMessage(busy, "hold-request", "hold-owner"))
	go func() {
		request, err := http.NewRequestWithContext(t.Context(), http.MethodPost, h.base+"/api/session/send", bytes.NewReader(body))
		if err == nil {
			request.Header.Set("Content-Type", "application/json")
			response, requestErr := h.client.Do(request)
			err = requestErr
			if response != nil {
				response.Body.Close()
				if response.StatusCode != http.StatusOK {
					err = fmt.Errorf("blocked send returned %s", response.Status)
				}
			}
		}
		post <- err
	}()
	coverageReceive(t, entered)
	disconnect := func(socket coverageSocket) *httpapi.Client {
		t.Helper()
		client := h.app.wire.Client(socket.id)
		if err := socket.conn.Close(); err != nil {
			t.Fatal(err)
		}
		select {
		case <-client.Detached():
			if client.Context().Err() == nil || h.app.wire.Client(socket.id) != nil {
				t.Fatal("disconnected client still active")
			}
		case <-time.After(2 * time.Second):
			t.Fatal("disconnect waited for an owner with no subscription")
		}
		return client
	}
	idle := h.socket(t, "never-subscribed")
	h.unsubscribe(t, idle, busy)
	disconnect(idle)
	old := disconnect(ws)
	if reply := h.post(t, "release", coverageFields{"session_id": watched}); reply["released"] != true {
		t.Fatalf("closed connection still pins its owner: %+v", reply)
	}
	replacement := h.socket(t, ws.id)
	h.subscribe(t, replacement, watched)
	// An old request may have resolved the client before disconnect.
	ctx, cancel := context.WithTimeout(t.Context(), 2*time.Second)
	defer cancel()
	sessions := h.app.services.Sessions
	sessions.Unsubscribe(ctx, old, busy)
	if ctx.Err() != nil {
		t.Fatal("late unsubscribe waited for an owner after disconnect")
	}
	sessions.Unsubscribe(ctx, old, watched)
	err := sessions.Subscribe(t.Context(), old, watched, false, nil)
	if apiErr, ok := err.(*httpapi.Error); !ok || apiErr.Status != http.StatusBadRequest || apiErr.Detail != "client not connected" {
		t.Fatalf("subscribe with disconnected handle: %v", err)
	}
	h.json(t, http.MethodPost, "/api/session/release", coverageFields{"session_id": watched}, "", http.StatusConflict)
	h.unsubscribe(t, replacement, watched)
	if reply := h.post(t, "release", coverageFields{"session_id": watched}); reply["released"] != true {
		t.Fatalf("replacement connection could not unsubscribe: %+v", reply)
	}
	releaseOwner()
	if err := coverageReceive(t, post); err != nil {
		t.Fatal(err)
	}
}
