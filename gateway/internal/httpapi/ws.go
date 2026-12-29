package httpapi

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net"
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
	frames    [][]byte
	scheduled time.Time
	partial   []int // Non-final frame indices. Unchunked batches need no extra allocation.
	bytes     int
	sent      chan struct{}
	chunks    int64
	ctx       context.Context
}

// Client identifies a particular connection. Keep this handle for subscriptions
// and directed events so a replacement using the same ID cannot inherit them.
type Client struct {
	id, role   string
	declared   bool
	stats      *wsCounters
	onDelivery func(time.Duration)
	ctx        context.Context
	cancel     context.CancelFunc

	mu         sync.Mutex
	ready      bool
	out        []outbound
	bytes      int
	eventBytes int
	wake       chan struct{}
	closeCode  int
	closeText  string
	watcherKey string
	detached   chan struct{}
}

func (c *Client) ID() string               { return c.id }
func (c *Client) Context() context.Context { return c.ctx }

// Detached closes after the tool host, peer reservation and list watch are released.
func (c *Client) Detached() <-chan struct{} { return c.detached }

// WatcherKey is private to this connection even if the public ID is reused.
// Unsubscribe must skip owner lookup if the client has never subscribed.
func (c *Client) WatcherKey(subscribe bool) string {
	c.mu.Lock()
	defer c.mu.Unlock()
	if subscribe && c.watcherKey == "" {
		c.watcherKey = randomID()
	}
	return c.watcherKey
}

func (c *Client) ReceivesEvents() bool { return c.role != RoleToolRuntime }

// Enqueue appends an ordered and indivisible batch of application events.
func (c *Client) Enqueue(events ...Event) bool {
	if !c.ReceivesEvents() {
		return false
	}
	batch, err := encodeEvents(events)
	if errors.Is(err, errQueueFull) {
		c.recycle(&c.stats.recycledBacklog)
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
		batch.addEvent(frames)
		if batch.bytes > queueBytes {
			return outbound{}, errQueueFull
		}
	}
	return batch, nil
}

func (batch *outbound) addEvent(frames [][]byte) {
	if len(frames) > 1 {
		batch.chunks++
		for i := range len(frames) - 1 {
			batch.partial = append(batch.partial, len(batch.frames)+i)
		}
	}
	batch.frames = append(batch.frames, frames...)
	for _, frame := range frames {
		batch.bytes += len(frame)
	}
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
			client.recycle(&client.stats.recycledBacklog)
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
		c.recycleLocked(&c.stats.recycledBacklog)
		return false
	}
	if len(batch.frames) > 0 {
		c.bytes += batch.bytes
		if batch.sent == nil {
			c.eventBytes += batch.bytes
			c.stats.eventsChunked.Add(batch.chunks)
			batch.scheduled = time.Now()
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
	}
	c.cancel()
}

func (c *Client) recycle(counter *atomic.Int64) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.recycleLocked(counter)
}

func (c *Client) recycleLocked(counter *atomic.Int64) {
	if c.closeCode == 0 {
		counter.Add(1)
	}
	c.stopLocked(websocket.CloseTryAgainLater, "slow consumer")
}

// Close starts shutdown of all upgraded session sockets and rejects new ones.
// Their handlers run disconnect callbacks before returning.
func (s *Server) Close() {
	s.mu.Lock()
	s.closed = true
	for _, c := range s.peers {
		c.stop(websocket.CloseGoingAway, "gateway shutdown")
	}
	s.mu.Unlock()
	if s.list != nil {
		s.list.close()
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
	c := &Client{id: id, role: role, declared: declared, stats: &s.wsStats, onDelivery: s.options.OnWebSocketDelivery,
		ctx: ctx, cancel: cancel, wake: make(chan struct{}, 1)}
	s.peers[id] = c
	return c
}

func (s *Server) release(c *Client) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.peers[c.id] == c {
		delete(s.peers, c.id)
	}
}

func (s *Server) serveWebSocket(w http.ResponseWriter, r *http.Request) {
	policy := s.policy()
	role, authorized := policy.authorize(extractKey(r, true))
	id := queryLast(r, "client_id")
	if policy.Setup || !authorized || !s.checkWebSocketOrigin(r) || id == "default" || (role == RoleToolRuntime && id == "") {
		w.WriteHeader(http.StatusForbidden)
		return
	}
	c := s.reserve(r, id, role)
	if c == nil {
		w.WriteHeader(http.StatusForbidden)
		return
	}
	var detached <-chan struct{}
	defer func() {
		c.stop(websocket.CloseNormalClosure, "")
		if detached == nil {
			s.release(c)
		} else {
			<-detached
		}
	}()
	conn, err := upgrader.Upgrade(w, r, nil)
	if err != nil {
		return
	}
	conn.SetReadLimit(HardFrameBytes)
	defer interruptSocketWrite(conn, c.ctx.Done())()
	c.detached = make(chan struct{})
	host := c.declared && s.options.RemoteTools != nil
	if host {
		s.options.RemoteTools.Attach(c)
	}
	hello := ConnectResponse{Type: "connected", ClientID: c.id}
	watchList := c.ReceivesEvents() && s.list != nil
	if watchList {
		hello.SessionListWatch = 1
		hello.SessionListToken = s.list.attach(c)
	}
	context.AfterFunc(c.ctx, func() {
		defer close(c.detached)
		if host {
			s.options.RemoteTools.Detach(c)
		}
		s.release(c)
		if watchList {
			s.list.detach(c)
		}
	})
	detached = c.Detached()
	c.mu.Lock()
	c.ready = true
	c.mu.Unlock()
	if err := writeClientFrame(conn, mustEncode(hello), nil); err != nil {
		c.cancel()
		_ = conn.Close()
		return
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		c.writeLoop(conn, s.options.Logger)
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

func writeClientFrame(conn *websocket.Conn, data []byte, budget context.Context) error {
	deadline := time.Now().Add(writeTimeout)
	if budget != nil {
		if expires, ok := budget.Deadline(); ok && expires.Before(deadline) {
			deadline = expires
		}
	}
	_ = conn.SetWriteDeadline(deadline)
	return conn.WriteMessage(websocket.TextMessage, data)
}

// Read only identifiers, and only on failure. Never send frame contents to the log.
func (c *Client) frameLogger(logger *slog.Logger, frame []byte) *slog.Logger {
	var meta struct {
		Type      string `json:"type"`
		OfType    string `json:"of_type"`
		ID        string `json:"id"`
		SessionID string `json:"session_id"`
		RequestID string `json:"request_id"`
	}
	_ = json.Unmarshal(frame, &meta)
	if meta.Type == "_chunk" {
		return logger.With("client_id", c.id, "type", meta.OfType, "chunk_id", meta.ID)
	}
	return logger.With("client_id", c.id, "type", meta.Type, "session_id", meta.SessionID, "request_id", meta.RequestID)
}

func (c *Client) writeLoop(conn *websocket.Conn, logger *slog.Logger) {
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
			for i, frame := range batch.frames {
				if c.ctx.Err() != nil || (batch.ctx != nil && batch.ctx.Err() != nil) {
					break
				}
				partial := len(batch.partial) > 0 && batch.partial[0] == i
				if partial {
					batch.partial = batch.partial[1:]
				}
				// Defense in depth if a producer ever bypasses the soft limit. RPCs check before enqueue.
				if batch.sent == nil && len(frame) > HardFrameBytes {
					c.frameLogger(logger, frame).Warn("Dropping oversized WebSocket frame", "size", len(frame), "limit", HardFrameBytes)
					continue
				}
				if err := writeClientFrame(conn, frame, batch.ctx); err != nil {
					var networkError net.Error
					if errors.As(err, &networkError) && networkError.Timeout() {
						c.recycle(&c.stats.recycledWriteTimeout)
					} else {
						c.recycle(&c.stats.recycledSendFailed)
					}
					if batch.sent == nil {
						c.frameLogger(logger, frame).Error("WebSocket event write failed", "error", err)
					}
					c.writeClose(conn)
					return
				}
				if batch.sent == nil {
					c.stats.outboundFrames.Add(1)
					c.stats.outboundBytes.Add(int64(len(frame)))
					if !partial && c.onDelivery != nil {
						c.onDelivery(time.Since(batch.scheduled))
					}
				}
			}
			if batch.sent != nil && c.ctx.Err() == nil && (batch.ctx == nil || batch.ctx.Err() == nil) {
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
	c.writeClose(conn)
}

func (c *Client) writeClose(conn *websocket.Conn) {
	c.mu.Lock()
	code, text := c.closeCode, c.closeText
	c.mu.Unlock()
	if code != 0 {
		_ = conn.WriteControl(websocket.CloseMessage, websocket.FormatCloseMessage(code, text), time.Now().Add(time.Second))
	}
}

// Give an in-flight write a short chance to complete so the writer can send
// its close frame. A broken or blocked socket cannot delay logical detach.
func interruptSocketWrite(conn *websocket.Conn, done <-chan struct{}) func() {
	finished := make(chan struct{})
	go func() {
		select {
		case <-finished:
			return
		case <-done:
		}
		const grace = time.Second
		_ = conn.UnderlyingConn().SetWriteDeadline(time.Now().Add(grace))
		timer := time.NewTimer(grace)
		defer timer.Stop()
		select {
		case <-finished:
		case <-timer.C:
			_ = conn.Close()
		}
	}()
	return func() { close(finished) }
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
				s.observeInvalidFrame()
				continue
			}
			s.rejectMalformedFrame(c, err)
			continue
		}
		if _, isResult := fields["call_id"]; isResult {
			s.receiveToolResult(c, data, fields)
			continue
		}
		if c.role == RoleToolRuntime {
			if fields == nil { // JSON null is a valid JSON value but not a request object.
				s.observeInvalidFrame()
			}
			c.sendFrameError(errors.New("tool_runtime role cannot send user messages"), "", "")
			continue
		}
		var body sendBody
		if err := json.Unmarshal(data, &body); err != nil {
			s.rejectMalformedFrame(c, err)
			continue
		}
		if body.SessionID == nil || body.Content == nil || (fields["request_id"] != nil && body.RequestID == nil) {
			s.rejectMalformedFrame(c, errors.New("invalid client request"))
			continue
		}
		message, err := body.message(c)
		if err != nil {
			s.rejectMalformedFrame(c, err)
			continue
		}
		if err := validateRequestID(message.RequestID); err != nil {
			s.rejectMalformedFrame(c, err)
			continue
		}
		if raw := fields["scoped_tools"]; raw != nil {
			if err := message.decodeScopedTools(raw, body.RequestID != nil); err != nil {
				c.sendFrameError(err, message.SessionID, message.RequestID)
				continue
			}
		}
		if field := unicodeField(data, ""); field != "" {
			c.sendFrameError(messageUnicodeError(field), message.SessionID, message.RequestID)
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

func (s *Server) rejectMalformedFrame(c *Client, err error) {
	s.observeInvalidFrame()
	c.sendFrameError(err, "", "")
}

func (s *Server) observeInvalidFrame() {
	if observe := s.options.OnWebSocketError; observe != nil {
		observe("invalid_frame")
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
	c.sendFrameErrorAt(err, session, request, time.Now())
}

func (c *Client) sendFrameErrorAt(err error, session, request string, now time.Time) {
	frame := ErrorFrame{Type: "error", CreatedAt: now.Format("2006-01-02T15:04:05.000000"), Status: 500, Message: err.Error(), SessionID: session, RequestID: request}
	var apiErr *Error
	if errors.As(err, &apiErr) {
		switch apiErr.Status {
		case http.StatusBadRequest:
			frame.Status, frame.ErrorCode = apiErr.Status, apiErr.Code
		case http.StatusConflict:
			frame.Status = apiErr.Status
		}
	}
	if request == "" {
		frame.RequestID = randomID()
	}
	frames, err := eventFrames(mustEncode(frame), frame.Type)
	if err != nil {
		return
	}
	var batch outbound
	batch.addEvent(frames)
	c.enqueue(batch)
}

// WebSocketStats reports live /ws clients, event writer counters and queue sizes.
type WebSocketStats struct {
	// Clients includes tool-runtime sockets. Terminal sockets have their own lifecycle.
	Clients                       int
	BacklogBytes, MaxBacklogBytes int64
	OutboundBytes, OutboundFrames int64
	EventsChunked                 int64
	RecycledBacklog               int64
	RecycledWriteTimeout          int64
	RecycledSendFailed            int64
}

type wsCounters struct {
	outboundBytes, outboundFrames, eventsChunked              atomic.Int64
	recycledBacklog, recycledWriteTimeout, recycledSendFailed atomic.Int64
}

func (s *Server) WebSocketStats() WebSocketStats {
	stats := WebSocketStats{
		OutboundBytes: s.wsStats.outboundBytes.Load(), OutboundFrames: s.wsStats.outboundFrames.Load(),
		EventsChunked: s.wsStats.eventsChunked.Load(), RecycledBacklog: s.wsStats.recycledBacklog.Load(),
		RecycledWriteTimeout: s.wsStats.recycledWriteTimeout.Load(), RecycledSendFailed: s.wsStats.recycledSendFailed.Load(),
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, c := range s.peers {
		c.mu.Lock()
		if c.ready && c.ctx.Err() == nil {
			stats.Clients++
			if c.ReceivesEvents() {
				queued := int64(c.eventBytes)
				stats.BacklogBytes += queued
				stats.MaxBacklogBytes = max(stats.MaxBacklogBytes, queued)
			}
		}
		c.mu.Unlock()
	}
	return stats
}
