package tools

import (
	"context"
	"encoding/json"
	"errors"
	"path/filepath"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/memory"
)

func TestMemoryToolValidatesModeBeforeArgumentValues(t *testing.T) {
	registry := NewRegistry()
	if err := InstallMemory(registry, nil); err != nil {
		t.Fatal(err)
	}
	bindings, _ := registry.ResolveRefs([]string{memoryQuery})
	snapshot, err := Bind(bindings)
	if err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		args, want string
		executed   bool
	}{
		{`{"z":null,"a":false,"id":null}`, "Unknown argument 'a' for MemoryQuery. Use only text, id, sources,", false},
		{`{"id":null,"text":"archive"}`, "Use MemoryQuery(id=123) without any other arguments.", true},
		{`{"id":null}`, "id must be a positive integer up to 9223372036854775807.", true},
		{`{"id":1.0}`, "id must be a positive integer up to 9223372036854775807.", true},
	} {
		result, err := snapshot.Execute(t.Context(), Invocation{}, Call{Name: memoryQuery, Arguments: json.RawMessage(tc.args)})
		if err != nil || result.Success || !strings.HasPrefix(result.Content, tc.want) || (result.DurationMS != nil) != tc.executed {
			t.Errorf("%s: result=%+v error=%v", tc.args, result, err)
		}
	}
}

func TestMemoryToolSetsInterruptionHintAtMutation(t *testing.T) {
	store := memory.New(filepath.Join(t.TempDir(), "memory.db"), nil)
	t.Cleanup(func() { _ = store.Close() })
	if _, err := store.Create(t.Context(), "seed", "original", nil); err != nil {
		t.Fatal(err)
	}
	registry := NewRegistry()
	if err := InstallMemory(registry, store); err != nil {
		t.Fatal(err)
	}
	bindings, _ := registry.ResolveRefs([]string{memoryWrite, memoryQuery})
	snapshot, err := Bind(bindings)
	if err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name, args string
		mutation   bool
	}{
		{memoryWrite, `{"action":"create","summary":"new","content":"new content"}`, true},
		{memoryWrite, `{"action":"update","id":1,"summary":"changed"}`, true},
		{memoryWrite, `{"action":"delete","id":1}`, true},
		{memoryWrite, `{"action":"create"}`, false},
		{memoryQuery, `{"id":1}`, false},
	} {
		ctx, cancel := context.WithCancel(t.Context())
		var hint string
		inv := Invocation{SessionID: "source", Model: "model", SetInterruptionHint: func(text string) {
			hint = text
			cancel()
		}}
		result, err := snapshot.Execute(ctx, inv, Call{Name: tc.name, Arguments: json.RawMessage(tc.args)})
		cancel()
		if tc.mutation {
			if hint != memory.WriteHint || !errors.Is(err, context.Canceled) {
				t.Errorf("%s %s: hint=%q error=%v", tc.name, tc.args, hint, err)
			}
		} else if hint != "" || err != nil || result.Success != (tc.name == memoryQuery) {
			t.Errorf("%s %s: hint=%q result=%+v error=%v", tc.name, tc.args, hint, result, err)
		}
	}
	detail, err := store.Get(t.Context(), 1)
	if err != nil || detail.Content != "original" || detail.Summary == nil || *detail.Summary != "seed" {
		t.Fatalf("mutations changed the seed: %+v %v", detail, err)
	}
	if _, err := store.Get(t.Context(), 2); err == nil {
		t.Fatal("canceled create inserted a second note")
	}
}
