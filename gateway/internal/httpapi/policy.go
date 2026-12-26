package httpapi

import (
	"crypto/sha256"
	"crypto/subtle"
	"net"
	"net/http"
	"net/url"
	"regexp"
	"slices"
	"strconv"
	"strings"
)

const RoleToolRuntime = "tool_runtime"

type APIKey struct {
	Key, Role string
}

// Policy is a per-request snapshot. The caller publishes an immutable Keys slice.
type Policy struct {
	AuthEnabled bool
	Keys        []APIKey
	Setup       bool
	SetupDetail string
}

func (s *Server) policy() Policy {
	if s.options.Policy != nil {
		return s.options.Policy()
	}
	return Policy{}
}

func (p Policy) authorize(key string) (string, bool) {
	if !p.AuthEnabled {
		return "", true
	}
	if key == "" {
		return "", false
	}
	digest := sha256.Sum256([]byte(key))
	for _, entry := range p.Keys {
		expected := sha256.Sum256([]byte(entry.Key))
		if subtle.ConstantTimeCompare(digest[:], expected[:]) == 1 {
			return entry.Role, true
		}
	}
	return "", false
}

func extractKey(r *http.Request, queryAllowed bool) string {
	if auth := r.Header.Get("Authorization"); len(auth) >= 7 && strings.EqualFold(auth[:7], "Bearer ") {
		if key := strings.TrimSpace(auth[7:]); key != "" {
			return key
		}
	}
	if key := r.Header.Get("X-API-Key"); key != "" {
		return key
	}
	if queryAllowed {
		return queryLast(r, "api_key")
	}
	return ""
}

func queryLast(r *http.Request, name string) string {
	values := ParseQuery(r.URL.RawQuery)[name]
	if len(values) == 0 {
		return ""
	}
	return values[len(values)-1]
}

func loopback(host string) bool {
	return host == "127.0.0.1" || host == "::1" || host == "localhost"
}

func setupAllowed(path string) bool {
	switch path {
	case "/api/health", "/metrics", "/api/settings/schema", "/api/settings/get", "/api/settings/status",
		"/api/settings/set", "/api/shutdown", "/openapi.json", "/docs", "/redoc":
		return true
	default:
		return false
	}
}

func (s *Server) serveHTTP(w http.ResponseWriter, r *http.Request) {
	if s.cors(w, r) {
		return
	}
	p := s.policy()
	path := r.URL.Path
	if p.Setup {
		peer, _, _ := net.SplitHostPort(r.RemoteAddr)
		switch {
		case !loopback(peer):
			s.observeAuthRejection("setup_non_loopback")
			WriteError(w, &Error{Status: 403, Detail: "gateway is in setup mode: only loopback clients may read or repair the configuration"})
			return
		case !loopback(s.options.Host):
			s.observeAuthRejection("setup_non_loopback_bind")
			WriteError(w, &Error{Status: 403, Detail: "gateway is in setup mode: it is bound to a non-loopback address (" + s.options.Host + ") — keyless repair access is not offered; set gateway.host back to 127.0.0.1 and restart, or edit config.yaml directly"})
			return
		case !setupAllowed(path):
			WriteError(w, &Error{Status: 503, Code: "setup_mode", Detail: p.SetupDetail})
			return
		}
	} else if path != "/api/health" {
		key := extractKey(r, path == "/api/session/media" || path == "/api/workspace/read" ||
			s.options.Fleet != nil && fleetQueryKeyAllowed(path))
		role, ok := p.authorize(key)
		if !ok {
			reason := "invalid_key"
			if key == "" {
				reason = "missing_key"
			}
			s.observeAuthRejection(reason)
			WriteError(w, &Error{Status: 401, Detail: "Invalid or missing API key"})
			return
		}
		if role == RoleToolRuntime && path != "/api/tools/register" {
			s.observeAuthRejection("role_forbidden")
			WriteError(w, &Error{Status: 403, Detail: "Role not permitted to access this endpoint"})
			return
		}
	}
	serveGzip(http.HandlerFunc(s.dispatchHTTP), w, r)
}

func (s *Server) dispatchHTTP(w http.ResponseWriter, r *http.Request) {
	if s.options.Fleet != nil && s.serveFleetHTTP(w, r) {
		return
	}
	s.router.ServeHTTP(w, r)
}

func (s *Server) observeAuthRejection(reason string) {
	if observe := s.options.OnAuthRejection; observe != nil {
		observe(reason)
	}
}

var loopbackOrigin = regexp.MustCompile(`^https?://(localhost|127\.0\.0\.1|\[::1\])(:[0-9]+)?$`)

const corsMethods = "GET, POST, PATCH, DELETE, HEAD, OPTIONS"
const corsHeaders = "Accept, Accept-Language, Authorization, Content-Language, Content-Type, X-API-Key, X-Client-Id"

func (s *Server) cors(w http.ResponseWriter, r *http.Request) bool {
	origins := r.Header.Values("Origin")
	if len(origins) == 0 {
		return false
	}
	origin := origins[0]
	wildcard := slices.Contains(s.options.Origins, "*")
	allowed := wildcard || slices.Contains(s.options.Origins, origin) ||
		(loopback(s.options.Host) && loopbackOrigin.MatchString(origin))
	headers := w.Header()
	if wildcard && r.Header.Get("Cookie") == "" {
		headers.Set("Access-Control-Allow-Origin", "*")
	} else if allowed {
		headers.Set("Access-Control-Allow-Origin", origin)
		headers.Add("Vary", "Origin")
	}
	method := r.Header.Get("Access-Control-Request-Method")
	if r.Method != http.MethodOptions || method == "" {
		headers.Set("Access-Control-Expose-Headers", "Content-Range, Content-Disposition, ETag, Accept-Ranges")
		return false
	}
	if !wildcard {
		headers.Set("Vary", "Origin")
	}
	headers.Set("Access-Control-Allow-Methods", corsMethods)
	headers.Set("Access-Control-Allow-Headers", corsHeaders)
	headers.Set("Access-Control-Max-Age", "600")
	var failures []string
	if !allowed {
		failures = append(failures, "origin")
	}
	if !slices.Contains(strings.Split(corsMethods, ", "), method) {
		failures = append(failures, "method")
	}
	if requested := r.Header.Get("Access-Control-Request-Headers"); requested != "" {
		allowedHeaders := strings.Split(strings.ToLower(corsHeaders), ", ")
		for _, header := range strings.Split(strings.ToLower(requested), ",") {
			if !slices.Contains(allowedHeaders, strings.TrimSpace(header)) {
				failures = append(failures, "headers")
				break
			}
		}
	}
	headers.Set("Content-Type", "text/plain; charset=utf-8")
	if len(failures) != 0 {
		w.WriteHeader(http.StatusBadRequest)
		_, _ = w.Write([]byte("Disallowed CORS " + strings.Join(failures, ", ")))
	} else {
		_, _ = w.Write([]byte("OK"))
	}
	return true
}

// WebSocketOriginAllowed applies the shared browser policy before upgrading.
func WebSocketOriginAllowed(r *http.Request, allowed []string) bool {
	if len(r.Header.Values("Origin")) == 0 {
		return true
	}
	value := r.Header.Get("Origin")
	if slices.Contains(allowed, "*") || slices.Contains(allowed, value) {
		return true
	}
	origin, err := url.Parse(value)
	if err != nil || origin.Hostname() == "" || origin.User != nil || origin.Path != "" || origin.RawQuery != "" || origin.Fragment != "" ||
		(origin.Scheme != "http" && origin.Scheme != "https") {
		return false
	}
	if loopback(strings.ToLower(origin.Hostname())) {
		return true
	}
	host, err := url.Parse(origin.Scheme + "://" + r.Host)
	if err != nil || !strings.EqualFold(origin.Hostname(), host.Hostname()) {
		return false
	}
	originPort, originOK := originPortNumber(origin)
	hostPort, hostOK := originPortNumber(host)
	return originOK && hostOK && originPort == hostPort
}

func originPortNumber(u *url.URL) (int, bool) {
	if u.Port() == "" {
		return -1, true
	}
	port, err := strconv.ParseUint(u.Port(), 10, 16)
	return int(port), err == nil
}

func (s *Server) checkWebSocketOrigin(r *http.Request) bool {
	if WebSocketOriginAllowed(r, s.options.Origins) {
		return true
	}
	s.options.Logger.Warn("rejected WebSocket handshake", "path", r.URL.Path, "origin", r.Header.Get("Origin"), "host", r.Host)
	return false
}
