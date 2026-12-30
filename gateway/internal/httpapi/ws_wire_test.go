package httpapi

import (
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"maps"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/media"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

const (
	wsWireSession = "20260102-030405-a1b2c3d4"
	wsWireRequest = "req-contract-0001"
	wsWireOther   = "20260101-000000-00000000"
	wsWireCall    = "tc-contract-1"
	wsWireCreated = "2026-01-02T03:04:05.123456"
	wsWireModel   = "qwen4-max"
	wsWireRegen   = "go -C gateway test ./internal/httpapi -run '^TestWSWireFixtures$' -count=1 -args -update-ws-wire"
)

var wsWireUpdate = flag.Bool("update-ws-wire", false, "regenerate current Rust WebSocket fixtures")

func wsWireID(n int) string { return fmt.Sprintf("c0de%028x", n) }

func wsWireTime() time.Time { return time.Date(2026, 1, 2, 3, 4, 5, 123456000, time.UTC) }

func wsWireMedia() []conversation.MediaRef {
	return []conversation.MediaRef{{ID: strings.Repeat("5f2a", 16), MIME: "image/png", Bytes: 4096, Width: 640, Height: 480, Name: new("shot.png")}}
}

func wsWireToolCall() conversation.ToolCall {
	return conversation.ToolCall{ID: wsWireCall, Name: "Bash", Arguments: mustEncode(map[string]any{"command": "ls -la", "timeout": 120})}
}

func wsWireDiff() tools.Diff {
	return tools.Diff{SessionID: wsWireSession, CallID: wsWireCall, Path: "a.py", OldText: new("old line\n"), NewText: "new line\n", OldStartLine: 10, NewStartLine: 10}
}

func wsWireSnapshot(t *testing.T, working bool) session.Snapshot {
	t.Helper()
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	bindings, missing := registry.ResolveRefs([]string{"Bash", "Read", "Edit"})
	bound, err := tools.Bind(bindings)
	if err != nil || len(missing) > 0 {
		t.Fatalf("missing tools %v: %v", missing, err)
	}
	snap := session.Snapshot{
		ID: wsWireSession, Status: "idle", ToolNames: bound.Names(), Skills: []string{"pdf-tools"}, Rules: []string{"AGENTS.md"},
		Execution: session.Execution{
			Model: settings.ModelRef{ID: "qmodel_latest", Name: wsWireModel, ProviderName: "qoder",
				Spec: settings.ModelSpec{DisplayName: new("Qwen4-Max")}},
			System: conversation.SystemPrompt{Base: "You are wing."}, WorkDir: "/tmp/contract-ws",
			EffectiveThinking: true, EffectiveEffort: new("high"), Limits: &conversation.CompactLimits{WindowTokens: 500000},
		},
		Metadata: storage.Metadata{
			SessionName: new("contract session"), Workspace: new("/tmp/contract-ws"),
			Usage: &storage.SessionUsage{UserMessages: 1, HumanMessages: 1, LLMCalls: 1, Turns: 1,
				PromptTokens: 300, CompletionTokens: 40, CachedTokens: 200, LLMTimeMS: 1200},
		},
		ToolTimings: map[string]session.ToolTiming{}, Stats: conversation.ContextStats{MessageCount: 12, Tokens: 3456},
	}
	first := conversation.Message{Role: conversation.RoleAssistant, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "done"}}}
	if working {
		first = conversation.Message{Role: conversation.RoleUser, Content: new("hello from the fixture"), ToolSuccess: new(false)}
		snap.Status = "working"
		snap.Metadata.Usage = &storage.SessionUsage{UserMessages: 3, HumanMessages: 2, LLMCalls: 4, ToolCalls: 5, Turns: 2,
			PromptTokens: 1200, CompletionTokens: 340, CachedTokens: 900, LLMTimeMS: 5600, ToolTimeMS: 780}
		snap.TurnStartedAt = new(wsWireTime())
		snap.Draft = new("half-typed draft")
		snap.Uncommitted = []conversation.Block{{Type: conversation.BlockText, Text: "partial answer"}}
		snap.UncommittedTools = []session.PendingTool{{ID: wsWireCall, Name: "Bash", ArgsFragment: string(wsWireToolCall().Arguments[:11])}}
		snap.ToolTimings[wsWireCall] = session.ToolTiming{ElapsedMS: 1200, TimeoutSeconds: new(120.0)}
		snap.Pending = []session.Input{{RequestID: wsWireRequest, Content: "queued while the turn runs", Media: wsWireMedia(), Sender: conversation.SenderUser, OriginSessionID: wsWireSession}}
	}
	calls := conversation.Message{Role: conversation.RoleAssistant, Blocks: []conversation.Block{
		{Type: conversation.BlockToolUse, ID: "tc-history-a", Name: "Read", Input: mustEncode(map[string]string{"path": "a.txt"})},
		{Type: conversation.BlockToolUse, ID: "tc-history-b", Name: "Bash", Input: mustEncode(map[string]any{"command": "false", "timeout": 5})},
		{Type: conversation.BlockToolUse, ID: "tc-history-c", Name: "Read", Input: mustEncode(map[string]string{"path": "c.txt"})},
	}}
	messages := []conversation.Message{first, calls}
	for _, result := range []struct {
		index   int
		success *bool
	}{{1, new(false)}, {0, new(true)}, {2, nil}} {
		messages = append(messages, conversation.Message{
			Role: conversation.RoleTool, Content: new("fixture tool output"),
			ToolCallID: calls.Blocks[result.index].ID, ToolSuccess: result.success,
		})
	}
	var nodes []conversation.Node
	var parent string
	for i := range messages {
		m := &messages[i]
		m.UUID, m.ParentUUID = wsWireID(0x24+i), parent
		parent = m.UUID
		nodes = append(nodes, conversation.Node{Message: m})
	}
	if working {
		fact := wsWireSessionEvent("diff_content", wsWireDiff())
		nodes = append(nodes, conversation.Node{Event: &conversation.Event{Type: fact.Type, UUID: wsWireID(0x1a), ParentUUID: parent, Payload: fact.Wire()}})
	}
	snap.Replay, snap.Events = conversation.NewChain(nodes).Replay(nil)
	return snap
}

func wsWireSessionEvent(kind string, data any) session.Event {
	return session.Event{Type: kind, SessionID: wsWireSession, RequestID: wsWireRequest, CreatedAt: wsWireCreated, Data: data}
}

func wsWireSessionEvents(t *testing.T) []session.Event {
	t.Helper()
	working, idle := wsWireSnapshot(t, true), wsWireSnapshot(t, false)
	init := idle
	init.Execution.Yolo = true
	q := session.Question{ToolCallID: wsWireCall, Questions: mustEncode([]tools.Question{{
		ID: "q1", Header: "Confirm", Question: "Proceed with the risky command?",
		Options: []tools.Option{{Label: "yes"}, {Label: "no", Description: "abort the command"}},
	}})}
	update := session.UpdateOptions{Agent: new("default"), Title: working.Metadata.SessionName}
	result := session.Result{Text: "done", Rounds: 3, DurationMS: 1234, Usage: conversation.Usage{PromptTokens: 120, CompletionTokens: 45}}
	user := session.Input{RequestID: wsWireRequest, Content: "hello from the gateway", Sender: conversation.SenderUser, OriginSessionID: wsWireOther}
	queued := session.Input{RequestID: wsWireRequest, Content: "queued while the turn runs", Media: wsWireMedia(), Sender: conversation.SenderAgent, OriginSessionID: wsWireOther}
	committed := session.InputCommit{RequestIDs: []string{wsWireRequest}, Message: conversation.Message{
		UUID: wsWireID(0x20), Role: conversation.RoleUser, Timestamp: wsWireCreated, Content: &user.Content,
		Sender: user.Sender, OriginSessionID: wsWireOther, Media: wsWireMedia(),
	}}
	usage := conversation.Usage{Model: wsWireModel, PromptTokens: 1200, CompletionTokens: 340, CachedTokens: 900, FirstChunkRTMS: 120.5, TokensPerSecond: 33.5, StopReason: new("tool_use")}
	call := wsWireToolCall()
	stream := provider.Frame{Text: user.Content, Thinking: "looking at the fixture", Usage: &usage,
		ToolDeltas: []provider.ToolDelta{{ID: wsWireCall, Name: "Bash", ArgsFragment: string(call.Arguments[:14]), Final: true}},
	}
	events := turn.FrameEvents(stream, "qoder", 1234*time.Millisecond, turn.CacheAttribution{Expected: new(int64(1000)), Verdict: "hit", Diverged: "skills:pdf-tools"})
	assistant := conversation.Message{Timestamp: wsWireCreated, Role: conversation.RoleAssistant, Usage: &usage, Blocks: []conversation.Block{
		{Type: conversation.BlockThinking, Thinking: "weighing the options"}, {Type: conversation.BlockText, Text: user.Content},
		{Type: conversation.BlockToolUse, ID: call.ID, Name: call.Name, Input: call.Arguments},
	}}
	out := tools.Result{Success: true, DurationMS: new(int64(1200)), Output: tools.Output{Content: "total 0\n", Media: wsWireMedia()}}
	compact := session.CompactResult{OriginalTokens: "400000", CompressedTokens: "12000"}
	add := func(kind string, data any) { events = append(events, wsWireSessionEvent(kind, data)) }
	add("notice", turn.RetryNotice("LLM call failed, retrying", 2, 5, 1500*time.Millisecond))
	add("turn_result", result)
	add("ask", q)
	add("ask_settled", session.Answer{Question: q, State: "answered", Text: new("yes")})
	add("error", "agent turn failed")
	add("delivered", nil)
	add("tool_call", turn.ToolCallEvent(call))
	add("tool_execution_timing", turn.ToolTimingEvent(call.ID, 120*time.Second, 1200*time.Millisecond, false))
	add("tool_call_result", turn.ToolCallResultEvent(wsWireModel, call, out))
	add("done", result)
	add("turn_started", nil)
	add("user_message_accepted", user)
	add("user_message_queued", queued)
	add("user_message_committed", committed)
	add("user_messages_dropped", []string{wsWireRequest})
	add("diff_content", wsWireDiff())
	add("assistant_turn", turn.AssistantEvent(assistant, wsWireModel, wsWireID(0x21)))
	denied := tools.Result{Output: tools.Output{Content: "permission denied"}}
	add("tool_result_turn", turn.ToolResultTurnEvent(call, denied, false, wsWireID(0x40)))
	interrupted := turn.InterruptedResult()
	add("tool_result_turn", turn.ToolResultTurnEvent(call, interrupted, true, wsWireID(0x41)))
	call.Name = "Write"
	interrupted.Content = "Check the file before retrying.\n" + interrupted.Content
	add("tool_result_turn", turn.ToolResultTurnEvent(call, interrupted, true, wsWireID(0x42)))
	add("sync_session", working)
	add("session_history_refreshed", idle)
	add("interrupted", []string{wsWireRequest})
	add("session_init", init)
	add("context_stats", idle)
	events = append(events,
		update.StateEvent(working, working.Execution.Model, "default"),
		compact.Event(wsWireSession, wsWireModel),
		session.BranchTargetsEvent(wsWireSession, []conversation.BranchTarget{
			{UUID: wsWireID(0x24), Content: "hello from the fixture", Role: conversation.RoleUser},
			{UUID: wsWireID(0x25), Content: "another rewind point", Role: conversation.RoleAssistant},
		}))

	const path = "/tmp/shot.png"
	read := conversation.ToolCall{ID: "tc-read", Name: "Read", Arguments: mustEncode(map[string]string{"path": path})}
	refs := wsWireMedia()
	image := tools.Output{Content: media.ImageEnvelope(path, refs[0], wsWireTime().Unix()), Media: refs}
	add("tool_call_result", turn.ToolCallResultEvent(wsWireModel, read, tools.Result{Success: true, Output: image}))

	for i := range events {
		e := &events[i]
		e.CreatedAt, e.RequestID, e.SessionID = wsWireCreated, wsWireRequest, wsWireSession
		if conversation.EventPersists(e.Type) || e.Type == "session_init" {
			e.UUID = wsWireID(i + 1)
		}
	}
	return events
}

func wsWireAsides() []session.Event {
	btw := session.AsideWire{SessionID: wsWireSession, RequestID: "req-contract-aside-1", Purpose: "btw"}
	dream := session.AsideWire{SessionID: wsWireSession, RequestID: "req-contract-dream", Purpose: "dream"}
	done := session.AsideResult{Content: "because the fixture is stale", Reasoning: "the fixture is generated", StopReason: new("end_turn"), ToolsIgnored: []string{"Bash"},
		Usage: conversation.Usage{PromptTokens: 1200, CompletionTokens: 80, CachedTokens: 1000}, CacheExpected: new(int64(1000)), CacheVerdict: "hit", DurationMS: 1234, Model: wsWireModel}
	empty := session.AsideResult{Content: string(mustEncode([]string{})), Model: wsWireModel, ToolsIgnored: []string{}}
	failed := errors.New("model returned no text")
	events := []session.Event{btw.Started(), btw.Delta("text", done.Content), btw.Delta("reasoning", done.Reasoning), btw.Terminal(done, nil), btw.Terminal(session.AsideResult{}, failed),
		dream.Started(), dream.Delta("text", empty.Content), dream.Terminal(empty, nil), dream.Terminal(session.AsideResult{}, failed)}
	for i := range events {
		events[i].CreatedAt = wsWireCreated
	}
	return events
}

// Use the same two projections as subscription delivery and committed journal records.
func wsWireProject(t *testing.T, e session.Event) Event {
	t.Helper()
	wire := e.Wire()
	var uuid string
	if raw := wire["uuid"]; raw != nil {
		if err := json.Unmarshal(raw, &uuid); err != nil {
			t.Fatal(err)
		}
	}
	canonical, err := (conversation.Event{UUID: uuid, Type: e.Type, Payload: wire}).Wire()
	if err != nil {
		t.Fatal(err)
	}
	if conversation.EventPersists(e.Type) {
		wire = canonical
	} else if !reflect.DeepEqual(wire, canonical) {
		t.Fatalf("%s live projection differs from event schema: %s vs %s", e.Type, mustEncode(wire), mustEncode(canonical))
	}
	return Event{Type: e.Type, Value: wire}
}

// Capture the real client's outbound queue before starting a socket writer.
func wsWireClient(t *testing.T, server *Server, id string) *Client {
	t.Helper()
	c := server.reserve(httptest.NewRequestWithContext(t.Context(), "GET", "/ws", nil), id, "admin")
	c.ready = true
	return c
}

func wsWireFrames(t *testing.T) [][]byte {
	t.Helper()
	s := New(Options{})
	defer s.Close()
	c := wsWireClient(t, s, "contract-client")
	c.sendFrameErrorAt(errors.New("gateway-level failure"), "", wsWireRequest, wsWireTime())
	c.sendFrameErrorAt(&Error{Status: 400, Code: "feedback_waiter_inactive", Detail: session.ErrInactiveAsk.Error()}, wsWireSession, wsWireRequest, wsWireTime())
	row := SessionListRow{
		ID: wsWireSession, Name: new("contract-active"), CreatedAt: new(wsWireCreated),
		TemplateName: new("default"), Workspace: new("/tmp/contract-ws"), ParentSessionID: new(wsWireOther),
		LastInteraction: new("2026-01-02T04:05:06.789012"), LastTurnEnd: new("2026-01-02T04:05:06.789012"), LastTurnSubtype: new("success"),
		Status: "idle", Tags: []string{"pin"}, TagMeta: map[string]TagMeta{"pin": {AddedAt: new("2026-01-02T04:00:00.000001")}},
		ModelID: new("qmodel_latest"), ModelName: new(wsWireModel), ProviderName: new("qoder"), ModelDisplayName: new("Qwen4-Max"), SortTime: 1767326706.789012,
	}
	watch := newListWatch(nil)
	defer watch.close()
	watch.attach(c)
	state := watch.states[c]
	state.generation = 1
	for _, archive := range []bool{true, false} {
		if !sendListChanges(c, state, []SessionListRow{normalizeRow(row)}, []string{"20251231-235959-ffffffff"}, archive) {
			t.Fatal("list change rejected")
		}
	}
	watch.resetClient(c, state)
	changed := session.SettingsChanged(settings.SaveResult{Changed: []string{"gateway.port", "providers.qoder.models"},
		RestartRequired: []string{"gateway.port"}, Fingerprint: "fp-contract-1"}, true)
	changed.CreatedAt, changed.RequestID = wsWireCreated, wsWireRequest
	s.Broadcast(wsWireProject(t, changed))
	for _, event := range append(wsWireSessionEvents(t), wsWireAsides()...) {
		if !c.Enqueue(wsWireProject(t, event)) {
			t.Fatalf("rejected %s", event.Type)
		}
	}
	var frames [][]byte
	for _, batch := range c.out {
		frames = append(frames, batch.frames...)
	}
	return frames
}

func wsWireChunkSample(t *testing.T) [][]byte {
	t.Helper()
	snapshot := wsWireSnapshot(t, false)
	snapshot.Replay = []conversation.ReplayMessage{conversation.ProjectMessage(conversation.Message{
		Role: conversation.RoleAssistant, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: `中🙂 "quote" \ path`}},
	})}
	event := wsWireProject(t, wsWireSessionEvent("sync_session", snapshot))
	payload := mustEncode(event.Value)
	frames, err := splitEventFrames(payload, event.Type, 240, func() string { return wsWireID(42) })
	if err != nil || len(frames) < 2 {
		t.Fatalf("split %d frames: %v", len(frames), err)
	}
	_, parts := wsWireParts(t, frames, 240, event.Type)
	if strings.Join(parts, "") != string(payload) {
		t.Fatal("chunk fixture failed byte-for-byte reconstruction")
	}
	return append([][]byte{payload}, frames...)
}

// Regeneration never writes the 0.10.0 samples. See OPENAPI.md for their provenance.
func TestWSWireFixtures(t *testing.T) {
	frames := wsWireFrames(t)
	wsWireCheckEvents(t, frames)
	release := map[string]string{
		"wire_events.jsonl":          "e80fe79afd710a455f22ef30a63c4911658db59679f5a761bc7d7cced8632c8a",
		"sync_session_chunked.jsonl": "e7361ae6ce33c4a51c97b66ba349d7aed6e3897ff64d4939ffa1818f0b1e4c37",
	}
	samples := map[string][][]byte{
		"wire_events.jsonl":          frames,
		"sync_session_chunked.jsonl": wsWireChunkSample(t),
		"wire_remote_tools.jsonl":    wsWireRemoteTools(t, ""),
		"wire_remote_numbers.jsonl":  wsWireRemoteNumbers(t),
		"wire_numbers.jsonl":         wsWireNumbers(t),
		"wire_remote_media.jsonl":    wsWireRemoteMedia(t),
	}
	// Go's test cache only tracks inputs under the module root. Keep both the
	// directory scans and the file reads on the in-module testdata link.
	const dir = "testdata/ws_wire_cli"
	for _, path := range []string{dir, filepath.Join(dir, "v010")} {
		files, err := os.ReadDir(path)
		if err != nil {
			t.Fatal(err)
		}
		for _, file := range files {
			name := file.Name()
			if !strings.HasSuffix(name, ".jsonl") {
				continue
			}
			if _, ok := samples[name]; !ok || (path != dir && release[name] == "") {
				t.Fatalf("orphan WS fixture %s", filepath.Join(path, name))
			}
			if !file.Type().IsRegular() {
				t.Fatalf("expected regular WS fixture %s", filepath.Join(path, name))
			}
		}
	}
	for name, digest := range release {
		if samples[name] == nil {
			t.Fatalf("missing producer for %s", name)
		}
		old, err := os.ReadFile(filepath.Join(dir, "v010", name))
		if err != nil || fmt.Sprintf("%x", sha256.Sum256(old)) != digest {
			t.Fatalf("v010/%s differs from the pinned 0.10.0 sample: %v", name, err)
		}
	}
	for name, sample := range samples {
		path := filepath.Join(dir, name)
		data := append(bytes.Join(sample, []byte{'\n'}), '\n')
		if *wsWireUpdate && !t.Failed() {
			if err := os.WriteFile(path, data, 0644); err != nil {
				t.Fatal(err)
			}
		}
		got, err := os.ReadFile(path)
		if err != nil || !bytes.Equal(data, got) {
			t.Errorf("%s differs from gateway frames (%v). Regenerate with %s", path, err, wsWireRegen)
		}
	}
}

func wsWireCheckEvents(t *testing.T, frames [][]byte) {
	t.Helper()
	want := map[string]bool{"session_list_changed": true, "session_list_reset": true}
	for _, kind := range conversation.EventKinds() {
		if kind != "llm_call_finished" {
			want[kind] = true
		}
	}
	got := map[string]bool{}
	counts := map[string]int{}
	for _, line := range frames {
		var event map[string]any
		if err := json.Unmarshal(line, &event); err != nil {
			t.Fatal(err)
		}
		kind := event["type"].(string)
		got[kind] = true
		counts[kind]++
		if kind == "session_list_changed" || kind == "session_list_reset" {
			if event["generation"] != 1.0 || event["seq"] != float64(counts["session_list_changed"]+counts["session_list_reset"]) {
				t.Errorf("list sequencing: %s", line)
			}
			if kind == "session_list_changed" {
				row := event["upsert"].([]any)[0].(map[string]any)
				pin := row["tag_meta"].(map[string]any)["pin"].(map[string]any)
				if row["created_at"] != wsWireCreated || row["last_turn_end"] != "2026-01-02T04:05:06.789012" ||
					row["last_interaction"] != row["last_turn_end"] || pin["added_at"] != "2026-01-02T04:00:00.000001" {
					t.Errorf("lost list timestamps: %s", line)
				}
				if value, ok := event["archive_changed"]; ok != (counts[kind] == 1) || ok && value != true {
					t.Errorf("archive flag: %s", line)
				}
			}
			continue
		}
		if event["created_at"] != wsWireCreated || event["request_id"] == nil {
			t.Fatalf("missing local event metadata: %s", line)
		}
		for _, key := range []string{"role", "parent_uuid", "unzip_last_uuid", "target"} {
			if _, ok := event[key]; ok {
				t.Errorf("storage or routing key %s: %s", key, line)
			}
		}
		if strings.HasPrefix(kind, "aside_") {
			wsWireCheckAside(t, event)
			key := event["purpose"].(string) + "/" + kind
			if kind == "aside_delta" {
				key += "/" + event["kind"].(string)
			}
			counts[key]++
		}
		switch kind {
		case "error":
			switch counts[kind] {
			case 1:
				if _, ok := event["session_id"]; ok || event["status_code"] != 500.0 {
					t.Errorf("bad global error: %s", line)
				}
			case 2:
				if event["status_code"] != 400.0 || event["error_code"] != "feedback_waiter_inactive" || event["session_id"] != wsWireSession || event["uuid"] != nil {
					t.Errorf("bad direct error: %s", line)
				}
			case 3:
				if event["uuid"] == nil || event["session_id"] != wsWireSession {
					t.Errorf("missing journal identity: %s", line)
				}
			}
		case "settings_changed":
			if _, ok := event["session_id"]; ok || event["setup_mode_exited"] != true || event["fingerprint"] != "fp-contract-1" {
				t.Errorf("global settings event: %s", line)
			}
		case "sync_session":
			for _, key := range []string{"uncommitted", "turn_started_at", "draft", "agent", "usage", "name"} {
				if event[key] == nil {
					t.Errorf("working snapshot missing %s", key)
				}
			}
			for _, key := range []string{"events", "pending_user_messages", "uncommitted_tools"} {
				if len(event[key].([]any)) != 1 {
					t.Errorf("working snapshot missing %s", key)
				}
			}
			if v, ok := event["uncommitted"].(map[string]any)["uuid"]; !ok || v != nil {
				t.Error("uncommitted message needs a nested null uuid")
			}
		case "session_history_refreshed":
			for _, key := range []string{"uncommitted", "turn_started_at", "draft"} {
				if _, ok := event[key]; ok {
					t.Errorf("idle snapshot unexpectedly includes %s", key)
				}
			}
		}
	}
	if !maps.Equal(got, want) {
		t.Fatalf("WS types %v, want broadcast registry plus list frames %v", slices.Sorted(maps.Keys(got)), slices.Sorted(maps.Keys(want)))
	}
	for name, n := range map[string]int{"error": 3, "session_list_changed": 2, "session_list_reset": 1, "tool_result_turn": 3, "aside_delta": 3,
		"btw/aside_delta/text": 1, "btw/aside_delta/reasoning": 1, "dream/aside_delta/text": 1} {
		if counts[name] != n {
			t.Errorf("%s: got %d frames, want %d", name, counts[name], n)
		}
	}
	for _, kind := range []string{"aside_started", "aside_done", "aside_failed"} {
		for _, purpose := range []string{"dream", "btw"} {
			if counts[purpose+"/"+kind] != 1 {
				t.Errorf("need one %s %s frame", purpose, kind)
			}
		}
	}
}

func wsWireCheckAside(t *testing.T, e map[string]any) {
	t.Helper()
	kind, purpose := e["type"].(string), e["purpose"].(string)
	req := map[string]string{"btw": "req-contract-aside-1", "dream": "req-contract-dream"}[purpose]
	if req == "" || e["request_id"] != req || e["session_id"] != wsWireSession {
		t.Fatalf("bad aside identity: %v", e)
	}
	node := conversation.Event{Type: kind, UUID: wsWireID(1), Payload: conversation.RawRecord{}}
	for key, value := range e {
		node.Payload[key] = mustEncode(value)
	}
	_, replay := conversation.NewChain([]conversation.Node{{Event: &node}}).Replay(nil)
	if conversation.EventPersists(kind) || len(replay) != 0 {
		t.Errorf("%s must be broadcast only", kind)
	}
	keys := "type purpose created_at request_id session_id"
	switch kind {
	case "aside_delta":
		keys += " kind content"
		content := map[string]string{"text": "because the fixture is stale", "reasoning": "the fixture is generated"}[e["kind"].(string)]
		if purpose == "dream" {
			content = "[]"
		}
		if e["content"] != content {
			t.Errorf("delta: %v", e)
		}
	case "aside_done":
		keys += " content prompt_tokens completion_tokens cached_tokens tools_ignored cache_verdict duration_ms model"
		if purpose == "btw" {
			keys += " reasoning_content stop_reason cache_expected_tokens"
			if !slices.Equal(e["tools_ignored"].([]any), []any{"Bash"}) || e["cache_expected_tokens"] != 1000.0 || e["cache_verdict"] != "hit" || e["duration_ms"] != 1234.0 {
				t.Errorf("terminal: %v", e)
			}
		}
	case "aside_failed":
		keys += " message"
	}
	expected := strings.Fields(keys)
	slices.Sort(expected)
	if !slices.Equal(expected, slices.Sorted(maps.Keys(e))) {
		t.Errorf("%s: %v, want keys %s", kind, e, keys)
	}
	for k, v := range e {
		if v == nil {
			t.Errorf("null %s in %s", k, kind)
		}
	}
}
