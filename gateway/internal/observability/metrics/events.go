package metrics

import (
	"context"
	"encoding/json"
	"strconv"
	"time"
)

// LLMUsage contains the facts from one accepted usage event. Record completion
// separately when the generation reaches its terminal frame.
type LLMUsage struct {
	Provider, Model                        string
	PromptTokens, CompletionTokens, Cached int64
	Duration, FirstChunk                   time.Duration
	CacheVerdict                           string
	CacheExpected                          *int64
}

func (r *Registry) RecordLLMUsage(ctx context.Context, usage LLMUsage) {
	provider, model := "other", "other"
	if r.options.Identity != nil {
		provider, model = r.options.Identity(usage.Provider, usage.Model)
	}
	r.Add(LLMCalls, 1, provider, model)
	r.recordTokens(ctx, LLMTokens, usage.PromptTokens, "prompt", provider, model)
	r.recordTokens(ctx, LLMTokens, usage.CompletionTokens, "completion", provider, model)
	r.recordTokens(ctx, LLMTokens, usage.Cached, "cached", provider, model)
	if usage.Duration > 0 {
		r.Observe(LLMDuration, usage.Duration.Seconds(), provider, model)
	}
	r.Observe(LLMFirstChunk, usage.FirstChunk.Seconds(), provider, model)
	switch usage.CacheVerdict {
	case "hit", "block_granularity", "provider_underdelivered", "prefix_broken", "cold", "cold_expired":
		r.Add(CacheVerdicts, 1, usage.CacheVerdict)
	}
	if usage.CacheExpected != nil {
		r.Add(CacheExpectedTokens, *usage.CacheExpected)
	}
}

func (r *Registry) RecordLLMFinished(reason string) {
	switch reason {
	case "stop", "length", "tool_calls", "content_filter", "function_call", "end_turn", "max_tokens",
		"stop_sequence", "tool_use", "pause_turn", "refusal", "interrupted":
	default:
		reason = "other"
	}
	r.Add(LLMStopReasons, 1, reason)
}

// RecordLLMFailure counts retry attempts and final failures at their owning layer.
// The provider adapter classifies network and HTTP failures before calling it.
func (r *Registry) RecordLLMFailure(stage, class string, exhausted bool) {
	if stage != "transport" && stage != "generation" {
		return
	}
	if !exhausted {
		r.Add(LLMRetries, 1, stage)
		return
	}
	if stage != "transport" && class != "invalid_generation" {
		return
	}
	switch class {
	case "closed", "header_timeout", "invalid_generation", "stream_error", "stream_idle", "total_timeout",
		"http_429", "http_5xx", "http_4xx", "timeout", "connect":
	default:
		class = "other"
	}
	r.Add(LLMErrors, 1, class)
}

func (r *Registry) RecordTurn(subtype string, rounds int, duration *time.Duration) {
	switch subtype {
	case "success", "error_during_execution", "error_max_turns":
	default:
		return
	}
	r.Add(Turns, 1, subtype)
	if duration != nil {
		r.Observe(TurnDuration, duration.Seconds())
	}
	r.Observe(LLMRounds, float64(rounds))
}

func (r *Registry) RecordTool(name string, success bool, duration *time.Duration) {
	switch name {
	case "Bash", "Read", "Write", "Edit", "Glob", "Grep", "ReadImage", "AskUserQuestion", "TodoWrite", "MemoryWrite", "MemoryQuery":
	default:
		name = "other"
	}
	if duration == nil {
		r.Add(ToolCalls, 1, name, "not_executed")
		return
	}
	outcome := "error"
	if success {
		outcome = "ok"
	}
	r.Add(ToolCalls, 1, name, outcome)
	r.Observe(ToolDuration, duration.Seconds(), name)
}

// RecordCompactionTokens observes the provider's exact counts, including overflow diagnostics.
func (r *Registry) RecordCompactionTokens(ctx context.Context, mode string, prompt, completion json.Number) {
	if mode != "manual" && mode != "auto" {
		return
	}
	for _, token := range []struct {
		kind  string
		count json.Number
	}{{"prompt", prompt}, {"completion", completion}} {
		count, err := token.count.Int64()
		if err != nil {
			r.warnTokenRange(ctx, token.kind)
			continue
		}
		r.recordTokens(ctx, CompactionTokens, count, token.kind, mode)
	}
}

func (r *Registry) recordTokens(ctx context.Context, family Metric, amount int64, kind string, labels ...string) {
	if amount == 0 {
		return
	}
	if amount < 0 || amount > 1<<53 {
		r.warnTokenRange(ctx, kind)
		return
	}
	r.Add(family, amount, append(labels, kind)...)
}

func (r *Registry) warnTokenRange(ctx context.Context, kind string) {
	r.options.Logger.WarnContext(ctx, "Ignoring provider "+kind+" token count outside (0, 2**53]")
}

func (r *Registry) RecordCompaction(mode, outcome string) {
	if mode != "manual" && mode != "auto" {
		return
	}
	switch outcome {
	case "applied", "failed", "discarded", "cancelled":
		r.Add(Compactions, 1, mode, outcome)
	}
}

func (r *Registry) RecordEvent(event string, fanout time.Duration) {
	r.CountEvent(event)
	r.Observe(EventBusFanout, fanout.Seconds())
}

// CountEvent records a live event before its transport fanout completes.
func (r *Registry) CountEvent(event string) {
	switch event {
	case "aside_delta", "aside_done", "aside_failed", "aside_started", "assistant_turn", "ask", "ask_settled", "branch_targets", "compact_done", "context_stats",
		"delivered", "diff_content", "done", "error", "interrupted", "llm_call_finished", "llm_call_metrics",
		"notice", "reasoning", "session_history_refreshed", "session_init", "session_state_changed", "settings_changed",
		"sync_session", "text", "tool_call", "tool_call_result", "tool_call_stream", "tool_execution_timing",
		"tool_result_turn", "turn_result", "turn_started", "user_message_accepted", "user_message_committed",
		"user_message_queued", "user_messages_dropped":
	default:
		event = "other"
	}
	r.Add(EventBusEvents, 1, event)
}

func (r *Registry) RecordError(component, kind string) {
	known := false
	switch component {
	case "tool":
		switch kind {
		case "error", "exception", "invalid_args", "unknown_tool", "remote_unavailable", "remote_send_failed", "remote_timeout":
			known = true
		}
	case "worker":
		// Worker replacement after an escaped exception (died, turn_crash) is Python-specific.
		known = kind == "undead" || kind == "died" || kind == "turn_crash"
	case "store":
		known = kind == "write_uncertain" || kind == "sealed_drop" || kind == "aux_corrupt" || kind == "archive_corrupt"
	case "db":
		switch kind {
		case "audit_dropped", "audit_unavailable", "degraded", "busy", "write_failed", "reclaim_failed", "usage_rollup_build_failed":
			known = true
		}
	case "wake":
		known = kind == "write_lost" || kind == "dispatch_failed"
	case "ws":
		known = kind == "invalid_frame" || kind == "frame_oversized"
	}
	if known {
		r.Add(Errors, 1, component, kind)
		return
	}
	r.mu.Lock()
	warn := !r.warned
	r.warned = true
	r.mu.Unlock()
	if warn {
		r.options.Logger.Warn("Ignoring unregistered telemetry error", "component", component, "kind", kind)
	}
}

// RecordHTTP is called on request completion with the registered route template.
// Give path relative to the gateway mount and an empty route for unmatched requests.
func (r *Registry) RecordHTTP(method, path, route string, status int, elapsed time.Duration) {
	if path == "/metrics" || route == "/metrics" {
		return
	}
	switch method {
	case "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH":
	default:
		method = "other"
	}
	if route == "" {
		route = "unmatched"
	}
	r.Add(HTTPRequests, 1, method, route, strconv.Itoa(status))
	if path != "/api/health" && route != "/api/health" {
		r.Observe(HTTPDuration, elapsed.Seconds(), route)
	}
}
