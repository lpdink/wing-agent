package turn

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/memory"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func TestInterruptedMemoryWriteWarningStaysWithItsReceipt(t *testing.T) {
	// A directory at the DB path forces a storage notice after the mutation was attempted.
	store := memory.New(t.TempDir(), nil)
	t.Cleanup(func() {
		if err := store.Close(); err != nil {
			t.Error(err)
		}
	})
	registry := tools.NewRegistry()
	if err := tools.InstallMemory(registry, store); err != nil {
		t.Fatal(err)
	}
	bindings, _ := registry.ResolveRefs([]string{"MemoryWrite"})
	bound, err := tools.Bind(bindings)
	if err != nil {
		t.Fatal(err)
	}
	started := make(chan string, 1)
	runner := New(Dependencies{
		Resolve: func(ctx context.Context, _ *session.Turn) (Binding, error) {
			return Binding{Model: "model", Tools: bound, Invocation: tools.Invocation{EmitMemoryNotice: func(text string) {
				started <- text
				<-ctx.Done()
			}}}, nil
		},
		Generate: func(context.Context, string, provider.Call, func(provider.Frame)) (provider.Result, error) {
			return provider.Result{Final: true, StopReason: new("tool_calls"), Blocks: []conversation.Block{
				{Type: conversation.BlockToolUse, ID: "write", Name: "MemoryWrite", Input: json.RawMessage(`{"action":"update","id":1,"summary":"new"}`)},
				{Type: conversation.BlockToolUse, ID: "invalid", Name: "MemoryWrite", Input: json.RawMessage(`{}`), InputError: new("expected an object")},
			}}, nil
		},
		MainCallCommitted: func(context.Context, *session.Turn) { t.Error("interrupted batch counted as a confirmed call") },
	})
	ctx, owner, events := localSession(t, runner.Run, nil)
	if err := owner.Post(ctx, session.Input{RequestID: "r1", Content: "save"}); err != nil {
		t.Fatal(err)
	}
	select {
	case text := <-started:
		if !strings.Contains(text, "unavailable") {
			t.Fatalf("storage notice %q", text)
		}
	case <-ctx.Done():
		t.Fatal(ctx.Err())
	}
	invalid := awaitEvent(t, ctx, events, "tool_result_turn").Data.(fields)
	if invalid["tool_use_id"] != "invalid" || invalid["is_error"] != true || invalid["interrupted"] != nil ||
		!strings.Contains(invalid["content"].(string), "expected an object") {
		t.Fatalf("invalid arguments: %+v", invalid)
	}
	if err := owner.Interrupt(ctx); err != nil {
		t.Fatal(err)
	}
	notice := awaitEvent(t, ctx, events, "notice").Data.(fields)
	if notice["level"] != "warning" || notice["message"] != memory.WriteHint {
		t.Fatalf("warning: %+v", notice)
	}
	live := awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
	duration, ok := live["duration_ms"].(int64)
	if live["tool_call_id"] != "write" || live["tool_success"] != false || !ok || duration < 0 {
		t.Fatalf("live receipt: %+v", live)
	}
	receipt := awaitEvent(t, ctx, events, "tool_result_turn").Data.(fields)
	text := memory.WriteHint + "\nTool call interrupted by user."
	if receipt["tool_use_id"] != "write" || receipt["interrupted"] != true || receipt["is_error"] != true ||
		receipt["content"] != text || live["tool_result"] != text {
		t.Fatalf("receipt %+v, live %+v", receipt, live)
	}
	awaitEvent(t, ctx, events, "interrupted")
	state, err := owner.Snapshot(ctx)
	if err != nil || len(state.Messages) != 4 ||
		state.Messages[2].ToolCallID != "write" || state.Messages[2].Text() != text ||
		state.Messages[3].ToolCallID != "invalid" || state.Messages[3].Text() != invalid["content"] {
		t.Fatalf("history %+v err=%v", state.Messages, err)
	}
}

func TestWriteAtToolBindingAndCommitBoundaries(t *testing.T) {
	const (
		revoked   = "binding lost"
		cancelled = "interrupt before launch"
		rejected  = "receipt append failed"
		retired   = "binding lost after commit"
	)
	for _, stage := range []string{revoked, cancelled, rejected, retired} {
		t.Run(stage, func(t *testing.T) {
			dir := t.TempDir()
			bound, declarations := fixtureTool(t, "Write")
			binding := Binding{Model: "writer", Tools: bound, Declarations: declarations, Invocation: tools.Invocation{CWD: dir, Yolo: true}}
			fault := errors.New(stage)
			resolving := make(chan struct{})
			var generated, appended, committed bool
			journal := testJournal(func(batch []conversation.Message) error {
				if batch[0].Role != conversation.RoleAssistant {
					return nil
				}
				if stage == rejected {
					if len(batch) != 2 || batch[1].ToolCallID != "edit" || batch[1].ToolSuccess == nil || !*batch[1].ToolSuccess {
						t.Errorf("attempted batch: %+v", batch)
					}
					return fault
				}
				appended = true
				return nil
			})
			runner := New(Dependencies{
				Resolve: func(ctx context.Context, _ *session.Turn) (Binding, error) {
					if !generated {
						return binding, nil
					}
					switch stage {
					case revoked:
						return Binding{}, fault
					case cancelled:
						close(resolving)
						<-ctx.Done()
						return Binding{}, ctx.Err()
					case retired:
						if appended {
							return Binding{}, fault
						}
					}
					return binding, nil
				},
				Generate: func(context.Context, string, provider.Call, func(provider.Frame)) (provider.Result, error) {
					if generated {
						t.Error("unexpected retry after tool failure")
						return provider.Result{}, fault
					}
					generated = true
					return provider.Result{Final: true, StopReason: new("tool_calls"), Usage: &conversation.Usage{PromptTokens: 17}, Blocks: []conversation.Block{
						{Type: conversation.BlockToolUse, Name: "Write", ID: "edit", Input: json.RawMessage(`{"path":"note","content":"saved"}`)},
					}}, nil
				},
				MainCallCommitted: func(context.Context, *session.Turn) {
					if !appended || committed {
						t.Error("expected one confirmation after append")
					}
					committed = true
				},
			})
			ctx, owner, events := localSessionWithJournal(t, runner.Run, nil, journal)
			if err := owner.Post(ctx, session.Input{RequestID: "r1", Content: "write"}); err != nil {
				t.Fatal(err)
			}
			awaitEvent(t, ctx, events, "assistant_turn")
			interrupted := stage == cancelled
			if interrupted {
				select {
				case <-resolving:
				case <-ctx.Done():
					t.Fatal(ctx.Err())
				}
				if err := owner.Interrupt(ctx); err != nil {
					t.Fatal(err)
				}
				receipt := awaitEvent(t, ctx, events, "tool_result_turn").Data.(fields)
				if receipt["interrupted"] != true || receipt["tool_use_id"] != "edit" || receipt["is_error"] != true {
					t.Fatalf("skipped write: %+v", receipt)
				}
				awaitEvent(t, ctx, events, "interrupted")
			} else {
				result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
				if !errors.Is(result.Err, fault) || result.Usage.PromptTokens != 17 {
					t.Fatalf("lost failure or billed tokens: %+v", result)
				}
			}
			confirmed := stage == retired
			state, err := owner.Snapshot(ctx)
			if err != nil || state.Status != "idle" || committed != confirmed {
				t.Fatalf("status=%s committed=%v err=%v", state.Status, committed, err)
			}
			if confirmed || interrupted {
				if len(state.Messages) != 3 || state.Messages[2].ToolCallID != "edit" ||
					state.Messages[2].ToolSuccess == nil || *state.Messages[2].ToolSuccess != confirmed {
					t.Fatalf("receipt history: %+v", state.Messages)
				}
			} else if len(state.Messages) != 1 || state.Messages[0].Role != conversation.RoleUser {
				t.Fatalf("uncommitted batch: %+v", state.Messages)
			}
			data, err := os.ReadFile(filepath.Join(dir, "note"))
			if confirmed || stage == rejected {
				if err != nil || string(data) != "saved" {
					t.Fatalf("write %q: %v", data, err)
				}
			} else if !errors.Is(err, os.ErrNotExist) {
				t.Fatalf("stale write %q: %v", data, err)
			}
		})
	}
}
