package session

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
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
	var logs bytes.Buffer
	logger := slog.New(slog.NewTextHandler(&logs, &slog.HandlerOptions{Level: slog.LevelWarn}))
	service, store, root := fileService(t, ctx, Options{Tools: registry, Logger: logger, Config: func() *settings.Config { return config }})
	for _, test := range []struct {
		id       string
		metadata string
		refs     []string
	}{
		{"collision", `{"tools":["Write","Write"]}`, []string{}},
		{"partial", `{"tools":["Write","missing"]}`, []string{"Write"}},
		{"missing", `{"tools":["missing"]}`, []string{}},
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
				if i > 0 {
					if _, err := service.Release(ctx, test.id); err != nil {
						t.Fatal(err)
					}
				}
				snapshot, err := service.Resume(ctx, test.id, Override{})
				if err != nil {
					t.Fatal(err)
				}
				if got := snapshot.ToolNames; !slices.Equal(got, test.refs) {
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
	for _, line := range strings.Split(logs.String(), "\n") {
		lower := strings.ToLower(line)
		if strings.Contains(lower, "tool") || strings.Contains(lower, "refs") {
			t.Fatalf("restore logged tool warning: %s", line)
		}
	}
	allowed := []string{"Write"}
	rebound, err := service.Resume(ctx, "collision", Override{Tools: &allowed})
	if err != nil || !slices.Equal(rebound.ToolNames, allowed) {
		t.Fatalf("rebind: tools=%v err=%v", rebound.ToolNames, err)
	}
}

func TestToolCallRemainsBlockedAfterConflictingHostDisconnects(t *testing.T) {
	ctx := testContext(t)
	registry, remote, host := selectionRegistry(t)
	if _, err := remote.RegisterHost(host, "host", []tools.Spec{{Name: "Lookup", LLMName: ptr("Read")}}); err != nil {
		t.Fatal(err)
	}
	service, _, root := fileService(t, ctx, Options{Tools: registry, Run: func(ctx context.Context, turn *Turn) Result {
		if err := turn.CommitInput(ctx); err != nil {
			return Result{Err: err}
		}
		admission, err := turn.ResolveTool(ctx, "Write", ToolAdmission{})
		if err != nil {
			return Result{Err: err}
		}
		result, err := admission.Tools.Execute(ctx, tools.Invocation{}, tools.Call{Name: "Write"})
		if result.Success || !strings.Contains(result.Content, "Read and host.Lookup") {
			t.Errorf("unexpected tool result: %+v", result)
		}
		return Result{Err: err}
	}})
	const id = "blocked"
	seedHistory(t, root, id, `{"tools":["Read","host.Lookup","Write"]}`, confirmedInput)
	events := serviceWatcher(t, ctx, service, id, "observer")
	remote.Drop(host, "offline")
	if err := service.Post(ctx, id, Input{RequestID: "check", Content: "continue"}); err != nil {
		t.Fatal(err)
	}
	if result := awaitEvent(t, ctx, events, "done").Data.(Result); result.Err != nil {
		t.Fatal(result.Err)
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
				if err != nil || !slices.Equal(after.ToolNames, []string{"Read"}) || !reflect.DeepEqual(after.Messages, before.Messages) || !reflect.DeepEqual(after.Metadata, before.Metadata) {
					t.Fatalf("failed update changed confirmed state: tools=%v messages=%v err=%v", after.ToolNames, after.Messages, err)
				}
				diskAfter, err := store.LoadMetadata(id)
				if err != nil || diskAfter == nil || !slices.Equal(value(diskAfter.Tools), value(diskBefore.Tools)) || value(diskAfter.SessionName) != value(diskBefore.SessionName) || !slices.Equal(diskAfter.Tags, diskBefore.Tags) {
					t.Fatalf("failed update changed persisted override: before=%+v after=%+v err=%v", diskBefore, diskAfter, err)
				}
				if _, err := service.Release(ctx, id); err != nil {
					t.Fatal(err)
				}
				cold, err := service.Resume(ctx, id, Override{})
				if err != nil || !slices.Equal(cold.ToolNames, []string{"Read"}) || !reflect.DeepEqual(cold.Messages, before.Messages) {
					t.Fatalf("cold state after failure: tools=%v messages=%v err=%v", cold.ToolNames, cold.Messages, err)
				}
				retry, err := entry.update(ctx, service, id, &refs)
				if err != nil || !slices.Equal(retry.ToolNames, refs) || len(retry.Messages) != 2 || !strings.Contains(retry.Messages[1].Text(), "Added: Write") {
					t.Fatalf("retry: tools=%v messages=%v err=%v", retry.ToolNames, retry.Messages, err)
				}
			})
		}
	}
}

// The storage tests inject directory sync errors on disk. This adapter holds
// the outcome at the session port so the owner can be tested deterministically.
type withheldBindingStore struct {
	*storage.FileStore
	allowConfirmation bool
}

func (s *withheldBindingStore) OpenLog(id string) (storage.MessageLog, error) {
	log, err := s.FileStore.OpenLog(id)
	if err != nil {
		return nil, err
	}
	return &withheldBindingLog{MessageLog: log, store: s}, nil
}

type withheldBindingLog struct {
	storage.MessageLog
	store   *withheldBindingStore
	meta    storage.Metadata
	records []json.RawMessage
}

func (l *withheldBindingLog) CommitBinding(meta storage.Metadata, records []json.RawMessage) (storage.WriteResult, error) {
	if l.records != nil {
		return storage.Indeterminate, storage.ErrRecoveryRequired
	}
	l.meta, l.records = meta, records
	return storage.Indeterminate, storage.ErrBindingUnconfirmed
}

func (l *withheldBindingLog) ConfirmBinding() error {
	if !l.store.allowConfirmation {
		return storage.ErrRecoveryRequired
	}
	committer := l.MessageLog.(interface {
		CommitBinding(storage.Metadata, []json.RawMessage) (storage.WriteResult, error)
	})
	if err := historyWriteError(committer.CommitBinding(l.meta, l.records)); err != nil {
		return err
	}
	l.records = nil
	return nil
}

func TestBindingPublicationRetryAppliesOriginalReminderOnce(t *testing.T) {
	ctx := testContext(t)
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	root := t.TempDir()
	file, err := storage.NewFile(root)
	if err != nil {
		t.Fatal(err)
	}
	store := &withheldBindingStore{FileStore: file}
	config := serviceConfig(t)
	service := NewService(ctx, Options{File: store, Tools: registry, Config: func() *settings.Config { return config }})
	closeLifecycleService(t, service)
	const id = "uncertain-binding"
	seedHistory(t, root, id, `{"tools":["Read"],"session_name":"original"}`, `{"uuid":"seed","role":"user","content":"saved context"}`)
	previous, err := service.Resume(ctx, id, Override{})
	if err != nil {
		t.Fatal(err)
	}
	refs := []string{"Read", "Write"}
	update := UpdateOptions{Tools: &refs, Title: ptr("confirmed title")}
	if _, err := service.Update(ctx, id, update); !errors.Is(err, ErrUncertainHistory) || !errors.Is(err, storage.ErrBindingUnconfirmed) {
		t.Fatalf("initial update = %v", err)
	}
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id), Override: Override{Tools: &refs}}); !errors.Is(err, ErrUncertainHistory) {
		t.Fatalf("unconfirmed adopt retry = %v", err)
	}
	hot, err := service.Get(ctx, id)
	if err != nil || !slices.Equal(hot.ToolNames, []string{"Read"}) || !reflect.DeepEqual(previous.Messages, hot.Messages) || value(hot.Metadata.SessionName) != "original" {
		t.Fatalf("unconfirmed candidate was visible: %+v, %v", hot, err)
	}
	store.allowConfirmation = true
	for i := 0; i < 2; i++ {
		retried, err := service.Update(ctx, id, update)
		if err != nil || !slices.Equal(retried.ToolNames, refs) || value(retried.Metadata.SessionName) != "confirmed title" ||
			len(retried.Messages) != 2 || !strings.Contains(retried.Messages[1].Text(), "Added: Write") {
			t.Fatalf("retry %d: tools=%v history=%v err=%v", i, retried.ToolNames, retried.Messages, err)
		}
	}
	if _, err := service.Release(ctx, id); err != nil {
		t.Fatal(err)
	}
	cold, err := service.Resume(ctx, id, Override{Tools: &refs})
	if err != nil || len(cold.Messages) != 2 || !slices.Equal(cold.ToolNames, refs) {
		t.Fatalf("cold retry: tools=%v history=%v err=%v", cold.ToolNames, cold.Messages, err)
	}
}
