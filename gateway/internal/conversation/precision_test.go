package conversation

import (
	"encoding/json"
	"math"
	"strings"
	"testing"
)

func TestAppendKeepsAssistantTimestampAcrossColdReplay(t *testing.T) {
	assistantStamp := "2026-01-02T03:04:05.000001"
	commitStamp := "2026-01-02T03:04:08.000002"
	text := "tool request"
	chain := NewChain(nil)
	plan, err := chain.PlanAppend([]Node{
		{Message: &Message{Role: RoleAssistant, Blocks: []Block{{Type: BlockText, Text: text}}, Timestamp: assistantStamp}},
		{Message: &Message{Role: RoleTool}},
	}, fixtureIDs("msg"), commitStamp)
	if err != nil {
		t.Fatal(err)
	}
	rows, err := plan.Records()
	if err != nil {
		t.Fatal(err)
	}
	cold := reloadRows(t, rows)
	chain, err = chain.Install(plan)
	if err != nil {
		t.Fatal(err)
	}
	for _, recovered := range []*Chain{chain, cold} {
		messages, _ := recovered.Replay(nil)
		if messages[0].Timestamp != assistantStamp || messages[1].Timestamp != commitStamp {
			t.Fatalf("timestamps: assistant=%q tool=%q", messages[0].Timestamp, messages[1].Timestamp)
		}
	}
}

func TestCompactDonePreservesTokenIntegersAcrossColdReplay(t *testing.T) {
	original, compressed := powerOfTen(308), powerOfTen(309)
	chain := NewChain(nil)
	plan, err := chain.PlanAppend([]Node{{Event: &Event{Type: "compact_done", Payload: RawRecord{
		"original_tokens": json.RawMessage(original), "compressed_tokens": json.RawMessage(compressed),
	}}}}, fixtureIDs("compact"), fixtureTimestamp)
	if err != nil {
		t.Fatal(err)
	}
	rows, err := plan.Records()
	if err != nil {
		t.Fatal(err)
	}
	assertExactField(t, rows[0], "original_tokens", original)
	assertExactField(t, rows[0], "compressed_tokens", compressed)
	_, events := reloadRows(t, rows).Replay(nil)
	if len(events) != 1 || textField(events[0], "type") != "compact_done" {
		t.Fatalf("cold replay events = %v", events)
	}
	assertExactField(t, events[0], "original_tokens", original)
	assertExactField(t, events[0], "compressed_tokens", compressed)
	if _, err := chain.PlanAppend([]Node{{Event: &Event{Type: "compact_done", Payload: RawRecord{
		"original_tokens": json.RawMessage(`1.5`), "compressed_tokens": json.RawMessage(compressed),
	}}}}, fixtureIDs("invalid"), fixtureTimestamp); err == nil {
		t.Fatal("accepted a fractional compact_done token count")
	}
}

func TestExactUsagePersistsInHistoryAndPending(t *testing.T) {
	for _, test := range []struct {
		name, prompt, completion, cached string
		stopReason                       *string
	}{
		{"outliers", powerOfTen(308), powerOfTen(309), "9007199254740993", nil},
		{"independent cached overflow", "45", "7", powerOfTen(309), new("stop")},
	} {
		t.Run(test.name, func(t *testing.T) {
			usage := Usage{Model: "test-model", RequestID: "call", TokensPerSecond: 2.5, StopReason: test.stopReason}
			usage.SetTokenCounts(json.Number(test.prompt), json.Number(test.completion), json.Number(test.cached))
			check := func(got *Usage) {
				t.Helper()
				if got == nil || got.PromptTokenCount().String() != test.prompt || got.CompletionTokenCount().String() != test.completion || got.CachedTokenCount().String() != test.cached ||
					got.PromptTokens != usage.PromptTokens || got.CompletionTokens != usage.CompletionTokens || got.CachedTokens != usage.CachedTokens ||
					got.TokensPerSecond != usage.TokensPerSecond || got.Model != usage.Model || got.RequestID != usage.RequestID {
					t.Fatalf("usage round trip: %+v", got)
				}
				if (got.StopReason == nil) != (test.stopReason == nil) || (test.stopReason != nil && *got.StopReason != *test.stopReason) {
					t.Fatalf("usage stop reason: %v", got.StopReason)
				}
			}
			assertPayload := func(raw json.RawMessage, pending bool) {
				t.Helper()
				row := rawRow(t, string(raw))
				assertExactField(t, row, "prompt_tokens", test.prompt)
				assertExactField(t, row, "completion_tokens", test.completion)
				assertExactField(t, row, "cached_tokens", test.cached)
				if test.stopReason == nil {
					_, present := row["stop_reason"]
					if present != pending || (present && string(row["stop_reason"]) != "null") {
						t.Fatalf("unexpected stop reason shape: %s", raw)
					}
				}
			}
			message := Message{UUID: "a", Role: RoleAssistant, Usage: &usage}
			row, err := EncodeNode(Node{Message: &message}, fixtureTimestamp)
			if err != nil {
				t.Fatal(err)
			}
			assertPayload(row["usage"], false)
			check(reloadRows(t, []RawRecord{row}).Window()[0].Usage)

			pending := PendingCompact{StartUUID: "u", EndUUID: "a", CompactContent: "[Compact] summary", Usage: &usage}
			encoded, err := EncodePendingCompact(pending)
			if err != nil {
				t.Fatal(err)
			}
			assertPayload(rawRow(t, string(encoded))["usage"], true)
			decoded, err := DecodePendingCompact(encoded)
			if err != nil {
				t.Fatal(err)
			}
			check(decoded.Usage)
		})
	}
}

func reloadRows(t *testing.T, rows []RawRecord) *Chain {
	t.Helper()
	nodes := make([]Node, 0, len(rows))
	for _, row := range rows {
		line, err := EncodeRecord(row)
		if err != nil {
			t.Fatal(err)
		}
		nodes = append(nodes, typedRow(t, string(line)))
	}
	return NewChain(nodes)
}

func powerOfTen(exponent int) string { return "1" + strings.Repeat("0", exponent) }

func assertExactField(t *testing.T, row RawRecord, key, expected string) {
	t.Helper()
	if got := string(row[key]); got != expected {
		t.Fatalf("%s = %s, want JSON integer %s", key, got, expected)
	}
}

func TestPromptPrecisionControlsReminderReplayAndCompaction(t *testing.T) {
	const raw = `{"z":0,"b":[true,null,"中🙂",1.00000000000000001,9007199254740993.0,1e400,1e-500],"z":1e-5}`
	const expected = `{"z": 1e-05, "b": [true, null, "中🙂", 1.00000000000000001, 9007199254740993.0, 1e400, 1e-500]}`
	msg := typedRow(t, `{"role":"assistant","uuid":"a","content_blocks":[{"type":"tool_use","name":"Search","id":"c","input":`+raw+`}]}`)
	chain := NewChain([]Node{msg})
	_, reminder, err := SyncDeclarations(nil).PlanToolChange(chain.Window(), []ToolDeclaration{{Name: "Search", OpenAI: json.RawMessage(raw)}})
	if err != nil || reminder == nil || !strings.Contains(reminder.Text(), "<tools>\n"+expected+"\n</tools>") {
		t.Fatalf("reminder=%+v err=%v", reminder, err)
	}
	row, err := EncodeNode(msg, fixtureTimestamp)
	if err != nil {
		t.Fatal(err)
	}
	for _, c := range []*Chain{chain, reloadRows(t, []RawRecord{row})} {
		shown, _ := c.Replay(nil)
		args := string(shown[0].ToolCalls[0].Arguments)
		if args != `{"z":1e-5,"b":[true,null,"中🙂",1.00000000000000001,9007199254740993.0,1e400,1e-500]}` {
			t.Fatalf("replay=%s", args)
		}
		// One CJK character, all other runes cost 0.3 including the framing.
		n := len([]rune("Message(assistant tool_calls=[Search(" + expected + ")])"))
		want := int64(0.7 + 0.3*float64(n-1))
		if got := c.ContextStats().Tokens; got != want {
			t.Fatalf("tokens=%d want=%d", got, want)
		}
		if c.DecideCompaction(&CompactLimits{WindowTokens: want + 1}, nil, false, nil).Start != nil {
			t.Fatal("premature compaction")
		}
		work := c.DecideCompaction(&CompactLimits{WindowTokens: want}, nil, false, nil).Start
		if work == nil || string(work.Request(Message{}, "")[1].ToolCalls()[0].Arguments) != args {
			t.Fatal("compaction missed the exact boundary or lost arguments")
		}
	}
}

func TestInvalidJSONNeverBecomesNewHistoryOrReminder(t *testing.T) {
	for _, raw := range []string{`{"n":NaN}`, `{"n":Infinity}`, `{"n":-Infinity}`, `{"x":"\ud800"}`, "{\"x\":\"\xff\"}"} {
		input := json.RawMessage(raw)
		message := Message{UUID: "a", Role: RoleAssistant, Blocks: []Block{{Type: BlockToolUse, Input: input}}}
		if _, err := EncodeNode(Node{Message: &message}, fixtureTimestamp); err == nil {
			t.Errorf("accepted invalid tool argument %s", raw)
		}
		if _, err := EncodeRecord(RawRecord{"extra": input}); err == nil {
			t.Errorf("accepted invalid row %s", raw)
		}
		if _, r, err := SyncDeclarations(nil).PlanToolChange([]Message{message}, []ToolDeclaration{{Name: "Tool", OpenAI: input}}); err == nil || r != nil {
			t.Errorf("published invalid schema %s", raw)
		}
	}
}

func TestMalformedRawCounterIsNotCoercedOnWrite(t *testing.T) {
	for _, raw := range []string{"+1", "01", "-Infinity", "NaN", "true", `"1"`, "1.0", "1e2"} {
		event := Event{Type: "compact_done", Payload: RawRecord{"original_tokens": json.RawMessage(raw), "compressed_tokens": json.RawMessage(`2`)}}
		if _, err := NewChain(nil).PlanAppend([]Node{{Event: &event}}, fixtureIDs("bad"), fixtureTimestamp); err == nil {
			t.Errorf("accepted malformed counter %s", raw)
		}
	}
}

func TestFrontMatterPreservesDecimalPromptText(t *testing.T) {
	const descriptor = "0.12345678901234567891"
	name, description, err := parseSkill("---\nname: 1.0\ndescription: " + descriptor + "\n---\n")
	if err != nil || name != "1.0" || description != descriptor {
		t.Fatalf("name=%s description=%s err=%v", name, description, err)
	}
}

func TestUnavailableHistoricalTimingKeepsUsageAndMessage(t *testing.T) {
	node := typedRow(t, `{"role":"assistant","uuid":"a","content_blocks":[{"type":"text","text":"kept"}],"usage":{"prompt_tokens":9007199254740993,"first_chunk_rt_ms":null,"tokens_per_sec":null}}`)
	if node.Message.Text() != "kept" || node.Message.Usage.PromptTokenCount() != "9007199254740993" {
		t.Fatal("lost history")
	}
	for _, value := range []float64{math.NaN(), math.Inf(1), math.Inf(-1)} {
		node.Message.Usage.TokensPerSecond = value
		if _, err := EncodeNode(node, fixtureTimestamp); err == nil {
			t.Fatal("nonfinite timing entered history")
		}
		if _, err := EncodePendingCompact(PendingCompact{Usage: node.Message.Usage}); err == nil {
			t.Fatal("nonfinite timing entered pending summary")
		}
	}
}

func TestHistoryScalarTypes(t *testing.T) {
	for _, row := range []string{
		`{"role":"assistant","usage":{"prompt_tokens":VALUE}}`,
		`{"role":"user","media":[{"id":"id","mime":"image/png","bytes":1,"width":VALUE,"height":2}]}`,
		`{"role":"event","type":"turn_result","duration_ms":VALUE}`,
		`{"role":"event","type":"compact_done","original_tokens":VALUE,"compressed_tokens":1}`,
	} {
		checkHistoryScalar(t, row, "3", "true", "false", `"3"`, `"1e2"`, "3.0", "2e1", "9007199254740993.0")
	}
	for _, row := range []string{
		`{"role":"tool","tool_success":VALUE}`,
		`{"role":"assistant","content_blocks":[{"type":"thinking","thinking":"test","redacted":VALUE}]}`,
		`{"role":"event","type":"turn_result","is_error":VALUE}`,
	} {
		checkHistoryScalar(t, row, "false", "1", "0", `"false"`, `"yes"`)
	}
	for _, row := range []string{
		`{"role":"assistant","usage":{"tokens_per_sec":VALUE}}`,
		`{"role":"event","type":"llm_call_metrics","prompt_tokens":1,"completion_tokens":2,"cached_tokens":0,"first_chunk_rt_ms":VALUE,"tokens_per_sec":10}`,
	} {
		checkHistoryScalar(t, row, "1e-5", "true", "false", `"2.5"`, "1e400")
	}
}

func checkHistoryScalar(t *testing.T, template, valid string, invalid ...string) {
	t.Helper()
	for _, value := range append(invalid, valid) {
		row := strings.Replace(template, "VALUE", value, 1)
		if _, err := DecodeNode(rawRow(t, row)); (err == nil) != (value == valid) {
			t.Errorf("unexpected history validation for %s: %v", row, err)
		}
	}
}
