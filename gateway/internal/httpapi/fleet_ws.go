package httpapi

import (
	"context"
	"errors"
	"net"
	"net/http"
	"slices"
	"strings"
	"time"

	"github.com/gorilla/websocket"
)

func (s *Server) serveFleetWebSocket(w http.ResponseWriter, r *http.Request) bool {
	supervisor := s.options.Fleet
	alias, suffix, matched := fleetPath(r.URL.Path)
	if !strings.HasPrefix(r.URL.Path, "/m/") {
		return false
	}
	if !matched || (suffix != "/ws" && suffix != "/ws/term") {
		WriteError(w, &Error{Status: 403})
		return true
	}
	policy := s.policy()
	if policy.Setup {
		WriteError(w, &Error{Status: 503, Code: "setup_mode", Detail: policy.SetupDetail})
		return true
	}
	role, ok := policy.authorize(extractKey(r, true))
	if !ok {
		WriteError(w, &Error{Status: 401})
		return true
	}
	if role == RoleToolRuntime {
		WriteError(w, &Error{Status: 403})
		return true
	}
	if !s.checkWebSocketOrigin(r) {
		WriteError(w, &Error{Status: 403, Detail: "Origin forbidden"})
		return true
	}
	target := fleetTarget(w, supervisor, alias)
	if target == nil {
		return true
	}
	remote := fleetURL(w, r, alias, suffix, target, "ws")
	if remote == nil {
		return true
	}
	ctx, cancel := fleetRequestContext(r, target)
	defer cancel()
	headers := fleetUpstreamHeaders(r.Header, target.APIKey)
	for _, key := range []string{"Sec-WebSocket-Key", "Sec-WebSocket-Version", "Sec-WebSocket-Extensions", "Sec-WebSocket-Protocol"} {
		headers.Del(key)
	}
	// The remote gateway checks the original Host and Origin while TCP stays on the SSH loopback.
	headers.Set("Host", r.Host)
	dialer := websocket.Dialer{HandshakeTimeout: target.Timeout, Subprotocols: websocket.Subprotocols(r)}
	upstream, response, err := dialFleetWebSocket(ctx, dialer, remote.String(), headers)
	if response != nil && response.Body != nil {
		defer response.Body.Close()
	}
	if err != nil {
		if response != nil && response.StatusCode != http.StatusSwitchingProtocols {
			WriteError(w, &Error{Status: response.StatusCode, Code: "fleet_upstream_rejected"})
		} else {
			if r.Context().Err() == nil {
				supervisor.Lost(alias, target)
			}
			writeFleetOffline(w, alias)
		}
		return true
	}
	defer upstream.Close()
	accept := upgrader
	if protocol := upstream.Subprotocol(); protocol != "" {
		if !slices.Contains(dialer.Subprotocols, protocol) {
			supervisor.Lost(alias, target)
			writeFleetOffline(w, alias)
			return true
		}
		accept.Subprotocols = []string{protocol}
	}
	client, err := accept.Upgrade(w, r, nil)
	if err != nil {
		return true
	}
	defer client.Close()
	client.SetReadLimit(HardFrameBytes)
	relayFleetWebSocket(ctx, client, upstream)
	return true
}

func dialFleetWebSocket(ctx context.Context, dialer websocket.Dialer, target string, headers http.Header) (*websocket.Conn, *http.Response, error) {
	var network net.Dialer
	var stop func() bool
	dialer.NetDialContext = func(dialCtx context.Context, networkName, address string) (net.Conn, error) {
		conn, err := network.DialContext(dialCtx, networkName, address)
		if err == nil {
			// Gorilla uses deadlines for the handshake. Cancellation also needs to wake its socket read.
			stop = context.AfterFunc(ctx, func() { _ = conn.Close() })
		}
		return conn, err
	}
	conn, response, err := dialer.DialContext(ctx, target, headers)
	if stop != nil {
		stop()
	}
	if err == nil && ctx.Err() != nil {
		_ = conn.Close()
		return nil, response, ctx.Err()
	}
	return conn, response, err
}

type fleetRelayEnd struct {
	fromUpstream bool
	writeFailed  bool
	err          error
}

func relayFleetWebSocket(ctx context.Context, client, upstream *websocket.Conn) {
	ended := make(chan fleetRelayEnd, 2)
	for _, conn := range []*websocket.Conn{client, upstream} {
		conn.SetCloseHandler(func(int, string) error { return nil })
	}
	go pumpFleetWebSocket(client, upstream, false, ended)
	go pumpFleetWebSocket(upstream, client, true, ended)
	remaining := 2
	defer func() {
		_ = client.Close()
		_ = upstream.Close()
		for range remaining {
			<-ended
		}
	}()
	var result fleetRelayEnd
	select {
	case <-ctx.Done():
		fleetClose(client, websocket.CloseInternalServerErr, "Upstream connection lost")
		return
	case result = <-ended:
		remaining--
	}
	if result.writeFailed && !result.fromUpstream {
		// Let the upstream reader forward any buffered messages and the remote close.
		timer := time.NewTimer(time.Second)
		defer timer.Stop()
		select {
		case result = <-ended:
			remaining--
		case <-timer.C:
		case <-ctx.Done():
		}
	}
	code, reason := result.closeStatus()
	if result.fromUpstream {
		fleetClose(client, code, reason)
		fleetClose(upstream, code, reason)
	} else {
		fleetClose(upstream, code, reason)
		fleetClose(client, code, reason)
	}
}

func (end fleetRelayEnd) closeStatus() (int, string) {
	var closed *websocket.CloseError
	if !end.writeFailed && errors.As(end.err, &closed) {
		switch closed.Code {
		case websocket.CloseNoStatusReceived, websocket.CloseTLSHandshake:
			return websocket.CloseNormalClosure, ""
		case websocket.CloseAbnormalClosure:
		default:
			return closed.Code, closed.Text
		}
	}
	if (end.fromUpstream && !end.writeFailed) || (!end.fromUpstream && end.writeFailed) {
		return websocket.CloseInternalServerErr, "Upstream connection lost"
	}
	return websocket.CloseNormalClosure, ""
}

func pumpFleetWebSocket(src, dst *websocket.Conn, fromUpstream bool, ended chan<- fleetRelayEnd) {
	for {
		kind, payload, err := src.ReadMessage()
		if err != nil {
			ended <- fleetRelayEnd{fromUpstream: fromUpstream, err: err}
			return
		}
		if err := dst.WriteMessage(kind, payload); err != nil {
			ended <- fleetRelayEnd{fromUpstream: fromUpstream, writeFailed: true, err: err}
			return
		}
	}
}

func fleetClose(conn *websocket.Conn, code int, reason string) {
	_ = conn.WriteControl(websocket.CloseMessage, websocket.FormatCloseMessage(code, reason), time.Now().Add(time.Second))
}
