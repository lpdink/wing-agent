package cacheledger

import (
	"context"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

type record struct {
	CallRow
	TSMillis       *int64
	Segments       int
	RefFingerprint *string
}

func recent(ctx context.Context, q *sqlite.Queries, id string) ([]record, error) {
	rows, err := q.QueryContext(ctx, `
SELECT ts, fp, purpose, model, prompt, cached, expected, ref_fp, verdict, segment_count, ts_ms
FROM cache_call WHERE session_id = ? ORDER BY id DESC LIMIT ?`, id, MaxCalls)
	if err != nil {
		return nil, err
	}
	defer func() { _ = rows.Close() }()
	var calls []record
	for rows.Next() {
		var ts, fp, purpose, model, prompt, cached, expected, refFP, verdict, segments, tsMillis any
		if err := rows.Scan(&ts, &fp, &purpose, &model, &prompt, &cached, &expected, &refFP, &verdict, &segments, &tsMillis); err != nil {
			return nil, err
		}
		call := record{TSMillis: optional[int64](tsMillis), RefFingerprint: optional[string](refFP)}
		var goodTS, goodFP, goodVerdict, goodPrompt, goodCached bool
		call.TS, goodTS = ts.(string)
		call.Fingerprint, goodFP = fp.(string)
		call.Verdict, goodVerdict = verdict.(string)
		call.Prompt, goodPrompt = prompt.(int64)
		call.Cached, goodCached = cached.(int64)
		if !goodTS || !goodFP || !goodVerdict || !goodPrompt || !goodCached {
			continue
		}
		call.Purpose, _ = purpose.(string)
		call.Model, _ = model.(string)
		call.Expected = optional[int64](expected)
		if count, ok := segments.(int64); ok {
			call.Segments = int(count)
		}
		calls = append(calls, call)
	}
	return calls, rows.Err()
}

func optional[T string | int64](raw any) *T {
	if value, ok := raw.(T); ok {
		return &value
	}
	return nil
}

func appendCall(ctx context.Context, q *sqlite.Queries, id, provider string, call record) error {
	_, err := q.ExecContext(ctx, `
INSERT INTO cache_call (session_id, ts, ts_ms, fp, purpose, model, provider, prompt, cached, expected, ref_fp, verdict, segment_count)
VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
		id, call.TS, call.TSMillis, call.Fingerprint, call.Purpose, call.Model, provider,
		call.Prompt, call.Cached, call.Expected, call.RefFingerprint, call.Verdict, call.Segments)
	if err != nil {
		return err
	}
	_, err = q.ExecContext(ctx, `
DELETE FROM cache_call WHERE session_id = ?1 AND id <= (
    SELECT id FROM cache_call WHERE session_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2
)`, id, MaxCalls)
	return err
}
