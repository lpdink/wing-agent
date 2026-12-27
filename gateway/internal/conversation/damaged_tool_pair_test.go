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
