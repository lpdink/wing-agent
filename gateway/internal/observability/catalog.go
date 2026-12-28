package observability

import (
	"context"
	"encoding/json"
	"iter"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

const insertCatalog = `INSERT OR IGNORE INTO session_catalog (
	session_id, created_at_ms, created_ts, created_source, parent_session_id,
	forked_from, workspace, template_name, model_id
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)`

// CatalogSession captures the binding at creation or fork.
// Preserve explicit empty strings separately from unknown values.
type CatalogSession struct {
	SessionID       string
	CreatedAt       string
	ParentSessionID *string
	ForkedFrom      *string
	Workspace       *string
	TemplateName    *string
	ModelID         *string
}

// RecordSessionCreated keeps the first row for a session. Call it after successful
// creation or fork, before publishing acceptance of the new session.
func (l *Ledger) RecordSessionCreated(ctx context.Context, session CatalogSession) {
	if l.db == nil {
		return
	}
	now := l.now()
	ms, ts := timestamp(now)
	at, ok := parseCatalogTime(session.CreatedAt, now.Location())
	if !ok {
		at = catalogStamp{ms: ms, text: ts}
	} else {
		at.text = session.CreatedAt
	}
	l.writeDiagnostic(ctx, "create session catalog row", insertCatalog, catalogArgs(session, at, "create")...)
}

// CatalogCandidate is a storage-owned summary. FirstRecord is read lazily for
// missing live IDs with no date in their prefix. Leave it nil for archives.
type CatalogCandidate struct {
	CatalogSession
	LastInteraction string
	FirstRecord     func(context.Context) (json.RawMessage, error)
	// LoadDetails fills in metadata after the ledger filters known session IDs.
	// The candidate's canonical ID is retained from the directory enumeration.
	LoadDetails func(context.Context) (CatalogSession, string, error)
}

// BackfillCatalog inserts the missing candidates in one transaction. The iterator
// may report a source error and continue yielding candidates from other sources.
func (l *Ledger) BackfillCatalog(ctx context.Context, candidates iter.Seq2[CatalogCandidate, error]) (int, error) {
	if err := ctx.Err(); err != nil {
		return 0, err
	}
	if l.db == nil {
		return 0, nil
	}
	known, err := l.catalogIDs(ctx)
	if err != nil {
		l.recordDatabaseFailure(ctx, "scan session catalog", err)
		return 0, err
	}
	var batch [][]any
	location := l.now().Location()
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
		if candidate.LoadDetails != nil {
			details, interaction, err := candidate.LoadDetails(ctx)
			if err := ctx.Err(); err != nil {
				return 0, err
			}
			if err != nil {
				l.log.WarnContext(ctx, "session_catalog: cannot read session metadata", "session_id", candidate.SessionID, "error", err)
				continue
			}
			details.SessionID = candidate.SessionID
			candidate.CatalogSession, candidate.LastInteraction = details, interaction
		}
		at, source, ok := l.catalogTime(ctx, candidate, location)
		if err := ctx.Err(); err != nil {
			return 0, err
		}
		if ok {
			batch = append(batch, catalogArgs(candidate.CatalogSession, at, source))
			known[candidate.SessionID] = struct{}{}
		}
	}
	if err := ctx.Err(); err != nil {
		return 0, err
	}
	if len(batch) == 0 {
		return 0, nil
	}
	var inserted int64
	err = l.db.WithTx(ctx, sqlite.DiagnosticBusyTimeout, func(queries *sqlite.Queries) error {
		for _, args := range batch {
			result, err := queries.ExecContext(ctx, insertCatalog, args...)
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
	err := l.db.WithConn(ctx, sqlite.DiagnosticBusyTimeout, func(queries *sqlite.Queries) error {
		rows, err := queries.QueryContext(ctx, "SELECT session_id FROM session_catalog")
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

func (l *Ledger) catalogTime(ctx context.Context, candidate CatalogCandidate, location *time.Location) (catalogStamp, string, bool) {
	if at, ok := parseCatalogTime(candidate.CreatedAt, location); ok {
		at.text = candidate.CreatedAt
		return at, "create", true
	}
	const idTimeLayout = "20060102-150405"
	if len(candidate.SessionID) >= len(idTimeLayout) {
		if at, err := time.Parse(idTimeLayout, candidate.SessionID[:len(idTimeLayout)]); err == nil && at.Year() > 0 {
			return localCatalogStamp(at, location), "id", true
		}
	}
	if candidate.FirstRecord != nil {
		raw, err := candidate.FirstRecord(ctx)
		if ctx.Err() != nil {
			return catalogStamp{}, "", false
		}
		if err != nil {
			l.log.WarnContext(ctx, "session_catalog: cannot read first history record", "session_id", candidate.SessionID, "error", err)
		} else {
			var record map[string]json.RawMessage
			if json.Unmarshal(raw, &record) == nil {
				for _, key := range []string{"ts", "created_at"} {
					var stamp string
					if json.Unmarshal(record[key], &stamp) == nil {
						if at, ok := parseCatalogTime(stamp, location); ok {
							return at, "log", true
						}
					}
				}
			}
		}
	}
	at, ok := parseCatalogTime(candidate.LastInteraction, location)
	return at, "meta", ok
}

func catalogArgs(session CatalogSession, at catalogStamp, source string) []any {
	return []any{session.SessionID, at.ms, at.text, source, sqlText(session.ParentSessionID), sqlText(session.ForkedFrom),
		sqlText(session.Workspace), sqlText(session.TemplateName), sqlText(session.ModelID)}
}

// Copy optional fields before returning to an iterator that may reuse them.
func sqlText(value *string) any {
	if value == nil {
		return nil
	}
	return *value
}
