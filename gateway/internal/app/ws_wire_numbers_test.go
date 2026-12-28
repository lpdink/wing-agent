package app

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

// Pause the OpenAI stream after the tool block is complete but before the
// provider returns. A subscriber can now observe the uncommitted projection.
func TestWSWireToolNumbersAcrossReconnect(t *testing.T) {
	for _, test := range []struct {
		name   string
		values []json.Number
	}{
		{"control", []json.Number{"1"}},
		{"overflow", []json.Number{"1e400"}},
		{"mixed", []json.Number{"1e400", "1e-500", "1.234567890123456789", "9007199254740993"}},
	} {
		t.Run(test.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "read.txt")
			if err := os.WriteFile(path, []byte("read succeeded"), 0600); err != nil {
				t.Fatal(err)
			}
			args := coverageJSON(t, coverageFields{"path": path, "z": test.values})
			call := coverageFields{"index": 0, "id": "exact-read", "type": "function", "function": coverageFields{"name": "Read", "arguments": string(args)}}
			response := func(delta coverageFields, reason string) []byte {
				return coverageJSON(t, coverageFields{"choices": []coverageFields{{"delta": delta, "finish_reason": reason}}})
			}
			tool := response(coverageFields{"tool_calls": []coverageFields{call}}, "tool_calls")
			text := response(coverageFields{"content": "read complete"}, "stop")
			release := make(chan struct{})
			var requests atomic.Int32
			upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodPost || r.URL.Path != "/chat/completions" {
					t.Errorf("unexpected upstream %s %s", r.Method, r.URL.Path)
					w.WriteHeader(404)
					return
				}
				w.Header().Set("Content-Type", "text/event-stream")
				switch requests.Add(1) {
				case 1:
					fmt.Fprintf(w, "data: %s\n\n", tool)
					w.(http.Flusher).Flush()
					select {
					case <-release:
					case <-r.Context().Done():
						return
					}
				case 2:
					wsWireCheckProviderReplay(t, r, args)
					fmt.Fprintf(w, "data: %s\n\n", text)
				default:
					t.Error("unexpected extra provider request")
				}
				fmt.Fprint(w, "data: [DONE]\n\n")
			}))
			t.Cleanup(upstream.Close)
			h := startCoverageGateway(t, upstream.URL, provider.OpenAI, nil)
			finish := sync.OnceFunc(func() { close(release) })
			defer finish()
			id := h.create(t, "exact-arguments", coverageFields{"tools": []string{"Read"}})
			client := h.socket(t, "live")
			h.subscribe(t, client, id)
			client.send(t, coverageMessage(id, "numeric-tool", "read the selected file"))
			stream := wsWireExpect(t, client, "tool_call_stream")
			if stream.Call != "exact-read" || stream.Fragment != string(args) {
				t.Fatalf("unexpected tool delta %q: %q", stream.Call, stream.Fragment)
			}
			pending := h.socket(t, "during-generation")
			h.json(t, http.MethodPost, "/api/session/subscribe", coverageFields{"session_id": id}, pending.id, http.StatusOK)
			mid := wsWireExpect(t, pending, "sync_session")
			wsWireCheckCall(t, mid.Uncommitted.ToolCalls, args)
			finish()
			assistant := wsWireExpect(t, client, "assistant_turn")
			if len(assistant.Blocks) != 1 || assistant.Blocks[0].ID != "exact-read" || !bytes.Equal(assistant.Blocks[0].Input, args) {
				t.Fatalf("assistant tool block: %+v", assistant.Blocks)
			}
			for _, kind := range []string{"tool_call", "tool_call_result"} {
				frame := wsWireExpect(t, client, kind)
				if frame.Call != "exact-read" || !bytes.Equal(frame.Args, args) {
					t.Fatalf("%s changed tool arguments: %s", kind, frame.Args)
				}
				if kind == "tool_call_result" && (!frame.Success || !strings.Contains(frame.Output, "read succeeded")) {
					t.Fatalf("tool did not read file: %q", frame.Output)
				}
			}
			final := wsWireExpect(t, client, "assistant_turn")
			if len(final.Blocks) != 1 || final.Blocks[0].Text != "read complete" {
				t.Fatalf("final blocks: %+v", final.Blocks)
			}
			if result := wsWireExpect(t, client, "turn_result"); result.Result != "read complete" {
				t.Fatalf("result: %q", result.Result)
			}
			wsWireExpect(t, client, "done")
			for _, socket := range []coverageSocket{pending, client} {
				peer := h.app.wire.Client(socket.id)
				if err := socket.conn.Close(); err != nil {
					t.Fatal(err)
				}
				coverageReceive(t, peer.Detached())
			}
			next := h.socket(t, "reconnected")
			h.json(t, http.MethodPost, "/api/session/subscribe", coverageFields{"session_id": id}, next.id, http.StatusOK)
			messages := wsWireExpect(t, next, "sync_session").Messages
			if len(messages) != 4 || messages[0].Content != "read the selected file" || messages[2].ToolCallID != "exact-read" ||
				!strings.Contains(messages[2].Content, "read succeeded") || messages[3].Content != "read complete" {
				t.Fatalf("incomplete replay: %+v", messages)
			}
			wsWireCheckCall(t, messages[1].ToolCalls, args)
			wsWireExpect(t, next, "session_init")
			wsWireExpect(t, next, "context_stats")
			if requests.Load() != 2 {
				t.Fatalf("provider requests: %d", requests.Load())
			}
		})
	}
}

func wsWireCheckProviderReplay(t *testing.T, r *http.Request, args []byte) {
	var request struct {
		Messages []struct {
			Calls []struct {
				ID       string
				Function struct{ Arguments string }
			} `json:"tool_calls"`
		}
	}
	if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
		t.Error(err)
		return
	}
	want, err := wirejson.Prompt(args)
	if err != nil {
		t.Error(err)
		return
	}
	for _, msg := range request.Messages {
		if len(msg.Calls) == 1 && msg.Calls[0].ID == "exact-read" && msg.Calls[0].Function.Arguments == want {
			return
		}
	}
	t.Errorf("missing tool arguments in followup provider request, want %s", want)
}

func wsWireCheckCall(t *testing.T, calls []conversation.ReplayToolCall, args []byte) {
	t.Helper()
	if len(calls) != 1 || calls[0].ID != "exact-read" || calls[0].Name != "Read" || !bytes.Equal(calls[0].Arguments, args) {
		t.Fatalf("wrong replay call: %+v", calls)
	}
}

// Do not decode free-form tool arguments through map[string]any (float64).
type wsWireFrame struct {
	Type   string
	Blocks []struct {
		ID, Text string
		Input    json.RawMessage
	} `json:"content_blocks"`
	Call        string          `json:"tool_call_id"`
	Fragment    string          `json:"args_fragment"`
	Args        json.RawMessage `json:"tool_args"`
	Output      string          `json:"tool_result"`
	Success     bool            `json:"tool_success"`
	Messages    []conversation.ReplayMessage
	Uncommitted conversation.ReplayMessage
	Result      string
}

func wsWireExpect(t *testing.T, ws coverageSocket, kind string) wsWireFrame {
	t.Helper()
	if err := ws.conn.SetReadDeadline(time.Now().Add(8 * time.Second)); err != nil {
		t.Fatal(err)
	}
	for range 80 {
		typ, raw, err := ws.conn.ReadMessage()
		if err != nil || typ != websocket.TextMessage {
			t.Fatalf("waiting for %s: %v", kind, err)
		}
		var frame wsWireFrame
		if err := json.Unmarshal(raw, &frame); err != nil {
			t.Fatal(err)
		}
		if frame.Type == kind {
			return frame
		}
		if frame.Type == "error" || frame.Type == "done" {
			t.Fatalf("unexpected %s before %s: %s", frame.Type, kind, raw)
		}
	}
	t.Fatalf("missing %s", kind)
	return wsWireFrame{}
}
