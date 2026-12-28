package turn

import (
	"crypto/rand"
	"encoding/hex"
	"fmt"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
)

type fields map[string]any

func FrameEvents(frame provider.Frame, providerName string, elapsed time.Duration, cache CacheAttribution) []session.Event {
	var events []session.Event
	if frame.Thinking != "" {
		events = append(events, session.Event{Type: "reasoning", Data: frame.Thinking})
	}
	if frame.Text != "" {
		events = append(events, session.Event{Type: "text", Data: frame.Text})
	}
	for _, delta := range frame.ToolDeltas {
		events = append(events, session.Event{Type: "tool_call_stream", Data: fields{
			"tool_call_id": delta.ID, "tool_name": delta.Name, "args_fragment": delta.ArgsFragment, "is_final": delta.Final,
		}})
	}
	if usage := frame.Usage; nonzeroUsage(usage) {
		durationMS := elapsed.Milliseconds()
		if elapsed > 0 {
			durationMS = max(1, durationMS)
		}
		data := fields{
			"model": usage.Model, "provider": providerName, "prompt_tokens": usage.PromptTokenCount(),
			"completion_tokens": usage.CompletionTokenCount(), "cached_tokens": usage.CachedTokenCount(),
			"first_chunk_rt_ms": usage.FirstChunkRTMS, "tokens_per_sec": usage.TokensPerSecond,
			"duration_ms": durationMS, "cache_verdict": cache.Verdict, "cache_diverged": cache.Diverged,
		}
		if usage.StopReason != nil {
			data["stop_reason"] = *usage.StopReason
		}
		if cache.Expected != nil {
			data["cache_expected_tokens"] = *cache.Expected
		}
		events = append(events, session.Event{Type: "llm_call_metrics", Data: data})
	}
	return events
}

func retryEvent(subject string, attempt, maxAttempts int, delay time.Duration, err error) fields {
	message := fmt.Sprintf("%s 调用失败 (%d/%d): %v, %.0fs 后重试", subject, attempt, maxAttempts, err, delay.Seconds())
	return RetryNotice(message, attempt, maxAttempts, delay)
}

func RetryNotice(message string, attempt, maxAttempts int, delay time.Duration) fields {
	return fields{
		"level": "warning", "message": message,
		"attempt": attempt, "max_attempts": maxAttempts, "retry_in_s": delay.Seconds(),
	}
}

func AssistantEvent(message conversation.Message, model, uuid string) fields {
	blocks := make([]fields, 0, len(message.Blocks))
	if reasoning := message.Reasoning(); reasoning != "" {
		blocks = append(blocks, fields{"type": "thinking", "thinking": reasoning})
	}
	if text := message.Text(); text != "" {
		blocks = append(blocks, fields{"type": "text", "text": text})
	}
	for _, call := range message.ToolCalls() {
		blocks = append(blocks, fields{"type": "tool_use", "id": call.ID, "name": call.Name, "input": call.Arguments})
	}
	data := fields{
		"uuid": uuid, "content_blocks": blocks, "ts": message.Timestamp,
		"model": model, "stop_reason": claudeStopReason(message, len(message.ToolCalls()) != 0),
	}
	if u := message.Usage; u != nil {
		data["usage"] = fields{"input_tokens": u.PromptTokenCount(), "output_tokens": u.CompletionTokenCount(), "cached_tokens": u.CachedTokenCount()}
	}
	return data
}

func eventID() string {
	var b [16]byte
	_, _ = rand.Read(b[:])
	return hex.EncodeToString(b[:])
}

func claudeStopReason(message conversation.Message, hasCalls bool) string {
	var reason string
	if message.StopReason != nil {
		reason = *message.StopReason
	}
	switch reason {
	case "length", "max_tokens":
		return "max_tokens"
	}
	if hasCalls {
		return "tool_use"
	}
	switch reason {
	case "tool_calls", "function_call":
		return "tool_use"
	case "content_filter":
		return "refusal"
	case "tool_use", "stop_sequence", "pause_turn", "refusal":
		return reason
	default:
		return "end_turn"
	}
}
