package session

import (
	"context"
	"encoding/json"
	"errors"
	"testing"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
)

func TestAskObserverReceivesOnlyDeliveredDirectedInputs(t *testing.T) {
	ctx := testContext(t)
	settlements := make(chan Event, 2)
	service, _, _ := fileService(t, ctx, Options{
		Run: func(ctx context.Context, turn *Turn) Result {
			if err := turn.CommitInput(ctx); err != nil {
				return Result{Err: err}
			}
			_, err := turn.Ask(ctx, "choice", json.RawMessage(`[]`), time.Minute)
			return Result{Err: err}
		},
		OnEvent: func(event Event) {
			if event.Type == "ask_settled" {
				settlements <- event
			}
		},
	})
	const sid = "ask-audit"
	if _, err := service.Create(ctx, CreateOptions{ID: ptr(sid)}); err != nil {
		t.Fatal(err)
	}
	watch := serviceWatcher(t, ctx, service, sid, "audit-observer")
	if err := service.Post(ctx, sid, Input{RequestID: "first", Content: "ask first"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, watch, "ask")
	answer := Input{RequestID: "answer", ToolCallID: "choice", OriginSessionID: "caller", Content: AskCancelToken}
	if err := service.Post(ctx, sid, answer); err != nil {
		t.Fatal(err)
	}
	if err := service.Post(ctx, sid, answer); !errors.Is(err, ErrInactiveAsk) {
		t.Fatalf("duplicate directed reply: %v", err)
	}
	first := coverageReceive(t, ctx, settlements)
	delivered := first.Data.(Answer)
	if first.SessionID != sid || delivered.State != "cancelled" || delivered.Input == nil ||
		delivered.Input.ToolCallID != "choice" || delivered.Input.OriginSessionID != "caller" ||
		delivered.Input.RequestID != "answer" || delivered.Input.Sender != conversation.SenderAgent {
		t.Fatalf("directed reply audit fact: %+v", delivered)
	}
	wire := first.Wire()
	if wire["answer"] != nil || wire["origin_session_id"] != nil || wire["sender"] != nil {
		t.Fatalf("audit fields leaked into the settlement: %v", wire)
	}
	awaitEvent(t, ctx, watch, "done")
	if err := service.Post(ctx, sid, Input{RequestID: "second", Content: "ask again"}); err != nil {
		t.Fatal(err)
	}
	awaitEvent(t, ctx, watch, "ask")
	if err := service.Interrupt(ctx, sid); err != nil {
		t.Fatal(err)
	}
	interrupted := coverageReceive(t, ctx, settlements).Data.(Answer)
	if interrupted.State != "interrupted" || interrupted.Input != nil || len(settlements) != 0 {
		t.Fatalf("server interruption carried a directed audit input: %+v", interrupted)
	}
}
