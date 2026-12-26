package app

import (
	"context"
	"errors"
	"math"
	"net"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/memory"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

func dreamIdleDuration(value float64) time.Duration {
	if value >= float64(math.MaxInt64)/float64(time.Second) {
		return time.Duration(math.MaxInt64)
	}
	return max(time.Nanosecond, seconds(value))
}

func runMemoryDream(dreamer *memory.Dreamer) session.RunDream {
	return func(ctx context.Context, request session.DreamRequest, generate session.DreamGenerate, notice func(string, string)) string {
		return dreamer.Run(ctx, memory.DreamBatch{
			SessionID: request.SessionID, RequestID: request.RequestID, Workspace: request.Workspace,
			MessageUUID: request.MessageUUID, Count: request.Count, Notice: notice,
			Generate: func(ctx context.Context, prompt string) (memory.DreamReply, error) {
				result, err := generate(ctx, prompt)
				if errors.Is(err, session.ErrAsideInterrupted) {
					err = context.Canceled
				}
				var timeout net.Error
				if errors.As(err, &timeout) && timeout.Timeout() {
					err = context.DeadlineExceeded
				}
				return memory.DreamReply{Content: result.Content, Model: result.Model, StopReason: result.StopReason,
					ToolAttempted: result.ToolAttempted || len(result.ToolsIgnored) > 0}, err
			},
		})
	}
}
