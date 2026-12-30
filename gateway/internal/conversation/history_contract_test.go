package conversation

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"
)

const fixtureTimestamp = "2026-01-02T03:04:05.123456"

// Frozen history, prompts and projections captured before the gateway migration.
type historyFixture struct {
	Rows, Canonical, Replay, Facts, Request, Applied, Fork []json.RawMessage
	ForkCurrent                                            []json.RawMessage `json:"fork_current"`
	SystemCache                                            []json.RawMessage `json:"system_cache"`
	WindowTokens                                           []int64           `json:"window_tokens"`
	ResourceFiles                                          map[string]string `json:"resource_files"`
	ResourcePatterns                                       struct {
		Rules  []string `json:"rules_patterns"`
		Skills []string `json:"skills_patterns"`
	} `json:"resource_patterns"`
	System, Append, Instruction, Response, Compact, Reminder string
	ResourcesInfo                                            string                                    `json:"resources_info"`
	EventPolicy                                              map[string]struct{ Persist, Replay bool } `json:"event_policy"`
	ToolOld                                                  json.RawMessage                           `json:"tool_old"`
	ToolNew                                                  json.RawMessage                           `json:"tool_new"`
	Pending, Rewind, Branches                                json.RawMessage
	ForkDraft                                                string `json:"fork_draft"`
	RewindDraft                                              string `json:"rewind_draft"`
	Anchor, Stats                                            []int64
}

func TestHistoryContract(t *testing.T) {
	data, err := os.ReadFile("testdata/history_contract.json")
	if err != nil {
		t.Fatal(err)
	}
	var fixture historyFixture
	if err := json.Unmarshal(data, &fixture); err != nil {
		t.Fatal(err)
	}
	var nodes []Node
	for _, record := range fixture.Rows {
		nodes = append(nodes, typedRow(t, string(record)))
	}
	t.Run("codec and replay", func(t *testing.T) {
		for i, node := range nodes {
			row, err := EncodeNode(node, fixtureTimestamp)
			if err != nil {
				t.Fatal(err)
			}
			line, err := EncodeRecord(row)
			if err != nil {
				t.Fatal(err)
			}
			assertEquivalentJSON(t, json.RawMessage(line), fixture.Canonical[i])
		}
		if len(eventSchemas) != len(fixture.EventPolicy) {
			t.Fatalf("registered %d events, history sample covers %d", len(eventSchemas), len(fixture.EventPolicy))
		}
		for kind, policy := range fixture.EventPolicy {
			if _, ok := eventSchemas[kind]; !ok || EventPersists(kind) != policy.Persist || replaysEvent(kind) != policy.Replay {
				t.Fatalf("event policy mismatch for %s", kind)
			}
		}
		chain := NewChain(nodes)
		replay, events := chain.Replay(map[string]bool{"q": true})
		assertEquivalentJSON(t, replay, fixture.Replay)
		assertEquivalentJSON(t, events, fixture.Facts)
	})
	t.Run("physical fork and rewind", func(t *testing.T) {
		for _, test := range []struct {
			target, id, draft string
			want              []json.RawMessage
		}{
			{"m", "fork", fixture.ForkDraft, fixture.Fork},
			{"current", "full", "", fixture.ForkCurrent},
		} {
			plan, err := NewChain(nodes).PlanFork(scanRows(fixture.Rows), test.target, fixtureIDs(test.id))
			if err != nil || plan.Draft != test.draft || len(plan.MediaIDs) != 1 {
				t.Fatalf("fork %q: draft=%q media=%v, %v", test.target, plan.Draft, plan.MediaIDs, err)
			}
			assertEquivalentJSON(t, plan.Records, test.want)
		}
		chain := NewChain(nodes)
		plan, err := chain.PlanRewind("p", "rewind-id", fixtureTimestamp)
		if err != nil || plan.Draft == nil || *plan.Draft != fixture.RewindDraft {
			t.Fatalf("rewind: %+v, %v", plan, err)
		}
		records, err := plan.Records()
		if err != nil {
			t.Fatal(err)
		}
		assertEquivalentJSON(t, records[0], fixture.Rewind)
		chain, err = chain.Install(plan.HistoryPlan)
		if err != nil {
			t.Fatal(err)
		}
		assertEquivalentJSON(t, chain.BranchTargets(), fixture.Branches)
	})
	t.Run("system resources and compaction", func(t *testing.T) {
		dir := t.TempDir()
		for name, text := range fixture.ResourceFiles {
			path := filepath.Join(dir, name)
			if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(path, []byte(text), 0o600); err != nil {
				t.Fatal(err)
			}
		}
		t.Chdir(dir)
		patterns := ResourcePatterns{Rules: fixture.ResourcePatterns.Rules, Skills: fixture.ResourcePatterns.Skills}
		resources, warnings := LoadResources(patterns)
		if got := resources.Info(patterns); got != fixture.ResourcesInfo {
			t.Fatalf("resources info = %q, want %q", got, fixture.ResourcesInfo)
		}
		if len(warnings) != 2 {
			t.Fatalf("resource diagnostics: %v", warnings)
		}
		const base = "base <>&"
		appendText := AppendSystemPrompt("  saved \n", "\x1c appended\r\n text \x1f")
		if appendText != fixture.Append {
			t.Fatalf("append = %q, want %q", appendText, fixture.Append)
		}
		system := resources.SystemPrompt(base, appendText).Compose()
		if system.Text() != fixture.System {
			t.Fatalf("system = %q\nwant %q", system.Text(), fixture.System)
		}
		parts := resources.CacheParts(base, appendText)
		for i, part := range parts {
			if part.Source != nil {
				part.Source.Mtime = ""
			}
			want := rawRow(t, string(fixture.SystemCache[i]))
			if absent(want["src"]) {
				delete(want, "src")
			}
			assertEquivalentJSON(t, part, want)
		}
		chain := NewChain(nodes)
		for i, message := range chain.Window() {
			if got := EstimateMessageTokens(message); got != fixture.WindowTokens[i] {
				t.Fatalf("estimated %s = %d, want %d", message.UUID, got, fixture.WindowTokens[i])
			}
		}
		stats := chain.ContextStats()
		if stats.Anchor == nil || stats.Anchor.MessageIndex != int(fixture.Anchor[0]) || stats.Anchor.PromptTokens != fixture.Anchor[1] ||
			stats.Tokens != fixture.Stats[1] || stats.MessageCount != int(fixture.Stats[0]) {
			t.Fatalf("context stats: %+v (anchor %+v)", stats, stats.Anchor)
		}
		work := chain.PlanManualCompact()
		summary, err := work.Render(fixture.Response)
		if err != nil || summary != fixture.Compact {
			t.Fatalf("compact = %q, %v\nwant %q", summary, err, fixture.Compact)
		}
		for i, message := range work.Request(system, fixture.Instruction) {
			row, err := EncodeNode(Node{Message: &message}, "")
			if err != nil {
				t.Fatal(err)
			}
			assertEquivalentJSON(t, row, fixture.Request[i])
		}
		limits := &CompactLimits{WindowTokens: 1000, KeepRecentTokens: 400}
		decision := chain.DecideCompaction(limits, nil, false, nil)
		if decision.Start == nil {
			t.Fatal("expected background work at 600 tokens")
		}
		pending, err := decision.Start.Pending(fixture.Response, &Usage{PromptTokens: 600, CompletionTokens: 18}, fixtureTimestamp)
		if err != nil {
			t.Fatal(err)
		}
		encoded, err := EncodePendingCompact(pending)
		if err != nil {
			t.Fatal(err)
		}
		assertEquivalentJSON(t, json.RawMessage(encoded), fixture.Pending)
		decoded, err := DecodePendingCompact(fixture.Pending)
		if err != nil || !reflect.DeepEqual(pending, decoded) {
			t.Fatalf("decoded pending=%+v, %v", decoded, err)
		}
		newInput := "new input"
		plan, err := chain.PlanPendingCompact(decoded, &Message{Role: RoleUser, Content: &newInput}, fixtureIDs("auto"), fixtureTimestamp)
		if err != nil {
			t.Fatal(err)
		}
		records, err := plan.Records()
		if err != nil {
			t.Fatal(err)
		}
		assertEquivalentJSON(t, records, fixture.Applied)
		chain, err = chain.Install(plan)
		if err != nil || chain.ContextStats().Anchor != nil {
			t.Fatalf("applied stats=%+v, %v", chain.ContextStats(), err)
		}
	})
	t.Run("tool schema and reminder", func(t *testing.T) {
		old := ToolDeclaration{"z-client", "Remove", fixture.ToolOld}
		newTool := ToolDeclaration{"a-client", "New", fixture.ToolNew}
		declared := SyncDeclarations([]ToolDeclaration{old})
		next, reminder, err := declared.PlanToolChange(NewChain(nodes).Window(), []ToolDeclaration{newTool})
		if err != nil || reminder == nil || reminder.Text() != fixture.Reminder || next.Tools()[0].Name != old.Name {
			t.Fatalf("reminder=%v, %v", reminder, err)
		}
	})
}

func fixtureIDs(prefix string) func() string {
	index := 0
	return func() string {
		id := fmt.Sprintf("%s-%d", prefix, index)
		index++
		return id
	}
}

func assertEquivalentJSON(t *testing.T, got, want any) {
	t.Helper()
	decode := func(value any) (any, string) {
		data, err := json.Marshal(value)
		if err != nil {
			t.Fatal(err)
		}
		var decoded any
		decoder := json.NewDecoder(bytes.NewReader(data))
		decoder.UseNumber()
		if err := decoder.Decode(&decoded); err != nil {
			t.Fatal(err)
		}
		return decoded, string(data)
	}
	gotValue, gotJSON := decode(got)
	wantValue, wantJSON := decode(want)
	if !equalJSONValues(gotValue, wantValue) {
		t.Fatalf("got  %s\nwant %s", gotJSON, wantJSON)
	}
}

func equalJSONValues(got, want any) bool {
	switch want := want.(type) {
	case map[string]any:
		got, ok := got.(map[string]any)
		if !ok || len(got) != len(want) {
			return false
		}
		for key, value := range want {
			// Only timing fields have decimal defaults when stored as floats.
			if key == "first_chunk_rt_ms" || key == "tokens_per_sec" {
				actual, isNumber := got[key].(json.Number)
				expected, wantNumber := value.(json.Number)
				if isNumber && wantNumber && strings.TrimSuffix(actual.String(), ".0") == strings.TrimSuffix(expected.String(), ".0") {
					continue
				}
			}
			if actual, exists := got[key]; !exists || !equalJSONValues(actual, value) {
				return false
			}
		}
		return true
	case []any:
		actual, ok := got.([]any)
		return ok && slices.EqualFunc(actual, want, equalJSONValues)
	default:
		return reflect.DeepEqual(got, want)
	}
}
