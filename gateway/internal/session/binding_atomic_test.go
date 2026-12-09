package session

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"

	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func TestRestoreRecordedTools(t *testing.T) {
	ctx := testContext(t)
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	config, issues := settings.Validate(map[string]any{
		"providers": []any{map[string]any{"name": "probe", "base_url": "http://127.0.0.1:9", "api_key": "test", "models": []any{map[string]any{"name": "model"}}}},
		"agents":    []any{map[string]any{"name": "probe-agent", "model": "model", "tools": []any{"Read"}}},
	})
	if config == nil {
		t.Fatalf("invalid test configuration: %+v", issues)
	}
	service, store, root := fileService(t, ctx, Options{Tools: registry, Config: func() *settings.Config { return config }})
	for _, test := range []struct {
		id       string
		metadata string
		refs     []string
	}{
		{"collision", `{"tools":["Write","Write"]}`, []string{"Read"}},
		{"partial", `{"tools":["Write","missing"]}`, []string{"Write"}},
		{"missing", `{"tools":["missing"]}`, []string{"Read"}},
		{"empty", `{"tools":[]}`, []string{}},
		{"absent", `{}`, []string{"Read"}},
	} {
		t.Run(test.id, func(t *testing.T) {
			seedHistory(t, root, test.id, test.metadata, `{"uuid":"seed","role":"user","content":"saved context"}`)
			before, err := store.LoadMetadata(test.id)
			if err != nil {
				t.Fatal(err)
			}
			for i := 0; i < 2; i++ {
				snapshot, err := service.Resume(ctx, test.id, Override{})
				if err != nil {
					t.Fatal(err)
				}
				if got := snapshot.Execution.Tools.Refs(); !slices.Equal(got, test.refs) {
					t.Fatalf("bound tools: %v, want %v", got, test.refs)
				}
				if len(snapshot.Execution.Declarations) != len(test.refs) || (len(test.refs) != 0 && snapshot.Execution.Declarations[0].Name != test.refs[0]) {
					t.Fatalf("declarations: %+v", snapshot.Execution.Declarations)
				}
				if len(snapshot.Messages) != 1 || snapshot.Messages[0].Text() != "saved context" || !reflect.DeepEqual(snapshot.Metadata.Tools, before.Tools) {
					t.Fatalf("restored history or metadata changed: %+v", snapshot)
				}
			}
			after, err := store.LoadMetadata(test.id)
			if err != nil || !reflect.DeepEqual(before, after) {
				t.Fatalf("persisted metadata changed: before=%+v after=%+v err=%v", before, after, err)
			}
		})
	}
	duplicate := []string{"Write", "Write"}
	if _, err := service.Update(ctx, "collision", UpdateOptions{Tools: &duplicate}); !errors.Is(err, ErrInvalidInput) {
		t.Fatalf("explicit collision update: %v", err)
	}
	if _, err := service.Create(ctx, CreateOptions{ID: ptr("collision"), Override: Override{Tools: &duplicate}}); !errors.Is(err, ErrInvalidInput) {
		t.Fatalf("explicit collision adopt: %v", err)
	}
}

func TestToolBindingWriteFailures(t *testing.T) {
	entries := []struct {
		name   string
		update func(context.Context, *Service, string, *[]string) (Snapshot, error)
	}{
		{"update", func(ctx context.Context, service *Service, id string, refs *[]string) (Snapshot, error) {
			return service.Update(ctx, id, UpdateOptions{Tools: refs, Title: ptr("updated")})
		}},
		{"resume", func(ctx context.Context, service *Service, id string, refs *[]string) (Snapshot, error) {
			return service.Resume(ctx, id, Override{Tools: refs})
		}},
		{"adopt", func(ctx context.Context, service *Service, id string, refs *[]string) (Snapshot, error) {
			return service.Create(ctx, CreateOptions{ID: &id, Override: Override{Tools: refs}, Tags: []string{"added"}})
		}},
	}
	for _, entry := range entries {
		for _, filename := range []string{"metadata.json", "history.jsonl"} {
			t.Run(entry.name+"/"+filename, func(t *testing.T) {
				ctx := testContext(t)
				registry := tools.NewRegistry()
				if err := tools.InstallBuiltins(registry); err != nil {
					t.Fatal(err)
				}
				service, store, root := fileService(t, ctx, Options{Tools: registry})
				const id = "binding"
				seedHistory(t, root, id, `{"tools":["Read"],"session_name":"original"}`, `{"uuid":"seed","role":"user","content":"saved context"}`)
				before, err := service.Resume(ctx, id, Override{})
				if err != nil {
					t.Fatal(err)
				}
				diskBefore, err := store.LoadMetadata(id)
				if err != nil {
					t.Fatal(err)
				}
				path := filepath.Join(root, id, filename)
				if err := os.Rename(path, path+".original"); err != nil {
					t.Fatal(err)
				}
				if err := os.Mkdir(path, 0o700); err != nil {
					t.Fatal(err)
				}
				refs := []string{"Read", "Write"}
				_, updateErr := entry.update(ctx, service, id, &refs)
				if err := os.Remove(path); err != nil {
					t.Fatal(err)
				}
				if err := os.Rename(path+".original", path); err != nil {
					t.Fatal(err)
				}
				if updateErr == nil {
					t.Fatal("expected a real file write failure")
				}
				after, err := service.Get(ctx, id)
				if err != nil || !slices.Equal(after.Execution.Tools.Refs(), []string{"Read"}) || !reflect.DeepEqual(after.Messages, before.Messages) || !reflect.DeepEqual(after.Metadata, before.Metadata) {
					t.Fatalf("failed update changed confirmed state: tools=%v messages=%v err=%v", after.Execution.Tools.Refs(), after.Messages, err)
				}
				diskAfter, err := store.LoadMetadata(id)
				if err != nil || diskAfter == nil || !slices.Equal(value(diskAfter.Tools), value(diskBefore.Tools)) || value(diskAfter.SessionName) != value(diskBefore.SessionName) || !slices.Equal(diskAfter.Tags, diskBefore.Tags) {
					t.Fatalf("failed update changed persisted override: before=%+v after=%+v err=%v", diskBefore, diskAfter, err)
				}
				if _, err := service.Release(ctx, id); err != nil {
					t.Fatal(err)
				}
				cold, err := service.Resume(ctx, id, Override{})
				if err != nil || !slices.Equal(cold.Execution.Tools.Refs(), []string{"Read"}) || !reflect.DeepEqual(cold.Messages, before.Messages) {
					t.Fatalf("cold state after failure: tools=%v messages=%v err=%v", cold.Execution.Tools.Refs(), cold.Messages, err)
				}
				retry, err := entry.update(ctx, service, id, &refs)
				if err != nil || !slices.Equal(retry.Execution.Tools.Refs(), refs) || len(retry.Messages) != 2 || !strings.Contains(retry.Messages[1].Text(), "Added: Write") {
					t.Fatalf("retry: tools=%v messages=%v err=%v", retry.Execution.Tools.Refs(), retry.Messages, err)
				}
			})
		}
	}
}
