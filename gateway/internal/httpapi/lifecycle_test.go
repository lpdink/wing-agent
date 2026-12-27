package httpapi

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/terminal"
)

func gatedServer(t *testing.T, options Options) (*Server, *httptest.Server, *writeGate) {
	t.Helper()
	s := New(options)
	h := httptest.NewUnstartedServer(s)
	gate := &writeGate{started: make(chan struct{}), deadline: make(chan time.Time, 1), release: make(chan struct{})}
	h.Listener = gatedListener{Listener: h.Listener, gate: gate}
	h.Start()
	t.Cleanup(func() {
		gate.unblock()
		s.Close()
		h.Close()
	})
	return s, h, gate
}

type writeGate struct {
	armed    atomic.Bool
	started  chan struct{}
	deadline chan time.Time
	release  chan struct{}
	once     sync.Once
}

func (g *writeGate) unblock() { g.once.Do(func() { close(g.release) }) }

func (g *writeGate) waitStart(t *testing.T) {
	t.Helper()
	select {
	case <-g.started:
	case <-time.After(5 * time.Second):
		t.Fatal("no blocked socket write")
	}
}

func (g *writeGate) waitDeadline(t *testing.T) {
	t.Helper()
	select {
	case deadline := <-g.deadline:
		if wait := time.Until(deadline); wait > 2*time.Second {
			t.Fatalf("socket retained normal write deadline: %v", wait)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("blocked socket did not receive a shutdown deadline")
	}
}

type gatedListener struct {
	net.Listener
	gate *writeGate
}

func (l gatedListener) Accept() (net.Conn, error) {
	c, err := l.Listener.Accept()
	if err != nil {
		return nil, err
	}
	return &gatedConn{Conn: c, gate: l.gate}, nil
}

type gatedConn struct {
	net.Conn
	gate    *writeGate
	blocked atomic.Bool
}

func (c *gatedConn) Write(data []byte) (int, error) {
	if c.gate.armed.CompareAndSwap(true, false) {
		c.blocked.Store(true)
		close(c.gate.started)
		<-c.gate.release
		c.blocked.Store(false)
	}
	return c.Conn.Write(data)
}

func (c *gatedConn) SetWriteDeadline(deadline time.Time) error {
	err := c.Conn.SetWriteDeadline(deadline)
	if err == nil && c.blocked.Load() {
		select {
		case c.gate.deadline <- deadline:
		default:
		}
	}
	return err
}

func TestSlowConsumerDetachesBeforeSocketDrains(t *testing.T) {
	p := testRemote{attached: make(chan *Client, 2), detached: make(chan *Client, 2)}
	var deliveries atomic.Int64
	s, server, gate := gatedServer(t, Options{RemoteTools: p, Sessions: wireSessions{},
		OnWebSocketDelivery: func(time.Duration) { deliveries.Add(1) }})
	address := server.URL + "/ws?client_id=reused"
	old := dial(t, address, nil)
	var hello ConnectResponse
	readWS(t, old, &hello)
	c := <-p.attached
	key := c.WatcherKey(true)
	gate.armed.Store(true)
	if !c.Enqueue(
		Event{"first", map[string]string{"type": "first"}},
		Event{"obsolete", map[string]string{"type": "obsolete"}},
	) {
		t.Fatal("seed batch did not enqueue")
	}
	gate.waitStart(t)
	// Share immutable wire bytes so the real byte budget can be exercised
	// without allocating the whole backlog in the test process.
	large := mustEncode(map[string]string{"type": "queued", "text": strings.Repeat("x", SoftFrameBytes-128)})
	batch := outbound{frames: [][]byte{large}, bytes: len(large)}
	filled := queueBytes / batch.bytes
	for i := 0; i < filled; i++ {
		if !c.enqueue(batch) {
			t.Fatalf("queue rejected frame %d below its byte budget", i)
		}
	}
	if c.enqueue(batch) {
		t.Fatal("a queue overflow was accepted")
	}
	select {
	case <-c.Detached():
		if c.Context().Err() == nil || s.Client("reused") != nil {
			t.Fatal("old adapter retained its connection")
		}
	case <-time.After(5 * time.Second):
		t.Fatal("detach waited on the socket writer")
	}
	select {
	case got := <-p.detached:
		if got != c {
			t.Fatal("detached the wrong tool host")
		}
	default:
		t.Fatal("connection released before tool detach")
	}
	gate.waitDeadline(t)
	next := dial(t, address, nil)
	readWS(t, next, &hello)
	replacement := <-p.attached
	if key == "" || c.WatcherKey(false) != key || replacement.WatcherKey(false) != "" || replacement.WatcherKey(true) == key {
		t.Fatal("replacement inherited the draining connection's watcher key")
	}
	gate.unblock()
	var first struct{ Type string }
	readWS(t, old, &first)
	if first.Type != "first" {
		t.Fatalf("unexpected in-flight event: %+v", first)
	}
	_, _, err := old.ReadMessage()
	if !websocket.IsCloseError(err, 1013) || !strings.Contains(err.Error(), "slow consumer") {
		t.Fatalf("expected 1013 after the in-flight frame, got %v", err)
	}
	if stats := s.WebSocketStats(); stats.RecycledBacklog != 1 || stats.RecycledWriteTimeout != 0 || stats.RecycledSendFailed != 0 {
		t.Fatalf("incorrect recycle accounting: %+v", stats)
	}
	if deliveries.Load() != 1 {
		t.Fatalf("expected only the in-flight event, got %d deliveries", deliveries.Load())
	}
	if s.Client("reused") != replacement || c == replacement {
		t.Fatal("old connection cleanup removed its replacement")
	}
}

func TestTerminalCancelsBlockedViewerWrites(t *testing.T) {
	for _, action := range []string{"replace", "close"} {
		t.Run(action, func(t *testing.T) {
			home := t.TempDir()
			t.Setenv("HOME", home)
			t.Setenv("WING_HOME", filepath.Join(home, "wing"))
			terms := terminal.New(nil)
			t.Cleanup(terms.Shutdown)
			_, server, gate := gatedServer(t, Options{Terminals: terms})
			status, body := post(t, server.URL+"/api/terminal/create", "", `{"cols":80,"rows":24,"shell":"/bin/sh"}`)
			var created struct{ Terminal terminal.Info }
			if err := json.Unmarshal([]byte(body), &created); err != nil || status != 200 {
				t.Fatalf("create: %d %s", status, body)
			}
			path := server.URL + "/ws/term?cols=80&rows=24&id=" + created.Terminal.ID
			old := dial(t, path, nil)
			var attached terminal.Attachment
			readWS(t, old, &attached)
			if _, _, err := old.ReadMessage(); err != nil {
				t.Fatal(err)
			}
			gate.armed.Store(true)
			if err := old.WriteMessage(websocket.BinaryMessage, []byte("printf 'hello\\n'\r")); err != nil {
				t.Fatal(err)
			}
			gate.waitStart(t)
			code, reason := 4009, "superseded"
			var closeResult chan bool
			if action == "replace" {
				next := dial(t, path, nil)
				readWS(t, next, &attached)
			} else {
				code, reason = 1000, "terminal closed"
				// Close also waits for PTY and process-group cleanup. Release the
				// socket write when its deadline is armed, while Close is running.
				closeResult = make(chan bool, 1)
				go func() { closeResult <- terms.Close(created.Terminal.ID) }()
			}
			gate.waitDeadline(t)
			gate.unblock()
			for {
				_, _, err := old.ReadMessage()
				if err != nil {
					if !websocket.IsCloseError(err, code) || !strings.Contains(err.Error(), reason) {
						t.Fatalf("expected close %d %s, got %v", code, reason, err)
					}
					break
				}
			}
			if closeResult != nil {
				select {
				case closed := <-closeResult:
					if !closed {
						t.Fatal("terminal had already closed")
					}
				case <-time.After(5 * time.Second):
					t.Fatal("terminal close did not complete")
				}
			}
		})
	}
}

func TestTerminalLetsOSResolveSymlinkAndParent(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("WING_HOME", filepath.Join(home, "wing"))
	for _, path := range []string{"left", "right/child"} {
		if err := os.MkdirAll(filepath.Join(home, path), 0o700); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Symlink("../right/child", filepath.Join(home, "left/link")); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, "right", "where"), []byte("right-directory\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	terms := terminal.New(nil)
	t.Cleanup(terms.Shutdown)
	_, server := testServer(t, Options{Terminals: terms})
	for _, cwd := range []string{home + "/left/link/..", "~/left/link/.."} {
		status, body := post(t, server.URL+"/api/terminal/create", "", fmt.Sprintf(`{"cols":80,"rows":24,"shell":"/bin/sh","cwd":%q}`, cwd))
		var created struct{ Terminal terminal.Info }
		if err := json.Unmarshal([]byte(body), &created); err != nil || status != 200 {
			t.Fatalf("terminal in %s: %d %s", cwd, status, body)
		}
		ws := dial(t, server.URL+"/ws/term?cols=80&rows=24&id="+created.Terminal.ID, nil)
		if err := ws.WriteMessage(websocket.BinaryMessage, []byte("cat ./where; exit\r")); err != nil {
			t.Fatal(err)
		}
		var output []byte
		for {
			kind, data, err := ws.ReadMessage()
			if err != nil {
				if !websocket.IsCloseError(err, 1000) {
					t.Fatal(err)
				}
				break
			}
			if kind == websocket.BinaryMessage {
				output = append(output, data...)
			}
		}
		if !bytes.Contains(output, []byte("right-directory\r\n")) {
			t.Fatalf("shell in %s lost kernel path resolution: %q", cwd, output)
		}
	}
}

// Constrain the real loopback send buffer so an unread RPC cannot fit in it.
type constrainedListener struct{ net.Listener }

func (listener constrainedListener) Accept() (net.Conn, error) {
	conn, err := listener.Listener.Accept()
	if err != nil {
		return nil, err
	}
	if err := conn.(*net.TCPConn).SetWriteBuffer(4096); err != nil {
		_ = conn.Close()
		return nil, err
	}
	return conn, nil
}

func TestBlockedToolRPCUsesCallDeadline(t *testing.T) {
	remote := testRemote{attached: make(chan *Client, 1), detached: make(chan *Client, 1)}
	s := New(Options{RemoteTools: remote, Sessions: wireSessions{}})
	server := httptest.NewUnstartedServer(s)
	server.Listener = constrainedListener{server.Listener}
	server.Start()
	t.Cleanup(func() { s.Close(); server.Close() })
	socket := dial(t, server.URL+"/ws?client_id=blocked-rpc", nil)
	var hello ConnectResponse
	readWS(t, socket, &hello)
	client := s.Client(hello.ClientID)
	if client == nil {
		t.Fatal("tool socket did not become ready")
	}
	payload := json.RawMessage(`{"text":"` + strings.Repeat("x", 4<<20) + `"}`)
	ctx, cancel := context.WithTimeout(t.Context(), 750*time.Millisecond)
	defer cancel()
	err := client.SendToolCall(ctx, ToolCallRequest{CallID: "blocked", Name: "test", Arguments: payload})
	if !errors.Is(err, context.DeadlineExceeded) && !errors.Is(err, errDisconnected) {
		t.Fatalf("blocked RPC error = %v", err)
	}
	select {
	case <-client.Detached():
		if client.Context().Err() == nil || s.Client(hello.ClientID) != nil {
			t.Fatal("blocked RPC retained its connection")
		}
		select {
		case detached := <-remote.detached:
			if detached != client {
				t.Fatal("detached the wrong tool host")
			}
		default:
			t.Fatal("connection released before tool detach")
		}
		if stats := s.WebSocketStats(); stats.RecycledWriteTimeout != 1 || stats.Clients != 0 {
			t.Fatalf("socket was not recycled for its write timeout: %+v", stats)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("RPC budget expired while the writer still owned the blocked socket")
	}
}

func TestEventDeliveryIncludesQueueWaitAndExcludesRPC(t *testing.T) {
	delivered := make(chan time.Duration, 8)
	s, server, gate := gatedServer(t, Options{OnWebSocketDelivery: func(d time.Duration) { delivered <- d }})
	ws := dial(t, server.URL+"/ws?client_id=watch", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	c := s.Client(hello.ClientID)
	gate.armed.Store(true)
	event := Event{"notice", map[string]string{"type": "notice"}}
	if !c.Enqueue(event) {
		t.Fatal("first enqueue failed")
	}
	gate.waitStart(t)
	if !c.Enqueue(event, event) {
		t.Fatal("batch enqueue failed")
	}
	const held = 10 * time.Millisecond
	time.Sleep(held)
	if len(delivered) != 0 {
		t.Fatal("observed a blocked write")
	}
	gate.unblock()
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	if err := c.SendToolCall(ctx, ToolCallRequest{CallID: "rpc"}); err != nil {
		t.Fatal(err)
	}
	if len(delivered) != 3 {
		t.Fatalf("observed %d events", len(delivered))
	}
	for range 3 {
		if elapsed := <-delivered; elapsed < held {
			t.Errorf("delivery omitted queue wait: %v", elapsed)
		}
	}
}
