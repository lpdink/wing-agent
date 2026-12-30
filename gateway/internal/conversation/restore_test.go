package conversation

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"reflect"
	"strings"
	"testing"
	"unicode/utf8"
)

// Borrowed field views must agree with ParseRecord on accepted rows.
func FuzzRecordBorrow(f *testing.F) {
	for _, row := range []string{
		`{"role":"user","uuid":"u","content":"sample","sender":"user"}`,
		`{"role":"event","uuid":"event","type":"turn_result","parent_uuid":"u","ts":"now"}`,
		`{"role":"assistant","uuid":"a","content_blocks":[{"type":"text","text":"ok"},{"type":"thinking","thinking":"..."}]}`,
		`{"role":"assistant","content_blocks":[{"type":"tool_use","id":"x","name":"Read","input":{"n":1,"n":2}}]}`,
		`{"role":"tool","uuid":"t","parent_uuid":"","unzip_last_uuid":"u","content":false,"tool_success":true}`,
		`{"role":"user","uuid":"x","uuid":"u","parent_uuid":null,"content":"\\\""}`,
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
		if decoder.read([]byte(line)) && (err != nil || !reflect.DeepEqual(row, decoder.row)) {
			t.Fatalf("borrowed record differs from ParseRecord: %v", err)
		}
		borrowed, borrowErr := decoder.borrow([]byte(line))
		if (borrowErr == nil) != (err == nil) || (err == nil && !reflect.DeepEqual(row, borrowed)) {
			t.Fatalf("borrow = %v, %v; ParseRecord = %v, %v", borrowed, borrowErr, row, err)
		}
	})
}

// restoreSource mirrors the storage snapshot surface for deterministic tests.
type restoreSource struct {
	data         []byte
	reverseErr   error
	scanErr      error
	scanStart    int64
	scanBytes    int64
	reverseRead  int64
	reverseCalls int
	lastStart    int64
}

func (s *restoreSource) Size() int64 { return int64(len(s.data)) }

func (s *restoreSource) ReadAt(p []byte, off int64) (int, error) {
	if off < 0 || off >= int64(len(s.data)) {
		return 0, io.EOF
	}
	n := copy(p, s.data[off:])
	if n < len(p) {
		return n, io.EOF
	}
	return n, nil
}

func (s *restoreSource) Reverse(yield func(line []byte, start int64) bool) error {
	s.reverseCalls++
	if s.reverseErr != nil {
		return s.reverseErr
	}
	end := len(s.data)
	for end > 0 {
		index := bytes.LastIndexByte(s.data[:end], '\n')
		start := 0
		if index >= 0 {
			start = index + 1
		}
		s.lastStart = int64(start)
		s.reverseRead += int64(end - start)
		if !yield(s.data[start:end], int64(start)) {
			return nil
		}
		if index < 0 {
			break
		}
		end = index
	}
	return nil
}

func (s *restoreSource) ScanFrom(start int64, yield func(json.RawMessage) bool) error {
	if s.scanErr != nil {
		return s.scanErr
	}
	if start < 0 || start > int64(len(s.data)) {
		return io.ErrUnexpectedEOF
	}
	s.scanStart = start
	s.scanBytes = int64(len(s.data)) - start
	for pos := start; pos < int64(len(s.data)); {
		rest := s.data[pos:]
		next := bytes.IndexByte(rest, '\n')
		var line []byte
		if next < 0 {
			line, pos = rest, int64(len(s.data))
		} else {
			line, pos = rest[:next], pos+int64(next)+1
		}
		line = bytes.TrimSpace(line)
		if len(line) == 0 {
			continue
		}
		if !yield(json.RawMessage(bytes.Clone(line))) {
			break
		}
	}
	return nil
}

func fullRestore(t *testing.T, lines []string) (*Chain, *TurnEnd) {
	t.Helper()
	source := &restoreSource{data: []byte(strings.Join(lines, "\n") + "\n")}
	var decoder HistoryDecoder
	if err := source.ScanFrom(0, func(line json.RawMessage) bool {
		_ = decoder.AppendLine(line)
		return true
	}); err != nil {
		t.Fatal(err)
	}
	chain := activeChainFrom(decoder.Chain())
	return chain, chain.TurnEnd()
}

func restoreWindow(t *testing.T, source *restoreSource) (*Chain, *TurnEnd) {
	t.Helper()
	chain, end, err := RestoreWindow(source)
	if err != nil {
		t.Fatal(err)
	}
	if chain == nil {
		var decoder HistoryDecoder
		if err := source.ScanFrom(0, func(line json.RawMessage) bool {
			_ = decoder.AppendLine(line)
			return true
		}); err != nil {
			t.Fatal(err)
		}
		chain, end = decoder.Restore()
	}
	return chain, end
}

func TestRestoreWindowReadErrors(t *testing.T) {
	failure := errors.New("read failure")
	for _, tc := range []struct {
		name   string
		source *restoreSource
		want   error
	}{
		{"reverse", &restoreSource{data: []byte(`{"role":"user","uuid":"u"}`), reverseErr: failure}, failure},
		{"forward", &restoreSource{data: []byte("{\"role\":\"user\",\"uuid\":\"u\"}\n{\"role\":\"user\",\"uuid\":\"n\",\"parent_uuid\":\"u\",\"diagnostic\":NaN}\n"), scanErr: failure}, failure},
		{"truncated reverse", &restoreSource{data: []byte(`{"role":"user","uuid":"u"`), reverseErr: io.ErrUnexpectedEOF}, io.ErrUnexpectedEOF},
	} {
		t.Run(tc.name, func(t *testing.T) {
			chain, end, err := RestoreWindow(tc.source)
			if chain != nil || end != nil || !errors.Is(err, tc.want) {
				t.Fatalf("restore = %v, %v, %v; want %v", chain, end, err, tc.want)
			}
		})
	}
}

func TestRestoreWindowMatchesActiveDecoder(t *testing.T) {
	const summary = `{"role":"user","uuid":"s","sender":"compaction","unzip_last_uuid":"r","content":"summary"}`
	const result = `{"role":"event","type":"turn_result","uuid":"r","parent_uuid":"large","ts":"2026-01-01T12:00:00"}`
	const badCall = `{"role":"assistant","uuid":"a","usage":{"model":[]},"content_blocks":[{"type":"tool_use","id":"x","name":"Read"}]}`
	const tool = `{"role":"tool","uuid":"tool","tool_call_id":"x","parent_uuid":"a","content":"ok"}`
	const goodCall = `{"role":"assistant","uuid":"a","content_blocks":[{"type":"tool_use","id":"x","name":"Read"}]}`
	large := `{"role":"assistant","uuid":"large","content_blocks":[{"type":"thinking","thinking":"` + strings.Repeat("t", 1<<20) + `"},{"type":"text","text":"body"}]}`
	for _, tc := range []struct {
		name string
		rows []string
	}{
		{"uncompacted", nil},
		{"good tool pair", []string{goodCall, tool, summary}},
		{"older event", []string{`{"role":"event","type":"done","uuid":"done","parent_uuid":"r","created_at":1728000000}`, summary}},
		{"invalid tool input", []string{`{"role":"assistant","uuid":"x","content_blocks":[{"type":"tool_use","id":"x","name":"Read","input":1}]}`, summary}},
		{"derived content", []string{`{"role":"assistant","uuid":"x","content":null}`, summary}},
		{"invalid event content", []string{`{"role":"event","uuid":"e","type":"user_message_accepted","content":42}`, summary}},
		{"late readable parent", []string{summary, badCall, tool, strings.Replace(goodCall, `"uuid":"a"`, `"uuid":"a","parent_uuid":"s"`, 1)}},
		{"malformed suffix", []string{summary, `{"uuid":"torn"`}},
		{"result in window", []string{summary, `{"role":"event","type":"turn_result","uuid":"new","parent_uuid":"s","subtype":""}`}},
		{"empty parent stops unzip", []string{`{"role":"user","uuid":"e","parent_uuid":"","unzip_last_uuid":"r"}`, strings.Replace(summary, `"r"`, `"e"`, 1)}},
		{"absent parent stops unzip", []string{`{"role":"user","uuid":"e","parent_uuid":null,"unzip_last_uuid":"r"}`, strings.Replace(summary, `"r"`, `"e"`, 1)}},
		{"abandoned summary", []string{summary, `{"role":"user","uuid":"next","parent_uuid":"large"}`}},
		{"missing parent", []string{`{"role":"user","uuid":"o","parent_uuid":"absent"}`, summary}},
		{"unknown event", []string{`{"role":"event","type":"old","uuid":"ignored"}`, summary}},
		{"bad blocks", []string{`{"role":"assistant","uuid":"a","content_blocks":[{"type":"text","text":1}]}`, summary}},
		{"damaged pair", []string{strings.Replace(badCall, `"uuid":"a"`, `"uuid":"a","parent_uuid":"large"`, 1), tool, summary}},
		{"rescued pair", []string{summary, badCall, tool, strings.Replace(goodCall, `"uuid":"a"`, `"uuid":"a","parent_uuid":"s"`, 1), `{"role":"user","uuid":"final","parent_uuid":"s","content":"fin"}`}},
		{"nonfinite timing", []string{`{"role":"assistant","uuid":"n","usage":{"tokens_per_sec":Infinity}}`, summary}},
		{"broken JSON", []string{`{"role":"user","uuid":"invalid"}garbage`, summary}},
		{"orphan tool result", []string{strings.Replace(badCall, `"uuid":"a"`, `"uuid":"a","parent_uuid":"r"`, 1), tool}},
		{"branch rows skipped", []string{summary, `{"role":"user","uuid":"other","parent_uuid":"s","content":"other"}`, `{"role":"user","uuid":"mine","parent_uuid":"s","content":"mine"}`}},
		{"unpaired surrogate", []string{`{"role":"user","uuid":"s","sender":"compaction","unzip_last_uuid":"r","content":"\ud800"}`, `{"role":"user","uuid":"x","parent_uuid":"s","content":"ok"}`}},
		{"rejected duplicate followed by readable parent", []string{
			`{"role":"user","uuid":"u","content":"q"}`,
			`{"role":"assistant","uuid":"a","parent_uuid":"u","usage":{"model":[]},"content_blocks":[{"type":"tool_use","id":"x","name":"Read"}]}`,
			`{"role":"event","type":"done","uuid":"e","parent_uuid":"a"}`,
			`{"role":"assistant","uuid":"a","parent_uuid":"u","content_blocks":[{"type":"tool_use","id":"x","name":"Read"}]}`,
			`{"role":"tool","uuid":"t","parent_uuid":"e","tool_call_id":"x","content":"ok"}`,
			`{"role":"assistant","uuid":"f","parent_uuid":"t","content_blocks":[{"type":"text","text":"fin"}]}`,
		}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			lines := append([]string{large, result}, tc.rows...)
			wantChain, wantEnd := fullRestore(t, lines)
			gotChain, gotEnd := restoreWindow(t, &restoreSource{data: []byte(strings.Join(lines, "\r\n") + "\r\n")})
			if !reflect.DeepEqual(gotChain.Window(), wantChain.Window()) || gotChain.Tip() != wantChain.Tip() ||
				!reflect.DeepEqual(gotEnd, wantEnd) || !reflect.DeepEqual(gotChain.ContextStats(), wantChain.ContextStats()) {
				t.Fatalf("restored tip/end/stats = %q/%+v/%+v, full decoder = %q/%+v/%+v",
					gotChain.Tip(), gotEnd, gotChain.ContextStats(), wantChain.Tip(), wantEnd, wantChain.ContextStats())
			}
			for _, node := range wantChain.Active() {
				id, _, _ := node.links()
				if id != "" && !gotChain.HasUUID(id) {
					t.Fatalf("active node %q missing from restored chain", id)
				}
			}
		})
	}
}

func TestRestoreWindowOrphanResultIsNotSentToModel(t *testing.T) {
	lines := []string{
		`{"role":"user","uuid":"u","content":"question"}`,
		`{"role":"assistant","uuid":"a","parent_uuid":"u","usage":{"model":[]},"content_blocks":[{"type":"tool_use","id":"x","name":"Read"}]}`,
		`{"role":"tool","uuid":"t","tool_call_id":"x","parent_uuid":"a","content":"secret tool output"}`,
	}
	source := &restoreSource{data: []byte(strings.Join(lines, "\n") + "\n")}
	chain, end := restoreWindow(t, source)
	if end != nil || chain.Tip() != "u" || len(chain.Window()) != 1 || chain.Window()[0].UUID != "u" {
		t.Fatalf("active window = %+v, end=%+v", chain.Window(), end)
	}
	if chain.HasUUID("t") || chain.HasUUID("a") {
		t.Fatal("orphan result or rejected assistant survived")
	}
}

func TestRestoreWindowStartsAtActiveRootAndSkipsOldPrefix(t *testing.T) {
	oldBody := strings.Repeat("old-body ", 1<<17)
	lines := []string{
		`{"role":"user","uuid":"old","content":"` + oldBody + `"}`,
		`{"role":"event","uuid":"result","parent_uuid":"old","type":"turn_result","subtype":"interrupted","ts":"2026-01-01T12:00:00"}`,
		`{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"result","content":"[Compact] summary"}`,
		`{"role":"user","uuid":"active","parent_uuid":"summary","content":"next"}`,
		`{"role":"event","uuid":"done","parent_uuid":"active","type":"turn_result","subtype":"success","ts":"2026-01-02T12:00:00"}`,
	}
	source := &restoreSource{data: []byte(strings.Join(lines, "\n") + "\n")}
	chain, end := restoreWindow(t, source)
	if chain.Tip() != "done" || len(chain.Window()) != 2 || chain.Window()[0].UUID != "summary" || chain.Window()[1].UUID != "active" {
		t.Fatalf("window = %+v", chain.Window())
	}
	if end == nil || end.Subtype != "success" || end.Timestamp != "2026-01-02T12:00:00" {
		t.Fatalf("turn end = %+v", end)
	}
	summaryOffset := int64(strings.Index(source.dataStr(), `{"role":"user","uuid":"summary"`))
	if source.lastStart != summaryOffset {
		t.Fatalf("reverse located root at %d, want summary offset %d", source.lastStart, summaryOffset)
	}
	if source.reverseRead >= int64(len(oldBody)) {
		t.Fatalf("reverse read %d bytes, old body is %d", source.reverseRead, len(oldBody))
	}
	if chain.HasUUID("old") || chain.HasUUID("result") {
		t.Fatal("old pre-compaction rows entered the installed chain")
	}
}

func (s *restoreSource) dataStr() string { return string(s.data) }

func TestRestoreWindowLongRootLineHasNoTailCap(t *testing.T) {
	old := `{"role":"assistant","uuid":"old","content_blocks":[{"type":"text","text":"` + strings.Repeat("x", 1<<20) + `"}]}`
	summary := `{"role":"user","uuid":"summary","sender":"compaction","unzip_last_uuid":"old","content":"` + strings.Repeat("s", 600<<10) + `"}`
	last := `{"role":"user","uuid":"last","parent_uuid":"summary","content":"tail"}`
	source := &restoreSource{data: []byte(old + "\n" + summary + "\n" + last + "\n")}
	chain, _ := restoreWindow(t, source)
	if len(chain.Window()) != 2 || chain.Window()[0].UUID != "summary" || chain.Window()[1].UUID != "last" {
		t.Fatalf("window = %+v", chain.Window())
	}
	summaryOffset := int64(len(old) + 1)
	if source.lastStart != summaryOffset {
		t.Fatalf("reverse located root at %d, want %d", source.lastStart, summaryOffset)
	}
}

func TestRestoreWindowContentMarkersDoNotExtendWindow(t *testing.T) {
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
	body, quoted := "unzip_last_uuid", `Paste "unzip_last_uuid" here`
	value := Message{Role: RoleUser, UUID: "last", Content: &body}
	paste := Message{Role: RoleUser, UUID: "last", Content: &quoted}
	nested := Message{Role: RoleAssistant, UUID: "last", Blocks: []Block{{
		Type: BlockToolUse, ID: "call", Name: "Read", Input: json.RawMessage(`{"unzip_last_uuid":"older"}`),
	}}}
	prefix := []Node{
		{Message: &Message{Role: RoleAssistant, UUID: "large", Blocks: []Block{{Type: BlockText, Text: strings.Repeat("x", 1<<20)}}}},
		{Event: &Event{Type: "turn_result", UUID: "r", Payload: RawRecord{
			"request_id": jsonString("req"), "created_at": jsonString(fixtureTimestamp), "subtype": jsonString("interrupted"),
		}}},
		{Message: &Message{Role: RoleUser, UUID: "older", ParentUUID: "r", Content: &quoted}},
	}
	source := NewChain(prefix)
	plan, err := source.PlanManualCommit(source.PlanManualCompact(), "[Compact] summary", "root", fixtureTimestamp)
	if err != nil {
		t.Fatal(err)
	}
	summary := encode(plan.nodes[0])
	var history []string
	for _, node := range prefix {
		history = append(history, encode(node))
	}
	for _, tc := range []struct {
		name  string
		root  string
		last  Message
		extra []string
	}{
		{"body only", "", value, nil},
		{"nested key only", "", nested, nil},
		{"body hides summary", summary, value, nil},
		{"nested key hides summary", summary, nested, nil},
		{"escaped quotes only", "", paste, nil},
		{"escaped quotes leave summary visible", summary, paste, nil},
	} {
		t.Run(tc.name, func(t *testing.T) {
			lines := append([]string{}, history...)
			var want []string
			if tc.root != "" {
				lines = append(lines, tc.root)
				tc.last.ParentUUID = "root"
				want = append(want, "[Compact] summary")
			}
			line := encode(Node{Message: &tc.last})
			lines = append(lines, line)
			lines = append(lines, tc.extra...)
			if tc.root != "" || tc.last.ParentUUID == "" {
				want = append(want, tc.last.Text())
			}
			chain, _ := restoreWindow(t, &restoreSource{data: []byte(strings.Join(lines, "\n") + "\n")})
			var got []string
			for _, message := range chain.Window() {
				got = append(got, message.Text())
			}
			if !reflect.DeepEqual(got, want) {
				t.Fatalf("window = %q, want %q", got, want)
			}
		})
	}
}

func TestFastLinksTopLevelAndFallback(t *testing.T) {
	for _, tc := range []struct {
		line         string
		uuid, parent string
		ok           bool
	}{
		{`{"role":"user","uuid":"u","parent_uuid":"p","content":"x"}`, "u", "p", true},
		{`{ "uuid" : "u" , "parent_uuid" : null }`, "u", "", true},
		{`{"role":"assistant","uuid":"a","content_blocks":[{"type":"tool_use","id":"x","name":"Read","input":{"uuid":"nested","parent_uuid":"wrong"}}]}`, "a", "", true},
		{`{"role":"user","uuid":"u","content":"\"uuid\":\"bad\" \"parent_uuid\":\"bad\""}`, "u", "", true},
		{`{"uuid":"first","uuid":"last","parent_uuid":"p"}`, "last", "p", true},
		{`{"role":"user","uuid":"\u0075","parent_uuid":"p"}`, "", "", false},
		{`{"role":"user","uuid":"u","parent_uuid":"\u0070"}`, "", "", false},
		{`{"role":"user","uuid":["u"]}`, "", "", false},
		{`{"role":"user","uuid":"u"} trailing`, "", "", false},
		{`{"role":"user","uuid":"u"`, "", "", false},
	} {
		uuid, parent, ok := fastLinks([]byte(tc.line))
		if ok != tc.ok || (ok && (string(uuid) != tc.uuid || string(parent) != tc.parent)) {
			t.Errorf("fastLinks(%s) = %q, %q, %v; want %q, %q, %v", tc.line, uuid, parent, ok, tc.uuid, tc.parent, tc.ok)
		}
	}
	lines := []string{
		`{"role":"user","uuid":"\u0072","content":"root"}`,
		`{"role":"user","uuid":"child","parent_uuid":"\u0072","content":"next"}`,
	}
	chain, _ := restoreWindow(t, &restoreSource{data: []byte(strings.Join(lines, "\n") + "\n")})
	if len(chain.Window()) != 2 || chain.Window()[0].UUID != "r" || chain.Window()[1].UUID != "child" {
		t.Fatalf("escaped link fallback window = %+v", chain.Window())
	}
}

func TestRestoreWindowStopsAtRejectedMatchedCandidate(t *testing.T) {
	old := `{"role":"user","uuid":"old","content":"` + strings.Repeat("o", 1<<20) + `"}`
	for _, rejected := range []string{
		`{"role":"assistant","uuid":"bad","parent_uuid":"old","content":"derived"}`,
		`{"role":"assistant","uuid":"bad","parent_uuid":"old","usage":{"model":[]},"content_blocks":[{"type":"text","text":"bad"}]}`,
	} {
		tail := `{"role":"user","uuid":"tail","parent_uuid":"bad","content":"next"}`
		data := old + "\n" + rejected + "\n" + tail + "\n"
		source := &restoreSource{data: []byte(data)}
		chain, _ := restoreWindow(t, source)
		if len(chain.Window()) != 1 || chain.Window()[0].UUID != "tail" {
			t.Fatalf("window = %+v", chain.Window())
		}
		if chain.HasUUID("old") || chain.HasUUID("bad") {
			t.Fatal("rejected candidate or old prefix entered the chain")
		}
		badOffset := int64(len(old) + 1)
		if source.lastStart != badOffset {
			t.Fatalf("reverse stopped at %d, want rejected candidate %d", source.lastStart, badOffset)
		}
		if source.reverseRead >= int64(len(old))/2 {
			t.Fatalf("reverse read %d bytes, old prefix is %d", source.reverseRead, len(old))
		}
	}
}

func FuzzFastLinks(f *testing.F) {
	for _, line := range []string{
		`{"role":"user","uuid":"u","parent_uuid":"p","content":"x"}`,
		`{"role":"assistant","uuid":"a","content_blocks":[{"type":"text","text":"{\\"uuid\\":\\"nested\\"}"}]}`,
		`{"uuid":"first","uuid":"last","parent_uuid":null}`,
		`{ "uuid" : "u" , "parent_uuid" : "" }`,
		`{"uuid":"\u0075","parent_uuid":"p"}`,
		`{"uuid":["u"]}`,
		`not json`,
	} {
		f.Add(line)
	}
	f.Fuzz(func(t *testing.T, line string) {
		data := []byte(line)
		uuid, parent, ok := fastLinks(data)
		if !ok || !utf8.Valid(data) || !json.Valid(data) {
			return
		}
		row, err := ParseRecord(data)
		if err != nil {
			t.Fatalf("fastLinks accepted unparsable row: %v", err)
		}
		var wantUUID, wantParent string
		_ = json.Unmarshal(row["uuid"], &wantUUID)
		_ = json.Unmarshal(row["parent_uuid"], &wantParent)
		if string(uuid) != wantUUID || string(parent) != wantParent {
			t.Fatalf("fastLinks(%s) = %q/%q, want %q/%q", line, uuid, parent, wantUUID, wantParent)
		}
	})
}

func TestRetainedTurnEndWindowReadFailure(t *testing.T) {
	content := "summary"
	node := Node{Message: &Message{
		UUID: "summary", Role: RoleUser, Content: &content, UnzipLastUUID: "old",
	}}
	chain := NewChain([]Node{node})
	failure := errors.New("retained read failure")
	source := &restoreSource{data: []byte(`{"role":"user","uuid":"old"}`), reverseErr: failure}
	end, err := RetainedTurnEndWindow(source, chain)
	if !errors.Is(err, failure) || end != nil {
		t.Fatalf("retained lookup = %+v, %v", end, err)
	}
}
