package session

import (
	"context"
	"encoding/json"
	"errors"
	"slices"
	"strings"
	"sync"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

type remoteFixtureSender struct{}

func (remoteFixtureSender) SendToolCall(context.Context, tools.RemoteRequest) error {
	return errors.New("unexpected tool dispatch in selection test")
}

func selectionRegistry(t *testing.T) (*tools.Registry, *tools.Remote, *tools.Host) {
	t.Helper()
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	remote := tools.NewRemote(registry, nil)
	host, err := remote.Attach("host", remoteFixtureSender{})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := remote.RegisterBatch(host, []tools.Spec{{Name: "Lookup"}}); err != nil {
		t.Fatal(err)
	}
	return registry, remote, host
}

func TestIncrementalToolSelectionKeepsOfflineAndUserRemovals(t *testing.T) {
	ctx := testContext(t)
	registry, remote, host := selectionRegistry(t)
	service, store, _ := fileService(t, ctx, Options{Tools: registry})
	const id = "incremental-selection"
	if _, err := service.Create(ctx, CreateOptions{
		ID: ptr(id), Override: Override{Tools: ptr([]string{"Read", "host.Lookup"})},
	}); err != nil {
		t.Fatal(err)
	}
	remote.Drop(host, "offline")
	snapshot, err := service.Update(ctx, id, UpdateOptions{ToolsAdd: ptr([]string{"Write"})})
	if err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(snapshot.Execution.SelectedTools, []string{"Read", "host.Lookup", "Write"}) ||
		!slices.Equal(snapshot.Execution.Tools.Refs(), []string{"Read", "Write"}) {
		t.Fatalf("offline selection: selected=%v available=%v", snapshot.Execution.SelectedTools, snapshot.Execution.Tools.Refs())
	}
	if err := service.Close(ctx); err != nil {
		t.Fatal(err)
	}
	reloaded, err := func() (Snapshot, error) {
		svc := NewService(ctx, Options{
			File: store, Config: service.options.Config, Tools: registry,
			Run: func(ctx context.Context, turn *Turn) Result { return Result{Err: turn.CommitInput(ctx)} },
		})
		closeLifecycleService(t, svc)
		return svc.Resume(ctx, id, Override{})
	}()
	if err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(reloaded.Execution.SelectedTools, []string{"Read", "host.Lookup", "Write"}) ||
		!slices.Equal(reloaded.Execution.Tools.Refs(), []string{"Read", "Write"}) {
		t.Fatalf("cold offline selection: selected=%v available=%v", reloaded.Execution.SelectedTools, reloaded.Execution.Tools.Refs())
	}

	registry2, _, host2 := selectionRegistry(t)
	service2, _, _ := fileService(t, ctx, Options{Tools: registry2})
	const second = "user-removal"
	if _, err := service2.Create(ctx, CreateOptions{
		ID: ptr(second), Override: Override{Tools: ptr([]string{"Read", "host.Lookup"})},
	}); err != nil {
		t.Fatal(err)
	}
	removed, err := service2.Update(ctx, second, UpdateOptions{ToolsRemove: ptr([]string{"host.Lookup"})})
	if err != nil || !slices.Equal(removed.Execution.SelectedTools, []string{"Read"}) {
		t.Fatalf("remove: selected=%v err=%v", removed.Execution.SelectedTools, err)
	}
	added, err := service2.Update(ctx, second, UpdateOptions{ToolsAdd: ptr([]string{"Write"})})
	if err != nil || !slices.Equal(added.Execution.SelectedTools, []string{"Read", "Write"}) {
		t.Fatalf("add after removal: selected=%v err=%v", added.Execution.SelectedTools, err)
	}
	_ = host2
}

func TestConcurrentIncrementalToolUpdatesDoNotClobber(t *testing.T) {
	ctx := testContext(t)
	registry, _, _ := selectionRegistry(t)
	service, _, _ := fileService(t, ctx, Options{Tools: registry})
	const id = "concurrent-selection"
	if _, err := service.Create(ctx, CreateOptions{
		ID: ptr(id), Override: Override{Tools: ptr([]string{"Read"})},
	}); err != nil {
		t.Fatal(err)
	}
	var wg sync.WaitGroup
	errs := make(chan error, 2)
	for _, ref := range []string{"Write", "Bash"} {
		wg.Add(1)
		go func(ref string) {
			defer wg.Done()
			_, err := service.Update(ctx, id, UpdateOptions{ToolsAdd: ptr([]string{ref})})
			errs <- err
		}(ref)
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		if err != nil {
			t.Fatal(err)
		}
	}
	snapshot, err := service.Get(ctx, id)
	if err != nil {
		t.Fatal(err)
	}
	for _, ref := range []string{"Read", "Write", "Bash"} {
		if !slices.Contains(snapshot.Execution.SelectedTools, ref) {
			t.Fatalf("lost concurrent add %q: %v", ref, snapshot.Execution.SelectedTools)
		}
	}
	if len(snapshot.Execution.SelectedTools) != 3 {
		t.Fatalf("selected = %v", snapshot.Execution.SelectedTools)
	}
}

func TestRuntimeNameConflictKeepsUnconflictedToolsAndVisibleNotice(t *testing.T) {
	ctx := testContext(t)
	registry, remote, host := selectionRegistry(t)
	executions := make(chan Execution, 4)
	service, _, _ := fileService(t, ctx, Options{
		Tools: registry,
		Run: func(ctx context.Context, turn *Turn) Result {
			if err := turn.CommitInput(ctx); err != nil {
				return Result{Err: err}
			}
			execution, err := turn.Execution(ctx)
			executions <- execution
			return Result{Err: err}
		},
	})
	const id = "runtime-conflict"
	if _, err := service.Create(ctx, CreateOptions{
		ID: ptr(id), Override: Override{Tools: ptr([]string{"host.Lookup", "Read"})},
	}); err != nil {
		t.Fatal(err)
	}
	if _, err := remote.RegisterBatch(host, []tools.Spec{{Name: "Lookup", LLMName: ptr("Read")}}); err != nil {
		t.Fatal(err)
	}
	snapshot, err := service.Get(ctx, id)
	if err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(snapshot.Execution.Tools.Refs(), []string{"Read"}) ||
		!slices.Equal(snapshot.Execution.SelectedTools, []string{"host.Lookup", "Read"}) ||
		!strings.Contains(snapshot.Execution.toolConflict, "LLM name collision") ||
		len(snapshot.Execution.Declarations) != 1 || snapshot.Execution.Declarations[0].Name != "Read" {
		t.Fatalf("conflict snapshot: tools=%v selected=%v conflict=%q decls=%v",
			snapshot.Execution.Tools.Refs(), snapshot.Execution.SelectedTools, snapshot.Execution.toolConflict, snapshot.Execution.Declarations)
	}
	owner, err := service.hot(id)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := invoke(ctx, owner, func(st *state) (bool, error) {
		if len(st.managed.binding.executable) != 2 {
			t.Fatalf("read-only snapshot mutated binding: %+v", st.managed.binding.executable)
		}
		return true, nil
	}); err != nil {
		t.Fatal(err)
	}
	events := serviceWatcher(t, ctx, service, id, "observer")
	if err := service.Post(ctx, id, Input{RequestID: "conflict-turn", Content: "continue"}); err != nil {
		t.Fatal(err)
	}
	select {
	case execution := <-executions:
		if !slices.Equal(execution.Tools.Refs(), []string{"Read"}) ||
			!slices.Equal(execution.SelectedTools, []string{"host.Lookup", "Read"}) ||
			!strings.Contains(execution.toolConflict, "LLM name collision") {
			t.Fatalf("turn execution: tools=%v selected=%v conflict=%q",
				execution.Tools.Refs(), execution.SelectedTools, execution.toolConflict)
		}
	case <-ctx.Done():
		t.Fatal("turn execution timed out")
	}
	notice := awaitNotice(t, ctx, events)
	if !strings.Contains(notice, "LLM name collision") {
		t.Fatalf("notice = %q", notice)
	}
	awaitEvent(t, ctx, events, "done")
}

func awaitNotice(t *testing.T, ctx context.Context, events <-chan Event) string {
	t.Helper()
	for {
		select {
		case event := <-events:
			if event.Type != "notice" {
				continue
			}
			data, ok := event.Data.(map[string]any)
			if !ok {
				t.Fatalf("notice data: %#v", event.Data)
			}
			message, _ := data["message"].(string)
			return message
		case <-ctx.Done():
			t.Fatal("waiting for notice timed out")
			return ""
		}
	}
}

func TestHostLifecycleToolsReachAllExecutionConsumers(t *testing.T) {
	ctx := testContext(t)
	registry, remote, host := selectionRegistry(t)
	seen := make(chan Execution, 8)
	asideExec := make(chan Execution, 2)
	summaries := make(chan Execution, 2)
	service, store, root := fileService(t, ctx, Options{
		Tools: registry,
		Run: func(ctx context.Context, turn *Turn) Result {
			if err := turn.CommitInput(ctx); err != nil {
				return Result{Err: err}
			}
			execution, err := turn.Execution(ctx)
			seen <- execution
			return Result{Err: err}
		},
		Summarize: func(_ context.Context, request CompactRequest) (Summary, error) {
			summaries <- request.Execution
			return Summary{Text: "summary"}, nil
		},
		RunAside: func(_ context.Context, request AsideRequest, _ func(string, string)) (AsideResult, error) {
			asideExec <- request.Execution
			return AsideResult{Content: "aside"}, nil
		},
	})
	const id = "consumer-tools"
	if _, err := service.Create(ctx, CreateOptions{
		ID: ptr(id), Override: Override{Tools: ptr([]string{"Read", "host.Lookup"})},
	}); err != nil {
		t.Fatal(err)
	}
	// Seed one turn so compact/fork have history and declared tools.
	if err := service.Post(ctx, id, Input{RequestID: "seed", Content: "seed"}); err != nil {
		t.Fatal(err)
	}
	<-seen
	service.Unsubscribe(ctx, id, "noop")
	remote.Drop(host, "offline")
	// Read-only snapshot must expose fresh availability without mutating binding.
	snapshot, err := service.Get(ctx, id)
	if err != nil || !slices.Equal(snapshot.Execution.Tools.Refs(), []string{"Read"}) ||
		!slices.Equal(snapshot.Execution.SelectedTools, []string{"Read", "host.Lookup"}) {
		t.Fatalf("snapshot after drop: %+v %v", snapshot.Execution, err)
	}
	if err := service.Post(ctx, id, Input{RequestID: "turn", Content: "next"}); err != nil {
		t.Fatal(err)
	}
	select {
	case execution := <-seen:
		if !slices.Equal(execution.Tools.Refs(), []string{"Read"}) {
			t.Fatalf("turn execution: %v", execution.Tools.Refs())
		}
	case <-ctx.Done():
		t.Fatal("turn timed out")
	}
	if _, err := service.Compact(ctx, id, ""); err != nil && !errors.Is(err, ErrInvalidInput) {
		t.Fatal(err)
	}
	select {
	case execution := <-summaries:
		if !slices.Equal(execution.Tools.Refs(), []string{"Read"}) {
			t.Fatalf("compact execution: %v", execution.Tools.Refs())
		}
	case <-ctx.Done():
		t.Fatal("compact timed out")
	}
	tail := conversation.Message{Role: "user"}
	if content := "aside"; content != "" {
		tail.Content = &content
	}
	if _, err := service.Aside(ctx, id, "req-aside", "check", tail); err != nil {
		t.Fatal(err)
	}
	select {
	case execution := <-asideExec:
		if !slices.Equal(execution.Tools.Refs(), []string{"Read"}) {
			t.Fatalf("aside execution: %v", execution.Tools.Refs())
		}
	case <-ctx.Done():
		t.Fatal("aside timed out")
	}
	var attached Execution
	err = service.Subscribe(ctx, ctx, id, "attach-live", false, nil, func(batch ...Event) bool {
		for _, event := range batch {
			if event.Type == "session_init" {
				attached = event.Data.(Snapshot).Execution
			}
		}
		return true
	})
	if err != nil || !slices.Equal(attached.Tools.Refs(), []string{"Read"}) {
		t.Fatalf("non-replay attach: %v %v", attached.Tools.Refs(), err)
	}
	branch, err := service.Fork(ctx, id, "current")
	if err != nil {
		t.Fatal(err)
	}
	meta, err := store.LoadMetadata(branch.Session.ID)
	if err != nil || meta == nil || meta.Tools == nil ||
		!slices.Equal(*meta.Tools, []string{"Read", "host.Lookup"}) {
		t.Fatalf("fork stable selection: %+v %v", meta, err)
	}
	if !slices.Equal(branch.Session.Execution.Tools.Refs(), []string{"Read"}) {
		t.Fatalf("fork execution: %v", branch.Session.Execution.Tools.Refs())
	}
	_ = root
}

func TestIncrementalToolUpdateValidationAndIdempotentAdd(t *testing.T) {
	ctx := testContext(t)
	registry, _, _ := selectionRegistry(t)
	service, _, _ := fileService(t, ctx, Options{Tools: registry})
	const id = "incremental-validation"
	if _, err := service.Create(ctx, CreateOptions{
		ID: ptr(id), Override: Override{Tools: ptr([]string{"Read"})},
	}); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name   string
		update UpdateOptions
		want   string
	}{
		{"full and incremental", UpdateOptions{Tools: ptr([]string{"Read"}), ToolsAdd: ptr([]string{"Write"})}, "cannot be combined with tools_add"},
		{"incremental and agent", UpdateOptions{ToolsRemove: ptr([]string{"Read"}), Agent: ptr("probe-agent")}, "cannot be combined with agent"},
		{"empty reference", UpdateOptions{ToolsAdd: ptr([]string{""})}, "invalid tool reference"},
	} {
		_, err := service.Update(ctx, id, tc.update)
		if !errors.Is(err, ErrInvalidInput) || !strings.Contains(err.Error(), tc.want) {
			t.Fatalf("%s: %v", tc.name, err)
		}
	}
	unchanged, err := service.Update(ctx, id, UpdateOptions{ToolsAdd: ptr([]string{"Read"})})
	if err != nil || !slices.Equal(unchanged.Execution.SelectedTools, []string{"Read"}) {
		t.Fatalf("idempotent add: selected=%v err=%v", unchanged.Execution.SelectedTools, err)
	}
	if _, err := service.Update(ctx, id, UpdateOptions{ToolsAdd: ptr([]string{"missing"})}); !errors.Is(err, ErrInvalidInput) || !strings.Contains(err.Error(), "cannot resolve tool reference") {
		t.Fatalf("unresolved add: %v", err)
	}
}

func TestRemoteSchemaChangeRefreshesDeclarations(t *testing.T) {
	ctx := testContext(t)
	registry, remote, host := selectionRegistry(t)
	service, _, _ := fileService(t, ctx, Options{Tools: registry})
	const id = "schema-refresh"
	if _, err := service.Create(ctx, CreateOptions{
		ID: ptr(id), Override: Override{Tools: ptr([]string{"host.Lookup"})},
	}); err != nil {
		t.Fatal(err)
	}
	before, err := service.Get(ctx, id)
	if err != nil || len(before.Execution.Declarations) != 1 {
		t.Fatalf("before: %+v, %v", before.Execution.Declarations, err)
	}
	schema := json.RawMessage(`{"type":"object","properties":{"value":{"type":"integer","const":9007199254740993}}}`)
	if _, err := remote.RegisterBatch(host, []tools.Spec{{Name: "Lookup", InputSchema: schema}}); err != nil {
		t.Fatal(err)
	}
	after, err := service.Get(ctx, id)
	if err != nil || len(after.Execution.Declarations) != 1 ||
		!slices.Equal(after.Execution.Tools.Refs(), []string{"host.Lookup"}) ||
		!strings.Contains(string(after.Execution.Declarations[0].OpenAI), "9007199254740993") {
		t.Fatalf("after: declarations=%+v err=%v", after.Execution.Declarations, err)
	}
}

func TestForkNormalizesNilTemplateSelection(t *testing.T) {
	ctx := testContext(t)
	cfg, issues := settings.Validate(map[string]any{
		"providers": []any{map[string]any{"name": "probe", "base_url": "http://127.0.0.1:9", "api_key": "test", "models": []any{map[string]any{"name": "model"}}}},
		"agents":    []any{map[string]any{"name": "probe-agent", "model": "model", "system_prompt": "test prompt"}},
	})
	if cfg == nil {
		t.Fatalf("invalid config: %+v", issues)
	}
	service, store, root := fileService(t, ctx, Options{Config: func() *settings.Config { return cfg }})
	const id = "fork-empty-selection"
	seedHistory(t, root, id, `{"template_name":"deleted-template"}`, `{"uuid":"u1","role":"user","content":"hello"}`)
	if _, err := service.Resume(ctx, id, Override{}); err != nil {
		t.Fatal(err)
	}
	branch, err := service.Fork(ctx, id, "current")
	if err != nil {
		t.Fatal(err)
	}
	meta, err := store.LoadMetadata(branch.Session.ID)
	if err != nil || meta == nil || meta.Tools == nil || len(*meta.Tools) != 0 {
		t.Fatalf("fork metadata tools: %+v, %v", meta, err)
	}
	if branch.Session.Execution.SelectedTools == nil || len(branch.Session.Execution.SelectedTools) != 0 {
		t.Fatalf("fork selected tools = %#v", branch.Session.Execution.SelectedTools)
	}
}
