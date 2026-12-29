package conversation

import (
	"errors"
	"slices"
	"testing"
)

func TestCollectFileOpsScopesResultsToAssistantBatch(t *testing.T) {
	read := Block{Type: BlockToolUse, ID: "lookup", Name: "Read", Input: []byte(`{"path":"first"}`)}
	write := Block{Type: BlockToolUse, ID: "other", Name: "Write", Input: []byte(`{"path":"saved"}`)}
	missing := Block{Type: BlockToolUse, ID: "lookup", Name: "Read", Input: []byte(`{"path":"missing"}`)}
	edit := Block{Type: BlockToolUse, ID: "lookup", Name: "Edit", Input: []byte(`{"path":"updated"}`)}
	success := Message{Role: RoleTool, ToolCallID: "lookup", ToolSuccess: new(true)}
	failed := Message{Role: RoleTool, ToolCallID: "lookup", ToolSuccess: new(false)}
	batch := Message{Role: RoleAssistant, Blocks: []Block{read, write}}
	interval := []Message{
		batch, success, {Role: RoleTool, ToolCallID: "other", ToolSuccess: new(true)},
		{Role: RoleAssistant, Blocks: []Block{missing}}, failed,
		{Role: RoleAssistant, Blocks: []Block{edit}}, success,
	}
	reads, modified := collectFileOps(interval)
	if !slices.Equal(reads, []string{"first"}) || !slices.Equal(modified, []string{"updated", "saved"}) {
		t.Fatalf("read=%v modified=%v", reads, modified)
	}
	for _, broken := range [][]Message{
		{success, batch},
		{batch, {Role: RoleUser}, success},
		{batch, {Role: RoleAssistant, Blocks: []Block{write}}, success},
		{batch, failed, success},
	} {
		if reads, modified := collectFileOps(broken); len(reads)+len(modified) != 0 {
			t.Fatalf("unmatched result counted in %v: read=%v modified=%v", broken, reads, modified)
		}
	}
}

func TestCompactionDecisionCut(t *testing.T) {
	for _, test := range []struct {
		name string
		rows []string
		want []string
	}{
		{name: "events only", rows: []string{`{"role":"event","type":"done","uuid":"e"}`}},
		{name: "anchor at first message", rows: []string{`{"role":"assistant","uuid":"a","usage":{"prompt_tokens":100}}`}},
		{
			name: "trailing user before event is kept",
			rows: []string{
				`{"role":"user","uuid":"u","content":"start"}`,
				`{"role":"assistant","uuid":"a","parent_uuid":"u"}`,
				`{"role":"user","uuid":"tail","parent_uuid":"a","content":"continue"}`,
				`{"role":"event","type":"done","uuid":"e","parent_uuid":"tail"}`,
			},
			want: []string{"u", "a"},
		},
		{
			name: "trailing assistant before event is eligible",
			rows: []string{
				`{"role":"user","uuid":"u","content":"start"}`,
				`{"role":"assistant","uuid":"a","parent_uuid":"u"}`,
				`{"role":"event","type":"done","uuid":"e","parent_uuid":"a"}`,
			},
			want: []string{"u", "a"},
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			var nodes []Node
			for _, row := range test.rows {
				nodes = append(nodes, typedRow(t, row))
			}
			chain := NewChain(nodes)
			limits := &CompactLimits{WindowTokens: 1}
			decision := chain.DecideCompaction(limits, nil, false, nil)
			var got []string
			if decision.Start != nil {
				for _, message := range decision.Start.interval {
					got = append(got, message.UUID)
				}
			}
			if (decision.Start == nil) != (len(test.want) == 0) || !slices.Equal(got, test.want) || decision.DiscardPending || decision.ApplyPending {
				t.Fatalf("decision=%+v, interval=%v, want interval=%v", decision, got, test.want)
			}
		})
	}
}

func TestCompactionDecisionPendingEndpoints(t *testing.T) {
	limits := &CompactLimits{WindowTokens: 100, KeepRecentTokens: 20}
	next := &Message{Role: RoleUser}
	applied := &PendingCompact{StartUUID: "u", EndUUID: "a"}
	valid := &PendingCompact{StartUUID: "u", EndUUID: "a", Timestamp: fixtureTimestamp}
	eventEnd := &PendingCompact{StartUUID: "u", EndUUID: "e"}
	chain := NewChain([]Node{
		{Message: &Message{UUID: applied.NodeID(), Role: RoleUser}},
		typedRow(t, `{"role":"user","uuid":"u"}`),
		typedRow(t, `{"role":"event","type":"done","uuid":"e","parent_uuid":"u"}`),
		typedRow(t, `{"role":"assistant","uuid":"a","parent_uuid":"e","usage":{"prompt_tokens":100}}`),
	})
	for _, test := range []struct {
		name    string
		limits  *CompactLimits
		pending *PendingCompact
		want    CompactDecision
	}{
		{name: "valid while running", limits: limits, pending: valid, want: CompactDecision{ApplyPending: true}},
		{name: "valid with compaction disabled", pending: valid},
		{name: "event start", limits: limits, pending: &PendingCompact{StartUUID: "e", EndUUID: "a"}, want: CompactDecision{DiscardPending: true}},
		{name: "event end", limits: limits, pending: eventEnd, want: CompactDecision{DiscardPending: true}},
		{name: "reversed", limits: limits, pending: &PendingCompact{StartUUID: "a", EndUUID: "u"}, want: CompactDecision{DiscardPending: true}},
		{name: "missing end with compaction disabled", pending: &PendingCompact{StartUUID: "u", EndUUID: "missing"}, want: CompactDecision{DiscardPending: true}},
		{name: "applied outside active chain", limits: limits, pending: applied, want: CompactDecision{DiscardPending: true}},
	} {
		t.Run(test.name, func(t *testing.T) {
			if got := chain.DecideCompaction(test.limits, test.pending, true, next); got != test.want {
				t.Fatalf("decision=%+v, want %+v", got, test.want)
			}
		})
	}
	if _, err := chain.PlanPendingCompact(*eventEnd, next, fixtureIDs("compact"), fixtureTimestamp); !errors.Is(err, ErrCompactionAborted) {
		t.Fatalf("plan with event endpoint: %v", err)
	}
}

func TestSummaryPreservesImageFailureWithoutChangingHistory(t *testing.T) {
	for _, text := range []string{"diagnostic", ""} {
		source := Message{Role: RoleTool, ToolCallID: "call", Content: &text, ToolSuccess: new(false), Media: []MediaRef{{ID: "image"}}}
		summary := summaryMessage(source)
		if len(summary.Media) > 0 || !summary.FailedToolWithMedia() || summary.ToolCallID != source.ToolCallID || summary.Text() == "" {
			t.Fatalf("summary: %+v", summary)
		}
		if len(source.Media) != 1 || source.Text() != text || !source.FailedToolWithMedia() {
			t.Fatalf("history changed: %+v", source)
		}
		source.Media = nil
		if summaryMessage(source).FailedToolWithMedia() {
			t.Fatal("plain text failure acquired an image marker")
		}
	}
}
