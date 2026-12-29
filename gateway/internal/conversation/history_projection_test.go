package conversation

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestForkReplayKeepsSettlementsWithoutRevivingInterruptedQuestions(t *testing.T) {
	prompt := strings.Repeat("界", 101)
	rows := []json.RawMessage{
		json.RawMessage(`{"uuid":"u","role":"user","content":"` + prompt + `"}`),
		json.RawMessage(`{"uuid":"ask1","parent_uuid":"u","role":"event","type":"ask","tool_call_id":"item","questions":[]}`),
		json.RawMessage(`{"uuid":"answer","parent_uuid":"ask1","role":"event","type":"ask_settled","tool_call_id":"item","questions":[],"state":"answered","answer":"yes"}`),
		json.RawMessage(`{"uuid":"ask2","parent_uuid":"answer","role":"event","type":"ask","tool_call_id":"item","questions":[{"id":"retry"}]}`),
		json.RawMessage(`{"uuid":"stop","parent_uuid":"ask2","role":"event","type":"interrupted","dropped_request_ids":["queued"],"created_at":"2026-02-01T01:02:03z"}`),
		json.RawMessage(`{"uuid":"late","parent_uuid":"stop","role":"event","type":"turn_result","duration_ms":99}`),
		// Damaged retries must not shadow the last readable facts.
		json.RawMessage(`{"uuid":"answer","role":"event","type":"ask_settled","state":"expired","questions":[null]}`),
		json.RawMessage(`{"uuid":"stop","role":"event","type":"interrupted","dropped_request_ids":"queued"}`),
		json.RawMessage(`{"uuid":"error","role":"event","type":"error","created_at":999999999999999}`),
		json.RawMessage(`{"uuid":"truncated"`),
	}
	source := restoreDamagedHistory(t, rows[:len(rows)-1])
	for _, target := range []string{"stop", "missing"} {
		if branch, err := source.PlanFork(scanRows(rows), target, fixtureIDs("child")); err == nil || len(branch.Records) != 0 {
			t.Fatalf("invalid cut %q produced %+v, %v", target, branch, err)
		}
	}
	branch, err := source.PlanFork(scanRows(rows), "current", fixtureIDs("child"))
	if err != nil || len(branch.Records) != 6 {
		t.Fatalf("fork: %+v, %v", branch, err)
	}
	var nodes []Node
	for _, record := range branch.Records {
		node, err := DecodeNode(record)
		if err != nil {
			t.Fatal(err)
		}
		nodes = append(nodes, node)
	}
	chain := NewChain(nodes)
	messages, events := chain.Replay(nil)
	if len(messages) != 1 || messages[0].Content != prompt || messages[0].TurnResult != nil {
		t.Fatalf("late result crossed interrupt: %+v", messages)
	}
	if len(events) != 2 || textField(events[0], "type") != "ask_settled" || textField(events[0], "answer") != "yes" ||
		textField(events[1], "type") != "interrupted" || textField(events[1], "created_at") != "2026-02-01T01:02:03Z" {
		t.Fatalf("cold replay: %s", events)
	}
	targets := chain.BranchTargets()
	if len(targets) != 2 || targets[0].Content != strings.Repeat("界", 100) {
		t.Fatalf("branch preview: %+v", targets)
	}
	plan, err := chain.PlanRewind(targets[0].UUID, "copy", fixtureTimestamp)
	if err != nil || plan.Draft == nil || *plan.Draft != prompt {
		t.Fatalf("draft was truncated: %+v, %v", plan, err)
	}
}

func TestRecompactPreservesUserIntentAndOnlySuccessfulFileEffects(t *testing.T) {
	chain := NewChain([]Node{
		typedRow(t, `{"uuid":"s","role":"system","content":"local policy"}`),
		typedRow(t, `{"uuid":"c","parent_uuid":"s","role":"user","sender":"compaction","content":"[Compact] old\n\n<last-user-message>\nkeep me\n</last-user-message>"}`),
		typedRow(t, `{"uuid":"a","parent_uuid":"c","role":"assistant","content_blocks":[
            {"type":"tool_use","id":"edit","name":"Edit","input":{"path":"a.md"}},
            {"type":"tool_use","id":"read","name":"Read","input":{"path":"a.md"}},
            {"type":"tool_use","id":"failed","name":"Write","input":{"path":"b.md"}},
            {"type":"tool_use","id":"blank","name":"Read","input":{"path":" "}}]}`),
		typedRow(t, `{"uuid":"1","parent_uuid":"a","role":"tool","tool_call_id":"edit","tool_success":true}`),
		typedRow(t, `{"uuid":"2","parent_uuid":"1","role":"tool","tool_call_id":"read","tool_success":true}`),
		typedRow(t, `{"uuid":"3","parent_uuid":"2","role":"tool","tool_call_id":"failed","tool_success":false}`),
		typedRow(t, `{"uuid":"4","parent_uuid":"3","role":"tool","tool_call_id":"blank","tool_success":true}`),
		typedRow(t, `{"uuid":"5","parent_uuid":"4","role":"user","sender":"system","content":"reminder"}`),
	})
	work := chain.PlanManualCompact()
	if _, err := work.Pending("partial", nil, fixtureTimestamp); err == nil {
		t.Fatal("incomplete summary became a candidate")
	}
	pending, err := work.Pending("<summary>edited notes</summary>", nil, fixtureTimestamp)
	const want = "[Compact] edited notes\n\n<last-user-message>\nkeep me\n</last-user-message>\n\n<modified-files>\na.md\n</modified-files>"
	if err != nil || pending.CompactContent != want || pending.StartUUID != "s" || pending.EndUUID != "5" {
		t.Fatalf("new candidate: %+v, %v", pending, err)
	}
}

func TestResourceRepairDoesNotRewriteFrozenPromptOrCacheSource(t *testing.T) {
	home, workspace := t.TempDir(), t.TempDir()
	t.Setenv("HOME", home)
	write := func(dir, path, body string) {
		t.Helper()
		if err := os.WriteFile(filepath.Join(dir, path), []byte(body), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	write(home, "team.md", "shared\r\nrule")
	write(workspace, "local.md", "\xff")
	write(workspace, "SKILL.md", "---\nname: draft\ndescription: [unfinished\n---")
	patterns := ResourcePatterns{Workspace: workspace, Rules: []string{"~/team.md", "local.md"}, Skills: []string{"**/SKILL.md"}}
	frozen, warnings := LoadResources(patterns)
	if len(warnings) != 2 || len(frozen.Skills) != 0 || len(frozen.Rules) != 1 ||
		!strings.Contains(frozen.Info(patterns), "暂无已加载的 Skills") {
		t.Fatalf("partial load: %+v, %v", frozen, warnings)
	}
	write(home, "team.md", "changed")
	write(workspace, "local.md", "local")
	write(workspace, "SKILL.md", "---\nname: draft\ndescription: 2.5\n---\nprivate body")
	next, warnings := LoadResources(patterns)
	if len(warnings) != 0 || len(next.Skills) != 1 || len(next.Rules) != 2 {
		t.Fatalf("reload: %+v, %v", next, warnings)
	}
	oldPrompt := frozen.SystemPrompt("base", "").Compose().Text()
	if oldPrompt != "base\n\n"+filepath.Join(home, "team.md")+"\n\nshared\nrule" {
		t.Fatal(oldPrompt)
	}
	prompt := next.SystemPrompt("base", "").Compose().Text()
	if !strings.Contains(prompt, "## draft\n2.5\n") || strings.Contains(prompt, "private body") ||
		!strings.Contains(prompt, "\n\nlocal\n\n# Agent Skills") {
		t.Fatal(prompt)
	}
	oldParts, newParts := frozen.CacheParts("base", ""), next.CacheParts("base", "")
	if len(oldParts) != 2 || len(newParts) != 4 || oldParts[1].SHA == newParts[1].SHA ||
		oldParts[1].Source == nil || oldParts[1].Source.Size == nil || *oldParts[1].Source.Size != int64(len("shared\r\nrule")) ||
		newParts[3].Source == nil || newParts[3].Source.Path != workspace {
		t.Fatalf("cache metadata: %+v -> %+v", oldParts, newParts)
	}
}

func TestForkKeepsValidMediaWhenCorruptReplacementHasAnOversizedName(t *testing.T) {
	name := strings.Repeat("图", 255)
	row := func(id, label string) json.RawMessage {
		return json.RawMessage(`{"role":"user","uuid":"photo","media":[{"id":"` + id + `","mime":"image/png","name":"` + label + `","bytes":80,"width":4294967296,"height":1}]}`)
	}
	rows := []json.RawMessage{
		row("original", name), row("invalid", name+"x"),
		json.RawMessage(`{"uuid":"answer","role":"assistant","parent_uuid":"photo","usage":{"prompt_tokens":9223372036854775808}}`),
	}
	branch, err := restoreDamagedHistory(t, rows).PlanFork(scanRows(rows), "current", fixtureIDs("copy"))
	if err != nil || len(branch.Records) != 2 || len(branch.MediaIDs) != 1 || branch.MediaIDs[0] != "original" {
		t.Fatalf("media copied: %+v, %v", branch, err)
	}
	photo, err := DecodeNode(branch.Records[0])
	if err != nil {
		t.Fatal(err)
	}
	answer, err := DecodeNode(branch.Records[1])
	if err != nil {
		t.Fatal(err)
	}
	chain := NewChain([]Node{photo, answer})
	shown, _ := chain.Replay(nil)
	if len(shown) != 2 || len(shown[0].Media) != 1 || shown[0].Media[0].Name == nil || *shown[0].Media[0].Name != name {
		t.Fatalf("recovered media: %+v", shown)
	}
	// Preserve out-of-range usage for audit, but fall back to local scoring.
	usage := answer.Message.Usage
	if usage == nil || !usage.HasTokenCounts() || usage.PromptTokenCount() != "9223372036854775808" {
		t.Fatalf("usage: %+v", usage)
	}
	// Include the 2^32 × 1 image, Message(user) and Message(assistant).
	const wantTokens = 5_726_624 + 3 + 5
	assertContextStats(t, chain, ContextStats{MessageCount: 2, Tokens: wantTokens})
}
