package turn

import (
	"context"
	"testing"
	"testing/synctest"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

func TestInterruptParallelQuestionsDuringSettlement(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		snapshot, _ := fixtureTool(t, "AskUserQuestion")
		message := conversation.Message{Role: conversation.RoleAssistant, Blocks: []conversation.Block{
			questionCall("first"), questionCall("second"),
		}}
		ctx, s, events := localSession(t, func(ctx context.Context, active *session.Turn) session.Result {
			executeTools(ctx, active, "model", Binding{Tools: snapshot}, message.ToolCalls())
			return session.Result{Err: ctx.Err()}
		}, nil)
		onEvents := func(batch ...session.Event) bool {
			for _, event := range batch {
				if event.Type == "ask_settled" {
					// Let any released tool finish before the owner settles the next question.
					synctest.Wait()
				}
			}
			return true
		}
		if err := s.Attach(ctx, "settlements", false, func(session.Snapshot) bool { return true }, onEvents); err != nil {
			t.Fatal(err)
		}
		if err := s.Post(ctx, session.Input{RequestID: "start", Content: "ask both"}); err != nil {
			t.Fatal(err)
		}
		for range 2 {
			awaitEvent(t, ctx, events, "ask")
		}
		if err := s.Interrupt(ctx); err != nil {
			t.Fatal(err)
		}
		for _, id := range []string{"first", "second"} {
			result := awaitEvent(t, ctx, events, "tool_call_result").Data.(fields)
			_, timed := result["duration_ms"]
			if result["tool_call_id"] != id || result["tool_success"] != false ||
				timed || result["tool_result"] != "Tool call interrupted by user." {
				t.Fatalf("expected synthetic interruption for %s, got %+v", id, result)
			}
			turn := awaitEvent(t, ctx, events, "tool_result_turn").Data.(fields)
			if turn["tool_use_id"] != id || turn["interrupted"] != true {
				t.Fatalf("missing interruption marker for %s: %+v", id, turn)
			}
		}
		awaitEvent(t, ctx, events, "interrupted")
	})
}
