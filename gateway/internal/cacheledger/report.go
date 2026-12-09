package cacheledger

import (
	"bytes"
	"context"
	"encoding/json"
	"math/big"
	"strconv"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

type Summary struct {
	Calls            int         `json:"calls"`
	PromptTokens     json.Number `json:"prompt_tokens"`
	CachedTokens     json.Number `json:"cached_tokens"`
	ExpectedTokens   json.Number `json:"expected_tokens"`
	TheoryRate       *reportRate `json:"theory_rate"`
	ActualRate       *reportRate `json:"actual_rate"`
	ProviderDebtRate *reportRate `json:"provider_debt_rate"`
}

// reportRate uses the Python response's float notation, including a decimal
// point on integral rates. Summary totals and call counts use JSON integers.
type reportRate float64

func (r reportRate) MarshalJSON() ([]byte, error) {
	value := float64(r)
	if value >= 1e16 || (value > 0 && value < 1e-5) {
		number := strconv.AppendFloat(nil, value, 'e', -1, 64)
		exponent := bytes.IndexByte(number, 'e') + 2 // Skip the marker and sign.
		if number[exponent] == '0' {
			number = append(number[:exponent], number[exponent+1:]...)
		}
		return number, nil
	}
	number := strconv.AppendFloat(nil, value, 'f', -1, 64)
	if bytes.IndexByte(number, '.') == -1 {
		number = append(number, '.', '0')
	}
	return number, nil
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
		rate := func(numerator *big.Int) *reportRate {
			ratio, _ := new(big.Rat).SetFrac(numerator, &prompt).Float64()
			formatted := strconv.FormatFloat(ratio, 'f', 6, 64)
			value, _ := strconv.ParseFloat(formatted, 64)
			return new(reportRate(value))
		}
		summary.TheoryRate = rate(&expected)
		summary.ActualRate = rate(&cached)
		summary.ProviderDebtRate = rate(&debt)
	}
	return summary
}
