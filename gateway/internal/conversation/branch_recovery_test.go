package conversation

import (
	"encoding/json"
	"errors"
	"reflect"
	"strings"
	"testing"
)

func TestForkMapCollisionLeavesNoPartialCopyAndCanRetry(t *testing.T) {
	rows := []json.RawMessage{
		json.RawMessage(`{"uuid":"first","role":"user","content":"first"}`),
		json.RawMessage(`{"uuid":"bad","role":"user","content":"damaged","media":[{"id":"bad","mime":"image/png","bytes":45,"height":2}]}`),
		json.RawMessage(`{"uuid":"summary","role":"user","sender":"compaction","content":"[Compact] first","unzip_last_uuid":"first","usage_boundary_uuid":"summary"}`),
		json.RawMessage(`{"uuid":"draft","role":"user","parent_uuid":"summary","content":"next"}`),
	}
	source := restoreDamagedHistory(t, rows)
	scan := scanRows(rows)
	failed, err := source.PlanFork(scan, "draft", func() string { return "collision" })
	if err == nil || len(failed.Records) != 0 || failed.Draft != "" {
		t.Fatalf("partially remapped fork: %+v, %v", failed, err)
	}
	if _, missing := errors.AsType[*BranchTargetNotFoundError](err); missing {
		t.Fatalf("remapping failure reported as a missing target: %v", err)
	}
	branch, err := source.PlanFork(scan, "draft", fixtureIDs("child"))
	if err != nil || branch.Draft != "next" || len(branch.Records) != 2 || len(branch.MediaIDs) != 0 {
		t.Fatalf("fork retry: %+v, %v", branch, err)
	}
	var nodes []Node
	for _, row := range branch.Records {
		node, err := DecodeNode(row)
		if err != nil {
			t.Fatal(err)
		}
		nodes = append(nodes, node)
	}
	chain := NewChain(nodes)
	active := chain.Window()
	if len(active) != 1 || active[0].Text() != "[Compact] first" ||
		active[0].UnzipLastUUID != nodes[0].Message.UUID || active[0].UsageBoundaryUUID != active[0].UUID {
		t.Fatalf("remapped summary: %+v", active)
	}
	if targets := chain.BranchTargets(); len(targets) != 2 || targets[0].UUID != active[0].UUID || targets[1].UUID != "current" {
		t.Fatalf("wrong active targets: %+v", targets)
	}
}

func TestPendingCompactRetryAfterTailIDCollision(t *testing.T) {
	chain := NewChain([]Node{
		typedRow(t, `{"role":"user","uuid":"first","content":"old"}`),
		typedRow(t, `{"role":"assistant","uuid":"answer","parent_uuid":"first","usage":{"prompt_tokens":900}}`),
		typedRow(t, `{"role":"user","uuid":"follow","parent_uuid":"answer","content":"retained"}`),
	})
	pending := PendingCompact{StartUUID: "first", EndUUID: "first", CompactContent: "[Compact] old", Timestamp: fixtureTimestamp}
	before := chain.Window()
	if _, err := chain.PlanPendingCompact(pending, nil, func() string { return "duplicate" }, fixtureTimestamp); err == nil {
		t.Fatal("duplicate tail IDs accepted")
	}
	if _, found := chain.Find(pending.NodeID()); found || !reflect.DeepEqual(chain.Window(), before) {
		t.Fatal("invalid batch left a summary or changed the tail")
	}
	plan, err := chain.PlanPendingCompact(pending, nil, fixtureIDs("retry"), fixtureTimestamp)
	if err != nil {
		t.Fatal(err)
	}
	chain, err = chain.Install(plan)
	if err != nil {
		t.Fatal(err)
	}
	after := chain.Window()
	if len(after) != 3 || after[0].UUID != pending.NodeID() || after[0].UsageBoundaryUUID != after[2].UUID ||
		after[1].Usage == nil || after[1].Usage.PromptTokens != 900 || after[2].Text() != "retained" {
		t.Fatalf("retry window: %+v", after)
	}
	if _, err := chain.PlanRewind("follow", "rewind", fixtureTimestamp); err == nil {
		t.Fatal("old tail target accepted")
	} else if _, missing := errors.AsType[*BranchTargetNotFoundError](err); !missing {
		t.Fatalf("old tail target classification = %v", err)
	}
	if targets := chain.BranchTargets(); len(targets) != 3 || targets[1].UUID != after[2].UUID || targets[1].Content != "retained" {
		t.Fatalf("relinked tail: %+v", targets)
	}
	if stats := chain.ContextStats(); stats.Anchor != nil || stats.DanglingBoundary != nil {
		t.Fatalf("trusted pre-compact usage: %+v", stats)
	}
	if !chain.DecideCompaction(nil, &pending, false, nil).DiscardPending {
		t.Fatal("committed summary remained eligible")
	}
	marker, err := json.Marshal(map[string]string{"discarded": pending.NodeID()})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := DecodePendingCompact(marker); !errors.Is(err, ErrCompactionDiscarded) {
		t.Fatalf("discard marker decoded as a candidate: %v", err)
	}
}

func TestToolChangeRetriesFromFrozenDeclarationsAfterInvalidSchema(t *testing.T) {
	original := ToolDeclaration{Name: "Read", Namespace: "local", OpenAI: json.RawMessage(`{"name":"Read"}`)}
	declared := SyncDeclarations([]ToolDeclaration{original})
	window := []Message{{Role: RoleUser}}
	write := ToolDeclaration{Name: "Write", Namespace: "local"}
	failed, reminder, err := declared.PlanToolChange(window, []ToolDeclaration{write})
	if err == nil || reminder != nil || !reflect.DeepEqual(failed.Tools(), declared.Tools()) {
		t.Fatalf("invalid schema changed declarations: %+v, %+v, %v", failed.Tools(), reminder, err)
	}
	write.OpenAI = json.RawMessage(`{"name":"Write","parameters":{"description":"a\tb\r\n","multipleOf":0.00001}}`)
	frozen, reminder, err := failed.PlanToolChange(window, []ToolDeclaration{write})
	if err != nil || reminder == nil || reminder.Sender != SenderSystem || !reflect.DeepEqual(frozen.Tools(), declared.Tools()) {
		t.Fatalf("retry: %+v, %+v, %v", frozen.Tools(), reminder, err)
	}
	if !strings.Contains(reminder.Text(), "Removed: Read (namespace: local)\nAdded: Write (namespace: local)") ||
		!strings.Contains(reminder.Text(), `{"name": "Write", "parameters": {"description": "a\tb\r\n", "multipleOf": 1e-05}}`) {
		t.Fatalf("retry reminder: %s", reminder.Text())
	}
	synced := SyncDeclarations([]ToolDeclaration{write})
	next, duplicate, err := synced.PlanToolChange(window, []ToolDeclaration{write})
	if err != nil || duplicate != nil || !reflect.DeepEqual(next.Tools(), synced.Tools()) {
		t.Fatalf("repeated reminder after sync: %+v, %v", duplicate, err)
	}
}
