package memory

import (
	"context"
	"database/sql"
	"errors"
	"os"
	"path/filepath"
	"strings"
)

const cursorFields = `offset, prefix, version, lineage, settled, paused, rejected_version, pending_offset, pending_prefix,
	bad, unmatched, model_known, model_total, workspace_known, workspace_total`

type traceCounts struct{ bad, unmatched, modelKnown, modelTotal, workspaceKnown, workspaceTotal int64 }

func (c *traceCounts) add(other traceCounts) {
	c.bad += other.bad
	c.unmatched += other.unmatched
	c.modelKnown += other.modelKnown
	c.modelTotal += other.modelTotal
	c.workspaceKnown += other.workspaceKnown
	c.workspaceTotal += other.workspaceTotal
}

type traceCursor struct {
	offset           int64
	prefix           []byte
	version, lineage *string
	settled, paused  bool
	rejected         *string
	pendingOffset    int64
	pendingPrefix    []byte
	counts           traceCounts
}

func loadCursor(ctx context.Context, tx *sql.Tx, root, id string) (traceCursor, error) {
	var c traceCursor
	err := tx.QueryRowContext(ctx, "SELECT "+cursorFields+" FROM trace_cursors WHERE root = ? AND session_id = ?", root, id).Scan(
		&c.offset, &c.prefix, &c.version, &c.lineage, &c.settled, &c.paused, &c.rejected, &c.pendingOffset, &c.pendingPrefix,
		&c.counts.bad, &c.counts.unmatched, &c.counts.modelKnown, &c.counts.modelTotal, &c.counts.workspaceKnown, &c.counts.workspaceTotal)
	if errors.Is(err, sql.ErrNoRows) {
		err = nil
	}
	return c, err
}

func saveCursor(ctx context.Context, tx *sql.Tx, root, id string, c traceCursor) error {
	_, err := tx.ExecContext(ctx, `INSERT OR REPLACE INTO trace_cursors (root, session_id, `+cursorFields+`) VALUES (`+marks(17)+`)`,
		root, id, c.offset, c.prefix, c.version, c.lineage, c.settled, c.paused, c.rejected, c.pendingOffset, c.pendingPrefix,
		c.counts.bad, c.counts.unmatched, c.counts.modelKnown, c.counts.modelTotal, c.counts.workspaceKnown, c.counts.workspaceTotal)
	return err
}

func (s *Store) traceCursor(ctx context.Context, root, id string) (traceCursor, error) {
	var c traceCursor
	err := s.transact(ctx, "trace checkpoint", false, func(ctx context.Context, tx *sql.Tx) error {
		var err error
		c, err = loadCursor(ctx, tx, root, id)
		return err
	})
	return c, err
}

func (s *Store) traceCursorIDs(ctx context.Context, root, after string, limit int) ([]string, error) {
	var ids []string
	err := s.transact(ctx, "trace checkpoints", false, func(ctx context.Context, tx *sql.Tx) error {
		rows, err := tx.QueryContext(ctx, `SELECT session_id FROM trace_cursors WHERE root = ? AND session_id > ?
			AND (offset > 0 OR paused = 1 OR pending_offset > 0) ORDER BY session_id LIMIT ?`, root, after, limit)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var id string
			if err := rows.Scan(&id); err != nil {
				return err
			}
			ids = append(ids, id)
		}
		return rows.Err()
	})
	return ids, err
}

func (s *Store) traceDiagnostics(ctx context.Context, root string) ([]string, traceCounts, error) {
	var ids []string
	var counts traceCounts
	err := s.transact(ctx, "trace diagnostics", false, func(ctx context.Context, tx *sql.Tx) error {
		rows, err := tx.QueryContext(ctx, `SELECT session_id FROM trace_cursors WHERE root = ? AND paused = 1 ORDER BY session_id`, root)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var id string
			if err := rows.Scan(&id); err != nil {
				return err
			}
			ids = append(ids, id)
		}
		if err := rows.Err(); err != nil {
			return err
		}
		return tx.QueryRowContext(ctx, `SELECT coalesce(sum(bad),0), coalesce(sum(unmatched),0),
			coalesce(sum(model_known),0), coalesce(sum(model_total),0), coalesce(sum(workspace_known),0), coalesce(sum(workspace_total),0)
			FROM trace_cursors WHERE root = ?`, root).Scan(&counts.bad, &counts.unmatched, &counts.modelKnown, &counts.modelTotal, &counts.workspaceKnown, &counts.workspaceTotal)
	})
	return ids, counts, err
}

func (s *Store) writeTrace(ctx context.Context, root, id string, segments []document, c traceCursor) error {
	return s.transact(ctx, "trace indexing", true, func(ctx context.Context, tx *sql.Tx) error {
		for _, d := range segments {
			old, err := scanDocument(tx.QueryRowContext(ctx, `SELECT `+documentFields+` FROM memory_documents
				WHERE source = 'trace' AND history_root = ? AND session_id = ? AND message_uuid = ? AND segment = ?`,
				d.root, d.SessionID, d.MessageUUID, d.Segment))
			if errors.Is(err, sql.ErrNoRows) {
				if _, err := insertDocument(ctx, tx, d); err != nil {
					return err
				}
				continue
			}
			if err != nil {
				return err
			}
			if old.Content != d.Content || !sameOptional(old.TS, d.TS) || !sameOptional(old.Workspace, d.Workspace) || !sameOptional(old.ModelName, d.ModelName) {
				return errConflict
			}
		}
		return saveCursor(ctx, tx, root, id, c)
	})
}

func sameOptional(a, b *string) bool { return a == b || a != nil && b != nil && *a == *b }

func historyRoot(root string) (string, error) {
	if !filepath.IsAbs(root) {
		cwd, err := os.Getwd()
		if err != nil {
			return "", err
		}
		// Abs and Join would clean a parent component before following its preceding symlink.
		root = cwd + string(os.PathSeparator) + root
	}
	return filepath.EvalSymlinks(root)
}

// ResetTrace removes one source's trace rows and cursor. Run while its indexer
// is stopped, as for Python's offline reset procedure.
func (s *Store) ResetTrace(ctx context.Context, root, id string) error {
	if !sessionIDValid(id) {
		return invalid("Invalid session_id filter.")
	}
	root, err := historyRoot(root)
	if err != nil {
		return err
	}
	return s.transact(ctx, "trace reset", true, func(ctx context.Context, tx *sql.Tx) error {
		const scope = "source = 'trace' AND history_root = ? AND session_id = ?"
		for after := int64(0); ; {
			rows, err := tx.QueryContext(ctx, "SELECT id, content FROM memory_documents WHERE "+scope+" AND id > ? ORDER BY id LIMIT 32", root, id, after)
			if err != nil {
				return err
			}
			batch := make([]document, 0, 32)
			for rows.Next() {
				var d document
				if err := rows.Scan(&d.ID, &d.Content); err != nil {
					_ = rows.Close()
					return err
				}
				batch = append(batch, d)
			}
			if err := errors.Join(rows.Err(), rows.Close()); err != nil {
				return err
			}
			if len(batch) == 0 {
				break
			}
			args := make([]any, 0, len(batch))
			for _, d := range batch {
				if err := writeTerms(ctx, tx, d, true); err != nil {
					return err
				}
				args = append(args, d.ID)
			}
			if _, err := tx.ExecContext(ctx, "DELETE FROM memory_documents WHERE id IN ("+marks(len(batch))+")", args...); err != nil {
				return err
			}
			after = batch[len(batch)-1].ID
		}
		_, err := tx.ExecContext(ctx, `DELETE FROM trace_cursors WHERE root = ? AND session_id = ?`, root, id)
		return err
	})
}

func recorded(ptr *string) string {
	if ptr == nil {
		return ""
	}
	return *ptr
}

func compactTitle(value string) string {
	words := strings.Join(strings.FieldsFunc(value, isSpace), " ")
	runes := []rune(words)
	return string(runes[:min(len(runes), 120)])
}
