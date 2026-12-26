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
	bindings, _ := registry.ResolveRefs([]string{"Write", "Bash"})
	bound, err := tools.Bind(bindings)
	if err != nil {
		t.Fatal(err)
	}
	workspace, tempDir := t.TempDir(), t.TempDir()
	full := strings.Repeat("x", 540)
	arguments, err := json.Marshal(map[string]any{"command": "printf '%s' '" + full + "'"})
	if err != nil {
		t.Fatal(err)
	}
	responses := [][]conversation.Block{
		{{Type: conversation.BlockToolUse, ID: "write", Name: "Write", Input: json.RawMessage(`{"path":"marker.txt","content":"hello"}`)}},
		{{Type: conversation.BlockToolUse, ID: "bash", Name: "Bash", Input: arguments}},
		{{Type: conversation.BlockText, Text: "done"}},
	}
	runner := New(Dependencies{
		Resolve: func(context.Context, *session.Turn) (Binding, error) {
			return Binding{Model: "fixture", Tools: bound, Invocation: tools.Invocation{CWD: workspace, Yolo: true},
				Truncation: &Truncation{TempDir: tempDir, MaxLength: 420, KeepChars: 12}}, nil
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
	live := awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
	if live["tool_call_id"] != "bash" || live["duration_ms"] == nil || !strings.Contains(live["tool_result"].(string), full) {
		t.Fatalf("live result lost full tool response or duration: %+v", live)
	}
	result := awaitEvent(t, ctx, events, "done").Data.(session.Result)
	state, err := s.Snapshot(ctx)
	if err != nil || result.Err != nil || result.Rounds != 3 || len(state.Messages) != 6 {
		t.Fatalf("unexpected tool history: %+v / %+v (%v)", result, state, err)
	}
	persisted := state.Messages[4].Text()
	if strings.Contains(persisted, full) || !strings.Contains(persisted, "[truncated") {
		t.Fatalf("history kept the full oversized result: %s", persisted)
	}
	files, err := filepath.Glob(filepath.Join(tempDir, "wing_truncated_*.txt"))
	if err != nil || len(files) != 1 || !strings.Contains(persisted, files[0]) {
		t.Fatalf("missing persisted full result file: %v (%v)", files, err)
	}
	saved, err := os.ReadFile(files[0])
	if err != nil || string(saved) != live["tool_result"] {
		t.Fatalf("saved full result differs from live output (%v)", err)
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
