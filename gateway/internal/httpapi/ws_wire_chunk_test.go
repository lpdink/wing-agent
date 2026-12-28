package httpapi

import (
	"bytes"
	"context"
	"encoding/json"
	"log/slog"
	"maps"
	"net"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

// Read the public keys independently of chunk's struct tags.
func wsWireParts(t *testing.T, frames [][]byte, soft int, kind string) (string, []string) {
	t.Helper()
	var id string
	var parts []string
	for i, frame := range frames {
		if len(frame) > soft || len(frame) > HardFrameBytes || !utf8.Valid(frame) {
			t.Fatalf("invalid frame %d (%d bytes)", i, len(frame))
		}
		var fields map[string]json.RawMessage
		if err := json.Unmarshal(frame, &fields); err != nil {
			t.Fatal(err)
		}
		keys := slices.Sorted(maps.Keys(fields))
		if !slices.Equal(keys, []string{"count", "data", "id", "index", "of_type", "type"}) {
			t.Fatalf("chunk keys: %v", keys)
		}
		var part chunk
		if err := json.Unmarshal(frame, &part); err != nil {
			t.Fatal(err)
		}
		if i == 0 {
			id = part.ID
		}
		if part.Type != "_chunk" || part.OfType != kind || part.ID == "" || part.ID != id || part.Index != i || part.Count != len(frames) || part.Data == "" {
			t.Fatalf("invalid %s envelope %d/%d", kind, i, len(frames))
		}
		if !bytes.Equal(fields["data"], mustEncode(part.Data)) {
			t.Fatalf("incorrect escaping in part %d", i)
		}
		parts = append(parts, part.Data)
	}
	return id, parts
}

func TestWSWireChunkLimits(t *testing.T) {
	if SoftFrameBytes != 8<<20 || HardFrameBytes != 16<<20 {
		t.Fatalf("unexpected limits %d/%d", SoftFrameBytes, HardFrameBytes)
	}
	small := mustEncode(wsWireSessionEvent("text", "hello").Wire())
	payload := bytes.Repeat([]byte{'x'}, SoftFrameBytes+1)
	for _, raw := range [][]byte{small, payload[:SoftFrameBytes]} {
		frames, err := eventFrames(raw, "text")
		if err != nil || len(frames) != 1 || !bytes.Equal(frames[0], raw) {
			t.Fatalf("changed %d-byte frame: %v", len(raw), err)
		}
	}
	frames, err := eventFrames(payload, "sync_session")
	if err != nil || len(frames) != 2 {
		t.Fatalf("one byte over limit gave %d frames: %v", len(frames), err)
	}
	_, parts := wsWireParts(t, frames, SoftFrameBytes, "sync_session")
	if strings.Join(parts, "") != string(payload) {
		t.Fatal("split changed payload")
	}
}

func TestWSWireChunkCuts(t *testing.T) {
	const kind = "sync_session"
	id := func() string { return "42" }
	// The production splitter reserves len(raw)'s digit width for both index and count.
	for _, tc := range []struct {
		name, unit          string
		count, soft, frames int
	}{
		{"full", "x", 2560, 1024, 3}, {"cjk", "中", 512, 1025, 2}, {"emoji", "🙂", 512, 1025, 3},
		{"escape", `"\`, 768, 1024, 4}, {"control", "a\x01b\\c\"d", 256, 1024, 4},
		{"separators", "\u2028\u2029\r\n\t\b\f", 256, 1024, 7},
	} {
		t.Run(tc.name, func(t *testing.T) {
			raw := strings.Repeat(tc.unit, tc.count)
			frames, err := splitEventFrames([]byte(raw), kind, tc.soft, id)
			if err != nil || len(frames) != tc.frames {
				t.Fatalf("got %d parts: %v", len(frames), err)
			}
			_, parts := wsWireParts(t, frames, tc.soft, kind)
			if strings.Join(parts, "") != raw {
				t.Fatal("payload mismatch")
			}
			for i, part := range parts[:len(parts)-1] {
				first, _ := utf8.DecodeRuneInString(parts[i+1])
				reserved := chunk{Type: "_chunk", ID: id(), OfType: kind, Index: len(raw), Count: len(raw), Data: part}
				if len(mustEncode(reserved)) > tc.soft {
					t.Fatal("exceeded chunk budget")
				}
				reserved.Data += string(first)
				if len(mustEncode(reserved)) <= tc.soft {
					t.Errorf("part %d left room for another character", i)
				}
			}
		})
	}
	for _, pieces := range [][]string{
		{strings.Repeat("a", 43) + `"`, `\` + strings.Repeat("b", 44), strings.Repeat("b", 46), strings.Repeat("b", 45)},
		{strings.Repeat("中", 15), strings.Repeat("中", 15), strings.Repeat("中", 15), "中\n\x00\"\\" + strings.Repeat("🙂", 7), strings.Repeat("🙂", 5)},
		{strings.Repeat("a", 45) + "\x7f", strings.Repeat("b", 46), strings.Repeat("b", 46), strings.Repeat("b", 8)},
	} {
		raw := []byte(strings.Join(pieces, ""))
		soft := 46 + len(mustEncode(chunk{Type: "_chunk", ID: id(), OfType: kind, Index: len(raw), Count: len(raw)}))
		frames, err := splitEventFrames(raw, kind, soft, id)
		if err != nil {
			t.Fatal(err)
		}
		_, got := wsWireParts(t, frames, soft, kind)
		if !slices.Equal(got, pieces) {
			t.Fatalf("cuts %q, want %q", got, pieces)
		}
	}
}

func TestWSWireTinyBudget(t *testing.T) {
	// Six bytes is the largest JSON escape. Reject an impossible envelope before slicing.
	raw := []byte(strings.Repeat("\x00", 150))
	id := func() string { return "42" }
	header := len(mustEncode(chunk{Type: "_chunk", ID: id(), OfType: "text", Index: len(raw), Count: len(raw)}))
	for _, soft := range []int{1, header + 1, header + 5} {
		if frames, err := splitEventFrames(raw, "text", soft, id); err == nil || len(frames) != 0 {
			t.Errorf("accepted impossible budget %d", soft)
		}
	}
	for _, unit := range []string{"\x00", "汉字", "🙂", `"""`, "abcdef"} {
		raw = []byte(strings.Repeat(unit, 150))
		frames, err := splitEventFrames(raw, "text", header+6, id)
		if err != nil || len(frames) != 150 {
			t.Fatalf("%q: %d frames, %v", unit, len(frames), err)
		}
		_, parts := wsWireParts(t, frames, header+6, "text")
		for i, part := range parts {
			if part != unit {
				t.Fatalf("part %d: %q, want %q", i, part, unit)
			}
		}
	}
}

func TestWSWireBroadcastAndDirectedChunks(t *testing.T) {
	s := New(Options{})
	defer s.Close()
	a, b := wsWireClient(t, s, "a"), wsWireClient(t, s, "b")
	text := strings.Repeat("x", SoftFrameBytes)
	queued := wsWireProject(t, wsWireSessionEvent("user_message_queued", session.Input{Content: text, RequestID: wsWireRequest}))
	committed := wsWireProject(t, wsWireSessionEvent("user_message_committed", session.InputCommit{RequestIDs: []string{wsWireRequest}, Message: conversation.Message{Role: conversation.RoleUser, Content: &text, UUID: wsWireID(1)}}))
	s.Broadcast(queued)
	s.Broadcast(committed)
	if !a.Enqueue(queued) || len(a.out) != 3 || len(b.out) != 2 {
		t.Fatal("unexpected queue size")
	}
	ids := map[string]bool{}
	for i, event := range []Event{queued, committed, queued} {
		batch := a.out[i]
		if len(batch.frames) != 2 || batch.chunks != 1 || !slices.Equal(batch.partial, []int{0}) {
			t.Fatalf("invalid batch %d", i)
		}
		id, parts := wsWireParts(t, batch.frames, SoftFrameBytes, event.Type)
		if ids[id] || strings.Join(parts, "") != string(mustEncode(event.Value)) {
			t.Fatalf("reused id or corrupted event %d", i)
		}
		ids[id] = true
		for j, f := range batch.frames {
			if i < 2 && &b.out[i].frames[j][0] != &f[0] {
				t.Fatal("broadcast split independently for each recipient")
			}
			if i == 2 {
				var global chunk
				if err := json.Unmarshal(b.out[0].frames[j], &global); err != nil || global.Data != parts[j] {
					t.Fatalf("directed cut %d differs: %v", j, err)
				}
			}
		}
	}
	if stats := s.WebSocketStats(); stats.EventsChunked != 5 || stats.BacklogBytes != int64(a.bytes+b.bytes) {
		t.Fatalf("accounting %+v", stats)
	}
}

func TestWSWireFirstBatchOverBudget(t *testing.T) {
	s := New(Options{})
	defer s.Close()
	c := wsWireClient(t, s, "over-budget")
	frame := mustEncode(wsWireSessionEvent("text", strings.Repeat("x", 1<<20)).Wire())
	var batch outbound
	for batch.bytes <= queueBytes {
		batch.addEvent([][]byte{frame})
	}
	if c.enqueue(batch) || c.closeCode != 1013 || c.closeText != "slow consumer" || c.ctx.Err() == nil || c.bytes != 0 || len(c.out) != 0 || s.WebSocketStats().RecycledBacklog != 1 {
		t.Fatal("oversized first batch was not rejected atomically")
	}
}

func TestWSWireBlockedWriterCleanup(t *testing.T) {
	for _, reason := range []string{"timeout", "detach"} {
		t.Run(reason, func(t *testing.T) {
			s, h, gate := gatedServer(t, Options{})
			slow := dial(t, h.URL+"/ws?client_id=slow", nil)
			fast := dial(t, h.URL+"/ws?client_id=fast", nil)
			var hello ConnectResponse
			readWS(t, slow, &hello)
			readWS(t, fast, &hello)
			c := s.Client("slow")
			var batch outbound
			if reason == "timeout" {
				// Keep the first write blocked in TCP after releasing the gate. A small
				// write can succeed between the context timer and the socket timer.
				if err := slow.UnderlyingConn().(*net.TCPConn).SetReadBuffer(64 << 10); err != nil {
					t.Fatal(err)
				}
				event := wsWireSessionEvent("text", strings.Repeat("x", SoftFrameBytes))
				frames, err := eventFrames(mustEncode(event.Wire()), event.Type)
				if err != nil || len(frames) < 2 {
					t.Fatalf("expected chunked event, got %d frames: %v", len(frames), err)
				}
				batch.addEvent(frames)
				budget, cancel := context.WithTimeout(t.Context(), 500*time.Millisecond)
				defer cancel()
				batch.ctx = budget
			} else {
				batch.addEvent(wsWireChunkSample(t)[1:])
			}
			gate.armed.Store(true)
			if !c.enqueue(batch) {
				t.Fatal("could not enqueue chunks")
			}
			gate.waitStart(t)
			c.sendFrameError(session.ErrInactiveAsk, wsWireSession, wsWireRequest)
			next := wsWireProject(t, wsWireSessionEvent("text", "peer is live"))
			s.Broadcast(next)
			_, raw, err := fast.ReadMessage()
			if err != nil || !bytes.Equal(raw, mustEncode(next.Value)) {
				t.Fatalf("peer stalled or changed payload: %v", err)
			}
			if reason == "detach" {
				c.stop(1000, "detach")
				gate.waitDeadline(t)
			}
			gate.unblock()
			select {
			case <-c.Detached():
			case <-time.After(5 * time.Second):
				t.Fatal("stale connection")
			}
			if s.Client("slow") != nil || c.Enqueue(next) {
				t.Fatal("accepted event after detach")
			}
			if reason == "detach" {
				_, raw, err = slow.ReadMessage()
				if err != nil || !bytes.Equal(raw, batch.frames[0]) {
					t.Fatalf("in-flight frame: %v", err)
				}
			}
			if _, _, err = slow.ReadMessage(); err == nil {
				t.Fatal("writer continued after cancellation")
			}
			deadline := time.Now().Add(5 * time.Second)
			for {
				c.mu.Lock()
				drained := c.bytes == 0 && c.eventBytes == 0 && len(c.out) == 0
				c.mu.Unlock()
				if drained {
					break
				}
				if time.Now().After(deadline) {
					t.Fatal("retained queued reply or chunks")
				}
				time.Sleep(time.Millisecond)
			}
			if reason == "timeout" && c.stats.recycledWriteTimeout.Load() != 1 {
				t.Fatal("missing write timeout")
			}
		})
	}
}

func TestWSWireHardLimitAtWriter(t *testing.T) {
	var logs bytes.Buffer
	delivered := make(chan struct{}, 4)
	s, h := testServer(t, Options{Logger: slog.New(slog.NewJSONHandler(&logs, nil)), OnWebSocketDelivery: func(time.Duration) { delivered <- struct{}{} }})
	socket := dial(t, h.URL+"/ws?client_id=drop-client", nil)
	var hello ConnectResponse
	readWS(t, socket, &hello)
	c := s.Client(hello.ClientID)
	// Exercise the final guard independently of eventFrames, which would split first.
	oversized := mustEncode(wsWireSessionEvent("text", strings.Repeat("x", HardFrameBytes)).Wire())
	var batch outbound
	for _, raw := range [][]byte{oversized, mustEncode(wsWireSessionEvent("text", "first").Wire()), oversized, mustEncode(wsWireSessionEvent("text", "last").Wire())} {
		batch.addEvent([][]byte{raw})
	}
	if !c.enqueue(batch) {
		t.Fatal("could not enqueue test batch")
	}
	for _, want := range []string{"first", "last"} {
		var message struct{ Content string }
		readWS(t, socket, &message)
		select {
		case <-delivered:
		case <-time.After(5 * time.Second):
			t.Fatal("missing delivery")
		}
		if message.Content != want {
			t.Fatalf("unexpected frame (%d bytes), want %q", len(message.Content), want)
		}
	}
	lines := strings.Split(strings.TrimSpace(logs.String()), "\n")
	if len(lines) != 2 {
		t.Fatalf("got %d warnings", len(lines))
	}
	for _, line := range lines {
		var fields map[string]any
		if err := json.Unmarshal([]byte(line), &fields); err != nil {
			t.Fatal(err)
		}
		if fields["level"] != "WARN" || fields["type"] != "text" || fields["client_id"] != hello.ClientID || fields["limit"] != float64(HardFrameBytes) || fields["size"] != float64(len(oversized)) || len(line) > 1024 {
			t.Fatal("missing frame context or logged payload")
		}
	}
}

func TestWSWireFailedWriteKeepsIdentity(t *testing.T) {
	var logs bytes.Buffer
	s := New(Options{Logger: slog.New(slog.NewJSONHandler(&logs, nil))})
	done := make(chan struct{})
	h := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { defer close(done); s.ServeHTTP(w, r) }))
	upgraded := make(chan *net.TCPConn, 1)
	h.Config.ConnState = func(conn net.Conn, state http.ConnState) {
		if state == http.StateHijacked {
			upgraded <- conn.(*net.TCPConn)
		}
	}
	h.Start()
	t.Cleanup(func() { s.Close(); h.Close() })
	ws := dial(t, h.URL+"/ws?client_id=write-error", nil)
	var hello ConnectResponse
	readWS(t, ws, &hello)
	c := s.Client(hello.ClientID)
	first := wsWireProject(t, wsWireSessionEvent("text", "first"))
	if !c.Enqueue(first) {
		t.Fatal("first event rejected")
	}
	readWS(t, ws, &EventHeader{})
	if err := (<-upgraded).CloseWrite(); err != nil {
		t.Fatal(err)
	}
	second := wsWireSessionEvent("text", "never log this text")
	second.SessionID, second.RequestID = "second-session", "second-request"
	if !c.Enqueue(wsWireProject(t, second), first) {
		t.Fatal("second batch rejected")
	}
	select {
	case <-c.Detached():
	case <-time.After(5 * time.Second):
		t.Fatal("failed write retained connection")
	}
	if stats := s.WebSocketStats(); stats.RecycledSendFailed != 1 || stats.OutboundFrames != 1 || stats.Clients != 0 {
		t.Fatalf("writer continued after failure: %+v", stats)
	}
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatal("failed writer did not stop")
	}
	var fields map[string]any
	if err := json.Unmarshal(logs.Bytes(), &fields); err != nil {
		t.Fatal(err)
	}
	if fields["level"] != "ERROR" || fields["request_id"] != second.RequestID || fields["session_id"] != second.SessionID || strings.Contains(logs.String(), "never log") {
		t.Fatal("incorrect error correlation or leaked content")
	}
}
