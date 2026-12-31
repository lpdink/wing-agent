package turn

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func TestBuiltinDiffTimingAndResultTruncation(t *testing.T) {
	registry := tools.NewRegistry()
	if err := tools.InstallBuiltins(registry); err != nil {
		t.Fatal(err)
	}
	bindings, _ := registry.ResolveRefs([]string{"Write", "Bash", "Read"})
	bound, err := tools.Bind(bindings)
	if err != nil {
		t.Fatal(err)
	}
	workspace, tempDir := t.TempDir(), t.TempDir()
	full := strings.Repeat("x", 540)
	if err := os.WriteFile(filepath.Join(workspace, "large"), []byte(full), 0o600); err != nil {
		t.Fatal(err)
	}
	arguments, err := json.Marshal(map[string]any{"command": "printf '%s' '" + full + "'"})
	if err != nil {
		t.Fatal(err)
	}
	responses := [][]conversation.Block{
		{{Type: conversation.BlockToolUse, ID: "write", Name: "Write", Input: json.RawMessage(`{"path":"marker.txt","content":"hello"}`)}},
		{{Type: conversation.BlockToolUse, ID: "bash", Name: "Bash", Input: arguments}},
		{{Type: conversation.BlockToolUse, ID: "read", Name: "Read", Input: json.RawMessage(`{"path":"large"}`)}},
		{{Type: conversation.BlockText, Text: "done"}},
	}
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{Model: "fixture", Tools: bound, Invocation: tools.Invocation{CWD: workspace, Yolo: true,
				Truncation: &tools.Truncation{TempDir: tempDir, MaxLength: 120, KeepChars: 12}}}, nil
		},
		Generate: func(context.Context, string, provider.Call, func(provider.Frame)) (provider.Result, error) {
			blocks := responses[0]
			responses = responses[1:]
			return provider.Result{Final: true, Blocks: blocks}, nil
		},
	})
	ctx, s, events := localSession(t, runner.Run, nil)
	if err := s.Post(ctx, session.Input{RequestID: "r1", Content: "run fixtures"}); err != nil {
		t.Fatal(err)
	}
	diff := awaitEvent(t, ctx, events, "diff_content").Data.(tools.Diff)
	if diff.CallID != "write" || diff.Path != filepath.Join(workspace, "marker.txt") || diff.NewText != "hello" {
		t.Fatalf("unexpected write diff: %+v", diff)
	}
	for _, running := range []bool{true, false} {
		data := awaitEvent(t, ctx, events, "tool_execution_timing").Data.(fields)
		if data["tool_call_id"] != "bash" || data["timing"].(fields)["running"] != running {
			t.Fatalf("wrong tool timing: %+v", data)
		}
	}
	bash := awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
	live := awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
	if bash["tool_call_id"] != "bash" || bash["duration_ms"] == nil || strings.Count(bash["tool_result"].(string), "[truncated") != 1 {
		t.Fatalf("expected one Bash preview: %+v", bash)
	}
	if live["tool_call_id"] != "read" || !strings.Contains(live["tool_result"].(string), full) {
		t.Fatalf("live Read lost its full response: %+v", live)
	}
	result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
	state, err := s.Snapshot(ctx)
	if err != nil || result.Err != nil || result.Rounds != 4 || len(state.Messages) != 8 {
		t.Fatalf("unexpected tool history: %+v / %+v (%v)", result, state, err)
	}
	if state.Messages[4].Text() != bash["tool_result"] {
		t.Fatal("Bash preview truncated twice")
	}
	files, err := filepath.Glob(filepath.Join(tempDir, "wing_truncated_*.txt"))
	if err != nil || len(files) != 2 {
		t.Fatalf("expected one spill per call: %v (%v)", files, err)
	}
	for index, want := range map[int]string{4: full, 6: live["tool_result"].(string)} {
		persisted := state.Messages[index].Text()
		if strings.Contains(persisted, full) || !strings.Contains(persisted, "[truncated") {
			t.Fatalf("wrong preview: %s", persisted)
		}
		var saved []byte
		for _, path := range files {
			if strings.Contains(persisted, path) {
				saved, err = os.ReadFile(path)
			}
		}
		if err != nil || string(saved) != want {
			t.Fatalf("wrong spill at index %d: %v", index, err)
		}
	}
}

func TestCanceledBashPublishesOnlyStartTiming(t *testing.T) {
	bound, _ := fixtureTool(t, "Bash")
	workspace := t.TempDir()
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{Model: "fixture", Tools: bound, Invocation: tools.Invocation{CWD: workspace, Yolo: true}}, nil
		},
		Generate: func(context.Context, string, provider.Call, func(provider.Frame)) (provider.Result, error) {
			return provider.Result{Final: true, Blocks: []conversation.Block{{
				Type: conversation.BlockToolUse, ID: "bash", Name: "Bash", Input: json.RawMessage(`{"command":"while :; do sleep 1; done"}`),
			}}}, nil
		},
	})
	ctx, s, events := localSession(t, runner.Run, nil)
	if err := s.Post(ctx, session.Input{RequestID: "r1", Content: "start"}); err != nil {
		t.Fatal(err)
	}
	started := awaitEvent(t, ctx, events, "tool_execution_timing").Data.(fields)
	if started["timing"].(fields)["running"] != true {
		t.Fatalf("first timing sample was not running: %+v", started)
	}
	if err := s.Interrupt(ctx); err != nil {
		t.Fatal(err)
	}
	for {
		select {
		case event := <-events:
			switch event.Type {
			case "tool_execution_timing":
				t.Errorf("canceled process produced a completion sample: %+v", event)
			case "interrupted":
				return
			}
		case <-ctx.Done():
			t.Fatal(ctx.Err())
		}
	}
}
