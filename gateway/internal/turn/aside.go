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
	var lastUsage *conversation.Usage
	var lastSegments []provider.CacheSegment
	var lastStop *string
	operation := "aside"
	if request.Purpose == "dream" {
		operation = "dream"
	}
	response, err := r.callProvider(ctx, &binding, operation, call, func(frame provider.Frame) {
		if retry := frame.Retry; retry != nil {
			r.observeRetry(ctx, &binding, operation, *retry)
		}
		toolAttempted = toolAttempted || frame.ToolAttempted || len(frame.ToolCalls) != 0 || len(frame.ToolDeltas) != 0
		if nonzeroUsage(frame.Usage) {
			lastUsage, lastSegments = frame.Usage, frame.CacheSegments
		}
		if frame.Usage != nil && frame.Usage.StopReason != nil {
			lastStop = frame.Usage.StopReason
		}
		if frame.Thinking != "" && delta != nil {
			delta("reasoning", frame.Thinking)
		}
		if frame.Text != "" && delta != nil {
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
		r.logFailure(ctx, &binding, operation, "generation", 1, false, errNoFinal)
		return session.AsideResult{}, errNoFinal
	}
	if response.StopReason == nil {
		response.StopReason = lastStop
	}
	if lastUsage == nil {
		lastUsage, lastSegments = response.Usage, response.CacheSegments
	}
	message := conversation.Message{Role: conversation.RoleAssistant, Blocks: response.Blocks}
	result := session.AsideResult{
		Content: message.Text(), Reasoning: message.Reasoning(), StopReason: response.StopReason,
		Model: binding.Model, DurationMS: time.Since(started).Milliseconds(), ToolsIgnored: []string{},
		ToolAttempted: toolAttempted || response.ToolAttempted || response.Unfinished != 0,
	}
	for _, tool := range message.ToolCalls() {
		result.ToolsIgnored = append(result.ToolsIgnored, tool.Name)
	}
	result.ToolAttempted = result.ToolAttempted || len(result.ToolsIgnored) > 0
	if strings.TrimSpace(result.Content) == "" {
		r.logFailure(ctx, &binding, operation, "generation", 1, false, errEmpty)
		if len(result.ToolsIgnored) > 0 {
			return session.AsideResult{}, fmt.Errorf("model returned no text; it attempted tool calls (%s) which aside never executes", strings.Join(result.ToolsIgnored, ", "))
		}
		return session.AsideResult{}, errors.New("model returned no text")
	}
	if nonzeroUsage(lastUsage) {
		result.Usage = *lastUsage
		// The answer is complete. Cancellation can stop cache accounting.
		if ctx.Err() == nil {
			cache := r.observeCache(ctx, request.SessionID, "aside:"+request.Purpose, binding, lastUsage, lastSegments)
			result.CacheExpected, result.CacheVerdict = cache.Expected, cache.Verdict
		}
	}
	return result, nil
}
