package conversation

import (
	"encoding/json"
	"testing"
)

func TestCanApplyPendingRequiresActiveMessageEndpoints(t *testing.T) {
	content := "waiting"
	chain := NewChain([]Node{
		{Message: &Message{UUID: "u", Role: RoleUser, Content: &content}},
		{Event: &Event{UUID: "e", Type: "done", ParentUUID: "u"}},
		{Message: &Message{UUID: "a", Role: RoleAssistant, ParentUUID: "e"}},
	})
	for _, tc := range []struct {
		name    string
		pending PendingCompact
		want    bool
	}{
		{"single", PendingCompact{StartUUID: "u", EndUUID: "u"}, true},
		{"across event", PendingCompact{StartUUID: "u", EndUUID: "a"}, true},
		{"reversed", PendingCompact{StartUUID: "a", EndUUID: "u"}, false},
		{"missing start", PendingCompact{StartUUID: "old", EndUUID: "a"}, false},
		{"missing end", PendingCompact{StartUUID: "u", EndUUID: "old"}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := chain.CanApplyPending(tc.pending); got != tc.want {
				t.Fatalf("CanApplyPending = %v, want %v", got, tc.want)
			}
		})
	}
}

func TestRetainedTurnEndWindowEdges(t *testing.T) {
	resultRow := `{"role":"event","type":"turn_result","uuid":"\u0074","subtype":"success","ts":"now"}`
	summary := func(unzip string) *Chain {
		return NewChain([]Node{{Message: &Message{UUID: "summary", Role: RoleUser, UnzipLastUUID: unzip}}})
	}
	emptySource := &restoreSource{}
	for _, tc := range []struct {
		name   string
		source WindowSource
		chain  *Chain
	}{
		{"empty source", emptySource, summary("t")},
		{"nil chain", &restoreSource{data: []byte(resultRow)}, nil},
		{"empty chain", &restoreSource{data: []byte(resultRow)}, NewChain(nil)},
	} {
		t.Run(tc.name, func(t *testing.T) {
			end, err := RetainedTurnEndWindow(tc.source, tc.chain)
			if err != nil || end != nil {
				t.Fatalf("retained = %+v, %v", end, err)
			}
		})
	}
	t.Run("missing and seen predecessor", func(t *testing.T) {
		for _, chain := range []*Chain{
			NewChain([]Node{{Message: &Message{UUID: "root", Role: RoleUser}}}),
			NewChain([]Node{
				{Message: &Message{UUID: "summary", Role: RoleUser, UnzipLastUUID: "question"}},
				{Message: &Message{UUID: "question", Role: RoleUser, ParentUUID: "summary"}},
			}),
		} {
			if end, err := RetainedTurnEndWindow(&restoreSource{data: []byte(resultRow)}, chain); err != nil || end != nil {
				t.Fatalf("retained = %+v, %v", end, err)
			}
		}
	})
	t.Run("skips malformed rows and decodes fallback result", func(t *testing.T) {
		data := resultRow + "\n\n{\"uuid\":123}\nnot json\n"
		end, err := RetainedTurnEndWindow(&restoreSource{data: []byte(data)}, summary("t"))
		if err != nil || end == nil || end.Subtype != "success" || end.Timestamp != "now" {
			t.Fatalf("retained = %+v, %v", end, err)
		}
	})
	t.Run("rejected matched candidate stops", func(t *testing.T) {
		bad := `{"role":"assistant","uuid":"t","usage":{"model":[]},"content_blocks":[{"type":"tool_use","id":"x","name":"Read"}]}`
		end, err := RetainedTurnEndWindow(&restoreSource{data: []byte(bad + "\n")}, summary("t"))
		if err != nil || end != nil {
			t.Fatalf("rejected retained = %+v, %v", end, err)
		}
	})
	t.Run("cycle between summary links stops", func(t *testing.T) {
		data := `{"role":"user","uuid":"a","sender":"compaction","unzip_last_uuid":"summary"}` + "\n" +
			`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"a"}` + "\n"
		end, err := RetainedTurnEndWindow(&restoreSource{data: []byte(data)}, summary("a"))
		if err != nil || end != nil {
			t.Fatalf("cycle retained = %+v, %v", end, err)
		}
	})
}

func TestRestoreWindowLoggedEmptyAndCallbacks(t *testing.T) {
	chain, end, err := RestoreWindow(&restoreSource{})
	if err != nil || chain == nil || end != nil || len(chain.Active()) != 0 {
		t.Fatalf("empty restore = %+v, %+v, %v", chain, end, err)
	}
	var skipped []error
	valid := `{"role":"user","uuid":"u","content":"ok"}`
	tailBad := `{"role":"user","uuid":"tail"`
	chain, end, err = RestoreWindowLogged(&restoreSource{data: []byte(valid + "\n" + tailBad + "\n")}, func(err error) {
		skipped = append(skipped, err)
	})
	if err != nil || chain == nil || end != nil || len(chain.Window()) != 1 || len(skipped) == 0 {
		t.Fatalf("logged restore = %+v, %+v, %v skipped=%d", chain, end, err, len(skipped))
	}
	skipped = nil
	firstBad := `not json`
	child := `{"role":"user","uuid":"child","parent_uuid":"u","content":"next"}`
	root := `{"role":"user","uuid":"u","content":"ok"}`
	chain, _, err = RestoreWindowLogged(&restoreSource{data: []byte(root + "\n" + firstBad + "\n" + child + "\n")}, func(err error) {
		skipped = append(skipped, err)
	})
	if err != nil || chain == nil || len(chain.Window()) != 2 || len(skipped) == 0 {
		t.Fatalf("root fallback restore = %+v, %v skipped=%d", chain, err, len(skipped))
	}
	noUUID := `{"role":"user","content":"missing uuid"}`
	chain, _, err = RestoreWindowLogged(&restoreSource{data: []byte(root + "\n" + noUUID + "\n" + child + "\n")}, nil)
	if err != nil || chain == nil || !chain.HasUUID("child") {
		t.Fatalf("missing uuid restore = %+v, %v", chain, err)
	}
}

func TestLocateFallbackLinksAndRejectedDuplicate(t *testing.T) {
	root := `{"role":"user","uuid":"u","content":"root"}`
	child := `{"role":"user","uuid":"child","parent_uuid":"u","content":"next"}`
	nonStringUUID := `{"uuid":123}`
	nonStringParent := `{"uuid":"\u0078","parent_uuid":123}`
	chain, _, err := RestoreWindow(&restoreSource{data: []byte(root + "\n" + nonStringUUID + "\n" + nonStringParent + "\n" + child + "\n")})
	if err != nil || chain == nil || !chain.HasUUID("u") || !chain.HasUUID("child") {
		t.Fatalf("fallback links restore = %+v, %v", chain, err)
	}

	bad := `{"role":"assistant","uuid":"a","parent_uuid":"u","usage":{"model":[]},"content_blocks":[{"type":"tool_use","id":"x","name":"Read"}]}`
	event := `{"role":"event","type":"done","uuid":"e","parent_uuid":"a"}`
	goodEscaped := `{"role":"assistant","uuid":"\u0061","parent_uuid":"u","content_blocks":[{"type":"tool_use","id":"x","name":"Read"}]}`
	extraBad := `{"role":"assistant","uuid":"a","parent_uuid":"u","usage":{"model":[]},"content_blocks":[{"type":"tool_use","id":"x","name":"Read"}]}`
	tool := `{"role":"tool","uuid":"t","parent_uuid":"e","tool_call_id":"x","content":"ok"}`
	final := `{"role":"assistant","uuid":"f","parent_uuid":"t","content_blocks":[{"type":"text","text":"found"}]}`
	rows := []string{root, bad, event, goodEscaped, extraBad, nonStringUUID, "not json", tool, final}
	data := ""
	for _, row := range rows {
		data += row + "\n"
	}
	var skipped []error
	chain, _, err = RestoreWindowLogged(&restoreSource{data: []byte(data)}, func(err error) { skipped = append(skipped, err) })
	if err != nil || chain == nil {
		t.Fatalf("duplicate fallback restore = %+v, %v", chain, err)
	}
	if !chain.HasUUID("u") || !chain.HasUUID("a") || !chain.HasUUID("t") || !chain.HasUUID("f") || len(skipped) == 0 {
		t.Fatalf("duplicate fallback chain = %+v skipped=%d", chain.Active(), len(skipped))
	}
}

func TestDecodeHistoryIdentityAndFastFieldEdges(t *testing.T) {
	for _, tc := range []struct {
		name  string
		line  string
		uuid  string
		event bool
		ok    bool
	}{
		{"event fast", `{"role":"event","uuid":"e","type":"done"}`, "e", true, true},
		{"user fast", `{"role":"user","uuid":"u","content":"x"}`, "u", false, true},
		{"fallback escaped", `{"role":"event","uuid":"\u0065"}`, "e", true, true},
		{"fallback unparsable", `{bad`, "", false, false},
		{"empty", " \n\t", "", false, false},
		{"empty object", `{}`, "", false, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			uuid, event, ok := DecodeHistoryIdentity(json.RawMessage(tc.line))
			if uuid != tc.uuid || event != tc.event || ok != tc.ok {
				t.Fatalf("identity = %q, %v, %v; want %q, %v, %v", uuid, event, ok, tc.uuid, tc.event, tc.ok)
			}
		})
	}
	for _, line := range []string{
		`{`,
		`{123}`,
		`{"bad\q":1}`,
		`{"bad` + "\x01" + `":1}`,
		`{"uuid" 1}`,
		`{"uuid":1}`,
		`{"role":1}`,
		`{"x":}`,
		`{"x":`,
		`{"x":`,
		`{"x":"unterminated`,
		`{"x":[1,2`,
		`{"uuid":"u" "parent_uuid":"p"}`,
		`{"x":1`,
		`{"uuid":"u",}`,
	} {
		if uuid, parent, _, ok := fastTopFields([]byte(line)); ok && (uuid != nil || parent != nil) {
			t.Fatalf("malformed fast fields %q accepted as %q/%q", line, uuid, parent)
		}
	}
	if _, _, _, ok := fastTopFields([]byte(`{}`)); !ok {
		t.Fatal("empty object fast fields rejected")
	}
}

func TestAppendValidatedUnlinkedRecordsAndNodeIdentity(t *testing.T) {
	decoder := HistoryDecoder{fork: true}
	bad := `{"role":"assistant","uuid":"a","tool_calls":[{"id":"x","name":"Read","arguments":{}}]}`
	if err := decoder.AppendLine(json.RawMessage(bad)); err == nil {
		t.Fatal("bad assistant accepted")
	}
	eventNode, err := decodeValidatedLine(&recordDecoder{}, []byte(`{"role":"event","type":"done","uuid":"e"}`))
	if err != nil {
		t.Fatal(err)
	}
	decoder.appendValidated(eventNode)
	toolNode, err := decodeValidatedLine(&recordDecoder{}, []byte(`{"role":"tool","uuid":"t","tool_call_id":"x","content":"ok"}`))
	if err != nil {
		t.Fatal(err)
	}
	decoder.appendValidated(toolNode)
	chain := decoder.Chain()
	if chain == nil || chain.HasUUID("t") {
		t.Fatalf("unlinked tool result was not filtered: %+v", chain.Active())
	}
	valid := Node{Message: &Message{UUID: "u", Role: RoleUser}}
	if sameNodeIdentity(valid, Node{}) || sameNodeIdentity(Node{}, valid) || !sameNodeIdentity(valid, valid) {
		t.Fatal("node identity error/comparison mismatch")
	}
}

func TestBranchTargetNotFoundClassificationAndInstallErrors(t *testing.T) {
	for _, event := range []bool{false, true} {
		missing := NewBranchTargetNotFound("x", event)
		if missing.IsEvent() != event {
			t.Fatalf("IsEvent(%v) = %v", event, missing.IsEvent())
		}
		want := `UUID "x" not found in history`
		if event {
			want = `UUID "x" is not a message node`
		}
		if missing.Error() != want {
			t.Fatalf("Error = %q, want %q", missing.Error(), want)
		}
	}
	var nilMissing *BranchTargetNotFoundError
	if nilMissing.IsEvent() {
		t.Fatal("nil BranchTargetNotFoundError reports event")
	}

	var unindexed Chain
	content := "ok"
	appendPlan, err := unindexed.PlanAppend([]Node{{Message: &Message{UUID: "u", Role: RoleUser, Content: &content}}}, fixtureIDs("append"), fixtureTimestamp)
	if err != nil {
		t.Fatal(err)
	}
	installed, err := unindexed.Install(appendPlan)
	if err != nil || !installed.HasUUID("u") {
		t.Fatalf("append install = %+v, %v", installed, err)
	}

	root := NewChain([]Node{{Message: &Message{UUID: "root", Role: RoleUser, Content: &content}}})
	replace := HistoryPlan{
		baseTip: "root",
		tip:     "new",
		replace: true,
		nodes:   []Node{{Message: &Message{UUID: "new", ParentUUID: "missing", Role: RoleUser, Content: &content}}},
	}
	next, err := root.Install(replace)
	if err != nil || next.Tip() != "new" || len(next.Active()) != 1 {
		t.Fatalf("missing-parent replacement = %+v, %v", next, err)
	}

	if _, ok := DecodeHistoryLine([]byte(`{"role":"user","uuid":"u","content":"x"}`)); !ok {
		t.Fatal("DecodeHistoryLine rejected valid row")
	}
	if _, ok := DecodeHistoryLine([]byte(`not json`)); ok {
		t.Fatal("DecodeHistoryLine accepted malformed row")
	}
}

func TestRetainedTurnEndWindowFollowsSummaryChainInOneReverse(t *testing.T) {
	rows := []string{
		`{"role":"event","type":"turn_result","uuid":"r0","subtype":"success","ts":"2026-01-02T00:00:00"}`,
		`{"role":"user","uuid":"s1","sender":"compaction","unzip_last_uuid":"r0","content":"one"}`,
		`{"role":"user","uuid":"s2","sender":"compaction","unzip_last_uuid":"s1","content":"two"}`,
		`{"role":"user","uuid":"s3","sender":"compaction","unzip_last_uuid":"s2","content":"three"}`,
	}
	data := ""
	for _, row := range rows {
		data += row + "\n"
	}
	node, err := decodeValidatedLine(&recordDecoder{}, []byte(rows[len(rows)-1]))
	if err != nil {
		t.Fatal(err)
	}
	chain := NewChain([]Node{node})
	source := &restoreSource{data: []byte(data)}
	end, err := RetainedTurnEndWindow(source, chain)
	if err != nil || end == nil || end.Subtype != "success" || end.Timestamp != "2026-01-02T00:00:00" {
		t.Fatalf("retained chain = %+v, %v", end, err)
	}
	if source.reverseCalls != 1 || source.reverseRead != int64(len(data)-len(rows)) {
		t.Fatalf("reverse calls=%d read=%d, want one pass over %d", source.reverseCalls, source.reverseRead, len(data)-len(rows))
	}
}
