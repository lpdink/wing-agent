package app

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

func TestUnavailableSessionListRecoversTaggedColdRows(t *testing.T) {
	h := startCoverageGateway(t, "http://127.0.0.1:1", provider.OpenAI, nil)
	const id = "cold-child"
	target := coverageFields{"session_id": id}
	parent := h.create(t, "parent", coverageFields{})
	h.post(t, "create", coverageFields{"session_id": "unrelated", "tags": []string{"review", "ready"}})
	h.post(t, "create", coverageFields{"session_id": id, "parent_session_id": parent, "tags": []string{"old"}})
	if got := h.post(t, "release", target); got["released"] != true {
		t.Fatal(got)
	}
	h.json(t, "POST", "/api/session/tag", coverageFields{"session_id": id, "add": []string{"review", "bad tag"}, "remove": []string{"old"}}, "", 400)
	if got := h.post(t, "tag", target); !reflect.DeepEqual(got["tags"], []any{"old"}) {
		t.Fatalf("invalid mutation leaked: %v", got)
	}
	tagged := h.post(t, "tag", coverageFields{"session_id": id, "add": []string{"review", "ready"}, "remove": []string{"old"}})
	if !reflect.DeepEqual(tagged["tags"], []any{"review", "ready"}) {
		t.Fatalf("tagged row: %v", tagged)
	}
	list := func(filter string, code int) coverageFields {
		t.Helper()
		return h.json(t, "GET", "/api/session/list?"+filter, nil, "", code)
	}
	const filter = "status=idle,inactive&parent=parent&tag=review,ready"
	if problem := list(filter+"&parent=other", 400); !strings.Contains(problem["detail"].(string), "parent") {
		t.Fatal(problem)
	}
	if problem := list("status=idle,unknown", 400); !strings.Contains(problem["detail"].(string), "unknown") {
		t.Fatal(problem)
	}
	path := filepath.Join(h.sessions, id, "metadata.json")
	if err := os.Rename(path, path+".saved"); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(path, 0o700); err != nil {
		t.Fatal(err)
	}
	if problem := list(filter, 503); !strings.Contains(problem["detail"].(string), "temporarily unavailable") {
		t.Fatalf("unreadable row: %v", problem)
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(path+".saved", path); err != nil {
		t.Fatal(err)
	}
	rows := list(filter, 200)["sessions"].([]any)
	if len(rows) != 1 {
		t.Fatalf("after repair: %v", rows)
	}
	row := rows[0].(coverageFields)
	if row["id"] != id || row["status"] != "inactive" || !reflect.DeepEqual(row["tag_meta"], tagged["tag_meta"]) {
		t.Fatalf("cold listing: %v", row)
	}
	if got := h.post(t, "archive", target); got["changed"] != true {
		t.Fatal(got)
	}
	if got := list(filter, 200)["sessions"].([]any); len(got) != 0 {
		t.Fatalf("archived row still listed: %v", got)
	}
	archived := h.json(t, "GET", "/api/session/archive", nil, "", 200)["sessions"].([]any)
	if len(archived) != 1 || !reflect.DeepEqual(archived[0].(coverageFields)["tags"], tagged["tags"]) {
		t.Fatalf("archive: %v", archived)
	}
	if got := h.json(t, "GET", "/api/session/branches?session_id="+id, nil, "", 404); got["error"] != "session_archived" {
		t.Fatal(got)
	}
	h.post(t, "archive", coverageFields{"session_id": id, "archived": false})
	h.post(t, "resume", target)
	info := h.json(t, "GET", "/api/session/info?session_id="+id, nil, "", 200)
	if info["parent_session_id"] != parent || !reflect.DeepEqual(info["tag_meta"], tagged["tag_meta"]) {
		t.Fatalf("restored binding: %v", info)
	}
}

func TestManualCompactionCanRetryAfterCanceledGeneration(t *testing.T) {
	var attempts atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var request struct {
			Stream bool `json:"stream"`
		}
		if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
			t.Error(err)
			return
		}
		if request.Stream {
			w.Header().Set("Content-Type", "text/event-stream")
			fmt.Fprint(w, `data: {"choices":[{"delta":{"content":"seed answer"},"finish_reason":"stop"}]}`+"\n\ndata: [DONE]\n\n")
			return
		}
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprint(w, `{"choices":[{"message":{"role":"assistant","content":"<summary>retained facts</summary>"},"finish_reason":"stop"}],"usage":{"prompt_tokens":45,"completion_tokens":7}}`)
	}))
	t.Cleanup(upstream.Close)
	h := startCoverageGateway(t, upstream.URL, provider.OpenAI, func(ctx context.Context, deps Dependencies) Services {
		generate := deps.Generate
		deps.Generate = func(ctx context.Context, name string, call provider.Call, emit func(provider.Frame)) (provider.Result, error) {
			if !call.Stream && attempts.Add(1) == 1 {
				return provider.Result{}, context.Canceled
			}
			return generate(ctx, name, call, emit)
		}
		return newServices(ctx, deps)
	})
	id := h.create(t, "summary-retry", coverageFields{})
	watch := h.socket(t, "compaction-reader")
	h.subscribe(t, watch, id)
	h.post(t, "send", coverageMessage(id, "setup", "remember these facts"))
	watch.expect(t, "done", "error")
	before := h.history(t, id)
	target := coverageFields{"session_id": id, "instruction": "preserve the facts"}
	if got := h.json(t, "POST", "/api/session/compact", target, "", 409); got["error"] != "conflict" || got["detail"] != "compaction interrupted" {
		t.Fatalf("canceled: %v", got)
	}
	if !bytes.Equal(before, h.history(t, id)) {
		t.Fatal("canceled summary changed the history")
	}
	if got := h.post(t, "compact", target); got["original_tokens"] != float64(45) || got["compressed_tokens"] != float64(7) {
		t.Fatalf("successful retry: %v", got)
	}
	watch.expect(t, "compact_done", "error")
	if history := h.history(t, id); !bytes.HasPrefix(history, before) || bytes.Count(history, []byte("retained facts")) != 1 {
		t.Fatalf("unexpected committed history: %s", history)
	}
	scrape := string(h.request(t, "GET", "/metrics", nil, "", "", 200))
	for _, sample := range []string{
		`wing_compaction_started_total{mode="manual"} 2`,
		`wing_compactions_total{mode="manual",outcome="applied"} 1`,
		`wing_compaction_tokens_total{mode="manual",kind="prompt"} 45`,
	} {
		if !strings.Contains(scrape, sample+"\n") {
			t.Errorf("missing %s", sample)
		}
	}
}

func TestArchiveRecoveryMetricAcrossPreflightPaths(t *testing.T) {
	upstream, _ := coverageProvider(t, provider.OpenAI, false)
	h := startCoverageGateway(t, upstream, provider.OpenAI, nil)
	const appendIntent, bindingIntent = ".wing-history-append", ".wing-binding-intent"
	count := func(t *testing.T) int {
		t.Helper()
		const prefix = `wing_errors_total{component="store",kind="write_uncertain"} `
		for line := range strings.SplitSeq(string(h.request(t, "GET", "/metrics", nil, "", "", 200)), "\n") {
			if raw, ok := strings.CutPrefix(line, prefix); ok {
				n, err := strconv.Atoi(raw)
				if err != nil {
					t.Fatal(err)
				}
				return n
			}
		}
		return 0
	}
	for _, tc := range []struct {
		name, intent, damage string
	}{
		{"append", appendIntent, "json"}, {"binding", bindingIntent, "json"},
		{"binding-dir", bindingIntent, "directory"},
		{"io", bindingIntent, "unreadable"}, {"io-append", appendIntent, "unreadable"},
	} {
		for _, named := range []bool{false, true} {
			id := tc.name
			if named {
				id += "-named"
			}
			t.Run(id, func(t *testing.T) {
				body := coverageFields{"session_id": id}
				status := 500
				if named {
					body["title"] = "title"
					status = 409
				}
				h.post(t, "create", body)
				dir := filepath.Join(h.sessions, id)
				if err := os.WriteFile(filepath.Join(dir, "history.jsonl"), []byte(`{"role":"user","content":"seed","uuid":"u"}`+"\n"), 0600); err != nil {
					t.Fatal(err)
				}
				path := filepath.Join(dir, tc.intent)
				switch tc.damage {
				case "directory":
					if err := os.Mkdir(path, 0700); err != nil {
						t.Fatal(err)
					}
				case "unreadable":
					if err := os.WriteFile(path, []byte(`{"previous_size":0}`), 0); err != nil {
						t.Fatal(err)
					}
					if _, err := os.ReadFile(path); err == nil {
						t.Skip("file permissions do not restrict this user")
					} else if !errors.Is(err, os.ErrPermission) {
						t.Fatal(err)
					}
				default:
					if err := os.WriteFile(path, []byte("{"), 0600); err != nil {
						t.Fatal(err)
					}
				}
				want := 1
				if tc.damage == "unreadable" {
					want = 0
				}
				before := count(t)
				h.request(t, "POST", "/api/session/archive", coverageJSON(t, coverageFields{"session_id": id}), "application/json", "", status)
				if delta := count(t) - before; delta != want {
					t.Errorf("uncertain archive delta = %d, want %d", delta, want)
				}
			})
		}
	}
}

func TestMetadataFailureVisibleOnResumeAndRestore(t *testing.T) {
	h := startCoverageGateway(t, "http://127.0.0.1:1", provider.OpenAI, nil)
	const id = "broken"
	target := coverageFields{"session_id": id}
	h.post(t, "create", coverageFields{"session_id": id, "title": "original"})
	h.post(t, "release", target)
	for _, archived := range []bool{false, true} {
		dir := h.sessions
		action := "resume"
		if archived {
			h.post(t, "archive", target)
			dir = filepath.Join(dir, ".archive")
			action = "archive"
			target["archived"] = false
		}
		path := filepath.Join(dir, id, "metadata.json")
		valid, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		const invalid = `{"session_name":"private-title","usage":{"llm_calls":1e-500}}`
		if err := os.WriteFile(path, []byte(invalid), 0600); err != nil {
			t.Fatal(err)
		}
		failure := h.json(t, "POST", "/api/session/"+action, target, "", 500)
		detail := failure["detail"].(string)
		if !strings.Contains(detail, "metadata.json") || !strings.Contains(detail, "repair") || strings.Contains(detail, "private-title") || strings.Contains(detail, dir) {
			t.Fatal(failure)
		}
		if got, err := os.ReadFile(path); err != nil || string(got) != invalid {
			t.Fatalf("snapshot moved or changed %q %v", got, err)
		}
		if err := os.WriteFile(path, valid, 0600); err != nil {
			t.Fatal(err)
		}
		h.post(t, action, target)
	}
	h.post(t, "resume", coverageFields{"session_id": id})
	if info := h.json(t, "GET", "/api/session/info?session_id="+id, nil, "", 200); info["session_name"] != "original" {
		t.Fatal(info)
	}
}
