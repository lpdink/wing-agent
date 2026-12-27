package conversation

import (
	"encoding/json"
	"slices"
	"testing"
)

func TestForkRejectedToolCallsStayOnTheirBranch(t *testing.T) {
	rows := []string{
		`{"uuid":"root","role":"user","content":"question"}`,
		`{"uuid":"before","parent_uuid":"root","role":"assistant","content_blocks":[{"type":"tool_use","id":"lookup","name":"Read"}]}`,
		`{"uuid":"first","parent_uuid":"before","role":"tool","tool_call_id":"lookup","content":"first"}`,
		`{"uuid":"before","role":"assistant","usage":{"model":[]},"content_blocks":[{"type":"tool_use","id":"lookup","name":"Read"}]}`,
		`{"uuid":"bad","parent_uuid":"root","role":"assistant","usage":{"model":[]},"content_blocks":[` +
			`{"type":"tool_use","id":"lookup","name":"Read"},null,{"type":"tool_use","id":[]},` +
			`{"type":"text","id":"other","text":"x"},{"type":"tool_use","id":"second","name":"Read"}]}`,
		`{"uuid":"lost","parent_uuid":"bad","role":"tool","tool_call_id":"lookup","content":"lost"}`,
		`{"uuid":"event","parent_uuid":"lost","role":"event","type":"done"}`,
		`{"uuid":"keep","parent_uuid":"event","role":"tool","tool_call_id":"other","content":"keep"}`,
		`{"uuid":"after","role":"assistant","usage":{"model":[]},"content_blocks":[{"type":"tool_use","id":"lookup","name":"Read"}]}`,
		`{"uuid":"after","parent_uuid":"root","role":"assistant","content_blocks":[{"type":"tool_use","id":"lookup","name":"Read"}]}`,
		`{"uuid":"lost2","parent_uuid":"keep","role":"tool","tool_call_id":"second","content":"lost2"}`,
		`{"uuid":"retry","parent_uuid":"before","role":"tool","tool_call_id":"lookup","content":"retry"}`,
		`{"uuid":"last","parent_uuid":"after","role":"tool","tool_call_id":"lookup","content":"last"}`,
	}
	var lines []json.RawMessage
	for _, row := range rows {
		lines = append(lines, json.RawMessage(row))
	}
	chain := restoreDamagedHistory(t, lines)
	for _, uuid := range []string{"lost", "lost2"} {
		if _, found := chain.Find(uuid); found {
			t.Fatalf("orphan result %q survived", uuid)
		}
	}
	if chain.Tip() != "last" || len(chain.Window()) != 3 {
		t.Fatalf("restored branch = %+v", chain.Window())
	}
	plan, err := PlanFork(scanRows(lines), "current", fixtureIDs("fork"))
	if err != nil {
		t.Fatal(err)
	}
	var results, parents []string
	for _, row := range plan.Records {
		parents = append(parents, textField(row, "parent_uuid"))
		if textField(row, "role") == "tool" {
			results = append(results, textField(row, "content"))
		}
	}
	if !slices.Equal(results, []string{"first", "keep", "retry", "last"}) {
		t.Fatalf("tool results = %q", results)
	}
	if !slices.Equal(parents, []string{"", "fork-0", "fork-1", "", "fork-3", "fork-0", "fork-1", "fork-5"}) {
		t.Fatalf("fork parents = %q", parents)
	}
}

func restoreDamagedHistory(t *testing.T, lines []json.RawMessage) *Chain {
	t.Helper()
	var decoder HistoryDecoder
	for _, line := range lines {
		row, err := ParseRecord(line)
		if err != nil {
			t.Fatal(err)
		}
		// As on cold load, unreadable rows do not end the scan.
		_ = decoder.Append(row)
	}
	return decoder.Chain()
}

func TestForkLateReadableAssistant(t *testing.T) {
	user := json.RawMessage(`{"uuid":"u","role":"user","content":"question"}`)
	const call = `"uuid":"a","parent_uuid":"u","role":"assistant","content_blocks":[{"type":"tool_use","id":"x","name":"Read"}]`
	bad := json.RawMessage(`{` + call + `,"usage":{"model":[]}}`)
	good := json.RawMessage(`{` + call + `}`)
	event := json.RawMessage(`{"uuid":"e","role":"event","type":"done","parent_uuid":"a"}`)
	tool := func(parent string) json.RawMessage {
		return json.RawMessage(`{"uuid":"t","parent_uuid":"` + parent + `","role":"tool","tool_call_id":"x","content":"result",` +
			`"media":[{"id":"picture","mime":"image/png","width":1,"height":1,"bytes":8}]}`)
	}
	final := json.RawMessage(`{"uuid":"f","role":"assistant","parent_uuid":"t","content_blocks":[{"type":"text","text":"found"}]}`)
	for _, test := range []struct {
		name     string
		rows     []json.RawMessage
		inPrefix bool
	}{
		{"after final", []json.RawMessage{user, bad, tool("a"), final, good}, false},
		{"after result", []json.RawMessage{user, bad, tool("a"), good, final}, true},
		{"after event", []json.RawMessage{user, bad, event, good, tool("e"), final}, true},
	} {
		t.Run(test.name, func(t *testing.T) {
			prefix, err := PlanFork(scanRows(test.rows), "f", fixtureIDs("slice"))
			if err != nil || prefix.Draft != "found" || slices.Contains(prefix.MediaIDs, "picture") != test.inPrefix {
				t.Fatalf("prefix=%+v err=%v", prefix, err)
			}
			plan, err := PlanFork(scanRows(test.rows), "current", fixtureIDs("fork"))
			if err != nil || !slices.Equal(plan.MediaIDs, []string{"picture"}) {
				t.Fatalf("media=%v err=%v", plan.MediaIDs, err)
			}
			var nodes []Node
			for _, row := range plan.Records {
				node, err := DecodeNode(row)
				if err != nil {
					t.Fatal(err)
				}
				nodes = append(nodes, node)
			}
			for _, chain := range []*Chain{restoreDamagedHistory(t, test.rows), NewChain(nodes)} {
				messages := chain.Window()
				if len(chain.Active()) != len(test.rows)-1 || len(messages) != 4 ||
					messages[0].Text() != "question" || messages[3].Text() != "found" {
					t.Fatalf("restored messages=%+v", messages)
				}
				calls := messages[1].ToolCalls()
				if len(calls) != 1 || calls[0].ID != "x" || messages[2].ToolCallID != "x" || messages[2].Text() != "result" {
					t.Fatalf("restored pair=%+v", messages[1:3])
				}
			}
		})
	}
}
