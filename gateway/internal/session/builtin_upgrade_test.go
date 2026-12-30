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
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

// Use the registry's Spec encoder and the session's snapshot writer to model
// an earlier Read parameter description and default without changing the binary.
func seedBuiltinUpgrade(t *testing.T, store *storage.FileStore, root, id string, history ...string) {
	t.Helper()
	registry := tools.NewRegistry()
	remote := tools.NewRemote(registry, nil)
	host, err := remote.Attach("fixture", remoteFixtureSender{})
	if err != nil {
		t.Fatal(err)
	}
	spec := tools.Spec{Name: "Read", Params: []tools.Param{
		{Name: "path", Type: "string"},
		{Name: "limit", Type: "integer", Default: json.RawMessage(`1`), Description: "old limit"},
	}}
	if _, err := remote.RegisterHost(host, "fixture", []tools.Spec{spec}); err != nil {
		t.Fatal(err)
	}
	old, ok := registry.Resolve("fixture.Read")
	if !ok {
		t.Fatal("missing fixture declaration")
	}
	remote.Drop(host, "finished")
	seedHistory(t, root, id, `{}`, history...)
	log, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	defer log.Seal()
	b := binding{window: toolWindow{Selected: []string{"Read"}, Catalog: map[string]tools.Declaration{"Read": old.PublicDeclaration()}}}
	b.resetDeclarations()
	meta := storage.Metadata{}
	if _, err := b.stageTools(log, &meta); err != nil {
		t.Fatal(err)
	}
	if err := store.SaveMetadata(id, meta); err != nil {
		t.Fatal(err)
	}
}

func TestBuiltinUpgradePreservesPrefixAndUsesCurrentHandler(t *testing.T) {
	ctx := testContext(t)
	registry := admissionTools(t)
	const id = "upgraded"
	work := t.TempDir()
	if err := os.WriteFile(filepath.Join(work, "note"), []byte("first\nsecond\n"), 0600); err != nil {
		t.Fatal(err)
	}
	summaries := make(chan Execution, 3)
	service, store, root := fileService(t, ctx, Options{Tools: registry, Summarize: func(_ context.Context, r CompactRequest) (Summary, error) {
		summaries <- r.Execution
		return Summary{Text: "<summary>ok</summary>"}, nil
	}})
	// The prior writer compacted without changing its declarations. Its snapshot
	// still names the previous root, so recovery must use its recorded schema.
	seedBuiltinUpgrade(t, store, root, id, confirmedInput,
		`{"uuid":"summary","role":"user","sender":"compaction","unzip_last_uuid":"prior","content":"[Compact] prior"}`,
		`{"uuid":"later","parent_uuid":"summary","role":"user","content":"later"}`)
	before, err := service.Resume(ctx, id, Override{})
	if err != nil || len(before.Execution.Declarations) != 1 || !strings.Contains(string(before.Execution.Declarations[0].OpenAI), "old limit") {
		t.Fatal(before, err)
	}
	owner, err := service.hot(id)
	if err != nil {
		t.Fatal(err)
	}
	window, err := invoke(ctx, owner, func(st *state) (toolWindow, error) { return st.managed.binding.window, nil })
	if err != nil {
		t.Fatal(err)
	}
	admitted, err := window.resolve(registry, "Read")
	if err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		args, want string
		success    bool
	}{{`{"path":"note"}`, "second", true}, {`{}`, "missing required argument", false}} {
		result, err := admitted.Execute(ctx, tools.Invocation{CWD: work}, tools.Call{Name: "Read", Arguments: json.RawMessage(tc.args)})
		if err != nil || result.Success != tc.success || !strings.Contains(result.Content, tc.want) {
			t.Fatal(result, err)
		}
	}
	if _, err := service.Rewind(ctx, id, "later"); err != nil {
		t.Fatal(err)
	}
	for _, refs := range [][]string{{}, {"Read"}} {
		snap, err := service.Update(ctx, id, UpdateOptions{Tools: &refs})
		if err != nil || !reflect.DeepEqual(before.Execution.Declarations, snap.Execution.Declarations) {
			t.Fatalf("changed hot prefix: %v %v", snap.Execution.Declarations, err)
		}
	}
	// Two selection changes return the active pointer to A. Block B before compact.
	blocked := filepath.Join(root, id, "tool-window-b.json")
	if err := os.Remove(blocked); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(blocked, 0700); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Compact(ctx, id, ""); !errors.Is(err, os.ErrInvalid) {
		t.Fatalf("expected failed stage: %v", err)
	}
	if err := os.Remove(blocked); err != nil {
		t.Fatal(err)
	}
	failed, err := service.Get(ctx, id)
	if err != nil || len(failed.Messages) != 3 || !reflect.DeepEqual(failed.Execution.Declarations, before.Execution.Declarations) {
		t.Fatal(failed.Messages, err)
	}
	if _, err := service.Compact(ctx, id, ""); err != nil {
		t.Fatal(err)
	}
	for range 2 {
		if got := (<-summaries).Declarations; !reflect.DeepEqual(got, before.Execution.Declarations) {
			t.Fatal("unexpected summary prefix", got)
		}
	}
	after, err := service.Get(ctx, id)
	if err != nil || len(after.Messages) != 1 || after.Messages[0].Sender != conversation.SenderCompaction {
		t.Fatal(after, err)
	}
	checkCurrentRead(t, registry, after)
	if _, err := service.Release(ctx, id); err != nil {
		t.Fatal(err)
	}
	cold, err := service.Resume(ctx, id, Override{})
	if err != nil || !reflect.DeepEqual(cold.Execution.Declarations, after.Execution.Declarations) {
		t.Fatal("cold prefix", cold.Execution.Declarations, err)
	}
	log, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	defer log.Seal()
	data, err := cold.Metadata.ReadTools(log)
	if err != nil {
		t.Fatal(err)
	}
	var saved toolWindow
	if err := json.Unmarshal(data, &saved); err != nil || saved.Root == "" || saved.Root != cold.Messages[0].UnzipLastUUID || strings.Contains(string(data), "old limit") {
		t.Fatalf("unsaved compact prefix %s %v", data, err)
	}
}

func checkCurrentRead(t *testing.T, r *tools.Registry, s Snapshot) {
	t.Helper()
	current, _ := r.Resolve("Read")
	want := toolWindow{Catalog: map[string]tools.Declaration{"Read": current.PublicDeclaration()}}
	if !slices.Equal(s.SelectedTools, []string{"Read"}) || !reflect.DeepEqual(s.Execution.Declarations, want.project(s.SelectedTools)) {
		t.Fatalf("stale builtin %s: %+v", s.ID, s.Execution.Declarations)
	}
}

func TestBuiltinUpgradeNewWindows(t *testing.T) {
	ctx := testContext(t)
	registry := admissionTools(t)
	service, store, root := fileService(t, ctx, Options{Tools: registry, Config: coverageCompactionConfig(t)})
	seedBuiltinUpgrade(t, store, root, "empty")
	blocked := filepath.Join(root, "empty", "tool-window-b.json")
	if err := os.Mkdir(blocked, 0700); err != nil {
		t.Fatal(err)
	}
	if _, err := service.Resume(ctx, "empty", Override{}); !errors.Is(err, os.ErrInvalid) {
		t.Fatalf("expected failure persisting new baseline: %v", err)
	}
	if err := os.Remove(blocked); err != nil {
		t.Fatal(err)
	}
	empty, err := service.Resume(ctx, "empty", Override{})
	if err != nil {
		t.Fatal(err)
	}
	checkCurrentRead(t, registry, empty)
	seedBuiltinUpgrade(t, store, root, "branch", confirmedInput)
	if _, err := service.Resume(ctx, "branch", Override{}); err != nil {
		t.Fatal(err)
	}
	branch, err := service.Fork(ctx, "branch", "prior")
	if err != nil {
		t.Fatal(err)
	}
	checkCurrentRead(t, registry, branch.Session)
	if _, err := service.Rewind(ctx, "branch", "prior"); err != nil {
		t.Fatal(err)
	}
	rewound, err := service.Get(ctx, "branch")
	if err != nil {
		t.Fatal(err)
	}
	checkCurrentRead(t, registry, rewound)
	const id = "pending-upgrade"
	seedBuiltinUpgrade(t, store, root, id, confirmedInput)
	log, err := store.OpenLog(id)
	if err != nil {
		t.Fatal(err)
	}
	defer log.Seal()
	pending := conversation.PendingCompact{StartUUID: "prior", EndUUID: "prior", CompactContent: "[Compact] seed"}
	data, err := conversation.EncodePendingCompact(pending)
	if err != nil {
		t.Fatal(err)
	}
	if err := log.WriteAux(conversation.PendingCompactKey, data); err != nil {
		t.Fatal(err)
	}
	events := serviceWatcher(t, ctx, service, id, "observer")
	if err := service.Post(ctx, id, Input{RequestID: "cross", Content: strings.Repeat("continue ", 100)}); err != nil {
		t.Fatal(err)
	}
	result := awaitEvent(t, ctx, events, "done").Data.(Result)
	if result.Err != nil {
		t.Fatal(result.Err)
	}
	service.Unsubscribe(ctx, id, "observer")
	if _, err := service.Release(ctx, id); err != nil {
		t.Fatal(err)
	}
	cold, err := service.Resume(ctx, id, Override{})
	if err != nil || len(cold.Messages) != 2 || cold.Messages[0].UUID != pending.NodeID() {
		t.Fatal(cold.Messages, err)
	}
	checkCurrentRead(t, registry, cold)
}
