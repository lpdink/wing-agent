package session

import (
	"bytes"
	"context"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func bindingRestoreConfig(t *testing.T, yolo, withTemporary bool) *settings.Config {
	t.Helper()
	agents := []any{
		map[string]any{"name": "default", "default": true, "model": "model", "system_prompt": "default prompt", "tools": []any{"Read", "Write"}, "yolo": true, "max_turns": 7},
		map[string]any{"name": "other", "model": "model", "system_prompt": "other prompt", "tools": []any{"Read"}, "yolo": false, "max_turns": 3},
	}
	if withTemporary {
		agents = append(agents, map[string]any{
			"name": "temporary", "model": "temp-model", "system_prompt": "temp prompt",
			"tools": []any{"Read", "Write"}, "yolo": true, "max_turns": 5,
		})
	}
	config, issues := settings.Validate(map[string]any{
		"yolo": yolo,
		"providers": []any{map[string]any{"name": "probe", "base_url": "http://127.0.0.1:9", "api_key": "test", "models": []any{
			map[string]any{"name": "model"}, map[string]any{"name": "temp-model"},
		}}},
		"agents": agents,
	})
	if config == nil {
		t.Fatalf("invalid test configuration: %+v", issues)
	}
	return config
}

func restoreTestService(t *testing.T, ctx context.Context, yolo bool) (*Service, *storage.FileStore, string) {
	t.Helper()
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	config := bindingRestoreConfig(t, yolo, false)
	return fileService(t, ctx, Options{Tools: registry, Config: func() *settings.Config { return config }})
}

func TestRestoreMissingTemplateKeepsOnlyRecordedPermissions(t *testing.T) {
	ctx := testContext(t)
	service, store, root := restoreTestService(t, ctx, true)
	const id = "deleted-template"
	metadata := `{"template_name":"deleted","model_id":"model","model_name":"model","provider_name":"probe"}`
	seedHistory(t, root, id, metadata, `{"uuid":"seed","role":"user","content":"saved context"}`)
	if _, err := service.Resume(ctx, id, Override{}); err != nil {
		t.Fatal(err)
	}
	snap, err := service.Get(ctx, id)
	if err != nil {
		t.Fatal(err)
	}
	if len(snap.Execution.Tools.Refs()) != 0 {
		t.Fatalf("missing template inherited default tools: %v", snap.Execution.Tools.Refs())
	}
	if snap.Execution.Yolo {
		t.Fatal("missing template inherited default YOLO")
	}
	// Deleted-template system prompt, resources and max_turns are unrecoverable.
	if text := snap.Execution.System.Compose().Text(); strings.Contains(text, "default prompt") || strings.Contains(text, "temp prompt") {
		t.Fatalf("missing template inherited another prompt: %q", text)
	}
	if snap.Execution.MaxTurns != nil {
		t.Fatalf("missing template inherited default max_turns: %d", *snap.Execution.MaxTurns)
	}
	if value(snap.Metadata.TemplateName) != "deleted" || snap.Execution.Model.Name != "model" {
		t.Fatalf("recorded identity changed: %+v model=%+v", snap.Metadata, snap.Execution.Model)
	}
	if _, err := service.Release(ctx, id); err != nil {
		t.Fatal(err)
	}
	after, err := store.LoadMetadata(id)
	if err != nil || after == nil || value(after.TemplateName) != "deleted" || after.Tools != nil || after.Yolo != nil {
		t.Fatalf("restore rewrote metadata: %+v, %v", after, err)
	}
	// A live session whose template disappeared can still switch to a real agent.
	if _, err := service.Resume(ctx, id, Override{}); err != nil {
		t.Fatal(err)
	}
	updated, err := service.Update(ctx, id, UpdateOptions{Agent: ptr("other")})
	if err != nil || !slices.Equal(updated.Execution.Tools.Refs(), []string{"Read"}) ||
		value(updated.Metadata.TemplateName) != "other" || !strings.Contains(updated.Execution.System.Compose().Text(), "other prompt") {
		t.Fatalf("explicit agent update: %+v, %v", updated.Metadata, err)
	}
}

func TestRestoreMissingTemplateKeepsExplicitOverrides(t *testing.T) {
	ctx := testContext(t)
	service, _, root := restoreTestService(t, ctx, true)
	const id = "deleted-template-overrides"
	metadata := `{"template_name":"deleted","model_id":"model","model_name":"model","provider_name":"probe","tools":["Read"],"yolo":true,"system_prompt":"recorded prompt","max_turns":4}`
	seedHistory(t, root, id, metadata, `{"uuid":"seed","role":"user","content":"saved context"}`)
	snap, err := service.Resume(ctx, id, Override{})
	if err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(snap.Execution.Tools.Refs(), []string{"Read"}) || !snap.Execution.Yolo ||
		value(snap.Execution.MaxTurns) != 4 || !strings.Contains(snap.Execution.System.Compose().Text(), "recorded prompt") {
		t.Fatalf("recorded overrides lost: tools=%v yolo=%t max_turns=%v prompt=%q",
			snap.Execution.Tools.Refs(), snap.Execution.Yolo, snap.Execution.MaxTurns, snap.Execution.System.Compose().Text())
	}
}

func TestRestoreAbsentTemplateNameUsesDefaultTemplate(t *testing.T) {
	ctx := testContext(t)
	service, _, root := restoreTestService(t, ctx, false)
	const id = "absent-template-name"
	seedHistory(t, root, id, `{}`, `{"uuid":"seed","role":"user","content":"saved context"}`)
	snap, err := service.Resume(ctx, id, Override{})
	if err != nil {
		t.Fatal(err)
	}
	if value(snap.Metadata.TemplateName) != "default" || !slices.Equal(snap.Execution.Tools.Refs(), []string{"Read", "Write"}) ||
		!snap.Execution.Yolo || value(snap.Execution.MaxTurns) != 7 {
		t.Fatalf("absent template name lost default binding: meta=%+v tools=%v yolo=%t max_turns=%v",
			snap.Metadata, snap.Execution.Tools.Refs(), snap.Execution.Yolo, snap.Execution.MaxTurns)
	}
}

func TestRestoreMissingTemplateStillRefusesDamagedMetadata(t *testing.T) {
	ctx := testContext(t)
	service, _, root := restoreTestService(t, ctx, false)
	const id = "deleted-template-damaged"
	seedHistory(t, root, id, `{"template_name":"deleted","max_turns":true}`, `{"uuid":"seed","role":"user","content":"saved context"}`)
	if snap, err := service.Resume(ctx, id, Override{}); !errors.Is(err, storage.ErrMetadataUnavailable) {
		t.Fatalf("resumed damaged metadata: %+v, %v", snap, err)
	}
	if service.owner(id) != nil {
		t.Fatal("damaged metadata published an owner")
	}
	path := filepath.Join(root, id, "metadata.json")
	want := `{"template_name":"deleted","max_turns":true}`
	if got, err := os.ReadFile(path); err != nil || string(got) != want {
		t.Fatalf("damaged metadata rewritten: %q, %v", got, err)
	}
}

func TestRestoreMissingTemplateDoesNotSubstituteDefaultModel(t *testing.T) {
	ctx := testContext(t)
	service, _, root := restoreTestService(t, ctx, false)
	const recorded = "deleted-template-model"
	seedHistory(t, root, recorded, `{"template_name":"deleted","model_id":"gone","model_name":"gone","provider_name":"probe"}`,
		`{"uuid":"seed","role":"user","content":"saved context"}`)
	snap, err := service.Resume(ctx, recorded, Override{})
	if err != nil {
		t.Fatal(err)
	}
	if snap.Execution.Model.Name != "gone" || snap.Execution.Model.ProviderName != "probe" || snap.Execution.Model.ID != "" {
		t.Fatalf("missing template substituted another model: %+v", snap.Execution.Model)
	}

	const absent = "deleted-template-no-model"
	seedHistory(t, root, absent, `{"template_name":"deleted","tags":["pin"]}`,
		`{"uuid":"seed","role":"user","content":"saved context"}`)
	snap, err = service.Resume(ctx, absent, Override{})
	if err != nil {
		t.Fatal(err)
	}
	if snap.Execution.Model.Name != "" || snap.Execution.Model.ProviderName != "" || len(snap.Execution.Tools.Refs()) != 0 || snap.Execution.Yolo {
		t.Fatalf("missing template used display fallback for execution: model=%+v tools=%v yolo=%t",
			snap.Execution.Model, snap.Execution.Tools.Refs(), snap.Execution.Yolo)
	}
}

func TestRestoreMissingTemplateUsesCreationModelAndArchiveDisplay(t *testing.T) {
	ctx := testContext(t)
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	current := bindingRestoreConfig(t, false, true)
	service, store, root := fileService(t, ctx, Options{
		Tools: registry, Config: func() *settings.Config { return current },
	})
	const id = "created-temporary"
	if _, err := service.Create(ctx, CreateOptions{
		ID: ptr(id), Template: ptr("temporary"), Title: ptr("named"), Tags: []string{"pin"},
	}); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Release(ctx, id); err != nil {
		t.Fatal(err)
	}
	meta, err := store.LoadMetadata(id)
	if err != nil || meta == nil || value(meta.TemplateName) != "temporary" ||
		meta.Creation == nil || value(meta.Creation.ModelID) != "temp-model" ||
		meta.ModelID != nil || meta.ModelName != nil || meta.ProviderName != nil {
		t.Fatalf("unexpected writer metadata: %+v, %v", meta, err)
	}
	path := filepath.Join(root, id, "metadata.json")
	before, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	current = bindingRestoreConfig(t, false, false)

	rows, err := service.List(ctx, ListFilter{})
	if err != nil || len(rows) != 1 || value(rows[0].ModelID) != "temp-model" ||
		rows[0].ModelName != "temp-model" || rows[0].ProviderName != "probe" {
		t.Fatalf("cold list model mismatch: %+v, %v", rows, err)
	}
	snap, err := service.Resume(ctx, id, Override{})
	if err != nil {
		t.Fatal(err)
	}
	if snap.Execution.Model.ID != "temp-model" || snap.Execution.Model.Name != "temp-model" ||
		snap.Execution.Model.ProviderName != "probe" || len(snap.Execution.Tools.Refs()) != 0 ||
		snap.Execution.Yolo || snap.Execution.MaxTurns != nil ||
		strings.Contains(snap.Execution.System.Compose().Text(), "default prompt") {
		t.Fatalf("missing template binding lost creation model or widened permissions: model=%+v tools=%v yolo=%t",
			snap.Execution.Model, snap.Execution.Tools.Refs(), snap.Execution.Yolo)
	}
	after, err := os.ReadFile(path)
	if err != nil || !bytes.Equal(before, after) {
		t.Fatalf("restore rewrote metadata: %q -> %q, %v", before, after, err)
	}
	if _, err := service.Release(ctx, id); err != nil {
		t.Fatal(err)
	}
	if result, err := service.Archive(ctx, id, true); err != nil || !result.Changed {
		t.Fatalf("archive: %+v, %v", result, err)
	}
	entries, err := service.ListArchived(ctx)
	if err != nil || len(entries) != 1 || value(entries[0].TemplateName) != "temporary" || value(entries[0].ModelID) != "temp-model" {
		t.Fatalf("archive entry lost creation model: %+v, %v", entries, err)
	}
	model := ArchivedModel(current, entries[0])
	if model.ID != "temp-model" || model.Name != "temp-model" || model.ProviderName != "probe" {
		t.Fatalf("archived model mismatch: %+v", model)
	}
	missing := ArchivedModel(current, storage.ArchiveEntry{TemplateName: ptr("deleted")})
	if missing.ID != "" || missing.Name != "" || missing.ProviderName != "" {
		t.Fatalf("archived display used default template: %+v", missing)
	}
}
