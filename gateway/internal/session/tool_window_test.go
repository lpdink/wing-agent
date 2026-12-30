package session

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func TestTurnUsesLatestSelectionAndExactContract(t *testing.T) {
	ctx := testContext(t)
	registry, remote, host := selectionRegistry(t)
	running := make(chan *Turn, 1)
	finish := make(chan struct{})
	service, _, _ := fileService(t, ctx, Options{Tools: registry, Run: func(ctx context.Context, turn *Turn) Result {
		if err := turn.CommitInput(ctx); err != nil {
			return Result{Err: err}
		}
		running <- turn
		select {
		case <-finish:
		case <-ctx.Done():
		}
		return Result{}
	}})
	const id = "admit-tool"
	const ref = "host.Lookup"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id), Override: Override{Tools: ptr([]string{"Read", "default.Read", ref})}}); err != nil {
		t.Fatal(err)
	}
	events := serviceWatcher(t, ctx, service, id, "watcher")
	if err := service.Post(ctx, id, Input{RequestID: "r", Content: "start"}); err != nil {
		t.Fatal(err)
	}
	turn := coverageReceive(t, ctx, running)
	before, err := service.Get(ctx, id)
	if err != nil || !slices.Equal(before.SelectedTools, []string{"Read", ref}) {
		t.Fatal(before.SelectedTools, err)
	}
	check := func(name, want string) {
		t.Helper()
		resolved, err := turn.ResolveTool(ctx, name, ToolAdmission{})
		if err != nil {
			t.Fatal(err)
		}
		got, err := resolved.Tools.Execute(ctx, tools.Invocation{}, tools.Call{Name: name})
		if err != nil || got.Success || !strings.Contains(got.Content, want) {
			t.Fatalf("%q: %+v %v", want, got, err)
		}
	}
	check("never", "unknown tool")
	if _, err := remote.RegisterHost(host, "host", []tools.Spec{{Name: "Lookup", InputSchema: json.RawMessage(`{"type":"object","required":["changed"]}`)}}); err != nil {
		t.Fatal(err)
	}
	check("Lookup", "contract has changed")
	if _, err := remote.RegisterHost(host, "host", []tools.Spec{{Name: "Lookup", LLMName: ptr("Other")}}); err != nil {
		t.Fatal(err)
	}
	check("Lookup", "contract has changed")
	check("Other", "unknown tool")
	remote.Drop(host, "offline")
	check("Lookup", "Tool host is not available: host")
	noop, err := service.Update(ctx, id, UpdateOptions{ToolsRemove: ptr([]string{ref, "Read"}), ToolsAdd: ptr([]string{"default.Read", ref, ref})})
	if err != nil || !slices.Equal(noop.SelectedTools, before.SelectedTools) || len(noop.Messages) != 1 {
		t.Fatalf("noop: %+v %v", noop.Messages, err)
	}
	other, err := remote.Attach("other", remoteFixtureSender{})
	if err != nil {
		t.Fatal(err)
	}
	if _, err = remote.RegisterHost(other, "other", []tools.Spec{{Name: "Lookup"}}); err != nil {
		t.Fatal(err)
	}
	for _, update := range []UpdateOptions{
		{ToolsRemove: ptr([]string{ref}), ToolsAdd: ptr([]string{"Write", "other.Lookup"}), Title: ptr("partial")},
		{Tools: ptr([]string{"Write", "missing"})},
		{Agent: ptr("probe-agent"), Tools: ptr([]string{"other.Lookup"})},
	} {
		if _, err := service.Update(ctx, id, update); !errors.Is(err, ErrInvalidInput) {
			t.Fatalf("failed batch: %v", err)
		}
		snap, err := service.Get(ctx, id)
		if err != nil || !reflect.DeepEqual(snap.Messages, noop.Messages) || !reflect.DeepEqual(snap.Metadata, noop.Metadata) {
			t.Fatal("batch changed state", err)
		}
	}
	removed, err := service.Update(ctx, id, UpdateOptions{ToolsRemove: ptr([]string{"default.Read", ref})})
	if err != nil || len(removed.SelectedTools) != 0 || len(removed.Messages) != 2 {
		t.Fatal(removed.Messages, err)
	}
	check("Lookup", "Tool is not selected: "+ref)
	check("Read", "Tool is not selected: Read")
	if _, err := service.Update(ctx, id, UpdateOptions{ToolsAdd: ptr([]string{"other.Lookup"})}); !errors.Is(err, ErrInvalidInput) {
		t.Fatalf("shadowed frozen name: %v", err)
	}
	if _, err := service.Update(ctx, id, UpdateOptions{ToolsAdd: ptr([]string{"Write"})}); err != nil {
		t.Fatal(err)
	}
	admitted, err := turn.ResolveTool(ctx, "Write", ToolAdmission{})
	if err != nil || !slices.Equal(admitted.Tools.Refs(), []string{"Write"}) {
		t.Fatal(admitted.Tools.Refs(), err)
	}
	close(finish)
	awaitEvent(t, ctx, events, "done")
	if _, err := turn.ResolveTool(ctx, "Write", ToolAdmission{}); !errors.Is(err, ErrStaleTurn) {
		t.Fatal(err)
	}
}

func TestRefOnlySessionEstablishesBaselineWithoutGuessing(t *testing.T) {
	ctx := testContext(t)
	registry, remote, host := selectionRegistry(t)
	remote.Drop(host, "offline")
	service, _, root := fileService(t, ctx, Options{Tools: registry, RunAside: func(context.Context, AsideRequest, func(string, string)) (AsideResult, error) {
		return AsideResult{}, nil
	}})
	const id = "ref-only"
	seedHistory(t, root, id, `{"tools":["Read","host.Lookup"]}`, `{"role":"user","uuid":"seed","content":"seed"}`)
	if _, err := service.Resume(ctx, id, Override{}); err != nil {
		t.Fatal(err)
	}
	aside := func() {
		t.Helper()
		if _, err := service.Aside(ctx, id, "aside", "test", conversation.Message{Role: conversation.RoleUser, Content: ptr("aside")}); err != nil {
			t.Fatal(err)
		}
	}
	check := func(count int) {
		t.Helper()
		snap, err := service.Get(ctx, id)
		if err != nil || len(snap.Execution.Declarations) != count || len(snap.Messages) != 1 || !slices.Equal(snap.SelectedTools, []string{"Read", "host.Lookup"}) {
			t.Fatalf("declared=%v messages=%v err=%v", snap.Execution.Declarations, snap.Messages, err)
		}
	}
	aside()
	check(1)
	host, err := remote.Attach("host", remoteFixtureSender{})
	if err != nil {
		t.Fatal(err)
	}
	if _, err = remote.RegisterHost(host, "host", []tools.Spec{{Name: "Lookup", LLMName: ptr("Read")}}); err != nil {
		t.Fatal(err)
	}
	aside()
	check(1)
	if _, err = remote.RegisterHost(host, "host", []tools.Spec{{Name: "Lookup", LLMName: ptr("Exact")}}); err != nil {
		t.Fatal(err)
	}
	aside()
	check(2)
	remote.Drop(host, "offline")
	if _, err := service.Release(ctx, id); err != nil {
		t.Fatal(err)
	}
	snap, err := service.Resume(ctx, id, Override{})
	if err != nil || snap.Execution.Declarations[0].Name != "Exact" || !slices.Equal(snap.ToolNames, []string{"Read"}) {
		t.Fatal(snap.Execution, err)
	}
	check(2)
}

func TestToolSnapshotDamageFencesColdOwner(t *testing.T) {
	for _, kind := range []string{"corrupt", "permission", "mismatch", "missing"} {
		t.Run(kind, func(t *testing.T) {
			ctx := testContext(t)
			registry, _, _ := selectionRegistry(t)
			service, store, root := fileService(t, ctx, Options{Tools: registry})
			const id = "damaged-tools"
			if _, err := service.Create(ctx, CreateOptions{ID: ptr(id), Override: Override{Tools: ptr([]string{"host.Lookup"})}}); err != nil {
				t.Fatal(err)
			}
			if _, err := service.Release(ctx, id); err != nil {
				t.Fatal(err)
			}
			path := filepath.Join(root, id, "tool-window-a.json")
			switch kind {
			case "permission":
				if os.Geteuid() == 0 {
					t.Skip("requires file permissions")
				}
				if err := os.Chmod(path, 0); err != nil {
					t.Fatal(err)
				}
			case "corrupt":
				if err := os.WriteFile(path, []byte(`{`), 0600); err != nil {
					t.Fatal(err)
				}
			case "missing":
				if err := os.Remove(path); err != nil {
					t.Fatal(err)
				}
			case "mismatch":
				meta, err := store.LoadMetadata(id)
				if err != nil {
					t.Fatal(err)
				}
				meta.Tools = ptr([]string{"Write"})
				if err := store.SaveMetadata(id, *meta); err != nil {
					t.Fatal(err)
				}
			}
			before, err := store.LoadMetadata(id)
			if err != nil {
				t.Fatal(err)
			}
			if _, err := service.Resume(ctx, id, Override{Tools: ptr([]string{"Read"})}); !errors.Is(err, storage.ErrMetadataUnavailable) || kind == "permission" && !errors.Is(err, os.ErrPermission) {
				t.Fatalf("resume: %v", err)
			}
			after, err := store.LoadMetadata(id)
			if err != nil || !reflect.DeepEqual(before, after) {
				t.Fatal("replaced unreadable selection", err)
			}
		})
	}
}

func TestToolWindowSurvivesBranchAndCommittedCompact(t *testing.T) {
	ctx := testContext(t)
	registry, remote, host := selectionRegistry(t)
	var requests []Execution
	service, _, root := fileService(t, ctx, Options{Tools: registry, Summarize: func(_ context.Context, request CompactRequest) (Summary, error) {
		requests = append(requests, request.Execution)
		return Summary{Text: "<summary>kept</summary>"}, nil
	}})
	const id = "tool-branches"
	seedHistory(t, root, id, `{"tools":["Read","host.Lookup"]}`, `{"uuid":"a","role":"user","content":"seed"}`, `{"uuid":"b","role":"user","parent_uuid":"a","content":"cut"}`)
	initial, err := service.Resume(ctx, id, Override{})
	if err != nil {
		t.Fatal(err)
	}
	remote.Drop(host, "offline")
	updated, err := service.Update(ctx, id, UpdateOptions{Tools: ptr([]string{"host.Lookup", "Write"})})
	if err != nil {
		t.Fatal(err)
	}
	if len(updated.Messages) != 3 || !strings.Contains(updated.Messages[2].Text(), "Removed: Read") || !strings.Contains(updated.Messages[2].Text(), `"name": "Lookup"`) {
		t.Fatal(updated.Messages)
	}
	check := func(snap Snapshot) {
		t.Helper()
		if !reflect.DeepEqual(snap.Execution.Declarations, initial.Execution.Declarations) || !slices.Equal(snap.ToolNames, []string{"Write"}) || !slices.Equal(snap.SelectedTools, updated.SelectedTools) || snap.Messages[len(snap.Messages)-1].Text() != updated.Messages[2].Text() {
			t.Fatal("branch restored stale state", snap.Execution, snap.Messages)
		}
	}
	cold := func(id string) Snapshot {
		t.Helper()
		if _, err := service.Release(ctx, id); err != nil {
			t.Fatal(err)
		}
		snap, err := service.Resume(ctx, id, Override{})
		if err != nil {
			t.Fatal(err)
		}
		return snap
	}
	for _, target := range []string{"current", "b"} {
		child, err := service.Fork(ctx, id, target)
		if err != nil {
			t.Fatal(err)
		}
		check(child.Session)
		check(cold(child.Session.ID))
	}
	if _, err := service.Rewind(ctx, id, "b"); err != nil {
		t.Fatal(err)
	}
	check(cold(id))
	for range 2 {
		if _, err := service.Compact(ctx, id, ""); err != nil {
			t.Fatal(err)
		}
		snap := cold(id)
		if len(snap.Messages) != 1 || len(snap.Execution.Declarations) != 2 || snap.Execution.Declarations[0].Name != "Lookup" || snap.Execution.Declarations[1].Name != "Write" {
			t.Fatal("stale prefix", snap.Execution.Declarations)
		}
	}
	if !reflect.DeepEqual(requests[0].Declarations, initial.Execution.Declarations) || requests[1].Declarations[1].Name != "Write" {
		t.Fatal("wrong compact prefix")
	}
}

func TestToolSnapshotStageFailureDoesNotPublish(t *testing.T) {
	ctx := testContext(t)
	registry, _, _ := selectionRegistry(t)
	service, store, root := fileService(t, ctx, Options{Tools: registry})
	const id = "staging"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id), Override: Override{Tools: ptr([]string{"unknown"})}}); !errors.Is(err, ErrInvalidInput) {
		t.Fatal(err)
	}
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id), Override: Override{Tools: ptr([]string{"Read"})}}); err != nil {
		t.Fatal(err)
	}
	events := serviceWatcher(t, ctx, service, id, "watcher")
	if err := service.Post(ctx, id, Input{RequestID: "turn", Content: "seed"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "done")
	path := filepath.Join(root, id, "tool-window-b.json")
	if err := os.Mkdir(path, 0700); err != nil {
		t.Fatal(err)
	}
	change := UpdateOptions{Title: ptr("new"), ToolsAdd: ptr([]string{"host.Lookup"})}
	if _, err := service.Update(ctx, id, change); err == nil {
		t.Fatal("failed stage was published")
	}
	saved, err := store.LoadMetadata(id)
	if err != nil || !slices.Equal(value(saved.Tools), []string{"Read"}) || value(saved.SessionName) == "new" {
		t.Fatal("selection changed on disk", err)
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	retry, err := service.Update(ctx, id, change)
	if err != nil || len(retry.Messages) != 2 || !strings.Contains(retry.Messages[1].Text(), "Added: Lookup") {
		t.Fatal(retry.Messages, err)
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Fork(ctx, id, "current"); !errors.Is(err, storage.ErrMetadataUnavailable) {
		t.Fatal(err)
	}
	if _, err := service.Update(ctx, id, UpdateOptions{Tools: ptr([]string{})}); !errors.Is(err, storage.ErrMetadataUnavailable) {
		t.Fatal(err)
	}
}

func TestRemoveUnresolvedRecordedRef(t *testing.T) {
	ctx := testContext(t)
	service, _, root := fileService(t, ctx, Options{Tools: admissionTools(t)})
	const id = "never-online"
	seedHistory(t, root, id, `{"tools":["Read","offline.fetch"]}`, `{"uuid":"a","role":"user","content":"seed"}`)
	if _, err := service.Resume(ctx, id, Override{}); err != nil {
		t.Fatal(err)
	}
	for range 2 {
		snap, err := service.Update(ctx, id, UpdateOptions{ToolsRemove: ptr([]string{"offline.fetch"})})
		if err != nil || len(snap.Messages) != 2 || !strings.Contains(snap.Messages[1].Text(), "Removed: offline.fetch") || !slices.Equal(snap.SelectedTools, []string{"Read"}) {
			t.Fatal(snap.Messages, err)
		}
	}
}

func TestUnreadableInactiveToolSlotBlocksPublication(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("requires enforced file permissions")
	}
	ctx := testContext(t)
	service, store, root := fileService(t, ctx, Options{Tools: admissionTools(t)})
	const id = "inactive-slot"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id), Override: Override{Tools: ptr([]string{"Read"})}}); err != nil {
		t.Fatal(err)
	}
	watcher := serviceWatcher(t, ctx, service, id, "watcher")
	if err := service.Post(ctx, id, Input{RequestID: "seed", Content: "hello"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, watcher, "done")
	service.Unsubscribe(ctx, id, "watcher")
	before, err := service.Update(ctx, id, UpdateOptions{ToolsAdd: ptr([]string{"Write"})})
	if err != nil || !strings.HasPrefix(before.Metadata.ToolSnapshot, "b") || len(before.Messages) != 2 {
		t.Fatal(before.Messages, err)
	}
	path := filepath.Join(root, id, "tool-window-a.json")
	original, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(path, 0); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Update(ctx, id, UpdateOptions{ToolsRemove: ptr([]string{"Write"}), Yolo: ptr(true)}); !errors.Is(err, os.ErrPermission) {
		t.Fatalf("expected permission failure: %v", err)
	}
	after, err := os.Stat(path)
	if err != nil || after.Mode().Perm() != 0 || !os.SameFile(original, after) {
		t.Fatalf("unreadable snapshot was changed: %v %v", after, err)
	}
	saved, err := store.LoadMetadata(id)
	if err != nil || saved.ToolSnapshot != before.Metadata.ToolSnapshot {
		t.Fatalf("changed pointer: %+v %v", saved, err)
	}
	check := func(snap Snapshot, err error) {
		t.Helper()
		if err != nil || !reflect.DeepEqual(snap.Messages, before.Messages) || snap.Execution.Yolo || !slices.Equal(snap.SelectedTools, []string{"Read", "Write"}) || !reflect.DeepEqual(snap.Execution.Declarations, before.Execution.Declarations) {
			t.Fatalf("published failed update: %+v %v", snap, err)
		}
	}
	check(service.Get(ctx, id))
	if release, err := service.Release(ctx, id); err != nil || !release.Released {
		t.Fatal(release, err)
	}
	check(service.Resume(ctx, id, Override{}))
}

func TestTemplateHostDoesNotExpandPublishedRefs(t *testing.T) {
	ctx := testContext(t)
	registry, remote, host := selectionRegistry(t)
	remote.Drop(host, "offline")
	config, issues := settings.Validate(map[string]any{
		"providers": []any{map[string]any{"name": "probe", "base_url": "http://127.0.0.1:9", "api_key": "test", "models": []any{map[string]any{"name": "model"}}}},
		"agents":    []any{map[string]any{"name": "delayed", "model": "model", "tools": []any{"default.Read", "Read", "host.Lookup"}}},
	})
	if config == nil {
		t.Fatal(issues)
	}
	service, store, _ := fileService(t, ctx, Options{Tools: registry, Config: func() *settings.Config { return config }, Run: func(ctx context.Context, turn *Turn) Result {
		if err := turn.CommitInput(ctx); err != nil {
			return Result{Err: err}
		}
		_, err := turn.Execution(ctx)
		return Result{Err: err}
	}})
	for _, id := range []string{"hot", "empty"} {
		snap, err := service.Create(ctx, CreateOptions{ID: &id})
		if err != nil || !slices.Equal(snap.SelectedTools, []string{"Read", "host.Lookup"}) || !slices.Equal(snap.ToolNames, []string{"Read"}) {
			t.Fatalf("initial selection: %+v %v", snap, err)
		}
	}
	post := func(id, request string) {
		t.Helper()
		events := serviceWatcher(t, ctx, service, id, "observer")
		if err := service.Post(ctx, id, Input{RequestID: request, Content: request}); err != nil {
			t.Fatal(err)
		}
		if result := awaitEvent(t, ctx, events, "done").Data.(Result); result.Err != nil {
			t.Fatal(result.Err)
		}
		service.Unsubscribe(ctx, id, "observer")
	}
	post("hot", "before")
	host, err := remote.Attach("host", remoteFixtureSender{})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := remote.RegisterHost(host, "host", []tools.Spec{{Name: "Lookup"}}); err != nil {
		t.Fatal(err)
	}
	for _, id := range []string{"hot", "empty"} {
		post(id, "after")
		log, err := store.OpenLog(id)
		if err != nil {
			t.Fatal(err)
		}
		meta, err := store.LoadMetadata(id)
		if err != nil {
			t.Fatal(err)
		}
		data, err := meta.ReadTools(log)
		log.Seal()
		if err != nil {
			t.Fatal(err)
		}
		want := []string{"Read"}
		if id == "empty" {
			want = append(want, "host.Lookup")
		}
		var w toolWindow
		if err := json.Unmarshal(data, &w); err != nil || !slices.Equal(w.Published, want) || w.Catalog["host.Lookup"].Name != "Lookup" {
			t.Fatalf("%s: published=%v %v", id, w.Published, err)
		}
		if _, err := service.Release(ctx, id); err != nil {
			t.Fatal(err)
		}
		restored, err := service.Resume(ctx, id, Override{})
		if err != nil || !slices.Equal(restored.ToolNames, []string{"Lookup", "Read"}) || len(restored.Execution.Declarations) != len(want) {
			t.Fatalf("%s after eviction: %+v %v", id, restored, err)
		}
	}
}
