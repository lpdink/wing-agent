package conversation

import (
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"testing"
)

func TestCompactionDecision(t *testing.T) {
	limits := &CompactLimits{WindowTokens: 1000, KeepRecentTokens: 400}
	for _, test := range []struct {
		name                    string
		tokens                  int64
		pending, stale, running bool
		start, apply, discard   bool
	}{
		{name: "below trigger", tokens: 599},
		{name: "trigger", tokens: 600, start: true},
		{name: "still running", tokens: 1000, running: true},
		{name: "await threshold", tokens: 999, pending: true},
		{name: "apply at threshold", tokens: 1000, pending: true, apply: true},
		{name: "discard and restart", tokens: 1000, pending: true, stale: true, running: true, start: true, discard: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			chain := NewChain([]Node{
				typedRow(t, `{"role":"user","uuid":"u","content":"original"}`),
				typedRow(t, `{"role":"event","type":"done","uuid":"event","parent_uuid":"u"}`),
				typedRow(t, fmt.Sprintf(`{"role":"assistant","uuid":"a","parent_uuid":"event","usage":{"prompt_tokens":%d}}`, test.tokens)),
				typedRow(t, `{"role":"user","uuid":"next","parent_uuid":"a","content":"latest"}`),
			})
			var pending *PendingCompact
			if test.pending {
				pending = &PendingCompact{StartUUID: "u", EndUUID: "u"}
				if test.stale {
					pending.StartUUID = "missing"
				}
			}
			result := chain.DecideCompaction(limits, pending, test.running, nil)
			if (result.Start != nil) != test.start || result.ApplyPending != test.apply || result.DiscardPending != test.discard {
				t.Fatalf("decision=%+v", result)
			}
			if result.Start != nil && (len(result.Start.interval) != 1 || result.Start.interval[0].UUID != "u") {
				t.Fatalf("cut included unmeasured messages: %+v", result.Start.interval)
			}
		})
	}
}

func TestPendingProspectiveInputUsesLocalEstimateOnlyWithoutUsage(t *testing.T) {
	original := "hello"
	next := strings.Repeat("中", 100)
	for _, tokens := range []int64{0, 25} {
		chain := NewChain([]Node{
			{Message: &Message{UUID: "u", Role: RoleUser, Content: &original}},
			{Message: &Message{UUID: "a", Role: RoleAssistant, ParentUUID: "u", Usage: &Usage{PromptTokens: tokens}}},
		})
		limits := &CompactLimits{WindowTokens: 50, KeepRecentTokens: 10}
		pending := &PendingCompact{StartUUID: "u", EndUUID: "u"}
		decision := chain.DecideCompaction(limits, pending, false, &Message{Role: RoleUser, Content: &next})
		if decision.ApplyPending != (tokens == 0) {
			t.Fatalf("usage=%d decision=%+v", tokens, decision)
		}
	}
}

func TestUsageBoundaryAndForkPin(t *testing.T) {
	rows := []RawRecord{
		rawRow(t, `{"role":"user","uuid":"u","content":"original"}`),
		rawRow(t, `{"role":"user","uuid":"root","unzip_last_uuid":"u","usage_boundary_uuid":"tip"}`),
		rawRow(t, `{"role":"user","uuid":"older","parent_uuid":"root","usage_boundary_uuid":"root"}`),
		rawRow(t, `{"role":"assistant","uuid":"tip","parent_uuid":"older","usage":{"prompt_tokens":1200}}`),
		rawRow(t, `{"role":"assistant","uuid":"future","parent_uuid":"tip","usage":{"prompt_tokens":23}}`),
	}
	load := func(rows []RawRecord) *Chain {
		var nodes []Node
		for _, row := range rows {
			node, err := DecodeNode(row)
			if err != nil {
				t.Fatal(err)
			}
			nodes = append(nodes, node)
		}
		return NewChain(nodes)
	}
	stats := load(rows).ContextStats()
	if stats.Anchor == nil || stats.Anchor.PromptTokens != 23 {
		t.Fatalf("stats=%+v", stats)
	}
	if stopped := load(rows[:4]).ContextStats(); stopped.Anchor != nil || stopped.DanglingBoundary != nil {
		t.Fatalf("trusted stale tokens: %+v", stopped)
	}
	if dangling := load(rows[:2]).ContextStats(); dangling.Anchor != nil || dangling.DanglingBoundary == nil || *dangling.DanglingBoundary != "tip" {
		t.Fatalf("stats=%+v", dangling)
	}
	var raw []json.RawMessage
	for _, row := range rows {
		data, err := EncodeRecord(row)
		if err != nil {
			t.Fatal(err)
		}
		raw = append(raw, data)
	}
	fork, err := load(rows).PlanFork(scanRows(raw), "tip", fixtureIDs("fork"))
	if err != nil {
		t.Fatal(err)
	}
	if got := textField(fork.Records[1], "usage_boundary_uuid"); got != "fork-2" {
		t.Fatalf("fork anchor=%q", got)
	}
	if pinned := load(fork.Records).ContextStats(); pinned.Anchor != nil || pinned.DanglingBoundary != nil {
		t.Fatalf("stats=%+v", pinned)
	}
}

func TestForkStopsAtTargetAndDropsUnusableTools(t *testing.T) {
	prefix := []RawRecord{
		rawRow(t, `{"role":"assistant","uuid":"legacy","tool_calls":[{"id":"x"}]}`),
		rawRow(t, `{"role":"tool","uuid":"tool","tool_call_id":"x"}`),
		rawRow(t, `{"role":"event","type":"ask","uuid":"bad","questions":null}`),
		rawRow(t, `{"role":"assistant","uuid":"target","content_blocks":[{"type":"text","text":"draft"}]}`),
	}
	scan := func(yield func(json.RawMessage) bool) error {
		for _, row := range prefix {
			data, err := json.Marshal(row)
			if err != nil {
				return err
			}
			if !yield(data) {
				return nil
			}
		}
		t.Fatal("read past target")
		return nil
	}
	node, err := DecodeNode(prefix[len(prefix)-1])
	if err != nil {
		t.Fatal(err)
	}
	plan, err := NewChain([]Node{node}).PlanFork(scan, "target", fixtureIDs("fork"))
	if err != nil || plan.Draft != "draft" || len(plan.Records) != 0 {
		t.Fatalf("fork=%+v, %v", plan, err)
	}
}

func TestManualCommitChecksMessagesAndRejectsStaleWrite(t *testing.T) {
	chain := NewChain([]Node{typedRow(t, `{"role":"user","uuid":"root","content":"hello"}`)})
	work := chain.PlanManualCompact()
	appendNodes := func(nodes ...Node) {
		t.Helper()
		plan, err := chain.PlanAppend(nodes, fixtureIDs("append"), fixtureTimestamp)
		if err != nil {
			t.Fatal(err)
		}
		chain, err = chain.Install(plan)
		if err != nil {
			t.Fatal(err)
		}
	}
	appendNodes(Node{Event: &Event{UUID: "e", Type: "done"}})
	plan, err := chain.PlanManualCommit(work, "[Compact] summary", "manual", fixtureTimestamp)
	if err != nil || plan.BaseTip() != "e" || plan.nodes[0].Message.UsageBoundaryUUID != "manual" {
		t.Fatalf("plan=%+v, %v", plan, err)
	}
	appendNodes(Node{Message: &Message{UUID: "u", Role: RoleUser}})
	if _, err := chain.PlanManualCommit(work, "[Compact] summary", "other", fixtureTimestamp); !errors.Is(err, ErrCompactionAborted) {
		t.Fatalf("aborted=%v", err)
	}
	if _, err := chain.Install(plan); err == nil || chain.Tip() != "u" {
		t.Fatalf("stale apply: tip=%q err=%v", chain.Tip(), err)
	}
}

func TestDeclarationsFreezeInitializedEmpty(t *testing.T) {
	window := []Message{{Role: RoleUser}}
	var declared Declarations
	declared, reminder, err := declared.PlanToolChange(window, nil)
	if err != nil || reminder != nil {
		t.Fatalf("cold reminder=%v, %v", reminder, err)
	}
	tools := []ToolDeclaration{{"x", "Z", []byte(`{"type":"function"}`)}, {"y", "A", []byte(`{"type":"function"}`)}}
	next, reminder, err := declared.PlanToolChange(window, tools)
	if err != nil || reminder == nil || len(next.Tools()) != 0 || !strings.Contains(reminder.Text(), "Added: Z (namespace: x), A (namespace: y)") {
		t.Fatalf("hot reminder=%v, %v", reminder, err)
	}
	synced := SyncDeclarations(tools).Tools()
	if synced[0].Name != "A" || tools[0].Name != "Z" {
		t.Fatalf("order: synced=%v input=%v", synced, tools)
	}
}

func scanRows(rows []json.RawMessage) func(func(json.RawMessage) bool) error {
	return func(yield func(json.RawMessage) bool) error {
		for _, row := range rows {
			if !yield(row) {
				break
			}
		}
		return nil
	}
}
