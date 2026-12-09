package cacheledger

import (
	"context"
	"math"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

type Summary struct {
	Calls            int      `json:"calls"`
	PromptTokens     int64    `json:"prompt_tokens"`
	CachedTokens     int64    `json:"cached_tokens"`
	ExpectedTokens   int64    `json:"expected_tokens"`
	TheoryRate       *float64 `json:"theory_rate"`
	ActualRate       *float64 `json:"actual_rate"`
	ProviderDebtRate *float64 `json:"provider_debt_rate"`
}

type CallRow struct {
	TS          string `json:"ts"`
	Model       string `json:"model"`
	Purpose     string `json:"purpose"`
	Prompt      int64  `json:"prompt"`
	Cached      int64  `json:"cached"`
	Expected    *int64 `json:"expected"`
	Verdict     string `json:"verdict"`
	Fingerprint string `json:"fp"`
}

type Report struct {
	SessionID string    `json:"session_id"`
	Summary   Summary   `json:"summary"`
	Forks     []any     `json:"forks"`
	Calls     []CallRow `json:"calls"`
}

// Report reads the canonical key and echoes the request's spelling. An empty
// canonical key represents a session that could not be resolved.
func (l *Ledger) Report(ctx context.Context, canonical, requested string, limit int) Report {
	empty := Report{SessionID: requested, Forks: []any{}, Calls: []CallRow{}}
	if l.db == nil || canonical == "" {
		return empty
	}
	ctx, cancel := context.WithTimeout(ctx, sqlite.DiagnosticBusyTimeout)
	defer cancel()
	var calls []record
	err := l.db.WithConn(ctx, sqlite.DiagnosticBusyTimeout, func(q *sqlite.Queries) error {
		var err error
		calls, err = recent(ctx, q, canonical)
		return err
	})
	if err != nil {
		l.warn(ctx, "read cache report", canonical, err)
		return empty
	}
	for _, call := range calls[:min(max(limit, 0), len(calls))] {
		empty.Calls = append(empty.Calls, call.CallRow)
	}
	empty.Summary = summarize(calls)
	return empty
}

func summarize(calls []record) Summary {
	summary := Summary{Calls: len(calls)}
	var debt int64
	for _, call := range calls {
		summary.PromptTokens += max(0, call.Prompt)
		cached := max(0, call.Cached)
		summary.CachedTokens += cached
		if call.Expected != nil {
			summary.ExpectedTokens += max(0, *call.Expected)
			if (call.Verdict == granular || call.Verdict == underdelivery) && *call.Expected > cached {
				debt += *call.Expected - cached
			}
		}
	}
	if summary.PromptTokens > 0 {
		rate := func(numerator int64) *float64 {
			return new(math.RoundToEven(float64(numerator)/float64(summary.PromptTokens)*1e6) / 1e6)
		}
		summary.TheoryRate = rate(summary.ExpectedTokens)
		summary.ActualRate = rate(summary.CachedTokens)
		summary.ProviderDebtRate = rate(debt)
	}
	return summary
}
