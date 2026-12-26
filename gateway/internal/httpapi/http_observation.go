package httpapi

import (
	"context"
	"net/http"
	"time"
)

type httpObservationKey struct{}

type observedResponse struct {
	http.ResponseWriter
	route  string
	status int
}

func (w *observedResponse) Unwrap() http.ResponseWriter { return w.ResponseWriter }

func (w *observedResponse) WriteHeader(status int) {
	w.ResponseWriter.WriteHeader(status)
	if w.status == 0 && (status >= 200 || status == http.StatusSwitchingProtocols) {
		w.status = status
	}
}

func (w *observedResponse) Write(data []byte) (int, error) {
	n, err := w.ResponseWriter.Write(data)
	if w.status == 0 {
		w.status = http.StatusOK
	}
	return n, err
}

func (w *observedResponse) Flush() { _ = w.FlushError() }

func (w *observedResponse) FlushError() error {
	err := http.NewResponseController(w.ResponseWriter).Flush()
	if err == nil && w.status == 0 {
		w.status = http.StatusOK
	}
	return err
}

func (s *Server) serveObservedHTTP(w http.ResponseWriter, r *http.Request) {
	observe := s.options.OnHTTPRequest
	if observe == nil {
		s.http.ServeHTTP(w, r)
		return
	}
	started := time.Now()
	method, path := r.Method, r.URL.Path
	response := &observedResponse{ResponseWriter: w, route: "unmatched"}
	completed := false
	defer func() {
		status := response.status
		switch {
		case !completed:
			status = http.StatusInternalServerError
		case status == 0:
			status = http.StatusOK
		}
		observe(method, path, response.route, status, time.Since(started))
	}()
	s.http.ServeHTTP(response, r.WithContext(context.WithValue(r.Context(), httpObservationKey{}, response)))
	completed = true
}

func recordHTTPRoute(req *http.Request, route string) {
	if observation, ok := req.Context().Value(httpObservationKey{}).(*observedResponse); ok {
		observation.route = route
	}
}

func limitWriter(w http.ResponseWriter) http.ResponseWriter {
	// MaxBytesReader needs the underlying writer to mark an oversized body on
	// the server connection. It does not follow the ResponseController chain.
	for {
		wrapper, ok := w.(interface{ Unwrap() http.ResponseWriter })
		if !ok {
			return w
		}
		w = wrapper.Unwrap()
	}
}
