package turn

import (
	"context"
	"encoding/json"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
)

// CacheCall is one model request's observed prefix and billed tokens. Purpose
// is main for ReAct and compact for manual and background summaries.
type CacheCall struct {
	SessionID string
	Purpose   string
	Model     string
	Provider  string
	Usage     conversation.Usage
	Segments  []provider.CacheSegment
}

// CacheAttribution is derived from the confirmed ledger write for CacheCall.
// The zero value leaves live metrics unattributed.
type CacheAttribution struct {
	Expected *int64
	Verdict  string
	Diverged string
}

func (r *Runner) observeCache(ctx context.Context, sessionID, purpose string, binding Binding, usage *conversation.Usage, segments []provider.CacheSegment) CacheAttribution {
	if r.deps.ObserveCache == nil || usage == nil || len(segments) == 0 {
		return CacheAttribution{}
	}
	// An outlier projected to zero would replace the cache head with a
	// measurement that was never reported by the provider.
	if !boundedCacheTokens(usage.PromptTokenCount()) || !boundedCacheTokens(usage.CachedTokenCount()) {
		return CacheAttribution{}
	}
	return r.deps.ObserveCache(ctx, CacheCall{
		SessionID: sessionID, Purpose: purpose, Model: binding.Model, Provider: binding.Provider, Usage: *usage, Segments: segments,
	})
}

func boundedCacheTokens(count json.Number) bool {
	tokens, err := count.Int64()
	return err == nil && tokens >= 0 && tokens <= 1<<53
}

func (r *Runner) observeRetry(ctx context.Context, retry provider.Retry) {
	if r.deps.ObserveRetry != nil {
		r.deps.ObserveRetry(ctx, retry)
	}
}
