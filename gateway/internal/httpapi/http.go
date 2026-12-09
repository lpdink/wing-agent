// Package httpapi implements the Gateway's public HTTP and WebSocket transport.
package httpapi

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"mime"
	"net/http"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/terminal"
)

type Options struct {
	Host, Version, Commit string
	Started               time.Time
	Origins               []string
	Policy                func() Policy
	Shutdown              func()
	// HTTPMiddleware wraps ordinary HTTP requests. WebSocket upgrades use the
	// transport lifecycle and WebSocketStats.
	HTTPMiddleware func(http.Handler) http.Handler
	// OnHTTPRequest observes completed HTTP dispatch. The route is the matched
	// template or "unmatched". The path has no query string.
	OnHTTPRequest func(method, path, route string, status int, elapsed time.Duration)
	// OnAuthRejection receives the reason at each HTTP authentication denial.
	OnAuthRejection func(reason string)
	// OnWebSocketError receives "invalid_frame" once for each malformed /ws frame.
	// It runs synchronously and may be called concurrently across connections.
	OnWebSocketError func(kind string)
	Sessions         Sessions
	RemoteTools      RemoteTools
	SessionList      SessionListSource
	Terminals        *terminal.Service
	SessionWorkspace SessionWorkspace
	SessionFiles     SessionFiles
	Metrics          http.Handler
	MetricsEnabled   func() bool
	Register         func(*Router)
}

type Server struct {
	options Options
	router  Router
	http    http.Handler
	openapi []byte
	mu      sync.Mutex
	peers   map[string]*Client
	closed  bool
	list    *listWatch
	wsStats wsCounters
}

func New(options Options) *Server {
	if options.Host == "" {
		options.Host = "127.0.0.1"
	}
	if options.Version == "" {
		options.Version = "dev"
	}
	if options.Started.IsZero() {
		options.Started = time.Now()
	}
	options.Origins = slices.Clone(options.Origins)
	s := &Server{options: options, router: Router{routes: make(map[string][]route)}, peers: make(map[string]*Client)}
	s.router.HandleFunc(http.MethodGet, "/api/health", s.health)
	s.registerWorkspace()
	s.registerDocs()
	if options.Metrics != nil {
		s.router.HandleFunc(http.MethodGet, "/metrics", func(w http.ResponseWriter, r *http.Request) {
			if !s.policy().Setup && options.MetricsEnabled != nil && !options.MetricsEnabled() {
				WriteError(w, &Error{Status: 404, Detail: "Not Found"})
				return
			}
			options.Metrics.ServeHTTP(w, r)
		})
	}
	if options.SessionFiles != nil {
		s.router.HandleFunc(http.MethodGet, "/api/session/media", s.readMedia)
		s.router.HandleFunc(http.MethodPost, "/api/session/media", s.upload(UploadMedia))
		s.router.HandleFunc(http.MethodPost, "/api/session/files", s.upload(UploadFile))
	}
	if options.Terminals != nil {
		s.registerTerminal()
	}
	if options.Shutdown != nil {
		s.router.HandleFunc(http.MethodPost, "/api/shutdown", func(w http.ResponseWriter, _ *http.Request) {
			WriteJSON(w, 200, struct {
				Status string `json:"status"`
			}{"shutting_down"})
			time.AfterFunc(100*time.Millisecond, options.Shutdown)
		})
	}
	if options.Sessions != nil {
		s.router.HandleFunc(http.MethodPost, "/api/session/send", s.send)
		s.router.HandleFunc(http.MethodPost, "/api/session/subscribe", s.subscription(true))
		s.router.HandleFunc(http.MethodPost, "/api/session/unsubscribe", s.subscription(false))
	}
	if options.RemoteTools != nil {
		s.router.HandleFunc(http.MethodPost, "/api/tools/register", s.registerTools)
	}
	if options.SessionList != nil {
		s.list = newListWatch(options.SessionList)
		s.router.HandleFunc(http.MethodPost, "/api/session/list/subscribe", s.listSubscription(true))
		s.router.HandleFunc(http.MethodPost, "/api/session/list/unsubscribe", s.listSubscription(false))
	}
	if options.Register != nil {
		options.Register(&s.router)
	}
	s.openapi = s.buildOpenAPI()
	s.http = http.HandlerFunc(s.serveHTTP)
	if options.HTTPMiddleware != nil {
		s.http = options.HTTPMiddleware(s.http)
	}
	return s
}

func (s *Server) health(w http.ResponseWriter, _ *http.Request) {
	var commit *string
	if s.options.Commit != "" {
		commit = &s.options.Commit
	}
	WriteJSON(w, 200, HealthResponse{"wing-gateway", "ok", s.options.Version, commit, int64(time.Since(s.options.Started) / time.Second)})
}

type HealthResponse struct {
	Service string  `json:"service"`
	Status  string  `json:"status"`
	Version string  `json:"version"`
	Commit  *string `json:"commit"`
	Uptime  int64   `json:"uptime"`
}

func (s *Server) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if r.Method == http.MethodGet && isUpgrade(r) {
		switch {
		case r.URL.Path == "/ws":
			s.serveWebSocket(w, r)
			return
		case r.URL.Path == "/ws/term" && s.options.Terminals != nil:
			s.serveTerminalWS(w, r)
			return
		}
	}
	s.serveObservedHTTP(w, r)
}

// Router registers exact public paths. Register routes during construction.
// Application handlers can use the same JSON and error helpers as built-in endpoints.
type Router struct {
	routes map[string][]route
}

type route struct {
	method  string
	handler http.Handler
	openapi json.RawMessage
}

func (r *Router) Handle(method, path string, handler http.Handler) {
	if r.routes == nil {
		r.routes = make(map[string][]route)
	}
	if method == "" || !strings.HasPrefix(path, "/") || handler == nil {
		panic("invalid gateway route: " + method + " " + path)
	}
	for _, existing := range r.routes[path] {
		if existing.method == method {
			panic("duplicate gateway route: " + method + " " + path)
		}
	}
	r.routes[path] = append(r.routes[path], route{method: method, handler: handler})
}

func (r *Router) HandleFunc(method, path string, handler http.HandlerFunc) {
	r.Handle(method, path, handler)
}

// Document changes the OpenAPI operation for a registered application route.
// The operation is a JSON object in the OpenAPI 3.1 Operation shape.
func (r *Router) Document(method, path string, operation json.RawMessage) {
	var value map[string]json.RawMessage
	if err := json.Unmarshal(operation, &value); err != nil || value == nil {
		panic("invalid OpenAPI operation: " + method + " " + path)
	}
	for i := range r.routes[path] {
		if r.routes[path][i].method == method {
			r.routes[path][i].openapi = slices.Clone(operation)
			return
		}
	}
	panic("unregistered OpenAPI operation: " + method + " " + path)
}

func (r *Router) ServeHTTP(w http.ResponseWriter, req *http.Request) {
	path := req.URL.Path
	if methods := r.routes[path]; len(methods) != 0 {
		recordHTTPRoute(req, path)
		for _, route := range methods {
			if req.Method == route.method {
				route.handler.ServeHTTP(w, req)
				return
			}
		}
		allow := make([]string, 0, len(methods))
		for _, route := range methods {
			allow = append(allow, route.method)
		}
		w.Header().Set("Allow", strings.Join(allow, ", "))
		WriteError(w, &Error{Status: 405, Detail: "Method Not Allowed"})
		return
	}
	if path != "/" {
		alternate := strings.TrimRight(path, "/")
		if alternate == path {
			alternate += "/"
		}
		if len(r.routes[alternate]) != 0 {
			url := *req.URL
			url.Path, url.RawPath = alternate, ""
			http.Redirect(w, req, url.String(), http.StatusTemporaryRedirect)
			return
		}
	}
	WriteError(w, &Error{Status: 404, Detail: "Not Found"})
}

type Error struct {
	Status    int    `json:"-"`
	Code      string `json:"error"`
	Detail    string `json:"detail,omitempty"`
	SessionID string `json:"session_id,omitempty"`
	UUID      string `json:"uuid,omitempty"`
}

func (e *Error) Error() string { return e.Detail }

var errorCodes = map[int]string{
	400: "bad_request", 401: "unauthorized", 403: "forbidden", 404: "not_found",
	405: "method_not_allowed", 422: "validation_error", 500: "internal_error",
	503: "service_unavailable", 504: "gateway_timeout",
}

func WriteError(w http.ResponseWriter, err error) {
	var coded *Error
	if !errors.As(err, &coded) {
		coded = &Error{Status: 500, Detail: "Internal Server Error"}
	}
	body := *coded
	if body.Code == "" {
		body.Code = errorCodes[body.Status]
		if body.Code == "" {
			body.Code = "error"
		}
	}
	WriteJSON(w, body.Status, body)
}

func WriteJSON(w http.ResponseWriter, status int, value any) {
	data, err := encodeJSON(value)
	if err != nil {
		status = 500
		data = []byte(`{"error":"internal_error","detail":"Internal Server Error"}`)
	}
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_, _ = w.Write(data)
}

func encodeJSON(value any) ([]byte, error) {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(value); err != nil {
		return nil, err
	}
	return buf.Bytes()[:buf.Len()-1], nil
}

// DecodeJSON decodes one complete JSON value. Request DTOs can use pointers to
// distinguish required fields from null and omitted fields.
var errMissingBody = &Error{Status: 422, Detail: "Field required"}

func DecodeJSON(w http.ResponseWriter, r *http.Request, dst any) error {
	body, err := io.ReadAll(http.MaxBytesReader(limitWriter(w), r.Body, HardFrameBytes))
	if err != nil {
		return &Error{Status: 400, Detail: "There was an error parsing the body"}
	}
	if len(bytes.TrimSpace(body)) == 0 || bytes.Equal(bytes.TrimSpace(body), []byte("null")) {
		return errMissingBody
	}
	mediaType, _, err := mime.ParseMediaType(r.Header.Get("Content-Type"))
	if err != nil || (mediaType != "application/json" &&
		!(strings.HasPrefix(mediaType, "application/") && strings.HasSuffix(mediaType, "+json"))) {
		return &Error{Status: 422, Detail: "Input should be a valid dictionary or object to extract fields from"}
	}
	if err := json.Unmarshal(body, dst); err != nil {
		detail := "Invalid request body"
		var syntax *json.SyntaxError
		if errors.As(err, &syntax) {
			detail = "JSON decode error"
		}
		return &Error{Status: 422, Detail: detail}
	}
	if field := unicodeField(body, ""); field != "" {
		return unicodeError(field)
	}
	return nil
}

func RequireClientID(r *http.Request) (string, error) {
	id := r.Header.Get("X-Client-Id")
	if id == "" {
		return "", &Error{Status: 400, Detail: "missing X-Client-Id header"}
	}
	return id, nil
}

func required(field string) *Error {
	return &Error{Status: 422, Detail: fmt.Sprintf("Field required: %s", field)}
}

type OK struct {
	OK bool `json:"ok"`
}
