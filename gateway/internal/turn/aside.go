package turn

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

// Aside makes one logical provider call using the same projection as the main
// turn. Its only outputs are transient deltas, the answer, and cache attribution.
func (r *Runner) Aside(ctx context.Context, request session.AsideRequest, binding Binding, delta func(kind, text string)) (session.AsideResult, error) {
	window := append(modelWindow(binding.System, request.History), request.Tail)
	call := binding.call(request.SessionID, window, true)
	started := time.Now()
	var toolAttempted bool
	response, err := r.deps.Generate(ctx, binding.Provider, call, func(frame provider.Frame) {
		if retry := frame.Retry; retry != nil {
			r.observeRetry(ctx, *retry)
		}
		toolAttempted = toolAttempted || len(frame.ToolCalls) != 0 || len(frame.ToolDeltas) != 0
		if frame.Thinking != "" {
			delta("reasoning", frame.Thinking)
		}
		if frame.Text != "" {
			delta("text", frame.Text)
		}
	})
	if err != nil || !response.Final {
		if ctx.Err() != nil {
			return session.AsideResult{}, session.ErrAsideInterrupted
		}
		if err != nil {
			return session.AsideResult{}, err
		}
		return session.AsideResult{}, errNoFinal
	}
	message := conversation.Message{Role: conversation.RoleAssistant, Blocks: response.Blocks}
	result := session.AsideResult{
		Content: message.Text(), Reasoning: message.Reasoning(), StopReason: response.StopReason,
		Model: binding.Model, DurationMS: time.Since(started).Milliseconds(), ToolsIgnored: []string{},
		ToolAttempted: toolAttempted || response.Unfinished != 0,
	}
	for _, tool := range message.ToolCalls() {
		result.ToolsIgnored = append(result.ToolsIgnored, tool.Name)
	}
	result.ToolAttempted = result.ToolAttempted || len(result.ToolsIgnored) > 0
	if strings.TrimSpace(result.Content) == "" {
		if len(result.ToolsIgnored) > 0 {
			return session.AsideResult{}, fmt.Errorf("model returned no text; it attempted tool calls (%s) which aside never executes", strings.Join(result.ToolsIgnored, ", "))
		}
		return session.AsideResult{}, errors.New("model returned no text")
	}
	if nonzeroUsage(response.Usage) {
		result.Usage = *response.Usage
		cache := r.observeCache(ctx, request.SessionID, "aside:"+request.Purpose, binding, response.Usage, response.CacheSegments)
		result.CacheExpected, result.CacheVerdict = cache.Expected, cache.Verdict
	}
	return result, nil
}
