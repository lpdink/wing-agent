package memory

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

var errOversized = errors.New("history record or tool group exceeds the trace read budget")

type checkpoint struct {
	offset int64
	prefix []byte
}
type evidence struct {
	uuid, title, body    string
	ts, model, workspace *string
}

func (e evidence) segments(root, id string) []document {
	body := []rune(e.body)
	heading := e.title + "\n"
	split := utf8.RuneCountInString(heading)+len(body) > ContentLimit
	var segments []document
	for i := int64(1); len(body) > 0 || i == 1; i++ {
		if split {
			heading = fmt.Sprintf("%s · 第 %d 段\n", e.title, i)
		}
		end := min(len(body), ContentLimit-utf8.RuneCountInString(heading))
		if end < len(body) {
			for j := end - 1; j >= 0; j-- {
				if body[j] == '\n' {
					end = j + 1
					break
				}
			}
		}
		segments = append(segments, document{Detail: Detail{Receipt: Receipt{Source: Trace, TS: e.ts, SessionID: &id, Workspace: e.workspace,
			ModelName: e.model, MessageUUID: &e.uuid}, Content: heading + string(body[:end]), Segment: new(i)}, root: &root})
		body = body[end:]
	}
	return segments
}

func traceText(raw json.RawMessage) *string {
	text := traceString(raw)
	if text == nil || trimSpace(*text) == "" || strings.ContainsRune(*text, 0) {
		return nil
	}
	return text
}

func traceString(raw json.RawMessage) *string {
	if len(raw) == 0 || raw[0] != '"' || !utf8.Valid(raw) || !validSurrogates(raw) {
		return nil
	}
	var value string
	if json.Unmarshal(raw, &value) != nil {
		return nil
	}
	return &value
}

func memoryTool(name string) bool { return name == "MemoryQuery" || name == "MemoryWrite" }

type traceTurn struct {
	model, workspace                 *string
	calls                            []conversation.ToolCall
	byID                             map[string]conversation.ToolCall
	ambiguous, unpaired, rows, chars int64
	plain                            *evidence
	results                          map[string]*evidence
	bad                              int64
}

func projectAssistant(row conversation.RawRecord) (*traceTurn, error) {
	blocks := row["content_blocks"]
	if len(blocks) == 0 || blocks[0] != '[' {
		return nil, errors.New("assistant history needs content blocks")
	}
	node, err := conversation.DecodeNode(conversation.RawRecord{"role": json.RawMessage(`"assistant"`), "content_blocks": blocks})
	if err != nil {
		return nil, err
	}
	turn := &traceTurn{workspace: traceText(row["workspace"]), byID: make(map[string]conversation.ToolCall), results: make(map[string]*evidence)}
	var usage map[string]json.RawMessage
	_ = json.Unmarshal(row["usage"], &usage)
	turn.model = traceText(usage["model"])
	if turn.model == nil {
		turn.model = traceText(row["model_name"])
	}
	if body := node.Message.Text(); trimSpace(body) != "" {
		if uuid := traceText(row["uuid"]); uuid != nil && !strings.ContainsRune(body, 0) && validSurrogates(blocks) {
			turn.plain = &evidence{*uuid, "Assistant", body, traceString(row["ts"]), turn.model, turn.workspace}
		} else {
			turn.bad++
		}
	}
	calls := node.Message.ToolCalls()
	freq := make(map[string]int, len(calls))
	for _, call := range calls {
		freq[call.ID]++
	}
	for _, call := range calls {
		if freq[call.ID] != 1 || validText("id", call.ID, 0) != nil || validText("name", call.Name, 0) != nil {
			turn.ambiguous++
			continue
		}
		turn.calls = append(turn.calls, call)
		turn.byID[call.ID] = call
	}
	return turn, nil
}

func toolArgument(call conversation.ToolCall) string {
	var args map[string]json.RawMessage
	if json.Unmarshal(call.Arguments, &args) != nil {
		return ""
	}
	switch call.Name {
	case "Bash":
		if cmd := traceText(args["command"]); cmd != nil {
			return "$ " + *cmd
		}
	case "Read", "ReadImage", "Write", "Edit":
		if path := traceText(args["path"]); path != nil {
			return "path: " + *path
		}
	case "Grep", "Glob":
		var pieces []string
		for _, key := range []string{"pattern", "path"} {
			if text := traceText(args[key]); text != nil {
				pieces = append(pieces, key+": "+*text)
			}
		}
		return strings.Join(pieces, "\n")
	}
	return ""
}

func (t *traceTurn) add(row conversation.RawRecord) error {
	t.rows++
	if t.rows > 4096 {
		return errOversized
	}
	id := recorded(traceText(row["tool_call_id"]))
	call, ok := t.byID[id]
	if !ok {
		t.unpaired++
		return nil
	}
	if memoryTool(call.Name) {
		t.results[id] = nil
		return nil
	}
	if _, exists := t.results[id]; exists {
		t.results[id] = nil
		t.unpaired++
		return nil
	}
	uuid := traceText(row["uuid"])
	raw := row["content"]
	result := traceString(raw)
	if uuid == nil || !missing(raw) && (result == nil || strings.ContainsRune(*result, 0) && trimSpace(*result) != "") {
		t.bad++
		t.results[id] = nil
		return nil
	}
	body := toolArgument(call)
	if result != nil && trimSpace(*result) != "" {
		if body != "" {
			body += "\n"
		}
		body += *result
	}
	t.chars += int64(utf8.RuneCountInString(body))
	if t.chars > 32*1024*1024 {
		return errOversized
	}
	status := "未知"
	switch string(row["tool_success"]) {
	case "true":
		status = "成功"
	case "false":
		status = "失败"
	}
	t.results[id] = &evidence{*uuid, compactTitle(call.Name) + " · " + status, body, traceString(row["ts"]), t.model, t.workspace}
	return nil
}

func (t *traceTurn) pending() bool {
	return t != nil && (t.unpaired < t.ambiguous || len(t.byID) > len(t.results))
}

func (t *traceTurn) damaged() bool {
	if t == nil {
		return false
	}
	if t.pending() {
		return true
	}
	for _, call := range t.calls {
		if !memoryTool(call.Name) && t.results[call.ID] == nil {
			return true
		}
	}
	return false
}

type projection struct {
	ready, last checkpoint
	turn        *traceTurn
}

func (p *projection) finish(counts *traceCounts, broken bool) []evidence {
	var out []evidence
	if t := p.turn; t != nil {
		if t.plain != nil {
			out = append(out, *t.plain)
		}
		counts.bad += t.bad
		counts.unmatched += t.unpaired + t.ambiguous
		for _, call := range t.calls {
			if memoryTool(call.Name) {
				continue
			}
			if result := t.results[call.ID]; result != nil && !broken {
				out = append(out, *result)
			} else {
				counts.unmatched++
			}
		}
		p.turn = nil
	}
	p.ready = p.last
	return out
}

func missing(field json.RawMessage) bool { return len(field) == 0 || string(field) == "null" }

func projectUser(row conversation.RawRecord, counts *traceCounts) []evidence {
	sender := row["sender"]
	if !missing(sender) && recorded(traceString(sender)) != "user" || recorded(traceString(row["origin_session_id"])) != "" || recorded(traceString(row["unzip_last_uuid"])) != "" {
		return nil
	}
	body := traceText(row["content"])
	uuid := traceText(row["uuid"])
	if body != nil && uuid != nil {
		return []evidence{{*uuid, "User", *body, traceString(row["ts"]), nil, traceText(row["workspace"])}}
	}
	if raw := row["content"]; !missing(raw) {
		text := traceString(raw)
		if text == nil || trimSpace(*text) != "" {
			counts.bad++
		}
	}
	return nil
}

func (p *projection) consume(raw []byte, end checkpoint, counts *traceCounts) ([]evidence, error) {
	if len(bytes.TrimSpace(raw)) == 0 {
		p.last = end
		if p.turn == nil {
			p.ready = end
		}
		return nil, nil
	}
	row, err := conversation.ParseRecord(raw)
	if err != nil {
		if object := storage.ReadObject(raw); object != nil {
			row, err = conversation.ParseRecord(object)
		}
	}
	role := recorded(traceString(row["role"]))
	if uuid := recorded(traceString(row["uuid"])); uuid != "" && uuid == recorded(traceString(row["usage_boundary_uuid"])) {
		role = ""
	}
	var out []evidence
	if role != "tool" {
		out = p.finish(counts, err != nil)
	}
	p.last = end
	switch {
	case err != nil:
		counts.bad++
	case role == "assistant":
		p.turn, err = projectAssistant(row)
		if err != nil {
			counts.bad++
		} else if len(p.turn.calls) == 0 && p.turn.ambiguous == 0 {
			out = append(out, p.finish(counts, false)...)
		}
	case role == "tool":
		if p.turn == nil {
			counts.unmatched++
		} else if err := p.turn.add(row); err != nil {
			return nil, err
		}
	case role == "user":
		out = append(out, projectUser(row, counts)...)
	}
	if p.turn == nil {
		p.ready = end
	}
	return out, nil
}

func validTraceObject(data []byte) bool {
	return storage.ReadObject(data) != nil
}
