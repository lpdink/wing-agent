package conversation

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation/wirejson"
)

func TestRecoveredEventTimes(t *testing.T) {
	for _, test := range []struct{ name, value, expected string }{
		{"numeric epoch", `0`, "1970-01-01T00:00:00Z"},
		{"millis epoch", `1700000000000`, "2023-11-14T22:13:20Z"},
		{"date", `"2026-01-02"`, "2026-01-02T00:00:00"},
		{"offset", `"2026-01-02T00:00:00+0830"`, "2026-01-02T00:00:00+08:30"},
		{"invalid date", `"invalid-date"`, ""},
		{"null", `null`, ""},
		{"boolean", `true`, ""},
	} {
		t.Run(test.name, func(t *testing.T) {
			node, err := DecodeNode(rawRow(t, `{"role":"event","type":"error","uuid":"missing-request-id","created_at":`+test.value+`}`))
			if test.expected == "" {
				if err == nil {
					t.Fatal("invalid event time decoded")
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			wire, err := node.Event.Wire()
			if err != nil || textField(wire, "created_at") != test.expected || textField(wire, "request_id") != "missingrequestid" {
				t.Fatalf("event=%v, %v", wire, err)
			}
		})
	}
	legacy := typedRow(t, `{"role":"event","type":"error","uuid":"e","ts":"2026-02-01T00:00:00"}`)
	if got := textField(legacy.Event.Payload, "created_at"); got != "2026-02-01T00:00:00" {
		t.Fatalf("legacy timestamp=%q", got)
	}
}

func TestDuplicateArgumentsPreserveLastValueAtFirstPosition(t *testing.T) {
	arg := json.RawMessage(`{"query":"` + strings.Repeat("x", 500) + `","other":{"x":1,"y":2,"x":3},"query":"x"}`)
	if got, err := wirejson.Prompt(arg); err != nil || got != `{"query": "x", "other": {"x": 3, "y": 2}}` {
		t.Fatalf("spaced arguments=%q, %v", got, err)
	}
	var message Message
	message.Role, message.UUID = RoleAssistant, "a"
	message.Blocks = []Block{{Type: BlockToolUse, Name: "Search", Input: arg}}
	chain := NewChain([]Node{{Message: &message}})
	limits := &CompactLimits{WindowTokens: 50}
	if got := chain.DecideCompaction(limits, nil, false, nil); got.Start != nil || chain.ContextStats().Tokens >= 50 {
		t.Fatalf("overridden input was measured: stats=%+v decision=%+v", chain.ContextStats(), got)
	}
}

func TestRewindRejectsExplicitEmptyParent(t *testing.T) {
	for _, test := range []struct {
		name string
		rows []string
	}{
		{"on message", []string{`{"role":"user","uuid":"target","parent_uuid":""}`}},
		{"on parent event", []string{`{"role":"event","type":"done","uuid":"e","parent_uuid":""}`, `{"role":"user","uuid":"target","parent_uuid":"e"}`}},
	} {
		t.Run(test.name, func(t *testing.T) {
			var nodes []Node
			for _, row := range test.rows {
				nodes = append(nodes, typedRow(t, row))
			}
			chain := NewChain(nodes)
			plan, err := chain.PlanRewind("target", "rewind", fixtureTimestamp)
			if err == nil || plan.Tip() != "" || chain.Tip() != "target" {
				t.Fatalf("rewind plan=%+v current tip=%q, %v", plan, chain.Tip(), err)
			}
		})
	}
}

func TestPlanRejectsDiscontinuousReplacement(t *testing.T) {
	chain := NewChain(nil)
	plan := HistoryPlan{nodes: []Node{
		{Message: &Message{Role: RoleUser, UUID: "one"}},
		{Message: &Message{Role: RoleUser, UUID: "two"}},
	}, tip: "two", replace: true}
	if _, err := chain.Install(plan); err == nil || chain.Tip() != "" {
		t.Fatalf("discontinuous plan installed tip=%q, %v", chain.Tip(), err)
	}
}

func TestSkillYAML11AndTrailingDirectoryPattern(t *testing.T) {
	dir := t.TempDir()
	files := map[string]string{
		"rule.md":    "rule",
		"a/SKILL.md": "---\nname: on\ndescription: yes\n---\n",
		"b/SKILL.md": "---\nname: true\ndescription: duplicated\n---\n",
		"c/SKILL.md": "---\nname: 'on'\ndescription: 'yes'\n---\n",
		"d/SKILL.md": "---\nname: off\ndescription: On\n---\n",
	}
	for name, content := range files {
		path := filepath.Join(dir, name)
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	t.Chdir(dir)
	resources, warnings := LoadResources(ResourcePatterns{
		Rules:  []string{"rule.md/", filepath.Join(dir, "rule.md") + "/"},
		Skills: []string{"**/SKILL.md"},
	})
	if len(resources.Rules) != 0 || len(warnings) != 2 || len(resources.Skills) != 2 ||
		resources.Skills[0].Name != "True" || resources.Skills[0].Description != "True" ||
		resources.Skills[1].Name != "on" || resources.Skills[1].Description != "yes" {
		t.Fatalf("resources=%+v, warnings=%v", resources, warnings)
	}
	// Joining a relative pattern to a workspace removes the trailing slash.
	workspace, warnings := LoadResources(ResourcePatterns{Workspace: dir, Rules: []string{"rule.md/"}})
	if len(workspace.Rules) != 1 || len(warnings) != 0 {
		t.Fatalf("workspace resources=%+v, warnings=%v", workspace, warnings)
	}
}

func TestPendingRecoveryAndSummaryInheritance(t *testing.T) {
	for _, test := range []struct {
		name, data string
		valid      bool
	}{
		{"missing usage", `{"compact_content":"[Compact] s","start_uuid":"u","end_uuid":"a"}`, true},
		{"empty usage", `{"compact_content":"[Compact] s","start_uuid":"u","end_uuid":"a","usage":{}}`, true},
		{"missing endpoint", `{"compact_content":"[Compact] s","start_uuid":"u"}`, false},
		{"bad usage", `{"compact_content":"[Compact] s","start_uuid":"u","end_uuid":"a","usage":{"prompt_tokens":null}}`, false},
		{"non-object", `[]`, false},
	} {
		t.Run(test.name, func(t *testing.T) {
			pending, err := DecodePendingCompact([]byte(test.data))
			if test.valid != (err == nil) || (test.valid && (pending.Usage != nil || pending.Timestamp != "")) {
				t.Fatalf("pending=%+v, %v", pending, err)
			}
		})
	}
	chain := NewChain([]Node{typedRow(t, `{"role":"system","uuid":"before"}`), typedRow(t, `{"role":"user","uuid":"root","sender":"compaction","content":"[Compact] previous\n\n<last-user-message>\n  first\n</last-user-message>\n  last  \n</last-user-message>"}`), typedRow(t, `{"role":"user","uuid":"reminder","parent_uuid":"root","sender":"system","content":"[System Reminder] refreshed"}`)})
	work := chain.PlanManualCompact()
	if got, err := work.Render("<summary> revised </summary>"); err != nil || got != "[Compact] revised\n\n<last-user-message>\n  first\n</last-user-message>\n  last  \n</last-user-message>" {
		t.Fatalf("inherited summary=%q, %v", got, err)
	}
	if _, err := work.Render("summary without required wrapper"); err == nil {
		t.Fatal("render accepted a missing summary")
	}
	if _, err := (CompactWork{}).Pending("<summary>unused</summary>", nil, fixtureTimestamp); err == nil {
		t.Fatal("empty cut was turned into a pending result")
	}
	if err := (CompactLimits{WindowTokens: 1000, KeepRecentTokens: 400}).Validate(); err != nil {
		t.Fatal(err)
	}
	if err := (CompactLimits{WindowTokens: 400, KeepRecentTokens: 400}).Validate(); err == nil {
		t.Fatal("window with no compressible region was accepted")
	}
}

func TestRecordTypesAndNullPreservation(t *testing.T) {
	for _, test := range []struct {
		name, record string
		valid        bool
	}{
		{"flat calls", `{"role":"tool","tool_calls":[{"id":"a","name":"read","arguments":{"free":null},"arguments_error":""}]}`, true},
		{"flat invalid args", `{"role":"tool","tool_calls":[{"id":"a","name":"read","arguments":[]}]}`, false},
		{"flat invalid list", `{"role":"tool","tool_calls":{}}`, false},
		{"flat invalid diagnostic", `{"role":"tool","tool_calls":[{"id":"a","name":"read","arguments":{},"arguments_error":23}]}`, false},
		{"media null", `{"role":"user","media":[null]}`, false},
		{"empty media", `{"role":"user","media":[]}`, true},
		{"media coerced", `{"role":"user","media":[{"id":"id","mime":"image/gif","bytes":"1","width":"2.0","height":true}]}`, false},
		{"usage coerced", `{"role":"assistant","usage":{"prompt_tokens":"9007199254740993","completion_tokens":"1e2","cached_tokens":false,"first_chunk_rt_ms":"1.25","tokens_per_sec":true}}`, false},
		{"invalid usage number", `{"role":"assistant","usage":{"prompt_tokens":1e999999}}`, false},
		{"invalid usage string", `{"role":"assistant","usage":{"model":null}}`, false},
		{"invalid usage float", `{"role":"assistant","usage":{"first_chunk_rt_ms":"bad"}}`, false},
		{"invalid usage object", `{"role":"assistant","usage":[]}`, false},
		{"tool with default arguments", `{"role":"assistant","content_blocks":[{"type":"tool_use","id":"c","name":"Read"}]}`, true},
		{"explicit null thinking", `{"role":"assistant","content_blocks":[{"type":"thinking","thinking":null}]}`, false},
		{"nonboolean redaction", `{"role":"assistant","content_blocks":[{"type":"thinking","thinking":"x","redacted":"unknown"}]}`, false},
	} {
		t.Run(test.name, func(t *testing.T) {
			node, err := DecodeNode(rawRow(t, test.record))
			if test.valid != (err == nil) {
				t.Fatalf("DecodeNode=%+v, %v", node, err)
			}
			if test.valid {
				row, err := EncodeNode(node, fixtureTimestamp)
				if err != nil {
					t.Fatal(err)
				}
				again, err := DecodeNode(row)
				if err != nil || again.Message.Text() != node.Message.Text() || len(again.Message.ToolCalls()) != len(node.Message.ToolCalls()) {
					t.Fatalf("roundtrip=%+v, %v", again, err)
				}
			}
		})
	}
	for _, data := range [][]byte{[]byte(`null`), []byte(`[]`), []byte(`{"bad":`), {0xff}} {
		if _, err := ParseRecord(data); err == nil {
			t.Fatalf("accepted invalid JSONL record %q", data)
		}
	}
}

func TestResourceLiteralAndNegatedGlob(t *testing.T) {
	for _, test := range []struct {
		pattern, name string
		want          bool
	}{
		{"[!a].md", "b.md", true},
		{"[!a].md", "a.md", false},
		{"[^a].md", "^.md", true},
		{"[[]file.md", "[file.md", true},
		{"[]]file.md", "]file.md", true},
		{`file\?.md`, `file\q.md`, true},
		{"left[.md", "left[.md", true},
	} {
		if got := matchResourcePart(test.pattern, test.name); got != test.want {
			t.Fatalf("match %q against %q = %t, want %t", test.pattern, test.name, got, test.want)
		}
	}
}

func TestRewindRootAndRefreshPlans(t *testing.T) {
	chain := NewChain([]Node{typedRow(t, `{"role":"user","uuid":"root","content":"draft"}`)})
	refresh, err := chain.PlanRewind("current", "", fixtureTimestamp)
	if err != nil || refresh.Draft != nil || refresh.Tip() != "root" {
		t.Fatalf("refresh=%+v, %v", refresh, err)
	}
	plan, err := chain.PlanRewind("root", "rewound", fixtureTimestamp)
	if err != nil || plan.Draft == nil || *plan.Draft != "draft" {
		t.Fatalf("rewind=%+v, %v", plan, err)
	}
	chain, err = chain.Install(plan.HistoryPlan)
	if err != nil {
		t.Fatal(err)
	}
	window := chain.Window()
	if len(window) != 1 || window[0].Text() != "[rewind_to_root]" || window[0].UsageBoundaryUUID != "rewound" {
		t.Fatalf("rewound window=%+v", window)
	}
}

func TestImageEstimateAtDimensionLimits(t *testing.T) {
	const maxUint32 = 1<<32 - 1
	for _, test := range []struct {
		w, h, tokens int64
	}{
		{1, 750, 1},
		{1, 751, 2},
		{maxUint32, maxUint32, 24595658753492823},
		{1 << 40, 1 << 40, 1<<63 - 1},
		{-(1 << 40), 1 << 40, -1 << 63},
		{-1, 1501, -2},
	} {
		if got := estimateImageTokens(MediaRef{Width: test.w, Height: test.h}); got != test.tokens {
			t.Fatalf("%dx%d = %d, want %d", test.w, test.h, got, test.tokens)
		}
	}
}
