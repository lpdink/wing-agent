package observability

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

// Every local offset is less than 24 hours in magnitude. Once a fact is
// 48 hours after the first epoch in its table, its frozen wall time cannot
// be earlier than that first fact's wall time, even across offset changes.
// Bound each textual MIN by that indexed prefix to avoid full history scans.
const earliestUsageDay = `SELECT MIN(day) FROM (
	SELECT MIN(substr(ts, 1, 10)) AS day FROM audit_llm_call
	WHERE ts_ms <= (SELECT MIN(ts_ms) FROM audit_llm_call) + :epoch_guard
	UNION ALL SELECT MIN(substr(ts, 1, 10)) FROM audit_tool_call
	WHERE ts_ms <= (SELECT MIN(ts_ms) FROM audit_tool_call) + :epoch_guard
	UNION ALL SELECT MIN(substr(ts, 1, 10)) FROM audit_user_message
	WHERE tool_call_id IS NULL AND ts_ms <= (SELECT MIN(ts_ms) FROM audit_user_message WHERE tool_call_id IS NULL) + :epoch_guard
)`

const usageScopeExists = `SELECT 1 FROM (
	SELECT 1 FROM session_catalog WHERE session_id = :sid
	UNION ALL SELECT 1 FROM audit_llm_call WHERE session_id = :sid
	UNION ALL SELECT 1 FROM audit_tool_call WHERE session_id = :sid
	UNION ALL SELECT 1 FROM audit_user_message WHERE session_id = :sid
) LIMIT 1`

const usageTree = ` AND session_id IN (
	WITH RECURSIVE tree(sid) AS (
		SELECT :sid UNION SELECT c.session_id FROM session_catalog c
		JOIN tree ON c.parent_session_id = tree.sid
	) SELECT sid FROM tree
)`

// Only constant SQL fragments are composed. Dates and scope use named parameters
// shared by all three arms of the union, so the planner sees each ts_ms index.
const usageFilter = `ts >= :since AND ts < :until_end AND ts_ms >= :low AND ts_ms < :high`

const llmFacts = `SELECT NULLIF(session_id, '') AS session_id, substr(ts, 1, 10) AS day, model AS name,
	COALESCE(provider, '') AS provider, 0 AS user_messages, 1 AS llm_calls,
	0 AS tool_calls, 0 AS tool_errors, 0 AS human_messages, prompt_tokens, completion_tokens, cached_tokens,
	COALESCE(duration_ms, 0) AS llm_time_ms, 0 AS tool_time_ms
	FROM audit_llm_call WHERE `

const toolFacts = `SELECT NULLIF(session_id, '') AS session_id, substr(ts, 1, 10) AS day, tool_name AS name,
	'' AS provider, 0 AS user_messages, 0 AS llm_calls, 1 AS tool_calls,
	CASE WHEN success = 0 THEN 1 ELSE 0 END AS tool_errors, 0 AS human_messages,
	0 AS prompt_tokens, 0 AS completion_tokens, 0 AS cached_tokens,
	0 AS llm_time_ms, COALESCE(duration_ms, 0) AS tool_time_ms
	FROM audit_tool_call WHERE `

const userFacts = `SELECT NULLIF(session_id, ''), substr(ts, 1, 10), '', '', 1, 0, 0, 0,
	CASE WHEN sender_kind = 'user' THEN 1 ELSE 0 END, 0, 0, 0, 0, 0
	FROM audit_user_message WHERE tool_call_id IS NULL AND `

const rollupFacts = `SELECT NULLIF(session_id, '') AS session_id, day,
	user_messages, llm_calls, tool_calls, tool_errors, human_messages, prompt_tokens,
	completion_tokens, cached_tokens, llm_time_ms, tool_time_ms FROM usage_rollup WHERE `

const rollupModelFacts = `SELECT NULLIF(session_id, '') AS session_id, model AS name, provider,
	0 AS user_messages, llm_calls, 0 AS tool_calls, 0 AS tool_errors, 0 AS human_messages, prompt_tokens,
	completion_tokens, cached_tokens, llm_time_ms, 0 AS tool_time_ms FROM usage_rollup WHERE llm_calls > 0 AND `

const rollupToolFacts = `SELECT NULLIF(session_id, '') AS session_id, tool_name AS name,
	0 AS user_messages, 0 AS llm_calls, tool_calls, tool_errors, 0 AS human_messages, 0 AS prompt_tokens,
	0 AS completion_tokens, 0 AS cached_tokens, 0 AS llm_time_ms, tool_time_ms FROM usage_rollup WHERE tool_calls > 0 AND `

const rollupFilter = `day >= :since AND day < :until_end`

const measureColumns = `COUNT(DISTINCT session_id) AS sessions,
	SUM(user_messages) AS user_messages, SUM(llm_calls) AS llm_calls,
	SUM(tool_calls) AS tool_calls, SUM(tool_errors) AS tool_errors,
	SUM(prompt_tokens) AS prompt_tokens, SUM(completion_tokens) AS completion_tokens,
	SUM(cached_tokens) AS cached_tokens, SUM(llm_time_ms) AS llm_time_ms,
	SUM(tool_time_ms) AS tool_time_ms, SUM(human_messages) AS human_messages`

func earliestDay(ctx context.Context, queries *sqlite.Queries, rollup bool) (*string, error) {
	var raw any
	if rollup {
		err := queries.QueryRowContext(ctx, "SELECT MIN(day) FROM usage_rollup").Scan(&raw)
		return usageText(raw), err
	}
	err := queries.QueryRowContext(ctx, earliestUsageDay, sql.Named("epoch_guard", (48*time.Hour).Milliseconds())).Scan(&raw)
	return usageText(raw), err
}

func checkUsageScope(ctx context.Context, queries *sqlite.Queries, id string) error {
	var found int
	err := queries.QueryRowContext(ctx, usageScopeExists, sql.Named("sid", id)).Scan(&found)
	if errors.Is(err, sql.ErrNoRows) {
		return usageError{kind: ErrUnknownSession, detail: fmt.Sprintf("session not found: %q", id)}
	}
	return err
}

func readUsage(ctx context.Context, queries *sqlite.Queries, window usageWindow, group GroupBy, rollup bool) (Measures, []usageBucket, error) {
	predicate := usageFilter
	args := []any{
		sql.Named("since", window.start.Format(time.DateOnly)),
		sql.Named("until_end", endExclusiveDay(window.end)),
	}
	if rollup {
		predicate = rollupFilter
	} else {
		// The index envelope covers offset changes. The stored wall date defines the bucket.
		args = append(args, sql.Named("low", window.start.AddDate(0, 0, -2).UnixMilli()),
			sql.Named("high", window.end.AddDate(0, 0, 3).UnixMilli()))
	}
	if window.sessionID != nil {
		scope := " AND session_id = :sid"
		if window.tree {
			scope = usageTree
		}
		predicate += scope
		args = append(args, sql.Named("sid", *window.sessionID))
	}
	llm, tool := llmFacts+predicate, toolFacts+predicate
	all := llm + " UNION ALL " + tool + " UNION ALL " + userFacts + predicate
	if rollup {
		all, llm, tool = rollupFacts+predicate, rollupModelFacts+predicate, rollupToolFacts+predicate
	}
	var raw [11]any
	if err := queries.QueryRowContext(ctx, "SELECT "+measureColumns+" FROM ("+all+")", args...).Scan(measureTargets(&raw)...); err != nil {
		return Measures{}, nil, err
	}
	totals := readMeasures(raw)
	var query string
	switch group {
	case ByDay:
		query = "SELECT day, NULL, NULL, NULL, NULL, " + measureColumns + " FROM (" + all + ") GROUP BY day"
	case ByModel:
		query = "SELECT name, provider, NULL, NULL, NULL, " + measureColumns + " FROM (" + llm + ") GROUP BY provider, name"
	case ByTool:
		query = "SELECT name, NULL, NULL, NULL, NULL, " + measureColumns + " FROM (" + tool + ") GROUP BY name"
	default:
		query = `SELECT b.session_id, NULL, c.parent_session_id, c.workspace, c.template_name,
			b.sessions, b.user_messages, b.llm_calls, b.tool_calls, b.tool_errors,
			b.prompt_tokens, b.completion_tokens, b.cached_tokens, b.llm_time_ms, b.tool_time_ms, b.human_messages
			FROM (SELECT session_id, ` + measureColumns + ` FROM (` + all + `) GROUP BY session_id) b
			LEFT JOIN session_catalog c ON c.session_id = b.session_id`
	}
	rows, err := queries.QueryContext(ctx, query, args...)
	if err != nil {
		return Measures{}, nil, err
	}
	defer rows.Close()
	var buckets []usageBucket
	for rows.Next() {
		var key, provider, parent, workspace, template any
		targets := append([]any{&key, &provider, &parent, &workspace, &template}, measureTargets(&raw)...)
		if err := rows.Scan(targets...); err != nil {
			return Measures{}, nil, err
		}
		if text, ok := key.(string); ok {
			buckets = append(buckets, usageBucket{text, textOrEmpty(usageText(provider)), usageText(parent),
				usageText(workspace), usageText(template), readMeasures(raw)})
		}
	}
	return totals, buckets, rows.Err()
}

func measureTargets(raw *[11]any) []any {
	targets := make([]any, len(raw))
	for i := range raw {
		targets[i] = &raw[i]
	}
	return targets
}

func readMeasures(raw [11]any) Measures {
	counts := [11]int64{}
	for i, v := range raw {
		switch value := v.(type) {
		case int64:
			counts[i] = value
		case float64:
			counts[i] = int64(value)
		}
	}
	return Measures{Sessions: counts[0], UserMessages: counts[1], LLMCalls: counts[2], ToolCalls: counts[3],
		ToolErrors: counts[4], PromptTokens: counts[5], CompletionTokens: counts[6], CachedTokens: counts[7],
		LLMTimeMS: counts[8], ToolTimeMS: counts[9], HumanMessages: counts[10]}
}

func usageText(v any) *string {
	if text, ok := v.(string); ok {
		return &text
	}
	return nil
}

func endExclusiveDay(end time.Time) string {
	if end.Year() == 9999 && end.Month() == time.December && end.Day() == 31 {
		return "9999-12-32"
	}
	return end.AddDate(0, 0, 1).Format(time.DateOnly)
}
