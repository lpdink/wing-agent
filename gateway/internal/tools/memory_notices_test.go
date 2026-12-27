package tools

import (
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/memory"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func TestMemoryNoticesFollowInvocation(t *testing.T) {
	root := t.TempDir()
	files, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	history := filepath.Join(root, "source", "history.jsonl")
	if err := os.MkdirAll(filepath.Dir(history), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(history, []byte(`{"role":"user","sender":"user","uuid":"u","content":"trace question"}`+"\n"+
		`{"role":"assistant","uuid":"a","model_name":"model","content_blocks":[{"type":"text","text":"trace answer"}]}`+"\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	store := memory.New(filepath.Join(root, "memory.db"), nil)
	t.Cleanup(func() {
		if err := store.Close(); err != nil {
			t.Error(err)
		}
	})
	index, err := memory.NewIndexer(store, root, files.OpenHistoryForTrace, slog.New(slog.DiscardHandler), nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := index.Close(); err != nil {
			t.Error(err)
		}
	})
	if err := index.Step(t.Context()); err != nil {
		t.Fatal(err)
	}
	page, err := store.Browse(t.Context(), memory.Browse{Sources: []string{memory.Trace}, MessageUUID: new("a")})
	if err != nil || len(page.Items) != 1 {
		t.Fatalf("seed trace: %+v, %v", page, err)
	}

	registry := NewRegistry()
	if err := InstallMemory(registry, store); err != nil {
		t.Fatal(err)
	}
	bindings, _ := registry.ResolveRefs([]string{memoryQuery, memoryWrite})
	snapshot, err := Bind(bindings)
	if err != nil {
		t.Fatal(err)
	}
	warnings := []string{memory.LaggingWarning, "second trace warning"}
	store.SetTraceWarnings(warnings)
	var notices []string
	inv := Invocation{SessionID: "writer", Model: "model", CWD: root, EmitMemoryNotice: func(text string) {
		notices = append(notices, text)
	}}
	const unavailable = "Memory storage is unavailable."
	const readOnly = "This trace comes from session history and is read-only. Create a note to add or correct a conclusion."
	for _, tc := range []struct {
		label, name, args string
		invocation        Invocation
		success           bool
		text              string
		notices           []string
	}{
		{"browse", memoryQuery, "{}", inv, true, "Warning · " + warnings[0] + " · Warning · " + warnings[1], warnings},
		{"detail", memoryQuery, fmt.Sprintf(`{"id":%d}`, page.Items[0].ID), inv, true,
			"Warning · " + warnings[0] + "\nWarning · " + warnings[1] + "\n", warnings},
		{"nil callback", memoryQuery, "{}", Invocation{}, true, "Warning · " + warnings[0], nil},
		{"invalid query input", memoryQuery, `{"limit":"one"}`, inv, false, "limit: Input should be a valid integer", nil},
		{"invalid write input", memoryWrite, `{"action":true}`, inv, false, "action: Input should be a valid string", nil},
		{"bad request", memoryQuery, `{"limit":0}`, inv, false, "limit", nil},
		{"missing note", memoryQuery, `{"id":9223372036854775807}`, inv, false, "Memory not found.", nil},
		{"read-only trace", memoryWrite, fmt.Sprintf(`{"action":"delete","id":%d}`, page.Items[0].ID), inv, false, readOnly, []string{readOnly}},
	} {
		t.Run(tc.label, func(t *testing.T) {
			notices = nil
			result := execute(t, snapshot, tc.invocation, tc.name, tc.args)
			if result.Success != tc.success || !strings.HasPrefix(result.Content, tc.text) || !slices.Equal(notices, tc.notices) {
				t.Fatalf("result=%+v notices=%q, want success=%v, prefix=%q, notices=%q", result, notices, tc.success, tc.text, tc.notices)
			}
		})
	}

	notices = nil
	created := execute(t, snapshot, inv, memoryWrite, `{"action":"create","summary":"origin","content":"details"}`)
	page, err = store.Browse(t.Context(), memory.Browse{Sources: []string{memory.Explicit}, SessionID: &inv.SessionID,
		ModelName: &inv.Model, Workspace: &inv.CWD})
	if !created.Success || err != nil || len(page.Items) != 1 || len(notices) != 0 {
		t.Fatalf("create=%+v, matching notes=%+v, error=%v, notices=%q", created, page.Items, err, notices)
	}

	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct{ name, args string }{
		{memoryQuery, "{}"},
		{memoryWrite, `{"action":"create","summary":"new","content":"details"}`},
		{memoryWrite, `{"action":"update","id":1,"summary":"changed"}`},
	} {
		t.Run(tc.name+" unavailable", func(t *testing.T) {
			notices = nil
			result := execute(t, snapshot, inv, tc.name, tc.args)
			if result.Success || result.Content != unavailable || !slices.Equal(notices, []string{unavailable}) {
				t.Fatalf("result=%+v notices=%q, want storage error and matching notice", result, notices)
			}
		})
	}
}
