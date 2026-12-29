package conversation

import (
	"encoding/json"
	"reflect"
	"strings"
	"testing"
)

func TestBranchWindowDoesNotFollowUnzipOrDetachedLinks(t *testing.T) {
	chain := NewChain([]Node{
		typedRow(t, `{"uuid":"old","role":"user","content":"compressed"}`),
		typedRow(t, `{"uuid":"summary","role":"user","sender":"compaction","unzip_last_uuid":"old","content":"[Compact] old"}`),
		typedRow(t, `{"uuid":"gone","role":"user","parent_uuid":"summary","content":"discarded"}`),
		typedRow(t, `{"uuid":"current","role":"user","parent_uuid":"summary","content":"reserved"}`),
		typedRow(t, `{"uuid":"  ","role":"user","parent_uuid":"current","content":"bad id"}`),
		typedRow(t, `{"uuid":"empty","role":"user","parent_uuid":"  ","content":""}`),
		typedRow(t, `{"uuid":"spaces","role":"user","parent_uuid":"empty","content":" \t "}`),
		typedRow(t, `{"uuid":"a","role":"assistant","parent_uuid":"spaces","content_blocks":[{"type":"text","text":"reply"}]}`),
	})
	want := []BranchTarget{{"summary", "[Compact] old", RoleUser}, {"spaces", " \t ", RoleUser}, {"current", "(current)", RoleUser}}
	if got := chain.BranchTargets(); !reflect.DeepEqual(got, want) {
		t.Errorf("targets = %+v, want %+v", got, want)
	}
	for _, id := range []string{"old", "gone", "  ", ""} {
		if plan, err := chain.PlanRewind(id, "new", fixtureTimestamp); err == nil || plan.Draft != nil || !strings.Contains(err.Error(), "active window") {
			t.Errorf("rewind to %q: %+v, %v", id, plan, err)
		}
	}
	for id, draft := range map[string]string{"a": "reply", "empty": "", "spaces": " \t "} {
		if plan, err := chain.PlanRewind(id, "new", fixtureTimestamp); err != nil || plan.Draft == nil || *plan.Draft != draft {
			t.Errorf("rewind to active %q: %+v, %v", id, plan, err)
		}
	}
	if full := chain.RetainedHistory(); len(full) != 7 || full[0].Message.UUID != "old" || chain.Tip() != "a" {
		t.Fatal("full history or tip changed")
	}
}

func TestForkResolvesRepeatedTargetAndParentOnTheSameBranch(t *testing.T) {
	rows := []json.RawMessage{
		json.RawMessage(`{"uuid":"parent","role":"user","content":"old"}`),
		json.RawMessage(`{"uuid":"draft","parent_uuid":"parent","role":"user","content":"repeat"}`),
		json.RawMessage(`{"uuid":"parent","role":"user","content":"live"}`),
		json.RawMessage(`{"uuid":"draft","parent_uuid":"parent","role":"user","content":"repeat"}`),
	}
	chain := restoreDamagedHistory(t, rows)
	plan, err := chain.PlanFork(scanRows(rows), "draft", fixtureIDs("child"))
	if err != nil || len(plan.Records) != 1 || textField(plan.Records[len(plan.Records)-1], "content") != "live" {
		t.Fatalf("fork recovered obsolete parent: %+v, %v", plan, err)
	}
	if plan, err := chain.PlanFork(scanRows(rows[:2]), "draft", fixtureIDs("stale")); err == nil || len(plan.Records) != 0 {
		t.Fatalf("stale history produced a fork: %+v, %v", plan, err)
	}
}

func TestForkAtActiveRootSkipsUnindexedRows(t *testing.T) {
	rows := []json.RawMessage{
		json.RawMessage(`{"role":"user","uuid":"old","content":"compressed"}`),
		json.RawMessage(`{"role":"user","content":"unindexed"}`),
		json.RawMessage(`{"role":"user","uuid":"summary","unzip_last_uuid":"old","content":"[Compact] test"}`),
	}
	chain := restoreDamagedHistory(t, rows)
	if plan, err := chain.PlanFork(scanRows(rows), "summary", fixtureIDs("child")); err != nil || len(plan.Records) != 0 {
		t.Fatalf("exposed history before the root: %+v, %v", plan, err)
	}
}

func TestPlanRewindChecksTheWindowRoot(t *testing.T) {
	empty := NewChain(nil)
	if plan, err := empty.PlanRewind("missing", "copy", fixtureTimestamp); err == nil || plan.Draft != nil || len(plan.nodes) != 0 {
		t.Fatalf("empty window returned %+v, %v", plan, err)
	}
	cycle := NewChain([]Node{
		typedRow(t, `{"role":"user","uuid":"a","parent_uuid":"b"}`),
		typedRow(t, `{"role":"user","uuid":"b","parent_uuid":"a"}`),
		typedRow(t, `{"role":"user","uuid":"leaf","parent_uuid":"b"}`),
	})
	for _, chain := range []*Chain{empty, cycle} {
		plan, err := chain.PlanRewind("current", "", fixtureTimestamp)
		if err != nil || plan.Draft != nil || plan.Tip() != chain.Tip() || len(plan.nodes) != 0 {
			t.Fatalf("refresh at %q: %+v, %v", chain.Tip(), plan, err)
		}
	}
	before := cycle.Active()
	for _, id := range []string{"a", "b", "leaf"} {
		plan, err := cycle.PlanRewind(id, "copy", fixtureTimestamp)
		if err == nil || !strings.Contains(err.Error(), "cyclic") || plan.Draft != nil || len(plan.nodes) != 0 {
			t.Fatalf("cyclic rewind to %q: %+v, %v", id, plan, err)
		}
	}
	if cycle.Tip() != "leaf" || cycle.HasUUID("copy") || !reflect.DeepEqual(before, cycle.Active()) {
		t.Fatal("rejected rewind changed the window")
	}
}
