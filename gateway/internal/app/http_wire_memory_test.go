package app

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/memory"
)

// Fix storage results at the same boundary as the release fixtures. Requests
// must reach the store unchanged through production decoding and validation.
type httpWireStore struct {
	t      *testing.T
	want   any
	result any
}

func httpWireReply[T any](s *httpWireStore, input any) (T, error) {
	s.t.Helper()
	if !reflect.DeepEqual(input, s.want) {
		s.t.Fatalf("memory input: %+v, want %+v", input, s.want)
	}
	s.want = nil
	if err, ok := s.result.(error); ok {
		var zero T
		return zero, err
	}
	return s.result.(T), nil
}

type httpWireNote struct {
	summary, content string
	origin           *memory.Origin
}
type httpWireEdit struct {
	id    int64
	patch memory.Patch
}

func (s *httpWireStore) Create(_ context.Context, summary, content string, origin *memory.Origin) (memory.Receipt, error) {
	return httpWireReply[memory.Receipt](s, httpWireNote{summary, content, origin})
}

func (s *httpWireStore) Browse(_ context.Context, req memory.Browse) (memory.Page, error) {
	return httpWireReply[memory.Page](s, req)
}

func (s *httpWireStore) Get(_ context.Context, id int64) (memory.Detail, error) {
	return httpWireReply[memory.Detail](s, id)
}

func (s *httpWireStore) Update(_ context.Context, id int64, req memory.Patch) (memory.Receipt, error) {
	return httpWireReply[memory.Receipt](s, httpWireEdit{id, req})
}

func (s *httpWireStore) Delete(_ context.Context, id int64) error {
	_, err := httpWireReply[struct{}](s, id)
	return err
}

func httpWireMemoryServer(t *testing.T, store memoryRouteStore) *httpapi.Server {
	server := httpapi.New(httpapi.Options{Register: func(router *httpapi.Router) { registerMemoryRoutes(router, store) }})
	t.Cleanup(server.Close)
	return server
}

func httpWireCall(t *testing.T, server http.Handler, method, path string, body []byte, status int) json.RawMessage {
	t.Helper()
	req := httptest.NewRequestWithContext(t.Context(), method, path, bytes.NewReader(body))
	req.Header.Set("Content-Type", "application/json")
	w := httptest.NewRecorder()
	server.ServeHTTP(w, req)
	if w.Code != status || w.Header().Get("Content-Type") != "application/json" || !json.Valid(w.Body.Bytes()) {
		t.Fatalf("%s %s %s: got %d %s, want JSON %d", method, path, body, w.Code, w.Body, status)
	}
	return w.Body.Bytes()
}

func httpWireMemory(t *testing.T) map[string]json.RawMessage {
	const summary = "归档优先读 history.jsonl"
	const content = "Read the plain history first.\n    Preserve indentation.\n"
	origin := memory.Origin{SessionID: httpWireActive, ModelName: "model-a", Workspace: new("/tmp/fixture")}
	human := memory.Receipt{ID: 418, Source: memory.Explicit, TS: new(httpWireCreated + "Z")}
	dream := memory.Receipt{
		ID: 1842, Source: memory.Dream, TS: human.TS, UpdatedAt: new(httpWireInteracted + "Z"),
		SessionID: &origin.SessionID, ModelName: &origin.ModelName, Workspace: origin.Workspace,
		MessageUUID: new(fmt.Sprintf("c0de%028x", 40)),
	}
	trace := memory.Receipt{
		ID: 9007199254740993, Source: memory.Trace, TS: new(httpWireInteracted + "+08:00"),
		SessionID: new(httpWireParent), MessageUUID: new(fmt.Sprintf("c0de%028x", 41)),
	}
	warnings := []string{"History indexing is still catching up."}
	store := &httpWireStore{t: t}
	server := httpWireMemoryServer(t, store)
	out := map[string]json.RawMessage{}
	capture := func(method, path, key string, status int, req any, input, result any) json.RawMessage {
		t.Helper()
		store.want, store.result = input, result
		var body []byte
		if req != nil {
			body = httpWireRequest(t, req)
			out[key] = body
		}
		response := httpWireCall(t, server, method, memoryPath+path, body, status)
		if store.want != nil {
			t.Fatalf("%s %s did not reach Memory", method, path)
		}
		return response
	}
	for i, key := range []string{"create_human", "create_agent", "create_agent_without_workspace"} {
		req := memoryCreateBody{Summary: summary, Content: content}
		note := httpWireNote{summary, content, nil}
		receipt := human
		receipt.ID += int64(i)
		if i > 0 {
			source := origin
			if i == 2 {
				source.Workspace = nil
			}
			req.Origin = coverageJSON(t, source)
			note.origin = &source
			receipt.SessionID, receipt.ModelName, receipt.Workspace = &source.SessionID, &source.ModelName, source.Workspace
		}
		out["created_"+strings.TrimPrefix(key, "create_")] = capture("POST", "", key, 201, req, note, receipt)
	}
	browse := func(key string, req memory.Browse, result memory.Page) json.RawMessage {
		path := "/list"
		if req.Text != nil {
			path = "/search"
		}
		return capture("POST", path, key, 200, req, req, result)
	}
	out["empty_page"] = browse("list_default", memory.Browse{}, memory.Page{Items: []memory.Hit{}})
	out["warned_empty_page"] = browse("search_filtered", memory.Browse{
		Text: new("history.jsonl"), Sources: []string{memory.Trace}, SessionID: trace.SessionID,
		ModelName: &origin.ModelName, MessageUUID: trace.MessageUUID,
		Since: new(httpWireCreated + "+08:00"), Until: trace.TS, Limit: new(int64(2)), Offset: new(int64(0)),
	}, memory.Page{Items: []memory.Hit{}, Warnings: warnings})
	dreamHit := memory.Hit{Receipt: dream, Summary: "Check the gzip archive"}
	out["list_page"] = browse("list_filtered", memory.Browse{
		Sources: []string{memory.Explicit, memory.Dream}, Workspace: origin.Workspace,
		Limit: new(int64(1)), Offset: new(int64(100)),
	}, memory.Page{Items: []memory.Hit{dreamHit}, NextOffset: new(int64(101))})
	out["search_page"] = browse("search_text", memory.Browse{Text: new("归档")}, memory.Page{
		Items:    []memory.Hit{{Receipt: human, Summary: summary}, dreamHit, {Receipt: trace, Summary: "Bash · failed · gzip"}},
		Warnings: warnings,
	})
	path := func(id int64) string { return fmt.Sprintf("/%d", id) }
	out["explicit_detail"] = capture("GET", path(human.ID), "", 200, nil, human.ID, memory.Detail{
		Receipt: human, Content: content, Summary: new(summary),
	})
	for key, ts := range map[string]*string{
		"trace_detail": trace.TS, "trace_local_time_detail": new(httpWireInteracted), "trace_unknown_time_detail": nil,
	} {
		d := memory.Detail{
			Receipt: trace, Content: "Bash · failed\n$ gzip -t history.jsonl.gz", Segment: new(int64(2)), Warnings: warnings,
		}
		d.TS = ts
		out[key] = capture("GET", path(trace.ID), "", 200, nil, trace.ID, d)
	}
	update := func(key string, patch memory.Patch) json.RawMessage {
		return capture("PATCH", path(dream.ID), key, 200, patch, httpWireEdit{dream.ID, patch}, dream)
	}
	out["updated_dream_summary"] = update("update_summary", memory.Patch{Summary: new(summary)})
	out["updated_dream"] = update("update_content", memory.Patch{Content: new(content)})
	out["deleted"] = capture("DELETE", path(human.ID), "", 200, nil, human.ID, struct{}{})
	// Inject storage outcomes whose real reproduction would require a writer
	// lock timeout or a failed SQLite COMMIT.
	for key, problem := range map[string]*memory.Error{
		"busy": {Status: 503, Code: "memory_busy", Detail: "Memory storage is busy. This write did not commit. Retry shortly."},
		"write_unconfirmed": {
			Status: 503, Code: "memory_write_unconfirmed",
			Detail: "Memory create could not be confirmed. The write may have committed. Check by ID or search before retrying.",
		},
	} {
		store.want, store.result = httpWireNote{summary, content, nil}, problem
		out[key] = httpWireCall(t, server, "POST", memoryPath, out["create_human"], 503)
	}
	httpWireStorageErrors(t, out, trace)
	return out
}

func httpWireStorageErrors(t *testing.T, out map[string]json.RawMessage, trace memory.Receipt) {
	path := filepath.Join(t.TempDir(), "memory.db")
	store := memory.New(path, nil)
	defer store.Close()
	server := httpWireMemoryServer(t, store)
	out["not_found"] = httpWireCall(t, server, "GET", memoryPath+"/418", nil, 404)
	db, err := sql.Open("sqlite", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`INSERT INTO memory_documents(id,source,content,history_root,session_id,message_uuid,segment)
 VALUES(?, 'trace', 'gzip', 'history', ?, ?, 2)`, trace.ID, *trace.SessionID, *trace.MessageUUID); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec(`INSERT INTO trace_cursors(root,session_id,offset,settled,paused,bad,unmatched,
 model_known,model_total,workspace_known,workspace_total) VALUES('history', ?, 0,0,1,0,0,0,0,0,0)`, *trace.SessionID); err != nil {
		t.Fatal(err)
	}
	url := fmt.Sprintf("%s/%d", memoryPath, trace.ID)
	out["not_found_with_paused_trace"] = httpWireCall(t, server, "GET", url, nil, 404)
	out["trace_read_only"] = httpWireCall(t, server, "PATCH", url, out["update_content"], 409)
	expired, cancel := context.WithDeadline(t.Context(), time.Unix(1, 0))
	defer cancel()
	timeout := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { server.ServeHTTP(w, r.WithContext(expired)) })
	out["timed_out"] = httpWireCall(t, timeout, "POST", memoryPath, out["create_human"], 504)
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
	out["unavailable"] = httpWireCall(t, server, "POST", memoryPath, out["create_human"], 503)
	if _, err := db.Exec("PRAGMA user_version=2147483647"); err != nil {
		t.Fatal(err)
	}
	future := memory.New(path, nil)
	defer future.Close()
	out["schema_error"] = httpWireCall(t, httpWireMemoryServer(t, future), "POST", memoryPath, out["create_human"], 503)
}
