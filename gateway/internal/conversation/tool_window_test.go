package conversation

import (
	"encoding/json"
	"slices"
	"strings"
	"testing"
)

func TestToolWindowDeltasAcrossRecoveryAndCompaction(t *testing.T) {
	read := ToolDeclaration{"default", "Read", []byte(`{"name":"Read"}`)}
	lookup := ToolDeclaration{"remote", "Lookup", []byte(`{"name":"Lookup"}`)}
	both := []ToolDeclaration{lookup, read}
	seed := Message{UUID: "start", Role: RoleUser}
	d := RestoreDeclarations(both, []ToolDeclaration{read})
	d, added, err := d.PlanToolChange([]Message{seed}, both)
	if err != nil || added == nil || !strings.Contains(added.Text(), "Added: Lookup") || !IsToolReminder(*added) {
		t.Fatal(added, err)
	}
	if _, again, err := d.PlanToolChange([]Message{seed}, both); err != nil || again != nil {
		t.Fatalf("repeat: %+v %v", again, err)
	}
	d, removed, err := d.PlanToolChange([]Message{seed}, []ToolDeclaration{read})
	if err != nil || removed == nil || !strings.Contains(removed.Text(), "Removed: Lookup") || len(d.Tools()) != 2 {
		t.Fatal(removed, err)
	}
	chain := NewChain([]Node{{Message: &seed}})
	follow := Message{Role: RoleUser, Content: new("continue")}
	plan, err := chain.PlanAppend([]Node{{Message: added}, {Message: &follow}, {Message: removed}}, fixtureIDs("old"), fixtureTimestamp)
	if err != nil {
		t.Fatal(err)
	}
	chain, err = chain.Install(plan)
	if err != nil {
		t.Fatal(err)
	}
	target := chain.Window()[2].UUID
	if chain.cutToolReminder("current") != nil || chain.cutToolReminder(seed.UUID) != nil || chain.cutToolReminder(target).Text() != removed.Text() {
		t.Fatal("branch lost the last list")
	}
	rewind, err := chain.PlanRewind(target, "rewind", fixtureTimestamp)
	if err != nil {
		t.Fatal(err)
	}
	if err := chain.PreserveToolReminder(&rewind, target, "current-list", fixtureTimestamp); err != nil {
		t.Fatal(err)
	}
	branch, err := chain.Install(rewind.HistoryPlan)
	if err != nil || branch.Window()[2].Text() != removed.Text() {
		t.Fatal("stale list on rewind", err)
	}
	pending := PendingCompact{StartUUID: seed.UUID, EndUUID: seed.UUID, CompactContent: "[Compact] seed"}
	compact, err := chain.PlanPendingCompact(pending, nil, fixtureIDs("tail"), fixtureTimestamp)
	if err != nil {
		t.Fatal(err)
	}
	next, err := chain.Install(compact)
	if err != nil || next.ToolWindowRoot() != seed.UUID || len(next.Window()) != 2 || next.Window()[1].Text() != follow.Text() || slices.ContainsFunc(next.Window(), IsToolReminder) {
		t.Fatal("obsolete reminder survived compact", err)
	}
}

func TestToolWindowRootTracksHistoryReplacements(t *testing.T) {
	event := Node{Event: &Event{UUID: "event"}}
	for _, test := range []struct {
		message Message
		want    string
	}{
		{Message{UUID: "normal", Role: RoleUser}, ""},
		{Message{UUID: "root", Role: RoleSystem, Content: new(rewindMarker)}, "root"},
		{Message{UUID: "summary", Role: RoleUser, Sender: SenderCompaction}, "summary"},
		{Message{UUID: "summary", Role: RoleUser, Sender: SenderCompaction, UnzipLastUUID: "previous"}, "previous"},
	} {
		test.message.ParentUUID = "event"
		chain := NewChain([]Node{event, {Message: &test.message}})
		if got := chain.ToolWindowRoot(); got != test.want {
			t.Fatalf("root=%q, want %q", got, test.want)
		}
		if got := chain.cutToolReminder(test.message.UUID); got != nil {
			t.Fatalf("unexpected reminder %+v", got)
		}
	}
}

func TestForkPreservesLastToolReminderAtCut(t *testing.T) {
	rows := []json.RawMessage{json.RawMessage(`{"uuid":"first","role":"user","content":"before"}`), json.RawMessage(`{"uuid":"cut","parent_uuid":"first","role":"user","content":"draft"}`), json.RawMessage(`{"uuid":"after","parent_uuid":"cut","role":"user","sender":"system","content":"[System Reminder] Your available tools have changed.\n\nRemoved: Write"}`)}
	chain := restoreDamagedHistory(t, rows)
	fork, err := chain.PlanFork(scanRows(rows), "cut", fixtureIDs("child"))
	if err != nil || len(fork.Records) != 2 || fork.Draft != "draft" {
		t.Fatal(fork, err)
	}
	node, err := DecodeNode(fork.Records[1])
	if err != nil || !IsToolReminder(*node.Message) || node.Message.ParentUUID != textField(fork.Records[0], "uuid") || node.Message.UUID == "after" {
		t.Fatal(node, err)
	}
	plan, err := chain.PlanRewind("first", "root", fixtureTimestamp)
	if err != nil {
		t.Fatal(err)
	}
	if err := chain.PreserveToolReminder(&plan, "first", "unused", fixtureTimestamp); err != nil || plan.Tip() != "root" {
		t.Fatal(plan, err)
	}
}
