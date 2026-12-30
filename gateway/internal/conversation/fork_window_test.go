package conversation

import (
	"encoding/json"
	"errors"
	"io"
	"slices"
	"strings"
	"testing"
)

func TestForkWindowFromDamagedHistory(t *testing.T) {
	const (
		old      = `{"role":"user","uuid":"o","content":"old"}`
		summary  = `{"role":"user","uuid":"s","unzip_last_uuid":"o","sender":"compaction","content":"summary"}`
		draft    = `{"role":"user","uuid":"t","parent_uuid":"s","content":"draft"}`
		other    = `{"role":"user","uuid":"g","parent_uuid":"s","content":"discarded"}`
		empty    = `{"role":"user","uuid":"","parent_uuid":"o","content":"unindexed"}`
		bad      = `{"role":"assistant","uuid":"bad","tool_calls":[{"id":"c"}]}`
		orphan   = `{"role":"tool","uuid":"t","parent_uuid":"bad","tool_call_id":"c","media":[{"id":"lost","mime":"image/png","width":1,"height":1,"bytes":2}]}`
		unlinked = `{"role":"tool","uuid":"t","tool_call_id":"c","content":"unlinked"}`
	)
	for _, tc := range []struct {
		name            string
		rows            []string
		current, reject bool
	}{
		{"linear", []string{old, summary, draft}, false, false},
		{"forward reference", []string{other, old, summary, draft}, false, false},
		{"duplicate summary", []string{old, summary, other, summary, draft}, false, false},
		{"orphan before cut", []string{old, bad, orphan, summary, draft}, false, false},
		{"orphan around cut", []string{old, bad, orphan, summary, draft, orphan}, false, false},
		{"empty parent", []string{old, empty, strings.Replace(summary, `"uuid":"s"`, `"uuid":"s","parent_uuid":""`, 1), draft}, false, false},
		{"empty id at end", []string{old, summary, draft, empty}, true, false},
		{"cut before root", []string{old, draft, summary}, false, true},
		{"filtered current", []string{old, bad, unlinked}, true, true},
		{"filtered winner", []string{draft, old, bad, unlinked}, true, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			lines := make([]json.RawMessage, len(tc.rows))
			for i, row := range tc.rows {
				lines[i] = json.RawMessage(row)
			}
			source := restoreDamagedHistory(t, lines)
			target := "t"
			want := []string{"summary"}
			if tc.current {
				target = "current"
				want = append(want, "draft")
			}
			scan := func(yield func(json.RawMessage) bool) error {
				for i, row := range lines {
					if !yield(row) {
						return nil
					}
					if !tc.current && tc.rows[i] == draft {
						t.Fatal("scan did not stop at the readable cut")
					}
				}
				return nil
			}
			plan, err := source.PlanFork(scan, target, fixtureIDs("copy"))
			if tc.reject {
				if !errors.Is(err, ErrOutsideWindow) || len(plan.Records) != 0 {
					t.Fatalf("unsafe cut returned %d rows, %v", len(plan.Records), err)
				}
				return
			}
			if err != nil || (!tc.current && plan.Draft != "draft") || len(plan.MediaIDs) != 0 {
				t.Fatalf("draft %q, media %v, err %v", plan.Draft, plan.MediaIDs, err)
			}
			var nodes []Node
			for _, row := range plan.Records {
				node, err := DecodeNode(row)
				if err != nil {
					t.Fatal(err)
				}
				nodes = append(nodes, node)
				if node.Message != nil && node.Message.Text() == "unindexed" && node.Message.UUID != "" {
					t.Error("empty UUID became indexed")
				}
			}
			child, err := plan.Child(nodes)
			if err != nil {
				t.Fatal(err)
			}
			var got []string
			for _, m := range child.Window() {
				got = append(got, m.Text())
			}
			if !slices.Equal(got, want) {
				t.Fatalf("child messages %q, want %q", got, want)
			}
			if tc.name == "empty parent" && !child.Active()[0].hasParentField() {
				t.Error("explicit empty parent became absent")
			}
			if tc.current && len(plan.Records) != len(lines) {
				t.Fatal("current lost physical rows")
			}
		})
	}
}

func TestRootForkStillConfirmsItsCut(t *testing.T) {
	rows := []json.RawMessage{
		json.RawMessage(`{"role":"user","uuid":"root","content":"old"}`),
		json.RawMessage(`{"role":"user","uuid":"root","content":"live"}`),
	}
	source := restoreDamagedHistory(t, rows)
	_, err := source.PlanFork(scanRows(rows[:1]), "root", nil)
	if _, ok := errors.AsType[*BranchTargetNotFoundError](err); !ok || err.Error() != `UUID "root" not found in history` {
		t.Fatalf("shadowed root: %v", err)
	}
	failed := func(yield func(json.RawMessage) bool) error {
		yield(rows[0])
		return io.ErrUnexpectedEOF
	}
	if _, err := source.PlanFork(failed, "root", nil); !errors.Is(err, io.ErrUnexpectedEOF) {
		t.Fatal(err)
	}
	plan, err := source.PlanFork(scanRows(rows), "root", nil)
	if err != nil || plan.Draft != "live" || len(plan.Records) != 0 {
		t.Fatalf("root cut: %+v, %v", plan, err)
	}
}

func TestForkChildRejectsCompetingLeaf(t *testing.T) {
	rows := []json.RawMessage{
		json.RawMessage(`{"role":"user","uuid":"s","content":"summary"}`),
		json.RawMessage(`{"role":"user","uuid":"t","parent_uuid":"s","content":"draft"}`),
	}
	source := restoreDamagedHistory(t, rows)
	plan, err := source.PlanFork(scanRows(rows), "current", fixtureIDs("child"))
	if err != nil {
		t.Fatal(err)
	}
	// Simulate a wrong parent remap while retaining both physical IDs.
	delete(plan.Records[1], "parent_uuid")
	var nodes []Node
	for _, row := range plan.Records {
		node, err := DecodeNode(row)
		if err != nil {
			t.Fatal(err)
		}
		nodes = append(nodes, node)
	}
	if child, err := plan.Child(nodes); !errors.Is(err, ErrOutsideWindow) || child != nil {
		t.Fatalf("accepted wrong window: %v, %v", child, err)
	}
}

func TestForkCutCannotRescueAnEarlierToolResult(t *testing.T) {
	rows := []json.RawMessage{
		json.RawMessage(`{"role":"user","uuid":"u","content":"question"}`),
		json.RawMessage(`{"role":"assistant","uuid":"a","tool_calls":[{"id":"c"}]}`),
		json.RawMessage(`{"role":"tool","uuid":"t","tool_call_id":"c","parent_uuid":"a","media":[{"id":"lost","mime":"image/png","width":1,"height":1,"bytes":2}]}`),
		json.RawMessage(`{"role":"user","uuid":"x","parent_uuid":"u","content":"next"}`),
		json.RawMessage(`{"role":"assistant","uuid":"a","parent_uuid":"x","content_blocks":[{"type":"tool_use","id":"c","name":"Read"}]}`),
	}
	source := restoreDamagedHistory(t, rows)
	if source.Tip() != "t" {
		t.Fatal("late assistant did not rescue source result")
	}
	plan, err := source.PlanFork(scanRows(rows), "a", fixtureIDs("child"))
	if err != nil || len(plan.Records) != 2 || len(plan.MediaIDs) != 0 {
		t.Fatalf("used assistant outside the cut: %d records, media %v, err %v", len(plan.Records), plan.MediaIDs, err)
	}
}

func TestColdForkUsesActiveDuplicateOccurrences(t *testing.T) {
	rows := []string{
		`{"role":"user","uuid":"o","content":"old"}`,
		`{"role":"user","uuid":"s","sender":"compaction","unzip_last_uuid":"o","content":"OLD summary"}`,
		`{"role":"user","uuid":"s","sender":"compaction","unzip_last_uuid":"o","content":"NEW summary"}`,
		`{"role":"user","uuid":"t","parent_uuid":"s","content":"draft"}`,
	}
	raw := make([]json.RawMessage, len(rows))
	for i, row := range rows {
		raw[i] = json.RawMessage(row)
	}
	chain, _ := restoreWindow(t, &restoreSource{data: []byte(strings.Join(rows, "\n") + "\n")})
	if window := chain.Window(); len(window) != 2 || window[0].UUID != "s" || window[0].Text() != "NEW summary" || window[1].UUID != "t" {
		t.Fatalf("cold active window = %+v", window)
	}
	plan, err := chain.PlanFork(scanRows(raw), "t", fixtureIDs("child"))
	if err != nil || plan.Draft != "draft" || len(plan.Records) == 0 {
		t.Fatalf("cold fork plan = %+v, %v", plan, err)
	}
	var nodes []Node
	for _, row := range plan.Records {
		node, err := DecodeNode(row)
		if err != nil {
			t.Fatal(err)
		}
		nodes = append(nodes, node)
	}
	child, err := plan.Child(nodes)
	if err != nil || len(child.Window()) != 1 || child.Window()[0].Text() != "NEW summary" {
		t.Fatalf("cold fork child = %+v, %v", child, err)
	}
	current, err := chain.PlanFork(scanRows(raw), "current", fixtureIDs("full"))
	if err != nil {
		t.Fatal(err)
	}
	nodes = nodes[:0]
	for _, row := range current.Records {
		node, err := DecodeNode(row)
		if err != nil {
			t.Fatal(err)
		}
		nodes = append(nodes, node)
	}
	copied, err := current.Child(nodes)
	if err != nil || len(copied.Window()) != 2 || copied.Window()[0].Text() != "NEW summary" || copied.Window()[1].Text() != "draft" {
		t.Fatalf("cold current fork = %+v, %v", copied.Window(), err)
	}
}

func TestColdForkUsesLatestRepeatedCutAndParent(t *testing.T) {
	rows := []string{
		`{"role":"user","uuid":"p","content":"OLD parent"}`,
		`{"role":"user","uuid":"d","parent_uuid":"p","content":"repeat"}`,
		`{"role":"user","uuid":"p","content":"LIVE parent"}`,
		`{"role":"user","uuid":"d","parent_uuid":"p","content":"repeat"}`,
	}
	raw := make([]json.RawMessage, len(rows))
	for i, row := range rows {
		raw[i] = json.RawMessage(row)
	}
	chain, _ := restoreWindow(t, &restoreSource{data: []byte(strings.Join(rows, "\n") + "\n")})
	plan, err := chain.PlanFork(scanRows(raw), "d", fixtureIDs("child"))
	if err != nil || len(plan.Records) != 1 {
		t.Fatalf("repeated cut plan = %+v, %v", plan, err)
	}
	node, err := DecodeNode(plan.Records[0])
	if err != nil || node.Message == nil || node.Message.Text() != "LIVE parent" {
		t.Fatalf("repeated cut parent = %+v, %v", node, err)
	}
	child, err := plan.Child([]Node{node})
	if err != nil || len(child.Window()) != 1 || child.Window()[0].Text() != "LIVE parent" {
		t.Fatalf("repeated cut child = %+v, %v", child, err)
	}
}
