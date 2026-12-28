package session

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

const restrictedMetadata = `"session_name":"keep","yolo":false,"tools":[],"tags":["pin"]`
const confirmedInput = `{"role":"user","uuid":"prior","content":"confirmed"}`

func TestMetadataFailureBlocksColdAdmission(t *testing.T) {
	ctx := testContext(t)
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	config, issues := settings.Validate(map[string]any{
		"yolo":      true,
		"providers": []any{map[string]any{"name": "probe", "base_url": "http://127.0.0.1:9", "api_key": "test", "models": []any{map[string]any{"name": "model"}}}},
		"agents":    []any{map[string]any{"name": "probe-agent", "model": "model", "tools": []any{"Bash"}}},
	})
	if config == nil {
		t.Fatal(issues)
	}
	for _, tc := range []struct{ name, field string }{
		{"boolean_limit", `"max_turns":true`},
		{"string_limit", `"max_turns":"3"`},
		{"decimal_limit", `"max_turns":3.0`},
		{"exponent_limit", `"max_turns":2e1`},
		{"boolean_usage", `"usage":{"turns":true}`},
		{"string_usage", `"usage":{"prompt_tokens":"1_024"}`},
		{"turns", `"max_turns":2.00000000000000001`},
		{"usage", `"usage":{"turns":3,"llm_calls":1e-400}`},
		{"truncated", `"usage":`},
		{"nonfinite", `"max_turns":NaN`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var effects atomic.Int32
			service, store, root := fileService(t, ctx, Options{
				Tools:     registry,
				Config:    func() *settings.Config { return config },
				OnHydrate: func(time.Duration) { effects.Add(1) },
				OnArchive: func(string, bool) { effects.Add(1) },
				Run:       func(context.Context, *Turn) Result { effects.Add(1); return Result{} },
			})
			const id = "20000101-000000-old"
			invalid := "{" + restrictedMetadata + "," + tc.field + "}"
			seedHistory(t, root, id, invalid, confirmedInput)
			if workspace, err := service.ReadWorkspace(ctx, id); !errors.Is(err, storage.ErrMetadataUnavailable) || workspace != nil {
				t.Errorf("workspace %v, %v", workspace, err)
			}
			if snap, err := service.Resume(ctx, id, Override{}); !errors.Is(err, storage.ErrMetadataUnavailable) {
				t.Errorf("resumed with yolo=%t tools=%v title=%q error=%v", snap.Execution.Yolo, snap.Execution.Tools.Refs(), value(snap.Metadata.SessionName), err)
			}
			if _, err := service.Update(ctx, id, UpdateOptions{Title: ptr("edit")}); !errors.Is(err, ErrNotFound) {
				t.Errorf("update: %v", err)
			}
			if archived, err := service.ArchiveIdle(ctx, time.Hour); err != nil || len(archived) != 0 {
				t.Fatalf("idle sweep %v, %v", archived, err)
			}
			if _, err := service.Fork(ctx, id, "prior"); !errors.Is(err, ErrNotFound) {
				t.Errorf("fork: %v", err)
			}
			if err := service.Subscribe(ctx, ctx, id, "watch", true, nil, func(...Event) bool { effects.Add(1); return true }); err == nil {
				t.Error("subscribed")
			}
			if _, err := service.Tags(ctx, id, []string{"edit"}, nil); err == nil {
				t.Error("tagged")
			}
			if _, err := service.Create(ctx, CreateOptions{ID: ptr(id)}); err == nil {
				t.Error("adopted")
			}
			if err := service.Post(ctx, id, Input{RequestID: "blocked", Content: "blocked"}); err == nil {
				t.Error("posted")
			}
			if result, err := service.Archive(ctx, id, true); err == nil || result.Changed {
				t.Errorf("archive %+v %v", result, err)
			}
			if effects.Load() != 0 || len(service.owners()) != 0 {
				t.Errorf("published owner or executed callbacks: %d", effects.Load())
			}
			for name, want := range map[string]string{"metadata.json": invalid, "history.jsonl": confirmedInput + "\n"} {
				if got, err := os.ReadFile(filepath.Join(root, id, name)); err != nil || string(got) != want {
					t.Fatalf("%s changed: %s %v", name, got, err)
				}
			}
			valid := `{` + restrictedMetadata + `,"max_turns":2,"usage":{"prompt_tokens":9007199254740993}}`
			if err := os.WriteFile(filepath.Join(root, id, "metadata.json"), []byte(valid), 0600); err != nil {
				t.Fatal(err)
			}
			snap, err := service.Resume(ctx, id, Override{})
			if err != nil || snap.Execution.Yolo || len(snap.Execution.Tools.Refs()) != 0 || value(snap.Metadata.SessionName) != "keep" || len(snap.Messages) != 1 {
				t.Fatalf("retry %+v %v", snap, err)
			}
			if _, err := service.Update(ctx, id, UpdateOptions{Title: ptr("edited")}); err != nil {
				t.Fatal(err)
			}
			m, err := store.LoadMetadata(id)
			if err != nil || m == nil || value(m.SessionName) != "edited" || m.Yolo == nil || *m.Yolo || m.Tools == nil || len(*m.Tools) != 0 || m.Usage == nil || m.Usage.PromptTokens != 9007199254740993 || !slices.Equal(m.Tags, []string{"pin"}) {
				t.Fatalf("lost restrictions or usage: %+v %v", m, err)
			}
		})
	}
}

func TestMetadataFailureAfterHydration(t *testing.T) {
	ctx := testContext(t)
	var turns atomic.Int32
	service, _, root := fileService(t, ctx, Options{Run: func(context.Context, *Turn) Result { turns.Add(1); return Result{} }})
	const id = "original"
	seedHistory(t, root, id, `{`+restrictedMetadata+`}`, confirmedInput)
	if _, err := service.Resume(ctx, id, Override{}); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(root, id, "metadata.json")
	const broken = `{"yolo":false,"tools":[],"usage":{"prompt_tokens":"unknown"}}`
	if err := os.WriteFile(path, []byte(broken), 0600); err != nil {
		t.Fatal(err)
	}
	check := func(err error) {
		t.Helper()
		if !errors.Is(err, storage.ErrMetadataUnavailable) {
			t.Fatalf("expected metadata error, got %v", err)
		}
	}
	_, err := service.Update(ctx, id, UpdateOptions{Title: ptr("edit")})
	check(err)
	_, err = service.Tags(ctx, id, []string{"edit"}, nil)
	check(err)
	_, err = service.Fork(ctx, id, "current")
	check(err)
	check(service.Post(ctx, id, Input{RequestID: "send", Content: "blocked"}))
	_, err = service.Archive(ctx, id, true)
	check(err)
	snap, err := service.Get(ctx, id)
	if err != nil || value(snap.Metadata.SessionName) != "keep" || snap.Execution.Yolo || !slices.Equal(snap.Metadata.Tags, []string{"pin"}) || len(snap.Messages) != 1 || turns.Load() != 0 {
		t.Fatalf("changed loaded owner: %+v %v", snap, err)
	}
	if _, err := service.Release(ctx, id); err != nil {
		t.Fatal(err)
	}
	if entries, err := os.ReadDir(root); err != nil || len(entries) != 1 || entries[0].Name() != id {
		t.Fatalf("published fork/archived: %v %v", entries, err)
	}
	if data, err := os.ReadFile(path); err != nil || string(data) != broken {
		t.Fatalf("overwrote snapshot %q %v", data, err)
	}
}

func TestMetadataMissingAllowsHistoryOnlyResume(t *testing.T) {
	ctx := testContext(t)
	service, store, root := fileService(t, ctx, Options{})
	const id = "history-only"
	seedHistory(t, root, id, `{}`, confirmedInput)
	if err := os.Remove(filepath.Join(root, id, "metadata.json")); err != nil {
		t.Fatal(err)
	}
	if m, err := store.LoadMetadata(id); err != nil || m != nil {
		t.Fatalf("missing metadata: %+v %v", m, err)
	}
	snap, err := service.Resume(ctx, id, Override{})
	if err != nil || len(snap.Messages) != 1 || snap.Messages[0].Text() != "confirmed" {
		t.Fatalf("history-only session: %+v %v", snap, err)
	}
	if _, err := service.Update(ctx, id, UpdateOptions{Title: ptr("recovered")}); err != nil {
		t.Fatal(err)
	}
	if m, err := store.LoadMetadata(id); err != nil || m == nil || value(m.SessionName) != "recovered" {
		t.Fatalf("new metadata: %+v %v", m, err)
	}
}

// Replace a previously valid snapshot between the service preflight and the
// storage operation, using the real filesystem for both reads.
type metadataDamageStore struct {
	*storage.FileStore
	path string
}

func (s metadataDamageStore) Archive(id string, at time.Time) error {
	if err := os.WriteFile(s.path, []byte(`{"tools":false}`), 0600); err != nil {
		return err
	}
	return s.FileStore.Archive(id, at)
}

func (s metadataDamageStore) SaveMetadata(id string, m storage.Metadata) error {
	if err := os.WriteFile(s.path, []byte(`{"tools":false}`), 0600); err != nil {
		return err
	}
	return s.FileStore.SaveMetadata(id, m)
}

func TestMetadataFailureDuringAlignmentOrMove(t *testing.T) {
	ctx := testContext(t)
	root := t.TempDir()
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	const id = "source"
	const valid = `{"session_name":"keep","tools":[],"yolo":false,"model_id":"model"}`
	seedHistory(t, root, id, valid, confirmedInput)
	path := filepath.Join(root, id, "metadata.json")
	service := coverageService(t, ctx, Options{File: metadataDamageStore{file, path}})
	if _, err := service.Resume(ctx, id, Override{}); !errors.Is(err, storage.ErrMetadataUnavailable) || service.owner(id) != nil {
		t.Fatalf("alignment published a damaged owner: %v", err)
	}
	if err := os.WriteFile(path, []byte(valid), 0600); err != nil {
		t.Fatal(err)
	}
	if result, err := service.Archive(ctx, id, true); !errors.Is(err, storage.ErrMetadataUnavailable) || result.Changed {
		t.Fatalf("archive after preflight: %+v %v", result, err)
	}
	if got, err := os.ReadFile(path); err != nil || string(got) != `{"tools":false}` {
		t.Fatalf("source changed: %q %v", got, err)
	}
	if err := os.WriteFile(path, []byte(valid), 0600); err != nil {
		t.Fatal(err)
	}
	if err := file.Archive(id, time.Now()); err != nil {
		t.Fatal(err)
	}
	archived := filepath.Join(root, ".archive", id, "metadata.json")
	if err := os.WriteFile(archived, []byte(`{"yolo":"invalid"}`), 0600); err != nil {
		t.Fatal(err)
	}
	if result, err := service.Archive(ctx, id, false); !errors.Is(err, storage.ErrMetadataUnavailable) || result.Changed {
		t.Fatalf("unarchive: %+v %v", result, err)
	}
	if got, err := os.ReadFile(archived); err != nil || string(got) != `{"yolo":"invalid"}` {
		t.Fatalf("archive changed: %q %v", got, err)
	}
}
