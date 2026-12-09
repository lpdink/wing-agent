package conversation

import (
	"encoding/json"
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
	if err := chain.Apply(plan); err != nil {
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
