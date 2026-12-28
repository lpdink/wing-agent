package app

import (
	"net/http"
	"sync"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
)

// requestDrain tracks handlers that still own upgraded connections after
// http.Server.Shutdown has drained ordinary HTTP requests.
type requestDrain struct {
	mu     sync.Mutex
	active int
	done   chan struct{}
}

func (d *requestDrain) admit() bool {
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.done != nil {
		return false
	}
	d.active++
	return true
}

func (d *requestDrain) release() {
	d.mu.Lock()
	defer d.mu.Unlock()
	d.active--
	if d.active == 0 && d.done != nil {
		close(d.done)
	}
}

func (d *requestDrain) stop() <-chan struct{} {
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.done == nil {
		d.done = make(chan struct{})
		if d.active == 0 {
			close(d.done)
		}
	}
	return d.done
}

func (a *App) serveRequest(w http.ResponseWriter, r *http.Request) {
	if !a.requests.admit() {
		httpapi.WriteError(w, &httpapi.Error{Status: 503, Detail: "gateway is shutting down"})
		return
	}
	defer a.requests.release()
	a.wire.ServeHTTP(w, r)
}
