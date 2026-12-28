package cacheledger

import (
	"context"
	"encoding/json"
	"math/big"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

type Summary struct {
	Calls            int          `json:"calls"`
	PromptTokens     json.Number  `json:"prompt_tokens"`
	CachedTokens     json.Number  `json:"cached_tokens"`
	ExpectedTokens   json.Number  `json:"expected_tokens"`
	TheoryRate       *json.Number `json:"theory_rate"`
	ActualRate       *json.Number `json:"actual_rate"`
	ProviderDebtRate *json.Number `json:"provider_debt_rate"`
}

// Round nonnegative ratios to nearest, with ties to even. Keep token counts
// exact above 2^53 and avoid a second rounding step at decimal boundaries.
func roundedRatio(numerator, denominator *big.Int) *big.Int {
	var quotient, remainder big.Int
	quotient.QuoRem(numerator, denominator, &remainder)
	cmp := remainder.Lsh(&remainder, 1).Cmp(denominator)
	if cmp > 0 || cmp == 0 && quotient.Bit(0) != 0 {
		quotient.Add(&quotient, big.NewInt(1))
	}
	return &quotient
}

func reportRate(count, total *big.Int) *json.Number {
	million := big.NewInt(1_000_000)
	units := roundedRatio(new(big.Int).Mul(count, million), total)
	var integral, fractional big.Int
	integral.QuoRem(units, million, &fractional)
	fraction := fractional.String()
	fraction = strings.TrimRight(strings.Repeat("0", 6-len(fraction))+fraction, "0")
	if fraction == "" {
		fraction = "0"
	}
	return new(json.Number(integral.String() + "." + fraction))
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

type ForkDetail struct {
	Path      *string `json:"path"`
	MTime     *string `json:"mtime"`
	Size      *int64  `json:"size"`
	RefTS     *string `json:"ref_ts"`
	SHABefore *string `json:"sha_before"`
	SHAAfter  *string `json:"sha_after"`
}

type ForkRow struct {
	TS               string     `json:"ts"`
	Index            int        `json:"index"`
	Label            string     `json:"label"`
	Kind             string     `json:"kind"`
	Blame            string     `json:"blame"`
	Avoidable        *bool      `json:"avoidable"`
	TokensLost       *int64     `json:"tokens_lost"`
	SegmentsAffected int        `json:"segments_affected"`
	Verdict          string     `json:"verdict"`
	Detail           ForkDetail `json:"detail"`
}

type Report struct {
	SessionID string    `json:"session_id"`
	Summary   Summary   `json:"summary"`
	Forks     []ForkRow `json:"forks"`
	Calls     []CallRow `json:"calls"`
}

// Report reads the canonical key and echoes the request's spelling. An empty
// canonical key represents a session that could not be resolved.
func (l *Ledger) Report(ctx context.Context, canonical, requested string, limit int) Report {
	report := Report{SessionID: requested, Forks: []ForkRow{}, Calls: []CallRow{}}
	if l.db == nil || canonical == "" {
		return report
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
		return report
	}
	for _, call := range calls[:min(max(limit, 0), len(calls))] {
		report.Calls = append(report.Calls, call.CallRow)
	}

	for position, call := range calls {
		if len(report.Forks) >= limit {
			break
		}
		if call.Fork == nil {
			continue
		}
		row := *call.Fork
		row.TS, row.Verdict = call.TS, call.Verdict
		row.Blame, row.Avoidable = blame(calls, position, row.Label)
		report.Forks = append(report.Forks, row)
	}
	report.Summary = summarize(calls)
	return report
}

func summarize(calls []record) Summary {
	var prompt, cached, expected, debt big.Int
	var amount big.Int
	add := func(total *big.Int, count int64) {
		total.Add(total, amount.SetInt64(max(0, count)))
	}
	for _, call := range calls {
		add(&prompt, call.Prompt)
		add(&cached, call.Cached)
		if call.Expected != nil {
			add(&expected, *call.Expected)
			if (call.Verdict == granular || call.Verdict == underdelivery) && *call.Expected > max(0, call.Cached) {
				add(&debt, *call.Expected-max(0, call.Cached))
			}
		}
	}
	summary := Summary{Calls: len(calls), PromptTokens: json.Number(prompt.String()),
		CachedTokens: json.Number(cached.String()), ExpectedTokens: json.Number(expected.String())}
	if prompt.Sign() > 0 {
		summary.TheoryRate = reportRate(&expected, &prompt)
		summary.ActualRate = reportRate(&cached, &prompt)
		summary.ProviderDebtRate = reportRate(&debt, &prompt)
	}
	return summary
}
