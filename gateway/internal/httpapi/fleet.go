package httpapi

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/fleet"
)

// RegisterFleet installs Fleet discovery routes during server construction.
func (s *Server) RegisterFleet(supervisor *fleet.Supervisor) {
	hosts := func(w http.ResponseWriter, _ *http.Request) {
		health := &fleet.Health{Version: s.options.Version, Uptime: float64(time.Since(s.options.Started) / time.Second)}
		if s.options.Commit != "" {
			health.Commit = &s.options.Commit
		}
		local := fleet.Host{Alias: fleet.LocalAlias, Status: "online", Health: health}
		WriteJSON(w, http.StatusOK, struct {
			Hosts []fleet.Host `json:"hosts"`
		}{Hosts: append([]fleet.Host{local}, supervisor.Hosts()...)})
	}
	s.router.HandleFunc(http.MethodGet, "/api/fleet/hosts", hosts)
	s.router.HandleFunc(http.MethodPost, "/api/fleet/refresh", func(w http.ResponseWriter, r *http.Request) {
		if err := supervisor.Refresh(r.Context()); err != nil {
			if r.Context().Err() == nil {
				WriteError(w, &Error{Status: 503, Detail: "Fleet is shutting down"})
			}
			return
		}
		hosts(w, r)
	})
}

func fleetPath(path string) (alias, suffix string, ok bool) {
	rest, prefixed := strings.CutPrefix(path, "/m/")
	alias, tail, separated := strings.Cut(rest, "/")
	return alias, "/" + tail, prefixed && separated && alias != ""
}

// FleetQueryKeyAllowed reports which Fleet byte endpoints accept query API keys.
func FleetQueryKeyAllowed(path string) bool {
	_, suffix, ok := fleetPath(path)
	return ok && (suffix == "/api/session/media" || suffix == "/api/workspace/read")
}

func fleetTarget(w http.ResponseWriter, supervisor *fleet.Supervisor, alias string) *fleet.Connection {
	known, target := supervisor.Target(alias)
	if !known {
		WriteError(w, &Error{Status: 404, Code: "fleet_unknown_host", Detail: fmt.Sprintf("Unknown Fleet host '%s'", alias)})
	} else if target == nil {
		writeFleetOffline(w, alias)
	}
	return target
}

func writeFleetOffline(w http.ResponseWriter, alias string) {
	WriteError(w, &Error{Status: 502, Code: "fleet_host_offline",
		Detail: fmt.Sprintf("Fleet host '%s' is offline. Check SSH and the remote Gateway.", alias)})
}

func fleetURL(w http.ResponseWriter, r *http.Request, alias, suffix string, target *fleet.Connection, scheme string) *url.URL {
	rawAlias, rawSuffix, ok := fleetPath(r.URL.EscapedPath())
	decodedAlias, err := url.PathUnescape(rawAlias)
	if !ok || err != nil || decodedAlias != alias {
		WriteError(w, &Error{Status: 500, Detail: "Could not resolve the Fleet proxy path"})
		return nil
	}
	return &url.URL{Scheme: scheme, Host: target.Address, Path: suffix, RawPath: rawSuffix,
		RawQuery: r.URL.RawQuery, ForceQuery: r.URL.ForceQuery}
}

func fleetHeaders(headers http.Header) http.Header {
	filtered := headers.Clone()
	for _, value := range headers.Values("Connection") {
		for token := range strings.SplitSeq(value, ",") {
			filtered.Del(strings.TrimSpace(token))
		}
	}
	for _, key := range []string{"Connection", "Keep-Alive", "Proxy-Authenticate", "Proxy-Authorization",
		"Proxy-Connection", "Te", "Trailer", "Transfer-Encoding", "Upgrade"} {
		filtered.Del(key)
	}
	return filtered
}

func fleetUpstreamHeaders(headers http.Header, key string) http.Header {
	filtered := fleetHeaders(headers)
	if key != "" {
		filtered.Del("X-API-Key")
		filtered.Set("Authorization", "Bearer "+key)
	}
	if _, present := filtered["User-Agent"]; !present {
		filtered.Set("User-Agent", "")
	}
	return filtered
}

func fleetRequestContext(r *http.Request, target *fleet.Connection) (context.Context, func()) {
	ctx, cancel := context.WithCancel(r.Context())
	stop := context.AfterFunc(target.Context(), cancel)
	if target.Context().Err() != nil {
		cancel()
	}
	return ctx, func() {
		stop()
		cancel()
	}
}

// ServeFleetHTTP dispatches the Fleet proxy after the ordinary HTTP policy checks.
func (s *Server) ServeFleetHTTP(w http.ResponseWriter, r *http.Request, supervisor *fleet.Supervisor) bool {
	alias, suffix, matched := fleetPath(r.URL.Path)
	if !matched {
		return false
	}
	recordHTTPRoute(r, "/m/{alias}/{path}")
	target := fleetTarget(w, supervisor, alias)
	if target == nil {
		return true
	}
	remote := fleetURL(w, r, alias, suffix, target, "http")
	if remote == nil {
		return true
	}
	ctx, cancel := fleetRequestContext(r, target)
	defer cancel()
	out := r.Clone(ctx)
	out.URL, out.Host, out.RequestURI = remote, remote.Host, ""
	out.Close, out.TransferEncoding, out.Trailer = false, nil, nil
	out.Header = fleetUpstreamHeaders(r.Header, target.APIKey)
	out.Header.Del("X-Forwarded-Proto")
	controller := http.NewResponseController(w)
	_ = controller.EnableFullDuplex()
	response, err := target.Transport.RoundTrip(out)
	if err != nil {
		if r.Context().Err() == nil {
			supervisor.Lost(alias, target)
			writeFleetOffline(w, alias)
		}
		return true
	}
	defer response.Body.Close()
	for key, values := range fleetHeaders(response.Header) {
		if strings.HasPrefix(key, "Access-Control-") && len(w.Header().Values(key)) > 0 {
			continue
		}
		for _, value := range values {
			if key == "Location" {
				value = fleetLocation(value, alias, target.Address)
			}
			w.Header().Add(key, value)
		}
	}
	w.WriteHeader(response.StatusCode)
	if r.Method == http.MethodHead || response.StatusCode == http.StatusSwitchingProtocols {
		return true
	}
	if controller.Flush() != nil {
		return true
	}
	reader := fleetResponseReader{response.Body, func() {
		if ctx.Err() == nil {
			supervisor.Lost(alias, target)
		}
	}}
	if _, err := io.Copy(fleetStreamWriter{w, controller}, reader); err != nil {
		// Headers are committed. End the stream without pretending the body is complete.
		panic(http.ErrAbortHandler)
	}
	return true
}

type fleetResponseReader struct {
	io.Reader
	upstreamLost func()
}

func (r fleetResponseReader) Read(p []byte) (int, error) {
	n, err := r.Reader.Read(p)
	if err != nil && !errors.Is(err, io.EOF) {
		r.upstreamLost()
	}
	return n, err
}

type fleetStreamWriter struct {
	io.Writer
	controller *http.ResponseController
}

func (w fleetStreamWriter) Write(p []byte) (int, error) {
	n, err := w.Writer.Write(p)
	if err == nil && n > 0 {
		err = w.controller.Flush()
	}
	return n, err
}

func fleetLocation(value, alias, address string) string {
	prefix := "/m/" + alias
	if strings.HasPrefix(value, "/") && !strings.HasPrefix(value, "//") {
		return prefix + value
	}
	location, err := url.Parse(value)
	if err != nil || !strings.EqualFold(location.Scheme, "http") || location.Host != address {
		return value
	}
	// Keep the upstream delimiter and escape spelling when replacing its authority.
	suffix := value[len("http://"):]
	split := strings.IndexAny(suffix, "/?#")
	if split == -1 {
		return prefix + "/"
	}
	suffix = suffix[split:]
	if !strings.HasPrefix(suffix, "/") {
		suffix = "/" + suffix
	}
	return prefix + suffix
}
