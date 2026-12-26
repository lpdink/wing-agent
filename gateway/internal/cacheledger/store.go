package cacheledger

import (
	"context"
	"database/sql"
	"errors"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

type record struct {
	CallRow
	TSMillis       *int64
	Segments       int
	RefFingerprint *string
	Fork           *ForkRow
}

func headFingerprint(ctx context.Context, q *sqlite.Queries, id string) (string, error) {
	var fingerprint string
	err := q.QueryRowContext(ctx, `SELECT fp FROM cache_head WHERE session_id = ?`, id).Scan(&fingerprint)
	if errors.Is(err, sql.ErrNoRows) {
		return "", nil
	}
	return fingerprint, err
}

func recent(ctx context.Context, q *sqlite.Queries, id string) ([]record, error) {
	rows, err := q.QueryContext(ctx, `
SELECT ts, fp, purpose, model, prompt, cached, expected, ref_fp, verdict, segment_count, ts_ms,
    fork_kind, fork_index, fork_label, fork_segments_affected, fork_tokens_lost,
    fork_sha_before, fork_sha_after, fork_ref_ts, fork_src_path, fork_src_mtime, fork_src_size
FROM cache_call WHERE session_id = ?1 AND (
    id >= COALESCE((SELECT id FROM cache_call WHERE session_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2), 0)
    OR id = (SELECT id FROM cache_call WHERE session_id = ?1 AND purpose NOT LIKE 'aside:%'
        AND fp = (SELECT fp FROM cache_head WHERE session_id = ?1) ORDER BY id DESC LIMIT 1)
) ORDER BY id DESC`, id, MaxCalls-1)
	if err != nil {
		return nil, err
	}
	defer func() { _ = rows.Close() }()
	var calls []record
	for rows.Next() {
		var ts, fp, purpose, model, prompt, cached, expected, refFP, verdict, segments, tsMillis any
		var forkKind, forkIndex, forkLabel, forkSegments, forkLost, shaBefore, shaAfter, refTS, path, mtime, size any
		if err := rows.Scan(&ts, &fp, &purpose, &model, &prompt, &cached, &expected, &refFP, &verdict, &segments, &tsMillis,
			&forkKind, &forkIndex, &forkLabel, &forkSegments, &forkLost, &shaBefore, &shaAfter, &refTS, &path, &mtime, &size); err != nil {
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

		kind, goodKind := forkKind.(string)
		index, goodIndex := forkIndex.(int64)
		label, goodLabel := forkLabel.(string)
		affected, goodAffected := forkSegments.(int64)
		if goodKind && goodIndex && goodLabel && goodAffected {
			detail := ForkDetail{RefTS: optional[string](refTS), SHABefore: optional[string](shaBefore), SHAAfter: optional[string](shaAfter)}
			if source := optional[string](path); source != nil {
				detail.Path, detail.MTime, detail.Size = source, optional[string](mtime), optional[int64](size)
			}
			call.Fork = &ForkRow{Kind: kind, Label: label, Index: int(index), SegmentsAffected: int(affected),
				TokensLost: optional[int64](forkLost), Detail: detail}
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

func insertCall(ctx context.Context, q *sqlite.Queries, id, provider string, call record) error {
	args := []any{id, call.TS, call.TSMillis, call.Fingerprint, call.Purpose, call.Model, provider,
		call.Prompt, call.Cached, call.Expected, call.RefFingerprint, call.Verdict, call.Segments}
	if fork := call.Fork; fork != nil {
		detail := fork.Detail
		args = append(args, fork.Kind, fork.Index, fork.Label, fork.SegmentsAffected, fork.TokensLost,
			detail.SHABefore, detail.SHAAfter, detail.RefTS, detail.Path, detail.MTime, detail.Size)
	} else {
		args = append(args, make([]any, 11)...)
	}
	_, err := q.ExecContext(ctx, `
INSERT INTO cache_call (session_id, ts, ts_ms, fp, purpose, model, provider, prompt, cached, expected, ref_fp, verdict, segment_count,
    fork_kind, fork_index, fork_label, fork_segments_affected, fork_tokens_lost,
    fork_sha_before, fork_sha_after, fork_ref_ts, fork_src_path, fork_src_mtime, fork_src_size)
VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`, args...)
	return err
}

func trimCalls(ctx context.Context, q *sqlite.Queries, id string) error {
	_, err := q.ExecContext(ctx, `
DELETE FROM cache_call WHERE session_id = ?1 AND id <= (
    SELECT id FROM cache_call WHERE session_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2
) AND id NOT IN (
    SELECT id FROM cache_call WHERE session_id = ?1 AND purpose NOT LIKE 'aside:%'
        AND fp = (SELECT fp FROM cache_head WHERE session_id = ?1) ORDER BY id DESC LIMIT 1
)`, id, MaxCalls)
	return err
}

// Clear drops the diagnostic window and head at a session lifecycle boundary.
func (l *Ledger) Clear(ctx context.Context, id string) {
	if l.db == nil {
		return
	}
	ctx, cancel := context.WithTimeout(ctx, sqlite.DiagnosticBusyTimeout)
	defer cancel()
	err := l.db.WithTx(ctx, sqlite.DiagnosticBusyTimeout, func(q *sqlite.Queries) error {
		if _, err := q.ExecContext(ctx, `DELETE FROM cache_call WHERE session_id = ?`, id); err != nil {
			return err
		}
		_, err := q.ExecContext(ctx, `DELETE FROM cache_head WHERE session_id = ?`, id)
		return err
	})
	if err != nil {
		l.warn(ctx, "clear cache ledger", id, err)
	}
}
