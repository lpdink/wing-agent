package observability

import (
	"context"
	"database/sql"
	"errors"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

const rollupLLM = `INSERT INTO usage_rollup (
	day, session_id, provider, model, tool_name, llm_calls,
	prompt_tokens, completion_tokens, cached_tokens, llm_time_ms
) `

const mergeLLM = ` ON CONFLICT(day, session_id, provider, model, tool_name) DO UPDATE SET
	llm_calls = llm_calls + excluded.llm_calls,
	prompt_tokens = prompt_tokens + excluded.prompt_tokens,
	completion_tokens = completion_tokens + excluded.completion_tokens,
	cached_tokens = cached_tokens + excluded.cached_tokens,
	llm_time_ms = llm_time_ms + excluded.llm_time_ms`

const rollupTool = `INSERT INTO usage_rollup (
	day, session_id, provider, model, tool_name, tool_calls, tool_errors, tool_time_ms
) `

const mergeTool = ` ON CONFLICT(day, session_id, provider, model, tool_name) DO UPDATE SET
	tool_calls = tool_calls + excluded.tool_calls,
	tool_errors = tool_errors + excluded.tool_errors,
	tool_time_ms = tool_time_ms + excluded.tool_time_ms`

const rollupMessage = `INSERT INTO usage_rollup (
	day, session_id, provider, model, tool_name, user_messages, human_messages
) `

const mergeMessage = ` ON CONFLICT(day, session_id, provider, model, tool_name) DO UPDATE SET
	user_messages = user_messages + excluded.user_messages,
	human_messages = human_messages + excluded.human_messages`

const upsertRollupLLM = rollupLLM +
	`VALUES (substr(?, 1, 10), COALESCE(?, ''), COALESCE(?, ''), ?, '', 1, ?, ?, ?, COALESCE(?, 0))` + mergeLLM

const upsertRollupTool = rollupTool +
	`VALUES (substr(?, 1, 10), COALESCE(?, ''), '', '', ?, 1, ?, ?)` + mergeTool

const upsertRollupMessage = rollupMessage +
	`VALUES (substr(?, 1, 10), ?, '', '', '', 1, ?)` + mergeMessage

const rollupBuilt = `SELECT built FROM usage_rollup_meta WHERE id = 1`

func usageRollupBuilt(ctx context.Context, q *sqlite.Queries) (bool, error) {
	var built int
	err := q.QueryRowContext(ctx, rollupBuilt).Scan(&built)
	if errors.Is(err, sql.ErrNoRows) {
		return false, nil
	}
	return built == 1, err
}

// EnsureUsageRollup rebuilds the projection when invalid or explicitly forced.
// Readers can aggregate the audit facts directly if rebuilding fails.
func (l *Ledger) EnsureUsageRollup(ctx context.Context, force bool) error {
	if l.db == nil {
		return nil
	}
	var built bool
	if !force {
		err := l.db.WithConn(ctx, sqlite.DiagnosticBusyTimeout, func(q *sqlite.Queries) error {
			var err error
			built, err = usageRollupBuilt(ctx, q)
			return err
		})
		if err == nil && built {
			return nil
		}
	}

	rebuilt := false
	err := l.db.WithTx(ctx, sqlite.DiagnosticBusyTimeout, func(q *sqlite.Queries) error {
		if !force {
			built, err := usageRollupBuilt(ctx, q)
			if err != nil || built {
				return err
			}
		}
		for _, statement := range []string{
			`DELETE FROM usage_rollup`,
			rollupLLM + `SELECT substr(ts, 1, 10), COALESCE(session_id, ''), COALESCE(provider, ''), model, '',
				COUNT(*), SUM(prompt_tokens), SUM(completion_tokens), SUM(cached_tokens), SUM(COALESCE(duration_ms, 0))
				FROM audit_llm_call GROUP BY 1, 2, 3, 4` + mergeLLM,
			rollupTool + `SELECT substr(ts, 1, 10), COALESCE(session_id, ''), '', '', tool_name,
				COUNT(*), SUM(CASE WHEN success = 0 THEN 1 ELSE 0 END), SUM(COALESCE(duration_ms, 0))
				FROM audit_tool_call GROUP BY 1, 2, 5` + mergeTool,
			rollupMessage + `SELECT substr(ts, 1, 10), COALESCE(session_id, ''), '', '', '', COUNT(*),
				SUM(CASE WHEN sender_kind = 'user' THEN 1 ELSE 0 END)
				FROM audit_user_message WHERE tool_call_id IS NULL GROUP BY 1, 2` + mergeMessage,
			`INSERT OR REPLACE INTO usage_rollup_meta (id, built) VALUES (1, 1)`,
		} {
			if _, err := q.ExecContext(ctx, statement); err != nil {
				return err
			}
		}
		rebuilt = true
		return nil
	})
	if err != nil {
		if ctx.Err() == nil {
			if l.dbFailure != nil {
				l.dbFailure("usage_rollup_build_failed")
			}
			l.log.WarnContext(ctx, "usage_rollup: build failed, using live aggregation", "error", err)
		}
		return err
	}
	if rebuilt {
		l.log.InfoContext(ctx, "usage_rollup: rebuilt from audit rows")
	}
	return nil
}
