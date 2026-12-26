package app

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

type diffFaultStore struct {
	*coverageRecoveryStore
	cancel context.CancelFunc
}

type diffFaultLog struct {
	storage.MessageLog
	store diffFaultStore
}

func (s diffFaultStore) OpenLog(id string) (storage.MessageLog, error) {
	log, err := s.coverageRecoveryStore.OpenLog(id)
	if err != nil || id != s.id {
		return log, err
	}
	return diffFaultLog{log, s}, nil
}

func (l diffFaultLog) AppendBatch(records []json.RawMessage) (storage.WriteResult, error) {
	var event struct {
		Type string `json:"type"`
		ID   string `json:"tool_call_id"`
		Line int    `json:"old_start_line"`
	}
	isDiff := len(records) == 1 && json.Unmarshal(records[0], &event) == nil && event.Type == "diff_content"
	if isDiff && event.ID == "write-cancel" {
		l.store.cancel()
		return storage.NotCommitted, context.Canceled
	}
	if isDiff && l.store.id == "edit-interrupt" && event.Line == 6 {
		// The first rejection has already reached Edit. Cancel before settling the second diff.
		l.store.cancel()
		switch event.ID {
		case "earlier":
			return storage.NotCommitted, context.Canceled
		case "uncertain":
			return storage.Indeterminate, context.Canceled
		}
	}
	if isDiff && (event.ID == "edit-many" || l.store.id == "edit-interrupt") && (event.Line == 1 || event.Line == 6) {
		return storage.NotCommitted, fmt.Errorf("refused line %d", event.Line)
	}
	// Leave an unconfirmed physical tail until the next real append.
	l.store.mu.Lock()
	l.store.fault = isDiff && event.ID == "write-one"
	l.store.mu.Unlock()
	return l.MessageLog.AppendBatch(records)
}

func startDiffGateway(t *testing.T, id string, calls []conversation.Block) (coverageGateway, coverageSocket, string) {
	t.Helper()
	logFile, err := os.CreateTemp(t.TempDir(), "log")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = logFile.Close() })
	h := startCoverageGateway(t, "http://localhost", provider.OpenAI, func(ctx context.Context, deps Dependencies) Services {
		ctx, cancel := context.WithCancel(ctx)
		t.Cleanup(cancel)
		deps.Logger = slog.New(slog.NewJSONHandler(logFile, nil))
		deps.Generate = func(_ context.Context, _ string, call provider.Call, _ func(provider.Frame)) (provider.Result, error) {
			if call.Messages[len(call.Messages)-1].Role == conversation.RoleUser {
				return provider.Result{Final: true, Blocks: calls}, nil
			}
			return provider.Result{Final: true, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "done"}}}, nil
		}
		return coverageSessionServices(func(d Dependencies, opts *session.Options) {
			opts.File = diffFaultStore{&coverageRecoveryStore{FileStore: d.Storage, id: id,
				path: filepath.Join(d.SessionsPath, id, "history.jsonl"), cut: -1}, cancel}
		})(ctx, deps)
	})
	h.create(t, id, coverageFields{"tools": []string{"Edit", "Write"}, "yolo": true})
	ws := h.socket(t, "diff-reader")
	h.subscribe(t, ws, id)
	ws.send(t, coverageMessage(id, "request", "run tools"))
	return h, ws, logFile.Name()
}

func TestToolDiffCancellation(t *testing.T) {
	path := filepath.Join(t.TempDir(), "cancel")
	_, ws, logs := startDiffGateway(t, "diff-cancel", []conversation.Block{{
		Type: conversation.BlockToolUse, ID: "write-cancel", Name: "Write",
		Input: coverageJSON(t, coverageFields{"path": path, "content": "saved"}),
	}})
	result := ws.expect(t, "tool_call_result", "notice", "diff_content", "error")
	if result["tool_success"] != true || result["tool_call_id"] != "write-cancel" {
		t.Fatalf("cancellation changed tool success: %v", result)
	}
	ws.expect(t, "tool_result_turn", "notice", "diff_content", "error")
	if got, err := os.ReadFile(path); err != nil || string(got) != "saved" {
		t.Fatalf("missing completed write: %q, %v", got, err)
	}
	if data, err := os.ReadFile(logs); err != nil || bytes.Contains(data, []byte("publish tool diff")) {
		t.Fatalf("unexpected cancellation logs: %s, %v", data, err)
	}
}

func diffEdit(t *testing.T, path, call string, count int) (conversation.Block, string) {
	t.Helper()
	before := strings.Repeat("private-old\n"+strings.Repeat(".\n", 7), count)
	if err := os.WriteFile(path, []byte(before), 0o600); err != nil {
		t.Fatal(err)
	}
	return conversation.Block{Type: conversation.BlockToolUse, ID: call, Name: "Edit", Input: coverageJSON(t, coverageFields{
		"path": path, "old_string": "private-old", "new_string": "private-old+", "replace_all": true,
	})}, strings.ReplaceAll(before, "private-old", "private-old+")
}

func TestToolDiffFailureBeforeCancellation(t *testing.T) {
	const id = "edit-interrupt"
	for _, tc := range []struct {
		name, call, label, outcome, secondError string
	}{
		{"earlier rejection", "earlier", "earlier", "保存失败", ""},
		{"unknown despite cancellation", "uncertain", "uncertain", "的保存结果未知", session.ErrUncertainHistory.Error()},
		{"path", "../outside", "#1", "保存失败", "refused line 6"},
		{"control", "bad\nID", "#1", "保存失败", "refused line 6"},
		{"long", strings.Repeat("a", 1000), "#1", "保存失败", "refused line 6"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "edit")
			call, edited := diffEdit(t, path, tc.call, 2)
			_, ws, logs := startDiffGateway(t, id, []conversation.Block{call})
			if event := ws.expect(t, "tool_call", "notice", "diff_content", "error"); event["tool_call_id"] != tc.call {
				t.Fatalf("changed tool call ID: %v", event)
			}
			warning := ws.expect(t, "notice", "tool_call_result", "tool_result_turn", "diff_content", "error")
			if warning["level"] != "warning" || warning["message"] != "Edit ("+tc.label+") 文件已写入，但变更记录"+tc.outcome+"。" {
				t.Errorf("unsafe or misattributed warning: %v", warning)
			}
			result := ws.expect(t, "tool_call_result", "notice", "tool_result_turn", "diff_content", "error")
			if result["tool_success"] != true || result["tool_call_id"] != tc.call {
				t.Fatalf("missing successful Edit: %v", result)
			}
			ws.expect(t, "tool_result_turn", "notice", "diff_content", "error")
			if got, err := os.ReadFile(path); err != nil || string(got) != edited {
				t.Errorf("unexpected file after cancellation: %q, %v", got, err)
			}
			want := []string{"refused line 1"}
			if tc.secondError != "" {
				want = append(want, tc.secondError)
			}
			if failures := readDiffLogs(t, logs, id); len(failures) != 1 || !slices.EqualFunc(failures[tc.call], want, strings.Contains) {
				t.Errorf("lost settled errors: %q", failures[tc.call])
			}
		})
	}
}

func TestToolDiffPublicationFailures(t *testing.T) {
	const id = "diff-recovery"
	dir := t.TempDir()
	edit, write := filepath.Join(dir, "edit"), filepath.Join(dir, "write")
	editCall, edited := diffEdit(t, edit, "edit-many", 4)
	calls := []conversation.Block{
		editCall,
		{Type: conversation.BlockToolUse, ID: "write-one", Name: "Write", Input: coverageJSON(t, coverageFields{
			"path": write, "content": "private-new",
		})},
	}
	h, ws, logs := startDiffGateway(t, id, calls)
	live := readDiffResults(t, ws, id)
	h.unsubscribe(t, ws, id)
	if h.post(t, "release", coverageFields{"session_id": id})["released"] != true {
		t.Fatal("session did not release")
	}
	h.post(t, "resume", coverageFields{"session_id": id})
	cold := h.subscribe(t, ws, id)
	for kind, events := range map[string][]any{"live": live, "cold": cold["events"].([]any)} {
		var lines []int
		for _, raw := range events {
			event := raw.(coverageFields)
			if event["type"] != "diff_content" || event["tool_call_id"] != "edit-many" {
				t.Fatalf("unexpected %s event: %v", kind, event)
			}
			lines = append(lines, int(event["old_start_line"].(float64)))
		}
		if !slices.Equal(lines, []int{14, 22}) {
			t.Errorf("%s diff lines: %v", kind, lines)
		}
	}
	messages := cold["messages"].([]any)
	if len(messages) != 5 || messages[4].(coverageFields)["content"] != "done" {
		t.Fatalf("cold messages: %v", messages)
	}
	for i, call := range calls {
		if result := messages[2+i].(coverageFields); result["tool_call_id"] != call.ID || result["tool_success"] != true {
			t.Errorf("cold tool result: %v", result)
		}
	}
	for path, want := range map[string]string{edit: edited, write: "private-new"} {
		if got, err := os.ReadFile(path); err != nil || string(got) != want {
			t.Errorf("file %s changed incorrectly: %q, %v", path, got, err)
		}
	}
	failures := readDiffLogs(t, logs, id)
	if len(failures) != 2 || !slices.EqualFunc(failures["edit-many"], []string{"refused line 1", "refused line 6"}, strings.HasSuffix) ||
		len(failures["write-one"]) != 1 || !strings.Contains(failures["write-one"][0], storage.ErrRecoveryRequired.Error()) {
		t.Errorf("diff failures: %q", failures)
	}
}

func readDiffResults(t *testing.T, ws coverageSocket, id string) []any {
	t.Helper()
	var live []any
	var rejected, unknown int
	var results []string
read:
	for {
		event := ws.read(t)
		switch event["type"] {
		case "notice":
			message := event["message"].(string)
			if event["level"] != "warning" || event["session_id"] != id || event["request_id"] != "request" ||
				!strings.Contains(message, "文件已写入") || !strings.Contains(message, "变更记录") || strings.Contains(message, "private-") {
				t.Errorf("unexpected warning: %v", event)
			}
			switch {
			case strings.Contains(message, "保存失败") && strings.Contains(message, "Edit (edit-many)"):
				rejected++
			case strings.Contains(message, "未知") && strings.Contains(message, "Write (write-one)"):
				unknown++
			default:
				t.Errorf("missing call attribution or failure outcome: %s", message)
			}
		case "diff_content":
			live = append(live, event)
		case "tool_call_result":
			call := event["tool_call_id"].(string)
			if event["tool_success"] != true || (call == "write-one" && !strings.Contains(event["tool_result"].(string), "(created)")) {
				t.Fatalf("tool failed or repeated: %v", event)
			}
			if (call == "edit-many" && (rejected != 1 || len(live) != 2)) || (call == "write-one" && unknown != 1) {
				t.Errorf("%s result before expected warnings and confirmed diffs", call)
			}
			results = append(results, call)
		case "error", "interrupted":
			t.Fatalf("unexpected turn failure: %v", event)
		case "done":
			break read
		}
	}
	if rejected != 1 || unknown != 1 {
		t.Errorf("want one warning per call, got %d definite and %d uncertain", rejected, unknown)
	}
	slices.Sort(results)
	if !slices.Equal(results, []string{"edit-many", "write-one"}) {
		t.Fatalf("live tool results: %v", results)
	}
	return live
}

func readDiffLogs(t *testing.T, path, id string) map[string][]string {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil || len(data) == 0 || bytes.Contains(data, []byte("private-")) {
		t.Fatalf("missing or unsafe tool diff logs, bytes=%d, err=%v", len(data), err)
	}
	failures := make(map[string][]string)
	for _, row := range coverageRows(t, data) {
		if row["msg"] == "publish tool diff" {
			if row["session_id"] != id || row["level"] != "ERROR" {
				t.Errorf("unattributed diff failure: %v", row)
			}
			call := row["tool_call_id"].(string)
			failures[call] = append(failures[call], row["error"].(string))
		}
	}
	return failures
}
