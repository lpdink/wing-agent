package turn

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"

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

// ModelFailure describes a retry decision or a terminal model failure.
type ModelFailure struct {
	Provider, Model, Operation, Stage string
	Attempt                           int
	Retrying                          bool
	Err                               error
}

func (r *Runner) logFailure(ctx context.Context, b *Binding, operation, stage string, attempt int, retrying bool, err error) {
	if r.deps.LogFailure == nil || ctx.Err() != nil || errors.Is(err, context.Canceled) || errors.Is(err, provider.ErrClosed) {
		return
	}
	r.deps.LogFailure(ctx, ModelFailure{Provider: b.Provider, Model: b.Model, Operation: operation,
		Stage: stage, Attempt: attempt, Retrying: retrying, Err: err})
}

func (r *Runner) observeRetry(ctx context.Context, b *Binding, operation string, retry provider.Retry) {
	if r.deps.ObserveRetry != nil {
		r.deps.ObserveRetry(ctx, retry)
	}
	if !retry.Exhausted || retry.Stage == "generation" {
		r.logFailure(ctx, b, operation, retry.Stage, retry.Attempt, !retry.Exhausted, retry.Err)
	}
}

// The returned error owns the terminal transport log, including failures before
// a provider can emit a retry frame. Retry frames still own the existing metrics.
func (r *Runner) callProvider(ctx context.Context, b *Binding, operation string, call provider.Call, emit func(provider.Frame)) (provider.Result, error) {
	result, err := r.deps.Generate(ctx, b.Provider, call, emit)
	if err != nil {
		r.logFailure(ctx, b, operation, "transport", max(1, result.Attempt), false, err)
	}
	return result, b.transportDiagnostic(err)
}

// Upstream validators may quote the entire private declaration in an HTTP or
// stream error. Project only after retry decisions and bounded telemetry.
func (b *Binding) transportDiagnostic(err error) error {
	if err == nil || !b.Tools.HasScopedTools() {
		return err
	}
	// Return just the sentinel. A wrapper or joined error can quote the private schema.
	if errors.Is(err, context.Canceled) {
		return context.Canceled
	}
	if errors.Is(err, provider.ErrClosed) {
		return provider.ErrClosed
	}
	class := provider.ErrorClass(err)
	var httpErr *provider.HTTPError
	if errors.As(err, &httpErr) {
		action := "check the model and scoped tool schemas"
		switch {
		case httpErr.StatusCode == 401 || httpErr.StatusCode == 403:
			action = "check provider credentials and access"
		case httpErr.StatusCode == 429 || httpErr.StatusCode >= 500:
			action = "check provider availability and rate limits before retrying"
		}
		return fmt.Errorf("provider transport failure (%s, HTTP %d): %s", class, httpErr.StatusCode, action)
	}
	var timeout *provider.TimeoutError
	if errors.As(err, &timeout) {
		return fmt.Errorf("provider transport failure (%s): %w", class, timeout)
	}
	return fmt.Errorf("provider transport failure (%s): check provider connectivity and scoped tool support", class)
}
