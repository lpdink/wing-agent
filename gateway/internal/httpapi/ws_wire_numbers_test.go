package httpapi

import (
	"bytes"
	"encoding/json"
	"math"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

// Each request isolates one numeric form. A raw sync_session is immediately
// followed by a chunked copy of the same queue bytes for transport parity.
func wsWireNumbers(t *testing.T) [][]byte {
	t.Helper()
	server := New(Options{})
	defer server.Close()
	client := wsWireClient(t, server, "numeric-contract")
	var lines [][]byte
	emit := func(request string, event session.Event, want []byte) {
		t.Helper()
		event.RequestID, event.SessionID, event.CreatedAt = request, wsWireSession, wsWireCreated
		var projected Event
		if conversation.EventPersists(event.Type) {
			event.UUID = wsWireID(100 + len(lines))
			projected = wsWireProject(t, event)
		} else {
			// Live metrics can exceed the disk event schema's int64 limit.
			// The subscription path sends transient events without journaling.
			projected = Event{Type: event.Type, Value: event.Wire()}
		}
		before := len(client.out)
		if !client.Enqueue(projected) || len(client.out) != before+1 {
			t.Fatalf("%s: rejected %s", request, event.Type)
		}
		batch := client.out[len(client.out)-1]
		if len(batch.frames) != 1 {
			t.Fatalf("%s: unexpected %s batch size %d", request, event.Type, len(batch.frames))
		}
		raw := batch.frames[0]
		if strings.HasPrefix(request, "usage-") && event.Type != "done" {
			wsWireCheckCount(t, event.Type, raw, want)
		} else if !bytes.Contains(raw, want) {
			t.Fatalf("%s: %s lost %s", request, event.Type, want)
		}
		lines = append(lines, raw)
		if event.Type != "sync_session" {
			return
		}
		frames, err := splitEventFrames(raw, event.Type, 512, func() string { return wsWireID(len(lines)) })
		if err != nil || len(frames) < 2 {
			t.Fatalf("%s: split %d frames: %v", request, len(frames), err)
		}
		_, parts := wsWireParts(t, frames, 512, event.Type)
		if strings.Join(parts, "") != string(raw) {
			t.Fatalf("%s: chunked snapshot changed", request)
		}
		lines = append(lines, frames...)
	}
	base := wsWireSnapshot(t, false)
	user := conversation.Message{Role: conversation.RoleUser, UUID: wsWireID(1), Content: new("read the selected file")}
	base.Replay = []conversation.ReplayMessage{conversation.ProjectMessage(user)}
	for _, tc := range []struct {
		request string
		value   any
	}{
		{"integer", json.Number("1")},
		{"finite", json.Number("1e4")},
		{"overflow", json.Number("1e400")},
		{"underflow", json.Number("1e-500")},
		{"decimal", json.Number("1.234567890123456789")},
		// Counter names inside arbitrary input must not trigger count coercion.
		{"nested", []any{map[string]any{
			"usage":   map[string]json.Number{"prompt_tokens": "1e400"},
			"numbers": []json.Number{"1e-500", "1.234567890123456789", "9007199254740993", "18446744073709551616"},
			"literal": "1e400",
		}}},
	} {
		args := mustEncode(map[string]any{"path": "read.txt", "value": tc.value})
		msg := conversation.Message{Role: conversation.RoleAssistant, UUID: wsWireID(2), ParentUUID: user.UUID, Timestamp: wsWireCreated,
			Blocks: []conversation.Block{{Type: conversation.BlockToolUse, Name: "Read", ID: "exact-read", Input: args}}}
		call := msg.ToolCalls()[0]
		out := tools.Result{Success: true, Output: tools.Output{Content: "read succeeded"}}
		pending := base
		pending.Status, pending.Uncommitted = "working", msg.Blocks
		emit(tc.request, wsWireSessionEvent("sync_session", pending), args)
		emit(tc.request, wsWireSessionEvent("assistant_turn", turn.AssistantEvent(msg, wsWireModel, msg.UUID)), args)
		emit(tc.request, wsWireSessionEvent("tool_call", turn.ToolCallEvent(call)), args)
		emit(tc.request, wsWireSessionEvent("tool_call_result", turn.ToolCallResultEvent(wsWireModel, call, out)), args)
		row, err := conversation.EncodeNode(conversation.Node{Message: &msg}, wsWireCreated)
		if err != nil {
			t.Fatal(err)
		}
		disk, err := conversation.EncodeRecord(row)
		if err != nil {
			t.Fatal(err)
		}
		row, err = conversation.ParseRecord(disk)
		if err != nil {
			t.Fatal(err)
		}
		recovered, err := conversation.DecodeNode(row)
		if err != nil {
			t.Fatal(err)
		}
		result := conversation.Message{Role: conversation.RoleTool, UUID: wsWireID(3), ParentUUID: msg.UUID, ToolCallID: call.ID, Content: &out.Content, ToolSuccess: &out.Success}
		history := base
		history.Replay, history.Events = conversation.NewChain([]conversation.Node{{Message: &user}, recovered, {Message: &result}}).Replay(nil)
		for _, kind := range []string{"sync_session", "session_history_refreshed"} {
			emit(tc.request, wsWireSessionEvent(kind, history), args)
		}
		emit(tc.request, wsWireSessionEvent("text", "after tool"), []byte("after tool"))
	}
	for _, tc := range []struct {
		request    string
		disk, wire json.Number
	}{
		{"usage-control", "120", "120"},
		{"usage-overflow", "9223372036854775808.0", "9223372036854775808"},
		{"usage-exponent", "1e500", json.Number("1" + strings.Repeat("0", 500))},
	} {
		var stored storage.SessionUsage
		if err := json.Unmarshal(mustEncode(map[string]json.Number{"prompt_tokens": tc.disk, "completion_tokens": "7"}), &stored); err != nil {
			t.Fatal(err)
		}
		if stored.CompletionTokens != 7 || (tc.disk != tc.wire && stored.PromptTokens != math.MaxInt64) {
			t.Fatalf("%s: unexpected stored usage %+v", tc.request, stored)
		}
		snapshot := base
		snapshot.Metadata.Usage = &stored
		want := []byte(tc.wire)
		for _, kind := range []string{"sync_session", "session_history_refreshed"} {
			emit(tc.request, wsWireSessionEvent(kind, snapshot), want)
		}
		usage := conversation.Usage{Model: wsWireModel}
		usage.SetTokenCounts(tc.wire, "7", "0")
		metrics := turn.FrameEvents(provider.Frame{Usage: &usage}, "qoder", time.Second, turn.CacheAttribution{})
		if len(metrics) != 1 || metrics[0].Type != "llm_call_metrics" {
			t.Fatalf("%s: expected metrics, got %+v", tc.request, metrics)
		}
		emit(tc.request, metrics[0], want)
		msg := conversation.Message{Role: conversation.RoleAssistant, Timestamp: wsWireCreated, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "reply"}}, Usage: &usage}
		emit(tc.request, wsWireSessionEvent("assistant_turn", turn.AssistantEvent(msg, wsWireModel, wsWireID(4))), want)
		emit(tc.request, wsWireSessionEvent("turn_result", session.Result{Text: "reply", Rounds: 1, Usage: usage}), want)
		aside := session.AsideWire{SessionID: wsWireSession, RequestID: tc.request, Purpose: "btw"}
		emit(tc.request, aside.Terminal(session.AsideResult{Content: "reply", Usage: usage, ToolsIgnored: []string{}, Model: wsWireModel}, nil), want)
		emit(tc.request, session.CompactResult{OriginalTokens: tc.wire, CompressedTokens: "7"}.Event(wsWireSession, wsWireModel), want)
		emit(tc.request, wsWireSessionEvent("done", session.Result{}), []byte("done"))
	}
	return lines
}

func wsWireCheckCount(t *testing.T, kind string, raw, want []byte) {
	t.Helper()
	var fields conversation.RawRecord
	if err := json.Unmarshal(raw, &fields); err != nil {
		t.Fatal(err)
	}
	key := "prompt_tokens"
	switch kind {
	case "sync_session", "session_history_refreshed", "assistant_turn", "turn_result":
		var usage conversation.RawRecord
		if err := json.Unmarshal(fields["usage"], &usage); err != nil {
			t.Fatal(err)
		}
		fields = usage
		if kind == "assistant_turn" || kind == "turn_result" {
			key = "input_tokens"
		}
	case "compact_done":
		key = "original_tokens"
	}
	if !bytes.Equal(fields[key], want) {
		t.Fatalf("%s %s: got %s, want %s", kind, key, fields[key], want)
	}
}
