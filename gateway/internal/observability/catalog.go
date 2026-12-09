package observability

import (
	"context"
	"database/sql"
	"encoding/json"
	"iter"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

const insertCatalog = `INSERT OR IGNORE INTO session_catalog (
	session_id, created_at_ms, created_ts, created_source, parent_session_id,
	forked_from, workspace, template_name, model_id
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)`

// CatalogSession captures the binding at materialization or fork.
// Preserve explicit empty strings separately from unknown values.
type CatalogSession struct {
	SessionID       string
	ParentSessionID *string
	ForkedFrom      *string
	Workspace       *string
	TemplateName    *string
	ModelID         *string
}

// RecordSessionCreated keeps the first row for a session. Call it after successful
// materialization or fork, before publishing acceptance of the new session.
func (l *Ledger) RecordSessionCreated(ctx context.Context, session CatalogSession) {
	if l.db == nil {
		return
	}
	args := catalogArgs(session, l.now().Local(), "create")
	err := l.db.WithConn(ctx, sqlite.DiagnosticBusyTimeout, func(conn *sql.Conn) error {
		_, err := conn.ExecContext(ctx, insertCatalog, args...)
		return err
	})
	if err != nil {
		l.recordDatabaseFailure(ctx, "create session catalog row", err)
	}
}

// CatalogCandidate is a storage-owned summary. FirstRecord is read lazily for
// missing live IDs with no date in their prefix. Leave it nil for archives.
type CatalogCandidate struct {
	CatalogSession
	LastInteraction string
	FirstRecord     func(context.Context) (json.RawMessage, error)
}

// BackfillCatalog inserts the missing candidates in one transaction. The iterator
// may report a source error and continue yielding candidates from other sources.
func (l *Ledger) BackfillCatalog(ctx context.Context, candidates iter.Seq2[CatalogCandidate, error]) (int, error) {
	if l.db == nil {
		return 0, nil
	}
	known, err := l.catalogIDs(ctx)
	if err != nil {
		l.recordDatabaseFailure(ctx, "scan session catalog", err)
		return 0, err
	}
	var batch [][]any
	for candidate, err := range candidates {
		if err := ctx.Err(); err != nil {
			return 0, err
		}
		if err != nil {
			l.log.WarnContext(ctx, "session_catalog: cannot list sessions", "error", err)
			continue
		}
		if _, exists := known[candidate.SessionID]; exists {
			continue
		}
		if at, source, ok := l.catalogTime(ctx, candidate); ok {
			batch = append(batch, catalogArgs(candidate.CatalogSession, at, source))
			known[candidate.SessionID] = struct{}{}
		}
	}
	if len(batch) == 0 {
		return 0, nil
	}
	var inserted int64
	err = l.db.WithTx(ctx, sqlite.DiagnosticBusyTimeout, func(tx *sql.Tx) error {
		stmt, err := tx.PrepareContext(ctx, insertCatalog)
		if err != nil {
			return err
		}
		defer stmt.Close()
		for _, args := range batch {
			result, err := stmt.ExecContext(ctx, args...)
			if err != nil {
				return err
			}
			changed, err := result.RowsAffected()
			if err != nil {
				return err
			}
			inserted += changed
		}
		return nil
	})
	if err != nil {
		l.recordDatabaseFailure(ctx, "backfill session catalog", err)
		return 0, err
	}
	if inserted != 0 {
		l.log.InfoContext(ctx, "session_catalog: backfilled session rows", "count", inserted)
	}
	return int(inserted), nil
}

func (l *Ledger) catalogIDs(ctx context.Context) (map[string]struct{}, error) {
	known := make(map[string]struct{})
	err := l.db.WithConn(ctx, sqlite.DiagnosticBusyTimeout, func(conn *sql.Conn) error {
		rows, err := conn.QueryContext(ctx, "SELECT session_id FROM session_catalog")
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var id any
			if err := rows.Scan(&id); err != nil {
				return err
			}
			if text, ok := id.(string); ok {
				known[text] = struct{}{}
			}
		}
		return rows.Err()
	})
	return known, err
}

func (l *Ledger) catalogTime(ctx context.Context, candidate CatalogCandidate) (time.Time, string, bool) {
	const idTimeLayout = "20060102-150405"
	if len(candidate.SessionID) >= len(idTimeLayout) {
		if at, err := time.ParseInLocation(idTimeLayout, candidate.SessionID[:len(idTimeLayout)], time.Local); err == nil && at.Year() > 0 {
			return at, "id", true
		}
	}
	if candidate.FirstRecord != nil {
		raw, err := candidate.FirstRecord(ctx)
		if err != nil {
			l.log.WarnContext(ctx, "session_catalog: cannot read first history record", "session_id", candidate.SessionID, "error", err)
		} else {
			var record map[string]json.RawMessage
			if json.Unmarshal(raw, &record) == nil {
				for _, key := range []string{"ts", "created_at"} {
					var stamp string
					if json.Unmarshal(record[key], &stamp) == nil {
						if at, ok := parseCatalogTime(stamp); ok {
							return at, "log", true
						}
					}
				}
			}
		}
	}
	at, ok := parseCatalogTime(candidate.LastInteraction)
	return at, "meta", ok
}

func parseCatalogTime(raw string) (time.Time, bool) {
	const dateTime = "2006-01-02T15:04:05"
	if len(raw) > len(time.DateOnly) && raw[10] == ' ' {
		raw = raw[:10] + "T" + raw[11:]
	}
	for _, layout := range []string{time.RFC3339Nano, dateTime, "2006-01-02T15:04", time.DateOnly, "20060102"} {
		if at, err := time.ParseInLocation(layout, raw, time.Local); err == nil && at.Year() > 0 {
			if layout == time.RFC3339Nano {
				_, offset := at.Zone()
				at = at.In(time.FixedZone("explicit offset", offset))
			}
			return at, true
		}
	}
	return time.Time{}, false
}

func catalogArgs(session CatalogSession, at time.Time, source string) []any {
	ms, ts := timestamp(at)
	if at.Location() != time.Local {
		// Existing aware metadata retains its original offset in created_ts.
		ts += at.Format("-07:00")
	}
	return []any{session.SessionID, ms, ts, source, session.ParentSessionID, session.ForkedFrom,
		session.Workspace, session.TemplateName, session.ModelID}
}
