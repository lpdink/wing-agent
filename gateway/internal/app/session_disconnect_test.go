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

type observedDisconnect struct {
	httpapi.Sessions
	finished chan string
}

func (s observedDisconnect) Disconnect(client *httpapi.Client) {
	s.Sessions.Disconnect(client)
	s.finished <- client.ID()
}

func TestDisconnectDoesNotVisitUnsubscribedOwner(t *testing.T) {
	upstream, _ := coverageProvider(t, provider.OpenAI, false)
	entered, unblock, finished := make(chan struct{}), make(chan struct{}), make(chan string, 2)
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
	h := startCoverageGateway(t, upstream, provider.OpenAI, func(ctx context.Context, deps Dependencies) Services {
		out := services(ctx, deps)
		out.Sessions = observedDisconnect{out.Sessions, finished}
		return out
	})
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
	if err := ws.conn.Close(); err != nil {
		t.Fatal(err)
	}
	select {
	case id := <-finished:
		if id != ws.id {
			t.Fatalf("disconnect completed for %q, want %q", id, ws.id)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("disconnect waited for an owner with no subscription")
	}
	if reply := h.post(t, "release", coverageFields{"session_id": watched}); reply["released"] != true {
		t.Fatalf("closed connection still pins its owner: %+v", reply)
	}
	replacement := h.socket(t, ws.id)
	h.subscribe(t, replacement, watched)
	h.unsubscribe(t, replacement, watched)
	if reply := h.post(t, "release", coverageFields{"session_id": watched}); reply["released"] != true {
		t.Fatalf("replacement connection could not unsubscribe: %+v", reply)
	}
	releaseOwner()
	if err := coverageReceive(t, post); err != nil {
		t.Fatal(err)
	}
}
