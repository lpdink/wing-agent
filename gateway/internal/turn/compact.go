package turn

import (
	"context"
	"regexp"
	"strings"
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
			r.observeRetry(ctx, *frame.Retry)
		}
	})
	result := CompactResult{Usage: upstream.Usage, Duration: time.Since(started)}
	if upstream.Final {
		message := conversation.Message{Role: conversation.RoleAssistant, Blocks: upstream.Blocks}
		result.Text = message.Text()
		result.OutputFormat = compactOutputFormat(result.Text, upstream.ToolAttempted || len(message.ToolCalls()) > 0)
	}
	switch {
	case ctx.Err() != nil:
		result.Generation = "cancelled"
		return result, ctx.Err()
	case err != nil:
		result.Generation = "provider_error"
		return result, err
	case !upstream.Final:
		result.Generation = "no_response"
		return result, compactGenerationError{}
	case result.OutputFormat == "missing_tags":
		result.Generation = "missing_tags"
		return result, compactGenerationError{}
	}
	result.Generation = "generated"
	if result.Usage != nil && len(upstream.CacheSegments) != 0 {
		r.observeCache(ctx, request.SessionID, "compact", binding, result.Usage, upstream.CacheSegments)
	}
	return result, ctx.Err()
}

type compactGenerationError struct{}

func (compactGenerationError) Error() string { return "can't extract summary" }
func (compactGenerationError) Unwrap() error { return session.ErrInvalidInput }

var compactTag = regexp.MustCompile(`</?(?:summary|last-user-message|read-files|modified-files)(?:[\t\n\f\r ][^<>]*)?/?>`)
var stripCompactTags = strings.NewReplacer(
	"<summary>", "", "</summary>", "", "<last-user-message>", "", "</last-user-message>", "",
	"<read-files>", "", "</read-files>", "", "<modified-files>", "", "</modified-files>", "",
)

func compactOutputFormat(text string, toolAttempted bool) string {
	text = strings.TrimSpace(text)
	prefix, rest, opened := strings.Cut(text, "<summary>")
	body, suffix, closed := strings.Cut(rest, "</summary>")
	switch {
	case !opened || !closed:
		return "missing_tags"
	case strings.TrimSpace(stripCompactTags.Replace(body)) == "":
		return "empty_summary"
	case toolAttempted:
		return "tool_attempted"
	case prefix != "" || suffix != "" || compactTag.MatchString(body):
		return "noncanonical"
	default:
		return "valid"
	}
}
