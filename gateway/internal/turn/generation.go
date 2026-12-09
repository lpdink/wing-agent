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
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func maxTurnsError(limit int) error { return fmt.Errorf("Reached max turns limit: %d", limit) }

var (
	errNoFinal = errors.New("provider did not emit authoritative content_blocks (stream ended without a complete block array)")
	errEmpty   = errors.New("模型本轮未产出 content，也没有收敛的 tool call（空响应 / 流被截断；reasoning 不作为收尾依据）")
	errCutTool = errors.New("模型本轮有 content 但 tool call 未收敛（流被截断）：content 已提交，未收敛的 tool call 未提交")
)

func (r *Runner) generate(ctx context.Context, active *session.Turn, binding Binding, turnResult *session.Result) (conversation.Message, error) {
	policy := binding.GenerationRetry
	if policy == nil {
		defaults := provider.DefaultConfig()
		policy = &RetryPolicy{MaxRetries: defaults.MaxRetries, MaxDelay: defaults.MaxRetryDelay}
	}
	maxDelay := max(policy.MaxDelay, 0)
	delay := min(3*time.Second, maxDelay)
	model := binding.Model
	for attempt := 1; ; attempt++ {
		window, err := active.History(ctx)
		if err != nil {
			return conversation.Message{}, err
		}
		stream, err := r.stream(ctx, active, binding, window)
		message := conversation.Message{Role: conversation.RoleAssistant, Blocks: stream.Blocks, Usage: stream.Usage, StopReason: stream.StopReason}
		if cause := ctx.Err(); cause != nil {
			if err := commitPartial(context.WithoutCancel(ctx), active, model, message); err != nil {
				return conversation.Message{}, err
			}
			return conversation.Message{}, cause
		}
		if err != nil {
			return conversation.Message{}, err
		}
		switch {
		case !stream.Final:
			err = errNoFinal
		case len(message.ToolCalls()) != 0:
			addUsage(&turnResult.Usage, message.Usage)
			return message, nil
		case strings.TrimSpace(message.Text()) == "":
			err = errEmpty
		case stream.Unfinished != 0:
			if err := active.Commit(ctx, []conversation.Message{message}); err != nil {
				return conversation.Message{}, err
			}
			err = errCutTool
		default:
			addUsage(&turnResult.Usage, message.Usage)
			return message, nil
		}
		if stream.Final {
			addUsage(&turnResult.Usage, message.Usage)
		}
		if err := active.EmitBlocks(ctx, nil); err != nil {
			return conversation.Message{}, err
		}
		if attempt > policy.MaxRetries {
			return conversation.Message{}, err
		}
		if err := active.Emit(ctx, "notice", retryEvent("模型生成", attempt, policy.MaxRetries, delay, err)); err != nil {
			return conversation.Message{}, err
		}
		timer := time.NewTimer(delay)
		select {
		case <-ctx.Done():
			timer.Stop()
			return conversation.Message{}, ctx.Err()
		case <-timer.C:
		}
		delay += min(delay, maxDelay-delay)
		binding, err = r.deps.Resolve(ctx, active)
		if err != nil {
			return conversation.Message{}, err
		}
		binding.Model = model
	}
}

func addUsage(total *conversation.Usage, usage *conversation.Usage) {
	if usage != nil {
		total.PromptTokens += usage.PromptTokens
		total.CompletionTokens += usage.CompletionTokens
		total.CachedTokens += usage.CachedTokens
	}
}

func (r *Runner) stream(ctx context.Context, active *session.Turn, binding Binding, window []conversation.Message) (provider.Result, error) {
	call := binding.call(active.SessionID(), modelWindow(binding.System, window), true)
	call.Accumulator = new(provider.Accumulator)
	started := time.Now()
	var lastUsage *conversation.Usage
	var usageAttempt, finalAttempt int
	var emitErr error
	result, err := r.deps.Generate(ctx, binding.Provider, call, func(frame provider.Frame) {
		if emitErr != nil || ctx.Err() != nil {
			return
		}
		if frame.Blocks != nil {
			finalAttempt = frame.Attempt
		}
		if nonzeroUsage(frame.Usage) {
			lastUsage = frame.Usage
			usageAttempt = frame.Attempt
		}
		events := frameEvents(frame, binding.Provider, time.Since(started))
		if frame.Retry != nil && frame.Retry.Exhausted {
			// The session terminal path reports the failed generation.
			return
		}
		blocks := call.Accumulator.Snapshot().Blocks
		if frame.Retry != nil {
			blocks = nil
		}
		emitErr = active.EmitBlocks(ctx, blocks, events...)
	})
	if lastUsage != nil {
		result.Usage = lastUsage
	} else if !nonzeroUsage(result.Usage) {
		result.Usage = nil
	}
	if err == nil && emitErr == nil && result.Final && finalAttempt != 0 && finalAttempt == usageAttempt {
		emitErr = active.Emit(ctx, "llm_call_finished", fields{"stop_reason": result.StopReason})
	}
	return result, errors.Join(err, emitErr)
}

func nonzeroUsage(usage *conversation.Usage) bool {
	return usage != nil && (usage.PromptTokens != 0 || usage.CompletionTokens != 0)
}

func commitPartial(ctx context.Context, active *session.Turn, model string, assistant conversation.Message) error {
	if len(assistant.Blocks) == 0 {
		return nil
	}
	reason := "interrupted"
	assistant.StopReason = &reason
	calls := assistant.ToolCalls()
	batch := make([]conversation.Message, 1, len(calls)+1)
	batch[0] = assistant
	for _, call := range calls {
		batch = append(batch, toolMessage(call, interruptedResult(), nil))
	}
	if err := active.Commit(ctx, batch); err != nil {
		return err
	}
	for _, call := range calls {
		emitToolResult(ctx, active, model, call, interruptedResult())
	}
	return nil
}

func interruptedResult() tools.Result {
	return tools.Result{Output: tools.Output{Content: "Tool call interrupted by user."}}
}
