package observability

import (
	"cmp"
	"context"
	"errors"
	"fmt"
	"slices"
	"strings"
	"time"
	"unicode"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

const (
	DefaultRangeDays = 84
	DefaultLimit     = 20
	MaxLimit         = 200
)

var (
	ErrInvalidUsageQuery = errors.New("invalid usage query")
	ErrUnknownSession    = errors.New("usage session not found")
)

type usageError struct {
	kind   error
	detail string
}

func (e usageError) Error() string { return e.detail }
func (e usageError) Unwrap() error { return e.kind }

func invalidUsage(format string, args ...any) error {
	return usageError{kind: ErrInvalidUsageQuery, detail: fmt.Sprintf(format, args...)}
}

// usageValueRepr matches the Python error envelope's quoted user input.
func usageValueRepr(value string) string {
	quote := '\''
	if strings.ContainsRune(value, '\'') && !strings.ContainsRune(value, '"') {
		quote = '"'
	}
	var out strings.Builder
	out.WriteRune(quote)
	for _, char := range value {
		switch {
		case char == quote || char == '\\':
			out.WriteByte('\\')
			out.WriteRune(char)
		case char == '\n':
			out.WriteString(`\n`)
		case char == '\r':
			out.WriteString(`\r`)
		case char == '\t':
			out.WriteString(`\t`)
		case unicode.IsPrint(char):
			out.WriteRune(char)
		case char < 0x100:
			fmt.Fprintf(&out, `\x%02x`, char)
		case char < 0x10000:
			fmt.Fprintf(&out, `\u%04x`, char)
		default:
			fmt.Fprintf(&out, `\U%08x`, char)
		}
	}
	out.WriteRune(quote)
	return out.String()
}

type GroupBy string

const (
	ByDay       GroupBy = "day"
	ByModel     GroupBy = "model"
	BySession   GroupBy = "session"
	ByTool      GroupBy = "tool"
	ByWorkspace GroupBy = "workspace"
	ByAgent     GroupBy = "agent"
	ByOrigin    GroupBy = "origin"
)

// UsageQuery distinguishes omitted query values from explicitly empty values.
// The zero value reports the default day window with the default limit.
type UsageQuery struct {
	Since     *string
	Until     *string
	GroupBy   *GroupBy
	SessionID *string
	Tree      bool
	Limit     *int
}

type UsageRange struct {
	Since     string  `json:"since"`
	Until     string  `json:"until"`
	DataSince *string `json:"data_since"`
}

type Measures struct {
	Sessions         int64 `json:"sessions"`
	UserMessages     int64 `json:"user_messages"`
	LLMCalls         int64 `json:"llm_calls"`
	ToolCalls        int64 `json:"tool_calls"`
	ToolErrors       int64 `json:"tool_errors"`
	PromptTokens     int64 `json:"prompt_tokens"`
	CompletionTokens int64 `json:"completion_tokens"`
	CachedTokens     int64 `json:"cached_tokens"`
	LLMTimeMS        int64 `json:"llm_time_ms"`
	ToolTimeMS       int64 `json:"tool_time_ms"`
	HumanMessages    int64 `json:"human_messages"`
}

type UsageRow struct {
	Key             string  `json:"key"`
	Label           *string `json:"label"`
	ParentSessionID *string `json:"parent_session_id"`
	Measures
}

type UsageReport struct {
	Range     UsageRange `json:"range"`
	GroupBy   GroupBy    `json:"group_by"`
	Totals    Measures   `json:"totals"`
	Rows      []UsageRow `json:"rows"`
	Truncated bool       `json:"truncated"`
}

// ModelLabel resolves the current configuration's display name for a provider call name.
type ModelLabel func(provider, model string) *string

type usageWindow struct {
	start, end time.Time
	all        bool
	sessionID  *string
	tree       bool
}

// Report reads a single connection's view of the audit facts. A degraded database
// yields the same empty shape as an available one, without a false scope 404.
func (l *Ledger) Report(ctx context.Context, query UsageQuery, label ModelLabel) (UsageReport, error) {
	if err := ctx.Err(); err != nil {
		return UsageReport{}, err
	}
	if err := l.flushAudit(ctx); err != nil {
		return UsageReport{}, err
	}
	window, group, limit, err := parseUsageQuery(query, l.now().Local())
	if err != nil {
		return UsageReport{}, err
	}
	var dataSince *string
	var totals Measures
	var buckets []usageBucket
	if l.db != nil {
		useRollup := l.EnsureUsageRollup(ctx, false) == nil
		read := func(preferRollup bool) error {
			return l.db.WithReadTx(ctx, sqlite.DiagnosticBusyTimeout, func(queries *sqlite.Queries) error {
				rollup := false
				var err error
				if preferRollup {
					rollup, err = usageRollupBuilt(ctx, queries)
					if err != nil {
						return err
					}
				}
				dataSince, err = earliestDay(ctx, queries, rollup)
				if err != nil {
					return err
				}
				window.resolveAll(dataSince)
				if window.sessionID != nil {
					if err := checkUsageScope(ctx, queries, *window.sessionID); err != nil {
						return err
					}
				}
				totals, buckets, err = readUsage(ctx, queries, window, group, rollup)
				return err
			})
		}
		err = read(useRollup)
		if err != nil && useRollup && !errors.Is(err, ErrUnknownSession) && ctx.Err() == nil {
			l.recordDatabaseFailure(ctx, "read usage rollup", err)
			err = read(false)
		}
		if err != nil {
			if ctx.Err() != nil {
				return UsageReport{}, ctx.Err()
			}
			if errors.Is(err, ErrUnknownSession) {
				return UsageReport{}, err
			}
			l.recordDatabaseFailure(ctx, "read usage", err)
			dataSince, totals, buckets = nil, Measures{}, nil
		}
	}
	window.resolveAll(dataSince)
	rows, truncated, err := projectUsage(ctx, window, group, limit, buckets, label)
	if err != nil {
		return UsageReport{}, err
	}
	return UsageReport{
		Range:   UsageRange{window.start.Format(time.DateOnly), window.end.Format(time.DateOnly), dataSince},
		GroupBy: group, Totals: totals, Rows: rows, Truncated: truncated,
	}, nil
}

func parseUsageQuery(q UsageQuery, now time.Time) (usageWindow, GroupBy, int, error) {
	group := ByDay
	if q.GroupBy != nil {
		group = *q.GroupBy
	}
	switch group {
	case ByDay, ByModel, BySession, ByTool, ByWorkspace, ByAgent, ByOrigin:
	default:
		return usageWindow{}, group, 0, invalidUsage("unknown group_by: %s; available: day, model, session, tool, workspace, agent, origin", usageValueRepr(string(group)))
	}
	limit := DefaultLimit
	if q.Limit != nil {
		limit = *q.Limit
	}
	if limit < 1 || limit > MaxLimit {
		return usageWindow{}, group, 0, invalidUsage("limit must be between 1 and %d (got %d)", MaxLimit, limit)
	}
	if q.SessionID != nil {
		if err := storage.ValidateSessionID(*q.SessionID); err != nil {
			return usageWindow{}, group, 0, invalidUsage("invalid session id: %s (expect non-empty UTF-8 encodable id, ≤ 128 bytes, no path separator / '..' / control char / leading '.')", usageValueRepr(*q.SessionID))
		}
	} else if q.Tree {
		return usageWindow{}, group, 0, invalidUsage("tree requires session_id")
	}
	end := time.Date(now.Year(), now.Month(), now.Day(), 0, 0, 0, 0, time.UTC)
	if q.Until != nil {
		var err error
		end, err = parseUsageDay(*q.Until, "until")
		if err != nil {
			return usageWindow{}, group, 0, err
		}
	}
	start := end.AddDate(0, 0, -DefaultRangeDays)
	all := q.Since != nil && strings.EqualFold(strings.TrimSpace(*q.Since), "all")
	if q.Since != nil && !all {
		var err error
		start, err = parseUsageDay(*q.Since, "since")
		if err != nil {
			return usageWindow{}, group, 0, err
		}
	}
	if !all && start.After(end) {
		return usageWindow{}, group, 0, invalidUsage("since (%s) is after until (%s)", start.Format(time.DateOnly), end.Format(time.DateOnly))
	}
	if !all && start.Year() < 1 {
		return usageWindow{}, group, 0, invalidUsage("default since precedes year 1")
	}
	return usageWindow{start: start, end: end, all: all, sessionID: q.SessionID, tree: q.Tree}, group, limit, nil
}

func parseUsageDay(raw, field string) (time.Time, error) {
	// Python's strptime accepts a single-digit month or day as well.
	day, err := time.Parse("2006-1-2", strings.TrimSpace(raw))
	if err != nil || day.Year() == 0 {
		return time.Time{}, invalidUsage("invalid %s: %s (expect YYYY-MM-DD)", field, usageValueRepr(raw))
	}
	return day, nil
}

func (w *usageWindow) resolveAll(dataSince *string) {
	if !w.all {
		return
	}
	w.start = w.end
	if dataSince != nil {
		if date, err := parseUsageDay(*dataSince, "since"); err == nil && date.Before(w.end) {
			w.start = date
		}
	}
}

type usageBucket struct {
	key       string
	provider  string
	parent    *string
	workspace *string
	template  *string
	measures  Measures
}

func projectUsage(ctx context.Context, window usageWindow, group GroupBy, limit int, buckets []usageBucket, label ModelLabel) ([]UsageRow, bool, error) {
	if err := ctx.Err(); err != nil {
		return nil, false, err
	}
	rows := make([]UsageRow, 0, len(buckets))
	switch group {
	case ByDay:
		days := make(map[string]Measures, len(buckets))
		for _, bucket := range buckets {
			if err := ctx.Err(); err != nil {
				return nil, false, err
			}
			days[bucket.key] = bucket.measures
		}
		for day := window.start; !day.After(window.end); day = day.AddDate(0, 0, 1) {
			if err := ctx.Err(); err != nil {
				return nil, false, err
			}
			key := day.Format(time.DateOnly)
			rows = append(rows, UsageRow{Key: key, Measures: days[key]})
		}
		return rows, false, ctx.Err()
	case ByOrigin:
		rows = []UsageRow{{Key: "me"}, {Key: "agents"}}
		for _, bucket := range buckets {
			if err := ctx.Err(); err != nil {
				return nil, false, err
			}
			i := 0
			if bucket.parent != nil {
				i = 1
			}
			rows[i].Measures.add(bucket.measures)
		}
		return rows, false, ctx.Err()
	case ByWorkspace, ByAgent:
		groups := make(map[string]Measures)
		for _, bucket := range buckets {
			if err := ctx.Err(); err != nil {
				return nil, false, err
			}
			key := bucket.workspace
			if group == ByAgent {
				key = bucket.template
			}
			name := textOrEmpty(key)
			sum := groups[name]
			sum.add(bucket.measures)
			groups[name] = sum
		}
		for key, measures := range groups {
			if err := ctx.Err(); err != nil {
				return nil, false, err
			}
			rows = append(rows, UsageRow{Key: key, Measures: measures})
		}
	default:
		for _, bucket := range buckets {
			if err := ctx.Err(); err != nil {
				return nil, false, err
			}
			row := UsageRow{Key: bucket.key, Measures: bucket.measures, ParentSessionID: bucket.parent}
			if group == ByModel {
				row.Key = bucket.provider + "/" + bucket.key
				if label != nil {
					row.Label = label(bucket.provider, bucket.key)
				}
			}
			rows = append(rows, row)
		}
	}
	if err := ctx.Err(); err != nil {
		return nil, false, err
	}
	slices.SortStableFunc(rows, func(a, b UsageRow) int {
		order := cmp.Compare(b.ToolCalls, a.ToolCalls)
		if group != ByTool {
			order = compareTokens(b.Measures, a.Measures)
		}
		if order != 0 {
			return order
		}
		return strings.Compare(a.Key, b.Key)
	})
	truncated := len(rows) > limit
	kept := rows[:min(len(rows), limit)]
	if group == BySession && window.sessionID != nil {
		anchor := UsageRow{Key: *window.sessionID}
		for index, row := range rows {
			if err := ctx.Err(); err != nil {
				return nil, false, err
			}
			if row.Key == anchor.Key {
				if index < len(kept) {
					return kept, truncated, ctx.Err()
				}
				anchor = row
				break
			}
		}
		kept = append(kept, anchor)
	}
	return kept, truncated, ctx.Err()
}

// Compare full-width sums without overflowing a signed 64-bit token count.
func compareTokens(a, b Measures) int {
	negative := func(m Measures) bool {
		return m.PromptTokens < 0 && m.CompletionTokens < 0 ||
			(m.PromptTokens < 0) != (m.CompletionTokens < 0) && m.PromptTokens+m.CompletionTokens < 0
	}
	if left, right := negative(a), negative(b); left != right {
		if left {
			return -1
		}
		return 1
	}
	return cmp.Compare(uint64(a.PromptTokens)+uint64(a.CompletionTokens), uint64(b.PromptTokens)+uint64(b.CompletionTokens))
}

func textOrEmpty(s *string) string {
	if s == nil {
		return ""
	}
	return *s
}

func (m *Measures) add(other Measures) {
	m.Sessions += other.Sessions
	m.UserMessages += other.UserMessages
	m.HumanMessages += other.HumanMessages
	m.LLMCalls += other.LLMCalls
	m.ToolCalls += other.ToolCalls
	m.ToolErrors += other.ToolErrors
	m.PromptTokens += other.PromptTokens
	m.CompletionTokens += other.CompletionTokens
	m.CachedTokens += other.CachedTokens
	m.LLMTimeMS += other.LLMTimeMS
	m.ToolTimeMS += other.ToolTimeMS
}
