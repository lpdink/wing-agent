package memory

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"math"
	"slices"
	"strings"
)

func (s *Store) Create(ctx context.Context, summary, content string, origin *Origin) (Receipt, error) {
	d := document{Detail: Detail{Receipt: Receipt{Source: Explicit, TS: new(stamp())}, Summary: &summary, Content: content}}
	if origin != nil {
		if err := validateOrigin(*origin); err != nil {
			return Receipt{}, err
		}
		d.SessionID, d.ModelName, d.Workspace = &origin.SessionID, &origin.ModelName, origin.Workspace
	}
	return s.create(ctx, d)
}

func (s *Store) CreateDream(ctx context.Context, summary, content string, origin Origin, uuid, ts string) (Receipt, error) {
	if err := validateOrigin(origin); err != nil {
		return Receipt{}, err
	}
	if err := validText("message_uuid", uuid, 0); err != nil {
		return Receipt{}, err
	}
	if _, err := timestamp(ts, false); err != nil {
		return Receipt{}, err
	}
	d := document{Detail: Detail{Receipt: Receipt{Source: Dream, TS: &ts, SessionID: &origin.SessionID, Workspace: origin.Workspace,
		ModelName: &origin.ModelName, MessageUUID: &uuid}, Summary: &summary, Content: content}}
	return s.create(ctx, d)
}

func (s *Store) create(ctx context.Context, d document) (Receipt, error) {
	if err := validateNote(*d.Summary, d.Content); err != nil {
		return Receipt{}, err
	}
	var receipt Receipt
	err := s.transact(ctx, "create", true, func(ctx context.Context, tx *sql.Tx) error {
		created, err := insertDocument(ctx, tx, d)
		receipt = created.Receipt
		return err
	})
	if err != nil {
		return Receipt{}, err
	}
	return receipt, nil
}

func (s *Store) Get(ctx context.Context, id int64) (Detail, error) {
	if err := validateID(id); err != nil {
		return Detail{}, err
	}
	var d document
	err := s.transact(ctx, "get", false, func(ctx context.Context, tx *sql.Tx) error {
		var err error
		d, err = scanDocument(tx.QueryRowContext(ctx, `SELECT `+documentFields+` FROM memory_documents AS d WHERE d.id = ? AND `+visible, id))
		if errors.Is(err, sql.ErrNoRows) {
			if slices.Contains(s.warnings(ctx, tx, true), pausedWarning) {
				return &Error{404, "", errNotFound.Detail + " " + pausedWarning}
			}
			return errNotFound
		}
		if err != nil {
			return err
		}
		if !validDocument(d) {
			return errUnavailable
		}
		if d.Source == Trace {
			d.Warnings = s.warnings(ctx, tx, true)
		}
		return nil
	})
	if err != nil {
		return Detail{}, err
	}
	if s.observe != nil {
		s.observe("reads", d.Source)
	}
	return d.Detail, nil
}

func validReceipt(r Receipt) bool {
	if r.ID <= 0 || (r.Source != Explicit && r.Source != Dream && r.Source != Trace) {
		return false
	}
	if r.SessionID != nil && !sessionIDValid(*r.SessionID) {
		return false
	}
	if r.Workspace != nil && validText("workspace", *r.Workspace, 0) != nil {
		return false
	}
	if r.ModelName != nil && validText("model_name", *r.ModelName, 0) != nil {
		return false
	}
	if r.Source != Explicit || r.MessageUUID != nil {
		if r.SessionID == nil || r.MessageUUID == nil || validText("message_uuid", *r.MessageUUID, 0) != nil {
			return false
		}
	}
	if r.Source == Dream || r.Source == Explicit && r.SessionID != nil {
		if r.ModelName == nil {
			return false
		}
	}
	if r.Source == Explicit && r.SessionID == nil && (r.Workspace != nil || r.ModelName != nil) {
		return false
	}
	if r.Source == Trace {
		return r.UpdatedAt == nil
	}
	if r.TS == nil {
		return false
	}
	if _, err := timestamp(*r.TS, false); err != nil {
		return false
	}
	if r.UpdatedAt != nil {
		if _, err := timestamp(*r.UpdatedAt, false); err != nil {
			return false
		}
	}
	return true
}

func validDocument(d document) bool {
	if !validReceipt(d.Receipt) || validText("content", d.Content, ContentLimit) != nil {
		return false
	}
	if d.Source == Trace {
		return d.Summary == nil && d.Segment != nil && *d.Segment > 0 && d.root != nil && validText("history_root", *d.root, 0) == nil
	}
	return d.Segment == nil && d.root == nil && d.Summary != nil && validText("summary", *d.Summary, SummaryLimit) == nil
}

func editable(ctx context.Context, tx *sql.Tx, id int64) (document, error) {
	d, err := scanDocument(tx.QueryRowContext(ctx, "SELECT "+documentFields+" FROM memory_documents WHERE id = ?", id))
	if errors.Is(err, sql.ErrNoRows) {
		return document{}, errNotFound
	}
	if err == nil && d.Source == Trace {
		return document{}, errReadOnly
	}
	return d, err
}

func (s *Store) Update(ctx context.Context, id int64, patch Patch) (Receipt, error) {
	if err := validateID(id); err != nil {
		return Receipt{}, err
	}
	if patch.Summary == nil && patch.Content == nil {
		return Receipt{}, invalid(`Supply summary or content, for example MemoryWrite(action="update", id=123, content="…").`)
	}
	if patch.Summary != nil {
		if err := validText("summary", *patch.Summary, SummaryLimit); err != nil {
			return Receipt{}, err
		}
	}
	if patch.Content != nil {
		if err := validText("content", *patch.Content, ContentLimit); err != nil {
			return Receipt{}, err
		}
	}
	var receipt Receipt
	err := s.transact(ctx, "update", true, func(ctx context.Context, tx *sql.Tx) error {
		d, err := editable(ctx, tx, id)
		if err != nil {
			return err
		}
		if !validDocument(d) {
			return errUnavailable
		}
		receipt = d.Receipt
		summary, content := *d.Summary, d.Content
		if patch.Summary != nil {
			summary = *patch.Summary
		}
		if patch.Content != nil {
			content = *patch.Content
		}
		if summary == *d.Summary && content == d.Content {
			return nil
		}
		if err := writeTerms(ctx, tx, d, true); err != nil {
			return err
		}
		d.Summary, d.Content, d.UpdatedAt = &summary, content, new(stamp())
		if _, err := tx.ExecContext(ctx, "UPDATE memory_documents SET summary = ?, content = ?, updated_at = ? WHERE id = ?", summary, content, d.UpdatedAt, id); err != nil {
			return err
		}
		receipt = d.Receipt
		return writeTerms(ctx, tx, d, false)
	})
	if err != nil {
		return Receipt{}, err
	}
	return receipt, nil
}

func (s *Store) Delete(ctx context.Context, id int64) error {
	if err := validateID(id); err != nil {
		return err
	}
	return s.transact(ctx, "delete", true, func(ctx context.Context, tx *sql.Tx) error {
		d, err := editable(ctx, tx, id)
		if err != nil {
			return err
		}
		if err := writeTerms(ctx, tx, d, true); err != nil {
			return err
		}
		_, err = tx.ExecContext(ctx, "DELETE FROM memory_documents WHERE id = ?", id)
		return err
	})
}

type browseQuery struct {
	filter        string
	args          []any
	limit, offset int64
	trace         bool
	stages        []stage
}

func marks(n int) string { return strings.TrimSuffix(strings.Repeat("?, ", n), ", ") }

func refine(b Browse) (browseQuery, error) {
	q := browseQuery{limit: DefaultLimit, trace: b.Sources == nil || slices.Contains(b.Sources, Trace)}
	if b.Limit != nil {
		q.limit = *b.Limit
	}
	if b.Offset != nil {
		q.offset = *b.Offset
	}
	if q.limit < 1 || q.limit > 100 {
		return browseQuery{}, invalid("limit must be an integer from 1 to 100.")
	}
	if q.offset < 0 {
		return browseQuery{}, invalid("offset must be an integer from 0 to 9223372036854775807.")
	}
	if b.Text != nil {
		if err := validText("text", *b.Text, 512); err != nil {
			return browseQuery{}, err
		}
		var err error
		q.stages, err = searchStages(*b.Text)
		if err != nil {
			return browseQuery{}, err
		}
	}
	if b.Sources != nil {
		sources := slices.Compact(slices.Sorted(slices.Values(b.Sources)))
		if len(sources) == 0 {
			return browseQuery{}, invalid("sources must contain explicit, dream or trace.")
		}
		for _, source := range sources {
			if source != Explicit && source != Dream && source != Trace {
				return browseQuery{}, invalid("sources must contain explicit, dream or trace.")
			}
			q.args = append(q.args, source)
		}
		q.filter += " AND d.source IN (" + marks(len(sources)) + ")"
	}
	for _, meta := range []struct {
		name  string
		value *string
	}{
		{"session_id", b.SessionID}, {"workspace", b.Workspace}, {"model_name", b.ModelName}, {"message_uuid", b.MessageUUID},
	} {
		if meta.value == nil {
			continue
		}
		if meta.name == "session_id" {
			if !sessionIDValid(*meta.value) {
				return browseQuery{}, invalid("Invalid session_id filter.")
			}
		} else if err := validText(meta.name, *meta.value, 0); err != nil {
			return browseQuery{}, err
		}
		q.filter += " AND d." + meta.name + " = ?"
		q.args = append(q.args, *meta.value)
	}
	var since, until *int64
	for _, bound := range []struct {
		name, op string
		value    *string
		dest     **int64
	}{
		{"since", ">=", b.Since, &since}, {"until", "<", b.Until, &until},
	} {
		if bound.value == nil {
			continue
		}
		micros, err := timestamp(*bound.value, false)
		if err != nil {
			return browseQuery{}, invalid("%s is invalid. %v", bound.name, err)
		}
		*bound.dest = micros
		q.filter += " AND d.ts_us " + bound.op + " ?"
		q.args = append(q.args, *micros)
	}
	if since != nil && until != nil && *since >= *until {
		return browseQuery{}, invalid("since must be earlier than until.")
	}
	if q.trace {
		q.filter += " AND " + visible
	}
	return q, nil
}

type match struct {
	id    int64
	stage *stage
}

func findMatches(ctx context.Context, tx *sql.Tx, q browseQuery) ([]match, error) {
	if q.stages == nil {
		return selectMatches(ctx, tx, `SELECT d.id FROM memory_documents AS d WHERE 1 `+q.filter+
			` ORDER BY d.ts_us DESC, d.id DESC LIMIT ? OFFSET ?`, nil, append(q.args, q.limit+1, q.offset))
	}
	var found []match
	var earlier []string
	skip := q.offset
	for i := range q.stages {
		stage := &q.stages[i]
		args := append([]any{stage.expression}, q.args...)
		from := ` FROM memory_fts JOIN memory_documents AS d ON d.id = memory_fts.rowid WHERE memory_fts MATCH ? ` + q.filter
		if len(earlier) != 0 {
			from += ` AND d.id NOT IN (SELECT rowid FROM memory_fts WHERE memory_fts MATCH ?)`
			args = append(args, strings.Join(earlier, " OR "))
		}
		rows, err := selectMatches(ctx, tx, `SELECT d.id`+from+` ORDER BY bm25(memory_fts),
			CASE d.source WHEN 'explicit' THEN 0 WHEN 'dream' THEN 1 ELSE 2 END,
			d.ts_us DESC, d.id LIMIT ? OFFSET ?`, stage, append(args, q.limit+1-int64(len(found)), skip))
		if err != nil {
			return nil, err
		}
		found = append(found, rows...)
		if int64(len(found)) == q.limit+1 || i == len(q.stages)-1 {
			break
		}
		if len(rows) == 0 && skip > 0 {
			var count int64
			if err := tx.QueryRowContext(ctx, `SELECT count(*)`+from, args...).Scan(&count); err != nil {
				return nil, err
			}
			skip = max(0, skip-count)
		} else {
			skip = 0
		}
		earlier = append(earlier, "("+stage.expression+")")
	}
	return found, nil
}

func selectMatches(ctx context.Context, tx *sql.Tx, query string, stage *stage, args []any) ([]match, error) {
	rows, err := tx.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var matches []match
	for rows.Next() {
		var id int64
		if err := rows.Scan(&id); err != nil {
			return nil, err
		}
		matches = append(matches, match{id, stage})
	}
	return matches, rows.Err()
}

func loadHits(ctx context.Context, tx *sql.Tx, matches []match) ([]Hit, error) {
	items := make([]Hit, 0, len(matches))
	if len(matches) == 0 {
		return items, nil
	}
	args := make([]any, 0, len(matches))
	for _, m := range matches {
		args = append(args, m.id)
	}
	rows, err := tx.QueryContext(ctx, "SELECT "+fields+`, summary, CASE WHEN source = 'trace' THEN content END
		 FROM memory_documents WHERE id IN (`+marks(len(matches))+")", args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	type hitRow struct {
		Receipt
		summary, trace *string
	}
	lookup := make(map[int64]hitRow, len(matches))
	for rows.Next() {
		var h hitRow
		if err := rows.Scan(&h.ID, &h.Source, &h.TS, &h.UpdatedAt, &h.SessionID, &h.Workspace, &h.ModelName, &h.MessageUUID, &h.summary, &h.trace); err != nil {
			return nil, err
		}
		lookup[h.ID] = h
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	for _, m := range matches {
		h := lookup[m.id]
		var summary string
		if h.trace != nil {
			summary = traceExcerpt(*h.trace, m.stage)
		} else if h.summary != nil {
			summary = *h.summary
		}
		if !validReceipt(h.Receipt) || validText("summary", summary, SummaryLimit) != nil {
			return nil, errUnavailable
		}
		items = append(items, Hit{h.Receipt, summary})
	}
	return items, nil
}

func (s *Store) Browse(ctx context.Context, b Browse) (Page, error) {
	q, err := refine(b)
	if err != nil {
		return Page{}, err
	}
	var page Page
	err = s.transact(ctx, "browse", false, func(ctx context.Context, tx *sql.Tx) error {
		matches, err := findMatches(ctx, tx, q)
		if err != nil {
			return err
		}
		if int64(len(matches)) > q.limit {
			if q.offset > math.MaxInt64-q.limit {
				return errUnavailable
			}
			page.NextOffset = new(q.offset + q.limit)
			matches = matches[:q.limit]
		}
		page.Items, err = loadHits(ctx, tx, matches)
		if err != nil {
			return err
		}
		if q.trace {
			hasTrace := slices.ContainsFunc(page.Items, func(h Hit) bool { return h.Source == Trace })
			page.Warnings = s.warnings(ctx, tx, hasTrace)
		}
		return nil
	})
	if err != nil {
		return Page{}, err
	}
	if s.observe != nil {
		for _, h := range page.Items {
			s.observe("hits", h.Source)
		}
	}
	return page, nil
}

func (s *Store) SetHistoryIndex(enabled bool) {
	if enabled {
		s.SetTraceWarnings([]string{LaggingWarning})
	}
	s.indexHistory.Store(enabled)
}

func (s *Store) SetTraceWarnings(warnings []string) {
	s.traceWarnings.Store(new(slices.Clone(warnings)))
}

func (s *Store) warnings(ctx context.Context, tx *sql.Tx, includesTrace bool) []string {
	var hasTrace, paused bool
	err := tx.QueryRowContext(ctx, `SELECT EXISTS (SELECT 1 FROM memory_documents WHERE source = 'trace'),
		EXISTS (SELECT 1 FROM trace_cursors WHERE paused = 1)`).Scan(&hasTrace, &paused)
	var result []string
	if s.indexHistory.Load() {
		if current := s.traceWarnings.Load(); current != nil {
			result = append(result, (*current)...)
		}
	} else if hasTrace || paused || includesTrace {
		result = append(result, traceDisabled)
	}
	if err != nil && ctx.Err() == nil {
		result = append(result, "轨迹索引状态暂不可用。")
	}
	if paused {
		result = append(result, pausedWarning)
	}
	return result
}

func pausedSourceWarning(ids []string) string {
	return fmt.Sprintf("当前历史根的轨迹索引已暂停 %d 个历史来源（%s），请恢复原日志前缀或重建轨迹索引", len(ids), strings.Join(ids[:min(len(ids), 5)], ", "))
}
