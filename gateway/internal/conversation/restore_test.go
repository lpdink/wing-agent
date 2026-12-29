package conversation

import (
	"encoding/json"
	"errors"
	"io"
	"reflect"
	"slices"
	"strings"
	"testing"
)

// Any accepted projection must give DecodeNode's links and terminal facts.
// A rejected projection leaves the whole log to HistoryDecoder.
func FuzzPrefixDecoder(f *testing.F) {
	for _, row := range []string{
		`{"role":"user","uuid":"u","content":"sample","sender":"user"}`,
		`{"role":"event","uuid":"event","type":"turn_result","parent_uuid":"u","ts":"now"}`,
		`{"role":"assistant","uuid":"a","content_blocks":[{"type":"text","text":"ok"},{"type":"thinking","thinking":"..."}]}`,
		`{"role":"assistant","content_blocks":[{"type":"tool_use","id":"x","name":"Read","input":{"n":1,"n":2}}]}`,
		`{"role":"tool","uuid":"t","parent_uuid":"","unzip_last_uuid":"u","content":false,"tool_success":true}`,
		`{"role":"user","uuid":"x","uuid":"u","parent_uuid":null,"content":"\\"}`,
		`{"role":"user","uuid":"u"} trailing`,
		`{"role":"assistant","content_blocks":[null]}`,
		`{"role":"assistant","content_blocks":[{"type":"text"}]}`,
		`{"role":"user","uuid":"bad"`,
		`{"role":`,
		`null`,
	} {
		f.Add(row)
	}
	f.Fuzz(func(t *testing.T, line string) {
		var decoder recordDecoder
		row, err := ParseRecord([]byte(line))
		if decoder.read([]byte(line), false) && (err != nil || !reflect.DeepEqual(row, decoder.row)) {
			t.Fatalf("borrowed record differs from ParseRecord: %v", err)
		}
		got, ok := decoder.decode([]byte(line))
		if !ok {
			return
		}
		if err != nil {
			t.Fatal(err)
		}
		want, err := DecodeNode(row)
		if err != nil {
			t.Fatalf("accepted unreadable record: %v", err)
		}
		id, parent, unzip := got.links()
		wid, wparent, wunzip := want.links()
		if id != wid || parent != wparent || unzip != wunzip || got.hasParentField() != want.hasParentField() ||
			!reflect.DeepEqual(got.turnEnd(), want.turnEnd()) {
			t.Fatalf("projection = %+v, decoded = %+v", got, want)
		}
	})
}

type failingHistory struct {
	io.ReaderAt
	err error
}

func (r failingHistory) ReadAt(b []byte, off int64) (int, error) {
	if off == 0 {
		return 0, r.err
	}
	return r.ReaderAt.ReadAt(b, off)
}

func TestWindowProjectionReadErrors(t *testing.T) {
	data := strings.Repeat(" ", 1<<20) + "\n" + `{"role":"user","uuid":"summary","unzip_last_uuid":"u"}`
	file := strings.NewReader(data)
	failure := errors.New("read failure")
	for _, tc := range []struct {
		reader io.ReaderAt
		size   int64
		want   error
	}{
		{file, file.Size() + 1, io.ErrUnexpectedEOF},
		{failingHistory{file, io.EOF}, file.Size(), io.ErrUnexpectedEOF},
		{failingHistory{file, failure}, file.Size(), failure},
	} {
		chain, result, err := TryRestoreWindow(io.NewSectionReader(tc.reader, 0, tc.size))
		if chain != nil || result != nil || !errors.Is(err, tc.want) {
			t.Fatalf("projection = %v, %v, %v; want %v", chain, result, err, tc.want)
		}
	}
}

func TestColdWindowMatchesFullDecoder(t *testing.T) {
	const summary = `{"role":"user","uuid":"s","sender":"compaction","unzip_last_uuid":"r","content":"summary"}`
	const result = `{"role":"event","type":"turn_result","uuid":"r","parent_uuid":"large","ts":"2026-01-01T12:00:00"}`
	const badCall = `{"role":"assistant","uuid":"a","usage":{"model":[]},"content_blocks":[{"type":"tool_use","id":"x","name":"Read"}]}`
	const tool = `{"role":"tool","uuid":"tool","tool_call_id":"x","parent_uuid":"a","content":"ok"}`
	const goodCall = `{"role":"assistant","uuid":"a","content_blocks":[{"type":"tool_use","id":"x","name":"Read"}]}`
	large := `{"role":"assistant","uuid":"large","content_blocks":[{"type":"thinking","thinking":"` + strings.Repeat("t", 1<<20) + `"},{"type":"text","text":"body"}]}`
	for _, tc := range []struct {
		name    string
		rows    []string
		project bool
	}{
		{"uncompacted", nil, false},
		{"good tool pair", []string{goodCall, tool, summary}, true},
		{"older event", []string{`{"role":"event","type":"done","uuid":"done","parent_uuid":"r","created_at":1728000000}`, summary}, true},
		{"invalid tool input", []string{`{"role":"assistant","uuid":"x","content_blocks":[{"type":"tool_use","id":"x","name":"Read","input":1}]}`, summary}, false},
		{"derived content", []string{`{"role":"assistant","uuid":"x","content":null}`, summary}, false},
		{"invalid event content", []string{`{"role":"event","uuid":"e","type":"user_message_accepted","content":42}`, summary}, false},
		{"late readable parent", []string{summary, badCall, tool, goodCall}, false},
		{"malformed suffix", []string{summary, `{"uuid":"torn"`}, false},
		{"unpaired surrogate", []string{`{"role":"user","uuid":"raw","content":"\ud800"}`, summary}, false},
		{"result in window", []string{summary, `{"role":"event","type":"turn_result","uuid":"new","parent_uuid":"s","subtype":""}`}, true},
		{"empty parent stops unzip", []string{`{"role":"user","uuid":"e","parent_uuid":"","unzip_last_uuid":"r"}`, strings.Replace(summary, `"r"`, `"e"`, 1)}, true},
		{"absent parent follows unzip", []string{`{"role":"user","uuid":"e","parent_uuid":null,"unzip_last_uuid":"r"}`, strings.Replace(summary, `"r"`, `"e"`, 1)}, true},
		{"abandoned summary", []string{summary, `{"role":"user","uuid":"next","parent_uuid":"large"}`}, false},
		{"duplicate root", []string{`{"role":"user","uuid":"s"}`, summary}, false},
		{"forward link", []string{`{"role":"user","uuid":"future","parent_uuid":"s"}`, summary}, false},
		{"missing parent", []string{`{"role":"user","uuid":"o","parent_uuid":"absent"}`, summary}, false},
		{"cycle", []string{`{"role":"user","uuid":"o","parent_uuid":"o"}`, summary}, false},
		{"unknown event", []string{`{"role":"event","type":"old","uuid":"ignored"}`, summary}, false},
		{"bad blocks", []string{`{"role":"assistant","uuid":"a","content_blocks":[{"type":"text","text":1}]}`, summary}, false},
		{"damaged pair", []string{badCall, tool, summary}, false},
		{"rescued pair", []string{badCall, tool, summary, goodCall}, false},
		{"legacy timing", []string{`{"role":"assistant","uuid":"n","usage":{"tokens_per_sec":Infinity}}`, summary}, false},
		{"broken JSON", []string{`{"role":"user","uuid":"invalid"}garbage`, summary}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			lines := append([]string{large, result}, tc.rows...)
			var full, fallback HistoryDecoder
			for _, line := range lines {
				row, err := ParseRecord([]byte(line))
				if err == nil {
					err = full.Append(row)
				}
				if (fallback.AppendLine([]byte(line)) == nil) != (err == nil) {
					t.Fatal("fallback and full decoder disagree about a damaged record")
				}
			}
			want := full.Chain()
			var fullEnd *TurnEnd
			for _, node := range slices.Backward(want.RetainedHistory()) {
				if fullEnd = node.turnEnd(); fullEnd != nil {
					break
				}
			}
			restored, restoredEnd := fallback.Restore()
			if !reflect.DeepEqual(restored, want) || !reflect.DeepEqual(restoredEnd, fullEnd) {
				t.Fatal("fallback changed the full history or last result")
			}
			if tc.name == "late readable parent" && want.Tip() != "tool" {
				t.Fatalf("rescued tip = %q, want tool", want.Tip())
			}
			file := strings.NewReader(strings.Join(lines, "\r\n"))
			got, end, err := TryRestoreWindow(io.NewSectionReader(file, 0, file.Size()))
			if err != nil || (got != nil) != tc.project {
				t.Fatalf("projected = %v, want %v, err = %v", got != nil, tc.project, err)
			}
			if got == nil {
				return
			}
			if got.Tip() != want.Tip() || !reflect.DeepEqual(end, fullEnd) ||
				!reflect.DeepEqual(got.Active(), want.Active()) || !reflect.DeepEqual(got.ContextStats(), want.ContextStats()) {
				t.Fatalf("tip/end = %q/%+v, full decoder = %q/%+v", got.Tip(), end, want.Tip(), fullEnd)
			}
			for _, id := range []string{"s", "large", "r", "a", "tool", "e", "done", "unknown"} {
				if got.HasUUID(id) != want.HasUUID(id) {
					t.Fatalf("different membership for %s", id)
				}
			}
		})
	}
}

func TestProjectionNeedsCompleteRootInBoundedTail(t *testing.T) {
	for _, line := range []string{
		`{"role":"user","uuid":"s","unzip_last_uuid":"u"}`,
		`{"role":"user","uuid":"s","content":"` + strings.Repeat("x", 1<<20) + `","unzip_last_uuid":"u"}`,
	} {
		file := strings.NewReader(line)
		chain, end, err := TryRestoreWindow(io.NewSectionReader(file, 0, file.Size()))
		if chain != nil || end != nil || err != nil {
			t.Fatalf("unexpected projection: %v, %v, %v", chain, end, err)
		}
	}
}

func TestWindowProjectionMarkerInMessage(t *testing.T) {
	encode := func(node Node) string {
		t.Helper()
		row, err := EncodeNode(node, fixtureTimestamp)
		if err != nil {
			t.Fatal(err)
		}
		line, err := EncodeRecord(row)
		if err != nil {
			t.Fatal(err)
		}
		return strings.TrimSuffix(string(line), "\n")
	}
	const marker = `"unzip_last_uuid"`
	body, quoted := "unzip_last_uuid", `Paste "unzip_last_uuid" here`
	value := Message{Role: RoleUser, UUID: "last", Content: &body}
	paste := Message{Role: RoleUser, UUID: "last", Content: &quoted}
	nested := Message{Role: RoleAssistant, UUID: "last", Blocks: []Block{{
		Type: BlockToolUse, ID: "call", Name: "Read", Input: json.RawMessage(`{"unzip_last_uuid":"older"}`),
	}}}
	// A real compaction links to the last message. Its preceding result is
	// reachable only through that link. Keep the tail small but probe a full MiB.
	prefix := []Node{
		{Message: &Message{Role: RoleAssistant, UUID: "large", Blocks: []Block{{Type: BlockText, Text: strings.Repeat("x", 1<<20)}}}},
		{Event: &Event{Type: "turn_result", UUID: "r", ParentUUID: "large", Payload: RawRecord{
			"request_id": jsonString("req"), "created_at": jsonString(fixtureTimestamp), "subtype": jsonString("interrupted"),
		}}},
		{Message: &Message{Role: RoleUser, UUID: "older", ParentUUID: "r", Content: &quoted}},
	}
	source := NewChain(prefix)
	plan, err := source.PlanManualCommit(source.PlanManualCompact(), "[Compact] summary", "root", fixtureTimestamp)
	if err != nil {
		t.Fatal(err)
	}
	root := encode(plan.nodes[0])
	assistant := encode(Node{Message: &Message{
		Role: RoleAssistant, UUID: "root", UnzipLastUUID: "older", Blocks: []Block{{Type: BlockText, Text: "saved"}},
	}})
	var history []string
	for _, node := range prefix {
		history = append(history, encode(node))
	}
	for _, tc := range []struct {
		name, root    string
		last          Message
		hint, project bool
	}{
		{"body only", "", value, true, false},
		{"nested key only", "", nested, true, false},
		{"body hides summary", root, value, true, false},
		{"nested key hides summary", root, nested, true, false},
		{"escaped quotes only", "", paste, false, false},
		{"escaped quotes leave summary visible", root, paste, false, true},
		{"non-user root", assistant, paste, false, true},
		{"escaped summary key", strings.Replace(root, marker, `"\u0075nzip_last_uuid"`, 1), paste, false, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			lines := slices.Clone(history)
			last := tc.last
			var want []Node
			var wantEnd *TurnEnd
			if tc.root != "" {
				lines = append(lines, tc.root)
				last.ParentUUID = "root"
				want = append(want, typedRow(t, tc.root))
				wantEnd = &TurnEnd{Timestamp: fixtureTimestamp, Subtype: "interrupted"}
			}
			line := encode(Node{Message: &last})
			if strings.Contains(line, marker) != tc.hint || (!tc.hint && !strings.Contains(line, `\"unzip_last_uuid\"`)) {
				t.Fatalf("unexpected marker bytes in %s", line)
			}
			if tc.hint && len(compactSuffix([]byte(line))) != 0 {
				t.Fatal("message body or tool input became a compact root")
			}
			want = append(want, typedRow(t, line))
			lines = append(lines, line)
			file := strings.NewReader(strings.Join(lines, "\n") + "\n")
			got, end, err := TryRestoreWindow(io.NewSectionReader(file, 0, file.Size()))
			if err != nil || (got != nil) != tc.project || (got == nil && end != nil) {
				t.Fatalf("projected=%v end=%+v err=%v", got != nil, end, err)
			}
			var decoder HistoryDecoder
			for _, row := range lines {
				if err := decoder.AppendLine([]byte(row)); err != nil {
					t.Fatal(err)
				}
			}
			full, fullEnd := decoder.Restore()
			if full.Tip() != last.UUID || !reflect.DeepEqual(full.Active(), want) || !reflect.DeepEqual(fullEnd, wantEnd) {
				t.Fatalf("full tip=%q, active count=%d, result=%+v", full.Tip(), len(full.Active()), fullEnd)
			}
			if got != nil && (got.Tip() != full.Tip() || !reflect.DeepEqual(got.Active(), full.Active()) || !reflect.DeepEqual(end, fullEnd)) {
				t.Fatal("projected history and full decode disagree")
			}
		})
	}
}
