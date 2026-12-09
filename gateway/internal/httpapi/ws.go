package httpapi

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"sync"
	"sync/atomic"
	"time"

	"github.com/gorilla/websocket"
)

const writeTimeout = 60 * time.Second

var errQueueFull = errors.New("WebSocket send queue full")
var errDisconnected = errors.New("WebSocket disconnected")

var upgrader = websocket.Upgrader{
	HandshakeTimeout: 10 * time.Second,
	CheckOrigin:      func(*http.Request) bool { return true },
}

func isUpgrade(r *http.Request) bool { return websocket.IsWebSocketUpgrade(r) }

type ConnectResponse struct {
	Type             string `json:"type"`
	ClientID         string `json:"client_id"`
	SessionListWatch int    `json:"session_list_watch,omitempty"`
	SessionListToken string `json:"session_list_token,omitempty"`
}

type outbound struct {
	frames [][]byte
	bytes  int
	sent   chan struct{}
	chunks int64
	ctx    context.Context
}

// Client identifies a particular connection. Keep this handle for subscriptions
// and directed events so a replacement using the same ID cannot inherit them.
type Client struct {
	id, role string
	declared bool
	stats    *wsCounters
	ctx      context.Context
	cancel   context.CancelFunc

	mu         sync.Mutex
	ready      bool
	out        []outbound
	bytes      int
	eventBytes int
	wake       chan struct{}
	closeCode  int
	closeText  string
}

func (c *Client) ID() string               { return c.id }
func (c *Client) Context() context.Context { return c.ctx }

func (c *Client) ReceivesEvents() bool { return c.role != RoleToolRuntime }

// Enqueue appends an ordered and indivisible batch of application events.
func (c *Client) Enqueue(events ...Event) bool {
	if !c.ReceivesEvents() {
		return false
	}
	batch, err := encodeEvents(events)
	if errors.Is(err, errQueueFull) {
		c.stop(websocket.CloseTryAgainLater, "slow consumer")
	}
	return err == nil && c.enqueue(batch)
}

func encodeEvents(events []Event) (outbound, error) {
	var batch outbound
	for _, event := range events {
		if event.Type == "llm_call_finished" {
			continue
		}
		data, err := encodeJSON(event.Value)
		if err != nil {
			return outbound{}, err
		}
		frames, err := eventFrames(data, event.Type)
		if err != nil {
			return outbound{}, err
		}
		if len(frames) > 1 {
			batch.chunks++
		}
		batch.frames = append(batch.frames, frames...)
		for _, frame := range frames {
			batch.bytes += len(frame)
		}
		if batch.bytes > queueBytes {
			return outbound{}, errQueueFull
		}
	}
	return batch, nil
}

// Broadcast sends one event to each currently ready event client.
func (s *Server) Broadcast(event Event) {
	batch, err := encodeEvents([]Event{event})
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, client := range s.peers {
		if client.role == RoleToolRuntime || !client.isReady() {
			continue
		}
		if errors.Is(err, errQueueFull) {
			client.stop(websocket.CloseTryAgainLater, "slow consumer")
		} else if err == nil {
			client.enqueue(batch)
		}
	}
}

func (c *Client) enqueue(batch outbound) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	if !c.ready || c.ctx.Err() != nil {
		return false
	}
	if c.bytes+batch.bytes > queueBytes {
		c.stopLocked(websocket.CloseTryAgainLater, "slow consumer")
		return false
	}
	if len(batch.frames) > 0 {
		c.bytes += batch.bytes
		if batch.sent == nil {
			c.eventBytes += batch.bytes
			c.stats.eventsChunked.Add(batch.chunks)
		}
		c.out = append(c.out, batch)
		select {
		case c.wake <- struct{}{}:
		default:
		}
	}
	return true
}

func (c *Client) isReady() bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.ready && c.ctx.Err() == nil
}

func (c *Client) stop(code int, text string) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.stopLocked(code, text)
}

func (c *Client) stopLocked(code int, text string) {
	if c.closeCode == 0 {
		c.closeCode, c.closeText = code, text
		if code == websocket.CloseTryAgainLater {
			c.stats.recycled.Add(1)
		}
	}
	c.cancel()
}

// Close starts shutdown of all upgraded session sockets and rejects new ones.
// Their handlers run disconnect callbacks before returning.
func (s *Server) Close() {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.closed = true
	for _, c := range s.peers {
		c.stop(websocket.CloseGoingAway, "gateway shutdown")
	}
}

// Client finds the currently ready connection for id.
func (s *Server) Client(id string) *Client {
	s.mu.Lock()
	defer s.mu.Unlock()
	if c := s.peers[id]; c != nil && c.isReady() {
		return c
	}
	return nil
}

func (s *Server) reserve(r *http.Request, id, role string) *Client {
	declared := id != ""
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed || (declared && s.peers[id] != nil) {
		return nil
	}
	if !declared {
		for id = randomID(); s.peers[id] != nil; id = randomID() {
		}
	}
	ctx, cancel := context.WithCancel(r.Context())
	c := &Client{id: id, role: role, declared: declared, stats: &s.wsStats, ctx: ctx, cancel: cancel, wake: make(chan struct{}, 1)}
	s.peers[id] = c
	return c
}

func (s *Server) serveWebSocket(w http.ResponseWriter, r *http.Request) {
	policy := s.policy()
	role, authorized := policy.authorize(extractKey(r, true))
	id := queryLast(r, "client_id")
	if policy.Setup || !authorized || id == "default" || (role == RoleToolRuntime && id == "") {
		w.WriteHeader(http.StatusForbidden)
		return
	}
	c := s.reserve(r, id, role)
	if c == nil {
		w.WriteHeader(http.StatusForbidden)
		return
	}
	defer func() {
		c.stop(websocket.CloseNormalClosure, "")
		s.mu.Lock()
		delete(s.peers, c.id)
		s.mu.Unlock()
	}()
	conn, err := upgrader.Upgrade(w, r, nil)
	if err != nil {
		return
	}
	conn.SetReadLimit(HardFrameBytes)
	var cleanup []func()
	if c.declared && s.options.RemoteTools != nil {
		s.options.RemoteTools.Attach(c)
		cleanup = append(cleanup, func() { s.options.RemoteTools.Detach(c) })
	}
	hello := ConnectResponse{Type: "connected", ClientID: c.id}
	if c.role != RoleToolRuntime && s.list != nil {
		hello.SessionListWatch = 1
		hello.SessionListToken = s.list.attach(c)
		cleanup = append(cleanup, func() { s.list.detach(c) })
	}
	if s.options.Sessions != nil && c.ReceivesEvents() {
		cleanup = append(cleanup, func() { s.options.Sessions.Disconnect(c) })
	}
	disconnected := make(chan struct{})
	context.AfterFunc(c.ctx, func() {
		defer close(disconnected)
		for _, release := range cleanup {
			release()
		}
	})
	defer func() {
		c.cancel()
		<-disconnected
	}()
	c.mu.Lock()
	c.ready = true
	c.mu.Unlock()
	if !c.write(conn, mustEncode(hello)) {
		c.cancel()
		_ = conn.Close()
		return
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		c.writeLoop(conn)
	}()
	s.readLoop(conn, c)
	c.stop(websocket.CloseNormalClosure, "")
	<-done
}

func mustEncode(value any) []byte {
	data, err := encodeJSON(value)
	if err != nil {
		panic(err)
	}
	return data
}

func (c *Client) write(conn *websocket.Conn, data []byte) bool {
	_ = conn.SetWriteDeadline(time.Now().Add(writeTimeout))
	return conn.WriteMessage(websocket.TextMessage, data) == nil
}

func (c *Client) writeLoop(conn *websocket.Conn) {
	defer conn.Close()
	defer c.cancel()
	defer func() {
		c.mu.Lock()
		defer c.mu.Unlock()
		c.out, c.bytes, c.eventBytes = nil, 0, 0
	}()
	for c.ctx.Err() == nil {
		c.mu.Lock()
		if len(c.out) == 0 {
			c.mu.Unlock()
			select {
			case <-c.ctx.Done():
			case <-c.wake:
			}
			continue
		}
		batch := c.out[0]
		c.out[0] = outbound{}
		c.out = c.out[1:]
		c.mu.Unlock()
		if batch.ctx == nil || batch.ctx.Err() == nil {
			for _, frame := range batch.frames {
				if !c.write(conn, frame) {
					return
				}
				if batch.sent == nil {
					c.stats.outboundFrames.Add(1)
					c.stats.outboundBytes.Add(int64(len(frame)))
				}
			}
			if batch.sent != nil {
				close(batch.sent)
			}
		}
		c.mu.Lock()
		c.bytes -= batch.bytes
		if batch.sent == nil {
			c.eventBytes -= batch.bytes
		}
		c.mu.Unlock()
	}
	c.mu.Lock()
	code, text := c.closeCode, c.closeText
	c.mu.Unlock()
	if code != 0 {
		_ = conn.WriteControl(websocket.CloseMessage, websocket.FormatCloseMessage(code, text), time.Now().Add(time.Second))
	}
}

func (s *Server) readLoop(conn *websocket.Conn, c *Client) {
	for c.ctx.Err() == nil {
		kind, data, err := conn.ReadMessage()
		if err != nil || kind != websocket.TextMessage {
			return
		}
		var fields map[string]json.RawMessage
		if err := json.Unmarshal(data, &fields); err != nil {
			if !json.Valid(data) {
				continue
			}
			c.sendFrameError(err, "", "")
			continue
		}
		if _, isResult := fields["call_id"]; isResult {
			s.receiveToolResult(c, data, fields)
			continue
		}
		if c.role == RoleToolRuntime {
			c.sendFrameError(errors.New("tool_runtime role cannot send user messages"), "", "")
			continue
		}
		var body sendBody
		if err := json.Unmarshal(data, &body); err != nil {
			c.sendFrameError(err, "", "")
			continue
		}
		if body.SessionID == nil || body.Content == nil || (fields["request_id"] != nil && body.RequestID == nil) {
			c.sendFrameError(errors.New("invalid client request"), "", "")
			continue
		}
		message := body.message(c)
		if err := validateRequestID(message.RequestID); err != nil {
			c.sendFrameError(err, "", "")
			continue
		}
		if field := unicodeField(data, ""); field != "" {
			c.sendFrameError(unicodeError(field), message.SessionID, message.RequestID)
			continue
		}
		if s.options.Sessions == nil {
			c.sendFrameError(errors.New("session service unavailable"), message.SessionID, message.RequestID)
			continue
		}
		if err := s.options.Sessions.Post(c.ctx, message); err != nil {
			c.sendFrameError(err, message.SessionID, message.RequestID)
		}
	}
}

type ErrorFrame struct {
	Type      string `json:"type"`
	CreatedAt string `json:"created_at"`
	Status    int    `json:"status_code"`
	Message   string `json:"message"`
	SessionID string `json:"session_id,omitempty"`
	RequestID string `json:"request_id,omitempty"`
	ErrorCode string `json:"error_code,omitempty"`
}

func (c *Client) sendFrameError(err error, session, request string) {
	frame := ErrorFrame{Type: "error", CreatedAt: time.Now().Format("2006-01-02T15:04:05.000000"), Status: 500, Message: err.Error(), SessionID: session, RequestID: request}
	var apiErr *Error
	if errors.As(err, &apiErr) && apiErr.Status == 400 {
		frame.Status, frame.ErrorCode = apiErr.Status, apiErr.Code
	}
	if request == "" {
		frame.RequestID = randomID()
	}
	frames, err := eventFrames(mustEncode(frame), frame.Type)
	if err != nil {
		return
	}
	batch := outbound{frames: frames}
	for _, data := range frames {
		batch.bytes += len(data)
	}
	c.enqueue(batch)
}

// WebSocketStats reports the event writer counters and current queue sizes.
type WebSocketStats struct {
	BacklogBytes, MaxBacklogBytes      int64
	OutboundBytes, OutboundFrames      int64
	EventsChunked, SlowClientsRecycled int64
}

type wsCounters struct {
	outboundBytes, outboundFrames, eventsChunked, recycled atomic.Int64
}

func (s *Server) WebSocketStats() WebSocketStats {
	stats := WebSocketStats{
		OutboundBytes: s.wsStats.outboundBytes.Load(), OutboundFrames: s.wsStats.outboundFrames.Load(),
		EventsChunked: s.wsStats.eventsChunked.Load(), SlowClientsRecycled: s.wsStats.recycled.Load(),
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, c := range s.peers {
		if !c.ReceivesEvents() {
			continue
		}
		c.mu.Lock()
		queued := int64(c.eventBytes)
		c.mu.Unlock()
		stats.BacklogBytes += queued
		stats.MaxBacklogBytes = max(stats.MaxBacklogBytes, queued)
	}
	return stats
}
