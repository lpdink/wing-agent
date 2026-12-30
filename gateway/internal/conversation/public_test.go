package conversation_test

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"reflect"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

const clock = "2026-01-02T03:04:05.123456"

func readNode(t *testing.T, line string) conversation.Node {
	t.Helper()
	raw, err := conversation.ParseRecord([]byte(line))
	if err != nil {
		t.Fatal(err)
	}
	node, err := conversation.DecodeNode(raw)
	if err != nil {
		t.Fatal(err)
	}
	return node
}

func ids() func() string {
	next := 0
	return func() string {
		next++
		return fmt.Sprintf("id-%d", next)
	}
}

func TestConfirmedBatchMatchesColdReplay(t *testing.T) {
	name := strings.Repeat("图", 255)
	input := "question"
	chain := conversation.NewChain(nil)
	plan, err := chain.PlanAppend([]conversation.Node{
		{Message: &conversation.Message{Role: conversation.RoleUser, Content: &input, Media: []conversation.MediaRef{{Name: &name}}}},
		{Event: &conversation.Event{Type: "ask", Payload: conversation.RawRecord{
			"tool_call_id": json.RawMessage(`"call-1"`),
			"questions":    json.RawMessage(`[{"question":"Choose","options":[{"label":"Continue"}]}]`),
			"session_id":   json.RawMessage(`"test-session"`),
		}}},
		{Message: &conversation.Message{Role: conversation.RoleAssistant, Blocks: []conversation.Block{}}},
	}, ids(), clock)
	if err != nil || plan.Tip() == "" || plan.BaseTip() != "" {
		t.Fatalf("plan=%+v, %v", plan, err)
	}
	rows, err := plan.Records()
	if err != nil {
		t.Fatal(err)
	}
	var loaded []conversation.Node
	for _, row := range rows {
		data, err := conversation.EncodeRecord(row)
		if err != nil {
			t.Fatal(err)
		}
		loaded = append(loaded, readNode(t, string(data)))
	}
	chain, err = chain.Install(plan)
	if err != nil {
		t.Fatal(err)
	}
	waiters := map[string]bool{"call-1": true}
	liveMessages, liveEvents := chain.Replay(waiters)
	cold := conversation.NewChain(loaded)
	coldMessages, coldEvents := cold.Replay(waiters)
	if len(liveMessages) != 2 || len(liveEvents) != 1 || chain.Tip() != cold.Tip() ||
		!reflect.DeepEqual(liveMessages, coldMessages) || !reflect.DeepEqual(liveEvents, coldEvents) {
		t.Fatalf("hot=(%v,%v), cold=(%v,%v)", liveMessages, liveEvents, coldMessages, coldEvents)
	}
	// This is the Rust EventMeta envelope, whose required fields use String.
	var envelope struct {
		CreatedAt *string `json:"created_at"`
		RequestID *string `json:"request_id"`
		SessionID *string `json:"session_id"`
	}
	wire, err := json.Marshal(liveEvents[0])
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(wire, &envelope); err != nil || envelope.CreatedAt == nil || *envelope.CreatedAt != clock ||
		envelope.RequestID == nil || *envelope.RequestID == "" || envelope.SessionID == nil || *envelope.SessionID != "test-session" {
		t.Fatalf("replay wire=%s, %v", wire, err)
	}
}

func TestInvalidAppendRejectedBeforeStorage(t *testing.T) {
	oversize := strings.Repeat("字", 256)
	for _, test := range []struct {
		name string
		msg  conversation.Message
	}{
		{"media name", conversation.Message{Role: conversation.RoleUser, Media: []conversation.MediaRef{{Name: &oversize}}}},
		{"required flat tool arguments", conversation.Message{Role: conversation.RoleTool, FlatToolCalls: []conversation.ToolCall{{Name: "Read"}}}},
		{"tool arguments null", conversation.Message{Role: conversation.RoleAssistant, Blocks: []conversation.Block{{Type: conversation.BlockToolUse, Input: json.RawMessage(`null`)}}}},
		{"invalid block", conversation.Message{Role: conversation.RoleAssistant, Blocks: []conversation.Block{{Type: "invalid"}}}},
		{"blocks on user", conversation.Message{Role: conversation.RoleUser, Blocks: []conversation.Block{}}},
		{"invalid role", conversation.Message{}},
	} {
		t.Run(test.name, func(t *testing.T) {
			chain := conversation.NewChain([]conversation.Node{readNode(t, `{"role":"user","uuid":"root"}`)})
			if _, err := chain.PlanAppend([]conversation.Node{{Message: &test.msg}}, ids(), clock); err == nil {
				t.Fatal("invalid history append was accepted")
			}
			if _, err := conversation.EncodeNode(conversation.Node{Message: &test.msg}, clock); err == nil {
				t.Fatal("invalid history node was encoded")
			}
			if chain.Tip() != "root" {
				t.Fatalf("invalid plan changed chain tip to %q", chain.Tip())
			}
		})
	}
}

func TestForkReportsScanErrorsAndStopsAtTarget(t *testing.T) {
	const root = `{"role":"user","uuid":"root"}`
	const next = `{"role":"user","uuid":"next","parent_uuid":"root","content":"draft"}`
	calls := 0
	scan := func(yield func(json.RawMessage) bool) error {
		for _, line := range []json.RawMessage{json.RawMessage(root), json.RawMessage(next)} {
			calls++
			if !yield(line) {
				return nil
			}
		}
		return io.ErrUnexpectedEOF
	}
	chain := conversation.NewChain([]conversation.Node{readNode(t, root), readNode(t, next)})
	plan, err := chain.PlanFork(scan, "current", ids())
	if !errors.Is(err, io.ErrUnexpectedEOF) || len(plan.Records) != 0 {
		t.Fatalf("corrupt prefix yielded a plan: %+v, %v", plan, err)
	}
	calls = 0
	plan, err = chain.PlanFork(scan, "next", ids())
	if err != nil || len(plan.Records) != 1 || plan.Draft != "draft" || calls != 2 {
		t.Fatalf("cut fork=%+v calls=%d, %v", plan, calls, err)
	}
}

func TestLiveEventWireAppliesSchemaAndCommonMetadata(t *testing.T) {
	event := conversation.Event{Type: "compact_done", Payload: conversation.RawRecord{
		"created_at": json.RawMessage(`"` + clock + `"`), "request_id": json.RawMessage(`"correlation"`),
		"original_tokens": json.RawMessage(`9`), "compressed_tokens": json.RawMessage(`3`), "extra": json.RawMessage(`true`),
	}}
	row, err := event.Wire()
	if err != nil || string(row["model"]) != `""` || row["extra"] != nil || string(row["request_id"]) != `"correlation"` || string(row["type"]) != `"compact_done"` {
		t.Fatalf("wire event=%v, %v", row, err)
	}
	delete(event.Payload, "created_at")
	if _, err := event.Wire(); err == nil {
		t.Fatal("wire accepted an event missing its timestamp")
	}
}
