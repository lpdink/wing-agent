package session

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func admissionTools(t *testing.T) *tools.Registry {
	t.Helper()
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	return registry
}

func TestUnconfirmedBindingFencesActiveTurnUntilResume(t *testing.T) {
	ctx := testContext(t)
	file, err := storage.NewFile(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	store := &withheldBindingStore{FileStore: file}
	workspace := t.TempDir()
	gate := make(chan struct{})
	runTurn := func(run context.Context, turn *Turn) Result {
		if err := turn.CommitInput(run); err != nil {
			return Result{Err: err}
		}
		select {
		case <-gate:
		case <-run.Done():
			return Result{Err: run.Err()}
		}
		execution, err := turn.Execution(run)
		if err != nil {
			if _, admissionErr := turn.ResolveTool(run, "Write", ToolAdmission{Yolo: true}); !errors.Is(admissionErr, storage.ErrBindingUnconfirmed) {
				t.Errorf("unconfirmed tool admission: %v", admissionErr)
			}
			return Result{Err: err}
		}
		invocation := tools.Invocation{SessionID: turn.SessionID(), CWD: execution.WorkDir}
		admitted, err := turn.ResolveTool(run, "Write", ToolAdmission{})
		if err != nil {
			return Result{Err: err}
		}
		invocation.Yolo = admitted.Yolo
		written, err := admitted.Tools.Execute(run, invocation, tools.Call{
			Name: "Write", Arguments: []byte(`{"path":"proof.txt","content":"confirmed"}`),
		})
		if err == nil && !written.Success {
			err = errors.New(written.Content)
		}
		return Result{Err: err}
	}
	service := coverageService(t, ctx, Options{File: store, Tools: admissionTools(t), Run: runTurn})
	const id = "pending-permission"
	if _, err := service.Create(ctx, CreateOptions{
		ID: ptr(id), Workspace: &workspace, Override: Override{Tools: ptr([]string{"Read"})},
	}); err != nil {
		t.Fatal(err)
	}
	events := serviceWatcher(t, ctx, service, id, "observer")
	if err := service.Post(ctx, id, Input{RequestID: "before", Content: "first"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, events, "turn_started")
	write := Override{Tools: ptr([]string{"Write"})}
	if _, err := service.Resume(ctx, id, write); !errors.Is(err, storage.ErrBindingUnconfirmed) || !errors.Is(err, ErrUncertainHistory) {
		t.Fatalf("binding change: %v", err)
	}
	if _, err := service.Update(ctx, id, UpdateOptions{Title: ptr("rejected")}); !errors.Is(err, storage.ErrRecoveryRequired) {
		t.Fatalf("overtaking title: %v", err)
	}
	close(gate)
	result := awaitEvent(t, ctx, events, "turn_result").Wire()
	if string(result["request_id"]) != `"before"` || string(result["is_error"]) != "true" ||
		string(result["subtype"]) != `"error_during_execution"` {
		t.Fatalf("unconfirmed binding turn_result: %s", result)
	}
	fault := nextEvent(t, ctx, events, "error").Wire()
	var message string
	if err := json.Unmarshal(fault["message"], &message); err != nil || strings.TrimSpace(message) == "" ||
		string(fault["request_id"]) != `"before"` {
		t.Fatalf("unconfirmed binding error: %s, %v", fault, err)
	}
	done := nextEvent(t, ctx, events, "done")
	if wire := done.Wire(); string(wire["request_id"]) != `"before"` {
		t.Fatalf("unconfirmed binding done: %s", wire)
	}
	failed := done.Data.(Result)
	if !errors.Is(failed.Err, ErrUncertainHistory) || !errors.Is(failed.Err, storage.ErrBindingUnconfirmed) {
		t.Fatalf("execution during publication: %v", failed.Err)
	}
	before := nextEvent(t, ctx, events, "session_history_refreshed").Data.(Snapshot)
	path := filepath.Join(workspace, "proof.txt")
	if _, err := os.Stat(path); !errors.Is(err, os.ErrNotExist) ||
		len(before.Messages) != 1 || !slices.Equal(before.ToolNames, []string{"Read"}) {
		t.Fatalf("unconfirmed write: %v, history=%v tools=%v", err, before.Messages, before.ToolNames)
	}
	store.allowConfirmation = true
	recovered, err := service.Resume(ctx, id, Override{})
	if err != nil {
		t.Fatal(err)
	}
	refresh := nextEvent(t, ctx, events, "session_history_refreshed").Data.(Snapshot)
	// The hot provider schema stays frozen. The reminder carries the new executable tools.
	for _, s := range []Snapshot{recovered, refresh} {
		if len(s.Messages) != 2 || !strings.Contains(s.Messages[1].Text(), "Added: Write") ||
			!slices.Equal(s.ToolNames, []string{"Write"}) ||
			len(s.Execution.Declarations) != 1 || s.Execution.Declarations[0].Name != "Read" {
			t.Fatalf("recovered binding: %+v", s)
		}
		if value(s.Metadata.SessionName) != "first" || s.Metadata.Usage == nil || s.Metadata.Usage.Turns != 1 ||
			value(s.Metadata.LastTurnSubtype) != "error_during_execution" || s.Metadata.LastTurnEnd == nil {
			t.Fatalf("lost settlement or published rejected title: %+v", s.Metadata)
		}
	}
	// Retrying the permission change with new metadata must not replay its reminder.
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(id), Override: write, Tags: []string{"approved"}}); err != nil {
		t.Fatal(err)
	}
	service.Unsubscribe(ctx, id, "observer")
	if _, err := service.Release(ctx, id); err != nil {
		t.Fatal(err)
	}
	cold, events := coverageSubscription(t, ctx, service, id, "reloaded")
	if len(cold.Messages) != 2 || cold.Messages[1].UUID != recovered.Messages[1].UUID ||
		!slices.Equal(cold.Metadata.Tags, []string{"approved"}) ||
		len(cold.Execution.Declarations) != 1 || cold.Execution.Declarations[0].Name != "Read" ||
		cold.Metadata.Usage == nil || cold.Metadata.Usage.Turns != 1 {
		t.Fatalf("cold binding: %+v", cold)
	}
	if err := service.Post(ctx, id, Input{RequestID: "after", Content: "retry"}); err != nil {
		t.Fatal(err)
	}
	if res := awaitEvent(t, ctx, events, "done").Data.(Result); res.Err != nil {
		t.Fatal(res.Err)
	}
	if data, err := os.ReadFile(path); err != nil || string(data) != "confirmed" {
		t.Fatalf("confirmed write = %q, %v", data, err)
	}
}
