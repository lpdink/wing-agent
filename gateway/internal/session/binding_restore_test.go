package session

import (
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

func restoreTestService(t *testing.T, ctx context.Context, yolo bool) (*Service, *storage.FileStore, string) {
	t.Helper()
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	config, issues := settings.Validate(map[string]any{
		"yolo":      yolo,
		"providers": []any{map[string]any{"name": "probe", "base_url": "http://127.0.0.1:9", "api_key": "test", "models": []any{map[string]any{"name": "model"}}}},
		"agents": []any{
			map[string]any{"name": "default", "default": true, "model": "model", "system_prompt": "default prompt", "tools": []any{"Read", "Write"}, "yolo": true},
			map[string]any{"name": "other", "model": "model", "system_prompt": "other prompt", "tools": []any{"Read"}, "yolo": false},
		},
	})
	if config == nil {
		t.Fatalf("invalid test configuration: %+v", issues)
	}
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
	if strings.Contains(snap.Execution.System.Compose().Text(), "default prompt") {
		t.Fatalf("missing template inherited default system prompt: %q", snap.Execution.System.Compose().Text())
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
	metadata := `{"template_name":"deleted","model_id":"model","model_name":"model","provider_name":"probe","tools":["Read"],"yolo":true}`
	seedHistory(t, root, id, metadata, `{"uuid":"seed","role":"user","content":"saved context"}`)
	snap, err := service.Resume(ctx, id, Override{})
	if err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(snap.Execution.Tools.Refs(), []string{"Read"}) || !snap.Execution.Yolo {
		t.Fatalf("recorded overrides lost: tools=%v yolo=%t", snap.Execution.Tools.Refs(), snap.Execution.Yolo)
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
