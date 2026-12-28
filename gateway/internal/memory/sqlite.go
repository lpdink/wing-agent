package memory

import (
	"context"
	"database/sql"
	_ "embed"
	"errors"
	"fmt"
	"io/fs"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
	"unicode"

	sqlite "modernc.org/sqlite"
)

// SQLite stores the original DDL text. Keep it byte-identical to Python's schema.
//
//go:embed schema.sql
var schema string

const (
	analyzerRevision  = 1
	projectionVersion = 1
	fields            = "id, source, ts, updated_at, session_id, workspace, model_name, message_uuid"
	documentFields    = fields + ", summary, content, history_root, segment"
	visible           = `(d.source <> 'trace' OR NOT EXISTS (SELECT 1 FROM trace_cursors AS c
		WHERE c.root = d.history_root AND c.session_id = d.session_id AND c.paused = 1))`
	// A Unicode upgrade changes indexVersion and rebuilds the whole FTS index.
	schemaMigrationTimeout = 15 * time.Minute
)

func indexVersion() int {
	version := analyzerRevision << 24
	for i, part := range strings.Split(unicode.Version, ".") {
		number, _ := strconv.Atoi(part)
		version |= number << (16 - 8*i)
	}
	return version
}

type Store struct {
	path          string
	opening       sync.Mutex
	pools         atomic.Pointer[connections]
	closed        atomic.Bool
	indexHistory  atomic.Bool
	traceWarnings atomic.Pointer[[]string]
	observe       func(metric, source string)
}

type connections struct{ reader, writer *sql.DB }

// New defers I/O until use, so a damaged memory database does not prevent chat.
func New(path string, observe func(metric, source string)) *Store {
	return &Store{path: path, observe: observe}
}

func (s *Store) Close() error {
	s.closed.Store(true)
	if pools := s.pools.Swap(nil); pools != nil {
		return errors.Join(pools.reader.Close(), pools.writer.Close())
	}
	return nil
}

func privateFiles(path string) error {
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return err
	}
	file, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err == nil {
		err = file.Close()
	}
	if err != nil && !errors.Is(err, fs.ErrExist) {
		return err
	}
	for _, suffix := range []string{"", "-wal", "-shm", "-journal"} {
		info, err := os.Lstat(path + suffix)
		if suffix != "" && errors.Is(err, fs.ErrNotExist) {
			continue
		}
		if err != nil {
			return err
		}
		if !info.Mode().IsRegular() {
			return errUnavailable
		}
		if mode := info.Mode().Perm(); mode&^0o600 != 0 {
			if err := os.Chmod(path+suffix, mode&0o600); err != nil {
				return err
			}
		}
	}
	return nil
}

func openPool(path, mode string) (*sql.DB, error) {
	uri := url.URL{Scheme: "file", Path: path}
	params := uri.Query()
	params.Set("mode", mode)
	params.Add("_pragma", "busy_timeout(5000)")
	if mode == "rw" {
		params.Set("_txlock", "immediate")
		params.Add("_pragma", "synchronous(FULL)")
	}
	uri.RawQuery = params.Encode()
	return sql.Open("sqlite", uri.String())
}

func (s *Store) connect(ctx context.Context) (*connections, error) {
	if current := s.pools.Load(); current != nil {
		return current, nil
	}
	s.opening.Lock()
	defer s.opening.Unlock()
	if current := s.pools.Load(); current != nil {
		return current, nil
	}
	if s.closed.Load() {
		return nil, errUnavailable
	}
	path, err := filepath.Abs(s.path)
	if err != nil {
		return nil, err
	}
	if err := privateFiles(path); err != nil {
		return nil, err
	}
	reader, err := openPool(path, "ro")
	if err != nil {
		return nil, err
	}
	writer, err := openPool(path, "rw")
	if err != nil {
		_ = reader.Close()
		return nil, err
	}

	index, projection, err := schemaVersion(ctx, reader)
	if err == nil {
		err = enableWAL(ctx, writer)
	}
	if err == nil && (index != indexVersion() || projection != projectionVersion) {
		migrate, cancel := context.WithTimeout(context.WithoutCancel(ctx), schemaMigrationTimeout)
		defer cancel()
		err = prepareSchema(migrate, writer)
	}
	if err != nil {
		_ = reader.Close()
		_ = writer.Close()
		return nil, err
	}
	pools := &connections{reader, writer}
	if s.closed.Load() {
		_ = reader.Close()
		_ = writer.Close()
		return nil, errUnavailable
	}
	s.pools.Store(pools)
	if s.closed.Load() {
		if s.pools.CompareAndSwap(pools, nil) {
			_ = reader.Close()
			_ = writer.Close()
		}
		return nil, errUnavailable
	}
	return pools, nil
}

type queryer interface {
	QueryContext(context.Context, string, ...any) (*sql.Rows, error)
	QueryRowContext(context.Context, string, ...any) *sql.Row
}

func schemaVersion(ctx context.Context, q queryer) (int, int, error) {
	rows, err := q.QueryContext(ctx, `SELECT name, type, tbl_name, coalesce(sql,'') FROM sqlite_schema`)
	if err != nil {
		return 0, 0, err
	}
	defer rows.Close()
	definitions := map[string]string{}
	for rows.Next() {
		var name, kind, table, definition string
		if err := rows.Scan(&name, &kind, &table, &definition); err != nil {
			return 0, 0, err
		}
		table = strings.ToLower(table)
		if kind == "trigger" && (table == "memory_documents" || table == "trace_cursors" || table == "memory_metadata" || table == "memory_fts" || strings.HasPrefix(table, "memory_fts_")) {
			return 0, 0, errSchema
		}
		definitions[name] = definition
	}
	if err := rows.Err(); err != nil {
		return 0, 0, err
	}
	if len(definitions) == 0 {
		return 0, 0, nil
	}
	for statement := range strings.SplitSeq(strings.TrimSuffix(strings.TrimSpace(schema), ";"), ";\n\n") {
		parts := strings.Fields(statement)
		kindAt := 1
		if parts[kindAt] == "VIRTUAL" || parts[kindAt] == "UNIQUE" {
			kindAt++
		}
		name := parts[kindAt+1]
		if definitions[name] != statement {
			return 0, 0, errSchema
		}
	}
	index, projection, err := versions(ctx, q)
	if errors.Is(err, sql.ErrNoRows) || index < 0 || index>>24 > analyzerRevision {
		return 0, 0, errSchema
	}
	if err != nil {
		return 0, 0, err
	}
	if projection > projectionVersion {
		return 0, 0, errUnavailable
	}
	return index, projection, nil
}

func versions(ctx context.Context, q queryer) (index, projection int, err error) {
	if err = q.QueryRowContext(ctx, "PRAGMA user_version").Scan(&index); err == nil {
		err = q.QueryRowContext(ctx, "SELECT trace_projection FROM memory_metadata WHERE id = 1").Scan(&projection)
	}
	return
}

func enableWAL(ctx context.Context, db *sql.DB) error {
	deadline := time.Now().Add(5 * time.Second)
	for {
		var mode string
		err := db.QueryRowContext(ctx, "PRAGMA journal_mode").Scan(&mode)
		if err == nil && mode != "wal" {
			err = db.QueryRowContext(ctx, "PRAGMA journal_mode = WAL").Scan(&mode)
		}
		if err == nil {
			if mode != "wal" {
				return errUnavailable
			}
			return nil
		}
		if !busy(err) || time.Now().After(deadline) {
			return err
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(10 * time.Millisecond):
		}
	}
}

func prepareSchema(ctx context.Context, db *sql.DB) error {
	tx, err := db.BeginTx(ctx, nil)
	if err != nil {
		return err
	}
	defer tx.Rollback()
	index, projection, err := schemaVersion(ctx, tx)
	if err != nil {
		return err
	}
	if index == indexVersion() && projection == projectionVersion {
		return nil
	}
	switch {
	case projection == 0:
		if _, err = tx.ExecContext(ctx, schema); err != nil {
			return err
		}
		if _, err = tx.ExecContext(ctx, "INSERT INTO memory_metadata VALUES (1, ?)", projectionVersion); err != nil {
			return err
		}
	default:
		if projection != projectionVersion {
			if _, err = tx.ExecContext(ctx, `DELETE FROM memory_documents WHERE source = 'trace'; DELETE FROM trace_cursors`); err != nil {
				return err
			}
			if _, err = tx.ExecContext(ctx, "UPDATE memory_metadata SET trace_projection = ? WHERE id = 1", projectionVersion); err != nil {
				return err
			}
		}
		if _, err = tx.ExecContext(ctx, "INSERT INTO memory_fts(memory_fts) VALUES ('delete-all')"); err != nil {
			return err
		}
		if err = rebuildTerms(ctx, tx); err != nil {
			return err
		}
	}
	if _, err := tx.ExecContext(ctx, fmt.Sprintf("PRAGMA user_version = %d", indexVersion())); err != nil {
		return err
	}
	return tx.Commit()
}

func rebuildTerms(ctx context.Context, tx *sql.Tx) error {
	rows, err := tx.QueryContext(ctx, "SELECT id, summary, content FROM memory_documents ORDER BY id")
	if err != nil {
		return err
	}
	defer rows.Close()
	for rows.Next() {
		var d document
		if err := rows.Scan(&d.ID, &d.Summary, &d.Content); err != nil {
			return err
		}
		if err := writeTerms(ctx, tx, d, false); err != nil {
			return err
		}
	}
	return rows.Err()
}

func writeTerms(ctx context.Context, tx *sql.Tx, d document, remove bool) error {
	exact, words := indexText(d.Summary, d.Content)
	query := "INSERT INTO memory_fts(rowid, exact, words) VALUES (?, ?, ?)"
	if remove {
		query = "INSERT INTO memory_fts(memory_fts, rowid, exact, words) VALUES ('delete', ?, ?, ?)"
	}
	_, err := tx.ExecContext(ctx, query, d.ID, exact, words)
	return err
}

func busy(err error) bool {
	var sqliteErr *sqlite.Error
	if !errors.As(err, &sqliteErr) {
		return false
	}
	code := sqliteErr.Code() & 0xff
	return code == 5 || code == 6
}

func storageError(err error, writing, starting bool) error {
	if err == nil || errors.Is(err, errConflict) {
		return err
	}
	var problem *Error
	if errors.As(err, &problem) {
		return err
	}
	if errors.Is(err, context.Canceled) {
		return err
	}
	if busy(err) && (writing || starting) {
		detail := "Memory storage is busy."
		if writing {
			detail += " This write did not commit."
		}
		return &Error{503, "memory_busy", detail + " Retry shortly."}
	}
	if busy(err) || errors.Is(err, context.DeadlineExceeded) {
		detail := "Memory operation timed out."
		if writing {
			detail += " The write may have committed. Check by ID or search before retrying."
		}
		return &Error{504, "", detail}
	}
	return errUnavailable
}

func (s *Store) transact(ctx context.Context, operation string, writing bool, fn func(context.Context, *sql.Tx) error) error {
	timeout := 10 * time.Second
	if writing {
		timeout = 30 * time.Second
	}
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	pools, err := s.connect(ctx)
	if err != nil {
		return storageError(err, writing, true)
	}
	pool := pools.reader
	if writing {
		pool = pools.writer
	}
	tx, err := pool.BeginTx(ctx, nil)
	if err != nil {
		return storageError(err, writing, true)
	}
	defer tx.Rollback()
	index, projection, err := versions(ctx, tx)
	if err != nil {
		return storageError(err, writing, false)
	}
	if index != indexVersion() || projection != projectionVersion {
		return errUnavailable
	}
	if err := fn(ctx, tx); err != nil {
		return storageError(err, writing, false)
	}
	if !writing {
		return nil
	}
	if err := tx.Commit(); err != nil {
		if ctx.Err() != nil {
			return storageError(ctx.Err(), writing, false)
		}
		return &Error{503, "memory_write_unconfirmed", fmt.Sprintf("Memory %s could not be confirmed. The write may have committed. Check by ID or search before retrying.", operation)}
	}
	return nil
}

func scanDocument(row interface{ Scan(...any) error }) (document, error) {
	var d document
	err := row.Scan(&d.ID, &d.Source, &d.TS, &d.UpdatedAt, &d.SessionID, &d.Workspace, &d.ModelName, &d.MessageUUID, &d.Summary, &d.Content, &d.root, &d.Segment)
	return d, err
}

func insertDocument(ctx context.Context, tx *sql.Tx, d document) (document, error) {
	var micros *int64
	if d.TS != nil {
		micros, _ = timestamp(*d.TS, d.Source == Trace)
	}
	inserted, err := scanDocument(tx.QueryRowContext(ctx, `INSERT INTO memory_documents
		(source, ts, session_id, workspace, model_name, message_uuid, summary, content, history_root, segment, ts_us)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING `+documentFields,
		d.Source, d.TS, d.SessionID, d.Workspace, d.ModelName, d.MessageUUID, d.Summary, d.Content, d.root, d.Segment, micros))
	if err != nil {
		return document{}, err
	}
	return inserted, writeTerms(ctx, tx, inserted, false)
}
