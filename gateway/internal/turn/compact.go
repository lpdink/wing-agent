package turn

import (
	"context"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

// CompactRequest is an authorized window and its execution binding. Session
// owns both the lifetime of this work and any eventual chain replacement.
type CompactRequest struct {
	SessionID   string
	Binding     Binding
	Work        conversation.CompactWork
	Instruction string
}

// CompactResult is the upstream response and its cost. The session renders
// Text through CompactWork and commits it against the authorized window.
type CompactResult struct {
	Text     string
	Usage    *conversation.Usage
	Duration time.Duration
}

// Summarize executes one non-streaming compaction call. A successful response
// may be committed only after the session revalidates the work's history cut.
func (r *Runner) Summarize(ctx context.Context, request CompactRequest) (CompactResult, error) {
	binding := request.Binding
	messages := request.Work.Request(binding.System.Compose(), request.Instruction)
	call := binding.call(request.SessionID, messages, false)
	started := time.Now()
	upstream, err := r.deps.Generate(ctx, binding.Provider, call, func(frame provider.Frame) {
		if frame.Retry != nil {
			r.observeRetry(ctx, *frame.Retry)
		}
	})
	result := CompactResult{Usage: upstream.Usage, Duration: time.Since(started)}
	if err != nil {
		return result, err
	}
	if err := ctx.Err(); err != nil {
		return result, err
	}
	if !upstream.Final {
		return result, errNoFinal
	}
	message := conversation.Message{Role: conversation.RoleAssistant, Blocks: upstream.Blocks}
	result.Text = message.Text()
	// Account for the Provider response even if the session rejects its
	// summary. The cache ledger records only valid summaries.
	if r.deps.ObserveCache != nil && result.Usage != nil && len(upstream.CacheSegments) != 0 {
		if _, err := request.Work.Render(result.Text); err == nil {
			r.observeCache(ctx, request.SessionID, "compact", binding, result.Usage, upstream.CacheSegments)
		}
	}
	return result, ctx.Err()
}
