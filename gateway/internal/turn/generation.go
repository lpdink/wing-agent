package turn

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math/big"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

func maxTurnsError(limit int) error {
	//lint:ignore ST1005 The message is part of the public turn result.
	return fmt.Errorf("Reached max turns limit: %d", limit)
}

var (
	errNoFinal = errors.New("provider did not emit authoritative content_blocks (stream ended without a complete block array)")
	errEmpty   = errors.New("模型本轮未产出 content，也没有收敛的 tool call（空响应 / 流被截断；reasoning 不作为收尾依据）")
	errCutTool = errors.New("模型本轮有 content 但 tool call 未收敛（流被截断）：content 已提交，未收敛的 tool call 未提交")
)

// Retries keep the call name, but may resolve a new provider or model catalog.
func (b *Binding) pinCallName(name string) {
	if b.Model == name {
		return
	}
	b.Model, b.Invocation.Model = name, name
	b.Invocation.ModelID = ""
	if b.IdentifyModel != nil {
		b.Invocation.ModelID, _ = b.IdentifyModel(b.Provider, name)
	}
}

func (r *Runner) generate(ctx context.Context, active *session.Turn, binding *Binding, turnResult *session.Result) (conversation.Message, bool, error) {
	policy := binding.GenerationRetry
	if policy == nil {
		defaults := provider.DefaultConfig()
		policy = &RetryPolicy{MaxRetries: defaults.MaxRetries, MaxDelay: defaults.MaxRetryDelay}
	}
	maxDelay := max(policy.MaxDelay, 0)
	delay := min(3*time.Second, maxDelay)
	model := binding.Model
	for attempt := 1; ; attempt++ {
		if r.deps.BeforeModel != nil {
			if err := r.deps.BeforeModel(ctx, active); err != nil {
				return conversation.Message{}, false, err
			}
		}
		window, err := active.History(ctx)
		if err != nil {
			return conversation.Message{}, false, err
		}
		if attempt > 1 || r.deps.BeforeModel != nil {
			*binding, err = r.deps.Resolve(ctx, active)
			if err != nil {
				return conversation.Message{}, false, err
			}
			binding.pinCallName(model)
		}
		if r.deps.BeforeModel != nil {
			if err := active.StartPreparedCompaction(ctx); err != nil {
				return conversation.Message{}, false, err
			}
		}
		stream, authoritativeStop, err := r.stream(ctx, active, *binding, window)
		message := assistantMessage(*binding, stream)
		if cause := ctx.Err(); cause != nil {
			if err := commitPartial(context.WithoutCancel(ctx), active, model, message); err != nil {
				return conversation.Message{}, false, err
			}
			return conversation.Message{}, false, cause
		}
		if err != nil {
			return conversation.Message{}, false, err
		}
		if stream.Final {
			addUsage(&turnResult.Usage, message.Usage)
		}
		hasCalls := len(message.ToolCalls()) != 0
		switch {
		case !stream.Final:
			err = errNoFinal
		case hasCalls:
			return message, confirmedMainCall(stream, authoritativeStop, hasCalls), nil
		case strings.TrimSpace(message.Text()) == "":
			err = errEmpty
		case stream.Unfinished != 0:
			if err := active.Commit(ctx, []conversation.Message{message}); err != nil {
				return conversation.Message{}, false, err
			}
			err = errCutTool
		default:
			return message, confirmedMainCall(stream, authoritativeStop, hasCalls), nil
		}
		err = fmt.Errorf("InvalidGenerationError: %w", err)
		if resetErr := r.publishStream(ctx, active, StreamUpdate{}); resetErr != nil {
			return conversation.Message{}, false, resetErr
		}
		retry := provider.Retry{Stage: "generation", Attempt: attempt, MaxRetries: policy.MaxRetries, Delay: delay, Err: err}
		if attempt > policy.MaxRetries {
			retry.Exhausted, retry.Delay = true, 0
		}
		r.observeRetry(ctx, binding, "main", retry)
		if retry.Exhausted {
			return conversation.Message{}, false, err
		}
		if err := active.Emit(ctx, "notice", retryEvent("模型生成", attempt, policy.MaxRetries, delay, err)); err != nil {
			return conversation.Message{}, false, err
		}
		timer := time.NewTimer(delay)
		select {
		case <-ctx.Done():
			timer.Stop()
			return conversation.Message{}, false, ctx.Err()
		case <-timer.C:
		}
		delay += min(delay, maxDelay-delay)
	}
}

func assistantMessage(binding Binding, result provider.Result) conversation.Message {
	message := conversation.Message{
		Role: conversation.RoleAssistant, Blocks: result.Blocks, Usage: result.Usage, StopReason: result.StopReason,
	}
	if workspace := binding.Invocation.CWD; workspace != "" {
		message.Workspace = &workspace
	}
	if model := binding.Model; model != "" && (result.Usage == nil || result.Usage.Model == "") {
		message.ModelName = &model
	}
	return message
}

// Dream admits only final-attempt completions with a protocol stop reason.
func confirmedMainCall(result provider.Result, stopReason *string, hasCalls bool) bool {
	if !result.Final || stopReason == nil || result.Unfinished != 0 {
		return false
	}
	if hasCalls {
		return *stopReason == "tool_calls" || *stopReason == "tool_use"
	}
	switch *stopReason {
	case "stop", "end_turn", "stop_sequence":
		return !result.ToolAttempted
	default:
		return false
	}
}

func addUsage(total *conversation.Usage, usage *conversation.Usage) {
	if usage == nil {
		return
	}
	total.SetTokenCounts(
		addTokenCounts(total.PromptTokenCount(), usage.PromptTokenCount()),
		addTokenCounts(total.CompletionTokenCount(), usage.CompletionTokenCount()),
		addTokenCounts(total.CachedTokenCount(), usage.CachedTokenCount()),
	)
}

func addTokenCounts(left, right json.Number) json.Number {
	var sum, addend big.Int
	sum.SetString(left.String(), 10)
	addend.SetString(right.String(), 10)
	return json.Number(sum.Add(&sum, &addend).String())
}

func (r *Runner) stream(ctx context.Context, active *session.Turn, binding Binding, window []conversation.Message) (provider.Result, *string, error) {
	call := binding.call(active.SessionID(), modelWindow(binding.System, window), true)
	call.Accumulator = new(provider.Accumulator)
	started := time.Now()
	requestCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	var lastUsage *conversation.Usage
	var lastStop *string
	var usageAttempt, finalAttempt int
	var observed bool
	var emitErr error
	var accepted provider.Result
	result, err := r.callProvider(requestCtx, &binding, "main", call, func(frame provider.Frame) {
		if emitErr != nil || ctx.Err() != nil {
			return
		}
		if retry := frame.Retry; retry != nil {
			r.observeRetry(ctx, &binding, "main", *retry)
			if !retry.Exhausted {
				emitErr = active.Emit(ctx, "notice", retryEvent("_generate", retry.Attempt, retry.MaxRetries, retry.Delay, retry.Err))
				if emitErr != nil {
					cancel()
				}
			}
			return
		}
		if frame.Usage != nil && frame.Usage.StopReason != nil {
			lastStop = frame.Usage.StopReason
		}
		elapsed := time.Since(started)
		var attribution CacheAttribution
		if nonzeroUsage(frame.Usage) && !observed {
			observed = true
			attribution = r.observeCache(ctx, active.SessionID(), "main", binding, frame.Usage, frame.CacheSegments)
		}
		blocks, pending := call.Accumulator.SnapshotFrame()
		if frame.Blocks != nil {
			blocks = frame.Blocks
		}
		update := StreamUpdate{Blocks: blocks, Pending: pending, Events: FrameEvents(frame, binding.Provider, elapsed, attribution)}
		emitErr = r.publishStream(ctx, active, update)
		if emitErr != nil {
			cancel()
			return
		}
		accepted = provider.Result{Attempt: frame.Attempt, Blocks: blocks, Pending: pending}
		if frame.Blocks != nil {
			finalAttempt = frame.Attempt
		}
		if nonzeroUsage(frame.Usage) {
			lastUsage = frame.Usage
			usageAttempt = frame.Attempt
		}
	})
	if ctx.Err() != nil {
		// Only frames accepted by the active owner can supply interrupted
		// history. A provider may return new blocks after cancellation.
		if accepted.Attempt != result.Attempt {
			return provider.Result{}, nil, errors.Join(err, emitErr)
		}
		accepted.Usage = lastUsage
		return accepted, nil, errors.Join(err, emitErr)
	}
	if lastUsage != nil {
		result.Usage = lastUsage
	} else if !nonzeroUsage(result.Usage) {
		result.Usage = nil
	}
	if err == nil && emitErr == nil && result.Final && finalAttempt != 0 && finalAttempt == usageAttempt && finalAttempt == result.Attempt {
		data := fields{}
		if result.StopReason != nil {
			data["stop_reason"] = *result.StopReason
		}
		emitErr = active.Emit(ctx, "llm_call_finished", data)
	}
	authoritativeStop := result.StopReason
	if result.StopReason == nil {
		result.StopReason = lastStop
	}
	return result, authoritativeStop, errors.Join(err, emitErr)
}

func nonzeroUsage(usage *conversation.Usage) bool {
	return usage != nil && (usage.PromptTokenCount() != "0" || usage.CompletionTokenCount() != "0")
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
		batch = append(batch, toolMessage(call, InterruptedResult(), nil))
	}
	if err := active.Commit(ctx, batch); err != nil {
		return err
	}
	for _, call := range calls {
		emitToolResult(ctx, active, model, call, InterruptedResult(), true)
	}
	return nil
}

func InterruptedResult() tools.Result {
	return tools.Result{Output: tools.Output{Content: "Tool call interrupted by user."}}
}
