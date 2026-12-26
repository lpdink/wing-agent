package observability

import (
	"context"
	"database/sql"
	"errors"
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
	WHERE ts_ms <= (SELECT MIN(ts_ms) FROM audit_user_message) + :epoch_guard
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

const llmFacts = `SELECT session_id, substr(ts, 1, 10) AS day, model AS name,
	COALESCE(provider, '') AS provider, 0 AS user_messages, 1 AS llm_calls,
	0 AS tool_calls, 0 AS tool_errors, prompt_tokens, completion_tokens, cached_tokens,
	COALESCE(duration_ms, 0) AS llm_time_ms, 0 AS tool_time_ms
	FROM audit_llm_call WHERE `

const toolFacts = `SELECT session_id, substr(ts, 1, 10) AS day, tool_name AS name,
	'' AS provider, 0 AS user_messages, 0 AS llm_calls, 1 AS tool_calls,
	CASE WHEN success = 0 THEN 1 ELSE 0 END AS tool_errors,
	0 AS prompt_tokens, 0 AS completion_tokens, 0 AS cached_tokens,
	0 AS llm_time_ms, COALESCE(duration_ms, 0) AS tool_time_ms
	FROM audit_tool_call WHERE `

const userFacts = `SELECT session_id, substr(ts, 1, 10), '', '', 1, 0, 0, 0, 0, 0, 0, 0, 0
	FROM audit_user_message WHERE `

const measureColumns = `COUNT(DISTINCT session_id) AS sessions,
	SUM(user_messages) AS user_messages, SUM(llm_calls) AS llm_calls,
	SUM(tool_calls) AS tool_calls, SUM(tool_errors) AS tool_errors,
	SUM(prompt_tokens) AS prompt_tokens, SUM(completion_tokens) AS completion_tokens,
	SUM(cached_tokens) AS cached_tokens, SUM(llm_time_ms) AS llm_time_ms,
	SUM(tool_time_ms) AS tool_time_ms`

func earliestDay(ctx context.Context, queries *sqlite.Queries) (*string, error) {
	var raw any
	err := queries.QueryRowContext(ctx, earliestUsageDay, sql.Named("epoch_guard", (48*time.Hour).Milliseconds())).Scan(&raw)
	return usageText(raw), err
}

func checkUsageScope(ctx context.Context, queries *sqlite.Queries, id string) error {
	var found int
	err := queries.QueryRowContext(ctx, usageScopeExists, sql.Named("sid", id)).Scan(&found)
	if errors.Is(err, sql.ErrNoRows) {
		return usageError{kind: ErrUnknownSession, detail: "session not found: " + usageValueRepr(id)}
	}
	return err
}

func readUsage(ctx context.Context, queries *sqlite.Queries, window usageWindow, group GroupBy) (Measures, []usageBucket, error) {
	predicate := usageFilter
	// Day boundaries are frozen in ts. The widened epoch envelope lets SQLite
	// seek by its index even if the write and read time zones differ.
	args := []any{
		sql.Named("since", window.start.Format(time.DateOnly)),
		sql.Named("until_end", endExclusiveDay(window.end)),
		sql.Named("low", window.start.AddDate(0, 0, -2).UnixMilli()),
		sql.Named("high", window.end.AddDate(0, 0, 3).UnixMilli()),
	}
	if window.sessionID != nil {
		predicate += " AND session_id = :sid"
		if window.tree {
			predicate = usageFilter + usageTree
		}
		args = append(args, sql.Named("sid", *window.sessionID))
	}
	all := llmFacts + predicate + " UNION ALL " + toolFacts + predicate + " UNION ALL " + userFacts + predicate
	var raw [10]any
	if err := queries.QueryRowContext(ctx, "SELECT "+measureColumns+" FROM ("+all+")", args...).Scan(measureTargets(&raw)...); err != nil {
		return Measures{}, nil, err
	}
	totals := readMeasures(raw)
	var query string
	switch group {
	case ByDay:
		query = "SELECT day, NULL, NULL, NULL, NULL, " + measureColumns + " FROM (" + all + ") GROUP BY day"
	case ByModel:
		query = "SELECT name, provider, NULL, NULL, NULL, " + measureColumns + " FROM (" + llmFacts + predicate + ") GROUP BY provider, name"
	case ByTool:
		query = "SELECT name, NULL, NULL, NULL, NULL, " + measureColumns + " FROM (" + toolFacts + predicate + ") GROUP BY name"
	default:
		query = `SELECT b.session_id, NULL, c.parent_session_id, c.workspace, c.template_name,
			b.sessions, b.user_messages, b.llm_calls, b.tool_calls, b.tool_errors,
			b.prompt_tokens, b.completion_tokens, b.cached_tokens, b.llm_time_ms, b.tool_time_ms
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

func measureTargets(raw *[10]any) []any {
	return []any{&raw[0], &raw[1], &raw[2], &raw[3], &raw[4], &raw[5], &raw[6], &raw[7], &raw[8], &raw[9]}
}

func readMeasures(raw [10]any) Measures {
	counts := [10]int64{}
	for i, v := range raw {
		switch value := v.(type) {
		case int64:
			counts[i] = value
		case float64:
			counts[i] = int64(value)
		}
	}
	return Measures{counts[0], counts[1], counts[2], counts[3], counts[4], counts[5], counts[6], counts[7], counts[8], counts[9]}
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
