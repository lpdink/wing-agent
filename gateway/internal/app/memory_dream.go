package app

import (
	"context"
	"errors"
	"net"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/memory"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

// runMemoryDream uses the application's frozen read-only Aside request with
// purpose dream. The caller supplies the same snapshot's origin coordinates.
func runMemoryDream(ctx context.Context, dreamer *memory.Dreamer, run session.RunAside, request session.AsideRequest, batch memory.DreamBatch, delta func(string, string)) string {
	batch.Generate = func(ctx context.Context, prompt string) (memory.DreamReply, error) {
		request.Purpose = "dream"
		request.Tail = conversation.Message{Role: conversation.RoleUser, Content: &prompt}
		result, err := run(ctx, request, delta)
		if errors.Is(err, session.ErrAsideInterrupted) {
			err = context.Canceled
		}
		var timeout net.Error
		if errors.As(err, &timeout) && timeout.Timeout() {
			err = context.DeadlineExceeded
		}
		return memory.DreamReply{Content: result.Content, Model: result.Model, StopReason: result.StopReason,
			ToolAttempted: result.ToolAttempted || len(result.ToolsIgnored) > 0}, err
	}
	return dreamer.Run(ctx, batch)
}
