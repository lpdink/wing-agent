package turn

import (
	"context"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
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
	// Generation and OutputFormat describe the provider call. The session owns
	// the separate disposition of the generated work.
	Generation   string
	OutputFormat string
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
			r.observeRetry(ctx, &binding, "compact", *frame.Retry)
		}
	})
	result := CompactResult{Usage: upstream.Usage, Duration: time.Since(started)}
	if upstream.Final {
		message := conversation.Message{Role: conversation.RoleAssistant, Blocks: upstream.Blocks}
		result.Text = message.Text()
		result.OutputFormat = conversation.CompactOutputFormat(result.Text, upstream.ToolAttempted || len(message.ToolCalls()) > 0)
	}
	switch {
	case ctx.Err() != nil:
		// The compaction budget covers transport and backoff. A prior HTTP
		// response cannot describe why the operation itself timed out.
		if ctx.Err() == context.DeadlineExceeded {
			r.logFailure(context.WithoutCancel(ctx), &binding, "compact", "operation", max(1, upstream.Attempt), false, ctx.Err())
		}
		result.Generation = "cancelled"
		return result, ctx.Err()
	case err != nil:
		r.logFailure(ctx, &binding, "compact", "transport", max(1, upstream.Attempt), false, err)
		result.Generation = "provider_error"
		return result, err
	case !upstream.Final:
		result.Generation = "no_response"
	case result.OutputFormat == "missing_tags":
		result.Generation = "missing_tags"
	default:
		result.Generation = "generated"
	}
	if result.Generation != "generated" {
		r.logFailure(ctx, &binding, "compact", "generation", 1, false, compactGenerationError{})
		return result, compactGenerationError{}
	}
	if result.Usage != nil && len(upstream.CacheSegments) != 0 {
		r.observeCache(ctx, request.SessionID, "compact", binding, result.Usage, upstream.CacheSegments)
	}
	return result, ctx.Err()
}

type compactGenerationError struct{}

func (compactGenerationError) Error() string { return "can't extract summary" }
func (compactGenerationError) Unwrap() error { return session.ErrInvalidInput }
