package app

import (
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

const (
	v010Tools   = "v010-tools"
	v010Long    = "v010-long"
	v010Archive = "v010-archive"
	v010Draft   = "d1160af9-87d9-515d-afb0-e51daeaf7d68"
	v010Image   = "431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460"
	v010Summary = "[Compact] 已归纳前255轮"
)

func readV010(t *testing.T, path string) []byte {
	t.Helper()
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	return b
}

// SHA256SUMS covers original bytes. Only the two databases and the long live
// history have an extra gzip layer for distribution. The archive stays compressed.
func restoreV010(t *testing.T, home string) {
	t.Helper()
	const fixture = "testdata/v010"
	core := filepath.Join(home, "core")
	for line := range strings.Lines(string(readV010(t, fixture+"/SHA256SUMS"))) {
		hash, name, ok := strings.Cut(strings.TrimSpace(line), "  ")
		if !ok || !filepath.IsLocal(name) {
			t.Fatalf("invalid manifest entry %q", line)
		}
		source := filepath.Join(fixture, "core", name)
		packed := name == "./wing.db" || name == "./memory/memory.db" || name == "./sessions/v010-long/history.jsonl"
		if packed {
			source += ".gz"
		}
		b := readV010(t, source)
		if packed {
			r, err := gzip.NewReader(bytes.NewReader(b))
			if err != nil {
				t.Fatal(err)
			}
			b, err = io.ReadAll(r)
			if err != nil {
				t.Fatal(err)
			}
			if err := r.Close(); err != nil {
				t.Fatal(err)
			}
		}
		if fmt.Sprintf("%x", sha256.Sum256(b)) != hash {
			t.Fatalf("changed v0.10.0 fixture %s", name)
		}
		dest := filepath.Join(core, name)
		if err := os.MkdirAll(filepath.Dir(dest), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(dest, b, 0600); err != nil {
			t.Fatal(err)
		}
	}
}

func v010Home(t *testing.T, upstream string) string {
	t.Helper()
	home := t.TempDir()
	restoreV010(t, home)
	core := filepath.Join(home, "core")
	config := filepath.Join(core, "config.yaml")
	yaml := bytes.Replace(readV010(t, config), []byte("http://127.0.0.1:1"), []byte(upstream), 1)
	if err := os.WriteFile(config, yaml, 0600); err != nil {
		t.Fatal(err)
	}
	return home
}

func startV010(t *testing.T, home string) coverageGateway {
	t.Helper()
	t.Setenv("HOME", home)
	t.Setenv("WING_HOME", home)
	a, err := New(t.Context(), Options{WingHome: home, LogOutput: io.Discard})
	if err != nil {
		t.Fatal(err)
	}
	h := coverageGateway{
		app: a, base: serveForTest(t, a), sessions: filepath.Join(home, "core", "sessions"),
		client: &http.Client{Timeout: 15 * time.Second},
	}
	if health := h.json(t, "GET", "/api/health", nil, "", 200); health["setup_mode"] == true {
		t.Fatalf("old configuration rejected: %v", health)
	}
	return h
}

func replayV010(t *testing.T, h coverageGateway, id string, n int) []conversation.ReplayMessage {
	t.Helper()
	data := h.request(t, "GET", "/api/session/get?session_id="+id, nil, "", "", 200)
	var snap struct {
		Messages []conversation.ReplayMessage `json:"messages"`
	}
	if err := json.Unmarshal(data, &snap); err != nil || len(snap.Messages) != n {
		t.Fatalf("%s replay: %d messages, want %d, %v", id, len(snap.Messages), n, err)
	}
	return snap.Messages
}

func checkToolsV010(t *testing.T, h coverageGateway, id string, n int) []conversation.ReplayMessage {
	t.Helper()
	m := replayV010(t, h, id, n)
	if m[0].Content != "查看样本" || len(m[0].Media) != 1 || m[0].Media[0].ID != v010Image ||
		m[1].Reasoning != "检查文件" || len(m[1].ToolCalls) != 1 || m[1].ToolCalls[0].ID != "read-01" || m[1].ToolCalls[0].Name != "Read" ||
		m[2].ToolCallID != "read-01" || m[2].ToolSuccess == nil || !*m[2].ToolSuccess ||
		m[2].Content != "v010 file\n" || m[3].Content != "读取完成" {
		t.Fatalf("lost tool chain in %s: %+v", id, m[:4])
	}
	var args struct {
		Extra []json.RawMessage `json:"extra"`
	}
	if err := json.Unmarshal(m[1].ToolCalls[0].Arguments, &args); err != nil {
		t.Fatal(err)
	}
	var text string
	var decimal float64
	if len(args.Extra) != 6 || string(args.Extra[0]) != "9007199254740993" ||
		json.Unmarshal(args.Extra[1], &decimal) != nil || decimal != 1.25e-7 ||
		string(args.Extra[2]) != "null" || string(args.Extra[3]) != "null" || string(args.Extra[4]) != "null" ||
		json.Unmarshal(args.Extra[5], &text) != nil || text != "<&>" {
		t.Fatalf("changed arguments: %s", m[1].ToolCalls[0].Arguments)
	}
	image := h.request(t, "GET", "/api/session/media?session_id="+id+"&media_id="+v010Image, nil, "", "", 200)
	if fmt.Sprintf("%x", sha256.Sum256(image)) != v010Image {
		t.Fatalf("lost image in %s", id)
	}
	return m
}

func checkUsageV010(t *testing.T, h coverageGateway, added float64) {
	t.Helper()
	get := func(path string) coverageFields { return h.json(t, "GET", "/api/"+path, nil, "", 200) }
	info := get("session/info?session_id=" + v010Tools)
	if info["session_name"] != "图片与工具" || info["model_id"] != "sample" || info["yolo"] != false ||
		info["tag_meta"].(coverageFields)["favorite"].(coverageFields)["added_at"] != "2026-12-01T10:20:30.123456" {
		t.Fatal(info)
	}
	usage := get("usage?session_id=" + v010Tools + "&since=all&group_by=session&until=9999-12-31")
	for _, row := range []any{info["usage"], usage["totals"]} {
		u := row.(coverageFields)
		if u["user_messages"] != 2+added || u["llm_calls"] != 3+added || u["tool_calls"] != 1.0 ||
			u["prompt_tokens"] != 963+added*1000 || u["completion_tokens"] != 39+added*5 ||
			u["cached_tokens"] != 768.0 || u["tool_time_ms"] != 3.0 {
			t.Errorf("usage: %v", u)
		}
	}
	calls := get("session/cache?session_id=" + v010Tools)["calls"].([]any)
	if len(calls) != 1+int(added) || calls[len(calls)-1].(coverageFields)["cached"] != 256.0 ||
		calls[len(calls)-1].(coverageFields)["prompt"] != 321.0 {
		t.Fatalf("cache ledger: %v", calls)
	}
}

func checkWakeV010(t *testing.T, h coverageGateway, state string) {
	t.Helper()
	wakes := h.json(t, "GET", "/api/wake/list?all=true", nil, "", 200)["wakes"].([]any)
	if len(wakes) != 1 {
		t.Fatalf("wake count: %v", wakes)
	}
	wake := wakes[0].(coverageFields)
	if wake["state"] != state || wake["prompt"] != "通知样本" || wake["on_events"] != "done,ask" ||
		wake["source_session_id"] != "v010-ask" || wake["target_session_id"] != v010Tools {
		t.Fatalf("wake: %v", wakes)
	}
}

func checkMemoryV010(t *testing.T, h coverageGateway, content string, violetHits int) {
	t.Helper()
	get := func(path string) coverageFields { return h.json(t, "GET", "/api/"+path, nil, "", 200) }
	if note := get("memory/1"); note["session_id"] != v010Tools || note["content"] != content || note["source"] != "explicit" {
		t.Fatal(note)
	}
	if dream := get("memory/2"); dream["source"] != "dream" || dream["content"] != "dream violet" {
		t.Fatal(dream)
	}
	if trace := get("memory/3"); trace["source"] != "trace" || trace["content"] != "查看样本" {
		t.Fatal(trace)
	}
	hits := h.json(t, "POST", "/api/memory/search", coverageFields{"text": "violet"}, "", 200)["items"].([]any)
	if len(hits) != violetHits {
		t.Fatalf("memory search: %v", hits)
	}
}

func continueV010(t *testing.T, home string, requests <-chan coverageFields) string {
	t.Helper()
	h := startV010(t, home)
	h.post(t, "resume", coverageFields{"session_id": v010Tools})
	before := h.history(t, v010Tools)
	original := checkToolsV010(t, h, v010Tools, 6)
	if original[3].TurnResult == nil || original[3].TurnResult.DurationMS != 97 || *original[4].UUID != v010Draft {
		t.Fatal(original)
	}
	checkUsageV010(t, h, 0)
	checkWakeV010(t, h, "active")
	checkMemoryV010(t, h, "persisted violet 样本", 2)
	fork := h.post(t, "fork", coverageFields{"source_session_id": v010Tools, "target_uuid": v010Draft})
	child := fork["session_id"].(string)
	forked := checkToolsV010(t, h, child, 4)
	if fork["draft"] != "下一轮草稿" || *forked[0].UUID == *original[0].UUID {
		t.Fatal(fork)
	}
	rewind := h.post(t, "rewind", coverageFields{"session_id": v010Tools, "target_uuid": v010Draft})
	if rewind["draft"] != fork["draft"] {
		t.Fatal(rewind)
	}
	ws := h.socket(t, "upgrade")
	h.subscribe(t, ws, v010Tools)
	h.post(t, "send", coverageMessage(v010Tools, "resume", "继续"))
	req := coverageReceive(t, requests)
	ws.expect(t, "done", "error")
	h.unsubscribe(t, ws, v010Tools)
	image := readV010(t, filepath.Join(h.sessions, v010Tools, "media", v010Image))
	payload := string(coverageJSON(t, req["messages"]))
	for _, want := range []string{
		"Check the sample.", "保留原文", base64.StdEncoding.EncodeToString(image),
		"9007199254740993", "read-01", "v010 file", "继续",
	} {
		if !strings.Contains(payload, want) {
			t.Fatalf("missing %s in %s", want, payload)
		}
	}
	if strings.Contains(payload, "原始结尾") || !bytes.HasPrefix(h.history(t, v010Tools), before) {
		t.Fatal("rewind lost physical history or exposed discarded branch")
	}
	h.json(t, "PATCH", "/api/memory/1", coverageFields{"content": "revised indigo"}, "", 200)
	if got := h.json(t, "POST", "/api/wake/cancel", coverageFields{"id": 1}, "", 200); got["canceled"] != true {
		t.Fatal(got)
	}
	h.post(t, "resume", coverageFields{"session_id": "v010-ask"})
	sync := h.subscribe(t, ws, "v010-ask")
	if len(sync["events"].([]any)) != 0 || len(sync["pending_user_messages"].([]any)) != 0 {
		t.Fatalf("replayed a dead waiter: %v", sync)
	}
	late := coverageMessage("v010-ask", "late", "stale answer")
	late["tool_call_id"] = "ask-01"
	h.json(t, "POST", "/api/session/send", late, "", 400)
	h.unsubscribe(t, ws, "v010-ask")
	archived := h.json(t, "GET", "/api/session/archive", nil, "", 200)["sessions"].([]any)
	if len(archived) != 1 || archived[0].(coverageFields)["name"] != "旧分支" {
		t.Fatal(archived)
	}
	h.post(t, "archive", coverageFields{"session_id": v010Archive, "archived": false})
	h.post(t, "resume", coverageFields{"session_id": v010Archive})
	if m := checkToolsV010(t, h, v010Archive, 6); m[5].Content != "归档终点" {
		t.Fatal(m[5])
	}
	h.post(t, "resume", coverageFields{"session_id": v010Long})
	long := replayV010(t, h, v010Long, 512)
	for i := range 256 {
		if long[i*2].Content != fmt.Sprintf("Q%03d ", i)+strings.Repeat("上下文 ", 420) ||
			long[i*2+1].Content != fmt.Sprintf("A%03d", i) {
			t.Fatalf("changed old turn %d", i)
		}
	}
	h.subscribe(t, ws, v010Long)
	h.post(t, "send", coverageMessage(v010Long, "compact", "压缩后继续"))
	msgs := coverageReceive(t, requests)["messages"]
	ws.expect(t, "done", "error")
	raw := string(coverageJSON(t, msgs))
	if !strings.Contains(raw, v010Summary) || strings.Contains(raw, "Q254") || !strings.Contains(raw, "A255") {
		t.Fatalf("bad compacted prompt: %.300s", raw)
	}
	h.unsubscribe(t, ws, v010Long)
	if err := ws.conn.Close(); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()
	if err := h.app.Shutdown(ctx); err != nil {
		t.Fatal(err)
	}
	return child
}

func TestUpgradeV010(t *testing.T) {
	requests := make(chan coverageFields, 4)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req coverageFields
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Error(err)
			return
		}
		select {
		case requests <- req:
		default:
			t.Error("unexpected provider request")
		}
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"reply"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":5}}`+"\n\ndata: [DONE]\n\n")
	}))
	defer upstream.Close()
	home := v010Home(t, upstream.URL)
	config := filepath.Join(home, "core", "config.yaml")
	yaml := readV010(t, config)
	backup := t.TempDir()
	if err := os.CopyFS(backup, os.DirFS(home)); err != nil {
		t.Fatal(err)
	}
	child := continueV010(t, home, requests)
	t.Run("restart", func(t *testing.T) {
		h := startV010(t, home)
		for _, id := range []string{v010Tools, child, v010Archive, v010Long} {
			h.post(t, "resume", coverageFields{"session_id": id})
		}
		if m := checkToolsV010(t, h, v010Tools, 6); m[4].Content != "继续" || m[5].Content != "reply" {
			t.Fatal(m[4:])
		}
		checkToolsV010(t, h, child, 4)
		checkToolsV010(t, h, v010Archive, 6)
		checkUsageV010(t, h, 1)
		checkWakeV010(t, h, "canceled")
		checkMemoryV010(t, h, "revised indigo", 1)
		m := replayV010(t, h, v010Long, 5)
		if *m[0].UUID != "45763f92-ca00-5885-b540-0a622da824d5" || m[0].Content != v010Summary ||
			m[2].Content != "A255" || m[3].Content != "压缩后继续" || m[4].Content != "reply" {
			t.Fatal(m)
		}
		if _, err := os.Stat(filepath.Join(h.sessions, v010Long, "pending_compact.json")); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("pending summary survived: %v", err)
		}
		before := readV010(t, filepath.Join(backup, "core", "sessions", v010Long, "history.jsonl"))
		data := h.history(t, v010Long)
		if bytes.Count(data, []byte(v010Summary)) != 1 || !bytes.HasPrefix(data, before) {
			t.Fatal("lost or duplicated compacted history")
		}
		branches := h.json(t, "GET", "/api/session/branches?session_id="+v010Long, nil, "", 200)["targets"].([]any)
		if len(branches) != 4 {
			t.Fatalf("unexpected active targets: %d", len(branches))
		}
		for i, uuid := range []string{*m[0].UUID, *m[1].UUID, *m[3].UUID, "current"} {
			if branches[i].(coverageFields)["uuid"] != uuid {
				t.Fatalf("target %d: got %v, want %s", i, branches[i], uuid)
			}
		}
		archived := h.json(t, "GET", "/api/session/archive", nil, "", 200)["sessions"].([]any)
		if len(archived) != 0 {
			t.Fatalf("stale archive index: %v", archived)
		}
		if string(readV010(t, filepath.Join(h.sessions, v010Tools, "files", "sample.txt"))) != "v010 file\n" {
			t.Fatal("lost uploaded file")
		}
		if !bytes.Equal(readV010(t, config), yaml) {
			t.Fatal("startup rewrote user YAML")
		}
	})
	t.Run("restore_cold_backup", func(t *testing.T) {
		restored := t.TempDir()
		if err := os.CopyFS(restored, os.DirFS(backup)); err != nil {
			t.Fatal(err)
		}
		h := startV010(t, restored)
		h.post(t, "resume", coverageFields{"session_id": v010Tools})
		if m := checkToolsV010(t, h, v010Tools, 6); m[5].Content != "原始结尾" {
			t.Fatal(m[5])
		}
		checkUsageV010(t, h, 0)
		checkWakeV010(t, h, "active")
		checkMemoryV010(t, h, "persisted violet 样本", 2)
	})
}

// Kill the actual lock owner after both SQLite commits and input persistence,
// while the provider still owes a response. No graceful shutdown runs in it.
func TestUpgradeV010Interrupted(t *testing.T) {
	const marker = "WING_TEST_V010_WRITER"
	if os.Getenv(marker) == "1" {
		home := os.Getenv("WING_HOME")
		if home == "" || !sameDirectory(".", home) || os.Getenv("HOME") != home {
			t.Fatal("missing isolated writer home")
		}
		h := startV010(t, home)
		h.json(t, "PATCH", "/api/memory/1", coverageFields{"content": "before kill"}, "", 200)
		h.json(t, "POST", "/api/wake/cancel", coverageFields{"id": 1}, "", 200)
		h.post(t, "resume", coverageFields{"session_id": v010Tools})
		ws := h.socket(t, "interrupted")
		h.subscribe(t, ws, v010Tools)
		h.post(t, "send", coverageMessage(v010Tools, "in-flight", "待回复"))
		ws.expect(t, "done", "error")
		t.Fatal("writer was not interrupted")
	}
	entered := make(chan struct{}, 1)
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if _, err := io.Copy(io.Discard, r.Body); err != nil {
			t.Error(err)
			return
		}
		select {
		case entered <- struct{}{}:
		case <-r.Context().Done():
			return
		}
		<-r.Context().Done()
	}))
	defer upstream.Close()
	defer upstream.CloseClientConnections()
	home := v010Home(t, upstream.URL)
	binary, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(t.Context(), binary, "-test.run=^TestUpgradeV010Interrupted$")
	cmd.Dir = home
	cmd.Env = []string{marker + "=1", "HOME=" + home, "WING_HOME=" + home, "GOMAXPROCS=2"}
	cmd.Stdout, cmd.Stderr = os.Stdout, os.Stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() {
		if cmd.ProcessState == nil {
			_ = cmd.Process.Kill()
			_ = cmd.Wait()
		}
	}()
	coverageReceive(t, entered)
	if second, err := New(t.Context(), Options{WingHome: home, LogOutput: io.Discard}); !errors.Is(err, ErrInstanceLocked) {
		if second != nil {
			_ = second.Shutdown(t.Context())
		}
		t.Fatalf("second writer was not locked out: %v", err)
	}
	if err := cmd.Process.Kill(); err != nil {
		t.Fatal(err)
	}
	if err := cmd.Wait(); err == nil || cmd.ProcessState == nil || cmd.ProcessState.ExitCode() != -1 {
		t.Fatalf("unexpected child exit: %v", err)
	}
	h := startV010(t, home)
	h.post(t, "resume", coverageFields{"session_id": v010Tools})
	if m := checkToolsV010(t, h, v010Tools, 7); m[5].Content != "原始结尾" || m[6].Content != "待回复" {
		t.Fatal(m[5:])
	}
	checkMemoryV010(t, h, "before kill", 1)
	checkWakeV010(t, h, "canceled")
}
