package app

import (
	"context"
	"encoding/json"
	"log/slog"
	"os"
	"path/filepath"
	"reflect"
	"sync/atomic"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/memory"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

func memoryRuntimeFixture(tb testing.TB) (Dependencies, *memory.Store) {
	tb.Helper()
	root := tb.TempDir()
	for name, content := range map[string]string{
		"config.yaml": `providers:
  - name: fixture
    protocol: openai
    base_url: http://localhost
    api_key: fixture
    models:
      - name: fixture-model
      - name: vision-sibling
        capabilities: {vision: true}
agents:
  - name: default
    model: fixture-model
    system_prompt: Use the configured tools.
    tools: [Read, Write, Edit, Bash, Grep, MemoryQuery, MemoryWrite]
    rules: [rules.md]
    skills: [SKILL.md]
`,
		"rules.md": "Check memory sources before quoting them.\n",
		"SKILL.md": "---\nname: fixture-skill\ndescription: Inspect prior context.\n---\nRead the source document.\n",
	} {
		if err := os.WriteFile(filepath.Join(root, name), []byte(content), 0o600); err != nil {
			tb.Fatal(err)
		}
	}
	boot := settings.Boot(filepath.Join(root, "config.yaml"))
	if !boot.OK() {
		tb.Fatalf("load fixture config: %+v", boot.Problems)
	}
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		tb.Fatal(err)
	}
	store := memory.New(filepath.Join(root, "memory.db"), nil)
	tb.Cleanup(func() {
		if err := store.Close(); err != nil {
			tb.Error(err)
		}
	})
	if err := tools.InstallMemory(registry, store); err != nil {
		tb.Fatal(err)
	}
	return Dependencies{Config: func() *settings.Config { return boot.Config }, Tools: registry,
		CorePath: root, BashRules: func() tools.BashRules { return tools.BashRules{} }}, store
}

func memoryRuntimeService(tb testing.TB, deps Dependencies, run session.RunTurn, onEvent func(session.Event)) *session.Service {
	tb.Helper()
	service := session.NewService(tb.Context(), session.Options{File: storage.NewMemory(), Config: deps.Config,
		Tools: deps.Tools, Run: run, OnEvent: onEvent})
	tb.Cleanup(func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if err := service.Close(ctx); err != nil {
			tb.Error(err)
		}
	})
	return service
}

func BenchmarkResolveTurnMemory(b *testing.B) {
	deps, _ := memoryRuntimeFixture(b)
	type activeTurn struct {
		ctx  context.Context
		turn *session.Turn
	}
	active := make(chan activeTurn, 1)
	commitErr := make(chan error, 1)
	service := memoryRuntimeService(b, deps, func(ctx context.Context, current *session.Turn) session.Result {
		if err := current.CommitInput(ctx); err != nil {
			commitErr <- err
			return session.Result{Err: err}
		}
		active <- activeTurn{ctx, current}
		<-ctx.Done()
		return session.Result{}
	}, nil)
	created, err := service.Create(b.Context(), session.CreateOptions{ID: new("memory-bench"), Workspace: &deps.CorePath})
	if err != nil {
		b.Fatal(err)
	}
	if len(created.Rules) != 1 || len(created.Skills) != 1 {
		b.Fatalf("missing benchmark resources: rules %v, skills %v", created.Rules, created.Skills)
	}
	if err := service.Post(b.Context(), created.ID, session.Input{RequestID: "bench", Content: "Inspect memory."}); err != nil {
		b.Fatal(err)
	}
	var running activeTurn
	select {
	case running = <-active:
	case err := <-commitErr:
		b.Fatal(err)
	case <-time.After(5 * time.Second):
		b.Fatal("benchmark turn did not start")
	}
	var binding turn.Binding
	for b.Loop() {
		binding, err = deps.resolveTurn(running.ctx, running.turn)
		if err != nil {
			b.Fatal(err)
		}
	}
	if binding.Model != "fixture-model" || len(binding.Tools.Refs()) != 7 {
		b.Fatalf("unexpected benchmark binding: model %q, tools %v", binding.Model, binding.Tools.Refs())
	}
}

func TestResolveTurnMemoryNoticesStayWithActiveSession(t *testing.T) {
	deps, store := memoryRuntimeFixture(t)
	deps.Logger = slog.New(slog.DiscardHandler)
	store.SetHistoryIndex(true)
	type sessionGate struct {
		ready    chan struct{}
		resolves atomic.Int32
	}
	ids := []string{"memory-first", "memory-second"}
	gates := map[string]*sessionGate{}
	for _, id := range ids {
		gates[id] = &sessionGate{ready: make(chan struct{})}
	}
	bound := make(chan string, len(ids))
	runner := turn.New(turn.Dependencies{
		BeforeModel: func(ctx context.Context, active *session.Turn) error { return active.PrepareContext(ctx) },
		Resolve: func(ctx context.Context, active *session.Turn) (turn.Binding, error) {
			binding, err := deps.resolveTurn(ctx, active)
			gate := gates[active.SessionID()]
			// Hold both turns at the tool-batch resolve before releasing either query.
			if err == nil && gate.resolves.Add(1) == 3 {
				bound <- active.SessionID()
				select {
				case <-gate.ready:
				case <-ctx.Done():
					return turn.Binding{}, ctx.Err()
				}
			}
			return binding, err
		},
		Generate: func(_ context.Context, _ string, call provider.Call, _ func(provider.Frame)) (provider.Result, error) {
			if call.Messages[len(call.Messages)-1].Role == conversation.RoleTool {
				return provider.Result{Final: true, Blocks: []conversation.Block{{Type: conversation.BlockText, Text: "done"}}}, nil
			}
			block := conversation.Block{Type: conversation.BlockToolUse, ID: "query", Name: "MemoryQuery", Input: json.RawMessage(`{}`)}
			return provider.Result{Final: true, Blocks: []conversation.Block{block}}, nil
		},
	})
	events := make(chan session.Event, 32)
	service := memoryRuntimeService(t, deps, runner.Run, func(event session.Event) {
		switch event.Type {
		case "tool_call", "notice", "tool_call_result", "tool_result_turn", "done":
			events <- event
		}
	})
	for _, id := range ids {
		if _, err := service.Create(t.Context(), session.CreateOptions{ID: &id, Workspace: &deps.CorePath}); err != nil {
			t.Fatal(err)
		}
		if err := service.Post(t.Context(), id, session.Input{RequestID: id + "-request", Content: "Inspect memory."}); err != nil {
			t.Fatal(err)
		}
	}
	first, second := coverageReceive(t, bound), coverageReceive(t, bound)
	if first == second {
		t.Fatalf("tool binding did not overlap across sessions: %s, %s", first, second)
	}
	for _, id := range ids {
		warnings := []string{"first warning for " + id, "second warning for " + id}
		store.SetTraceWarnings(warnings)
		close(gates[id].ready)
		for _, kind := range []string{"tool_call", "notice", "notice", "tool_call_result", "tool_result_turn", "done"} {
			event := coverageReceive(t, events)
			if event.Type != kind || event.SessionID != id || event.RequestID != id+"-request" {
				t.Fatalf("%s: event=%+v, want %s for the active request", id, event, kind)
			}
			switch kind {
			case "notice":
				want := map[string]any{"level": "warning", "message": warnings[0]}
				if !reflect.DeepEqual(event.Data, want) {
					t.Fatalf("notice=%+v, want %+v", event.Data, want)
				}
				warnings = warnings[1:]
			case "tool_call_result":
				if string(event.Wire()["tool_success"]) != "true" {
					t.Fatalf("memory query failed: %+v", event.Data)
				}
			case "done":
				result := event.Data.(session.Result)
				if result.Err != nil || result.Rounds != 2 || result.Text != "done" || gates[id].resolves.Load() != 6 {
					t.Fatalf("turn result=%+v, resolves=%d", result, gates[id].resolves.Load())
				}
			}
		}
	}
}
