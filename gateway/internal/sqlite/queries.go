package sqlite

import (
	"context"
	"database/sql"
	"errors"
)

type queryRunner interface {
	ExecContext(context.Context, string, ...any) (sql.Result, error)
	QueryContext(context.Context, string, ...any) (*sql.Rows, error)
}

// Queries is valid only during a WithConn or WithTx callback. The callback
// owns its SQL and result consumption. Transaction-control SQL and reentry
// into the parent DB belong outside the callback.
type Queries struct {
	runner queryRunner
	failed error
	rows   []*Rows
}

func runQueries(runner queryRunner, fn func(*Queries) error) error {
	queries := &Queries{runner: runner}
	defer queries.closeRows()
	err := fn(queries)
	queries.closeRows()
	if err != nil {
		return err
	}
	return queries.failed
}

func (q *Queries) remember(err error) error {
	if err != nil && q.failed == nil {
		q.failed = err
	}
	return err
}

func (q *Queries) closeRows() {
	for _, rows := range q.rows {
		_ = rows.Close()
	}
	q.rows = nil
}

func (q *Queries) ExecContext(ctx context.Context, statement string, args ...any) (sql.Result, error) {
	// SQLite can end a transaction immediately on a statement error. Further
	// statements must not run in autocommit before the callback returns.
	if q.failed != nil {
		return nil, q.failed
	}
	result, err := q.runner.ExecContext(ctx, statement, args...)
	return result, q.remember(err)
}

func (q *Queries) QueryContext(ctx context.Context, statement string, args ...any) (*Rows, error) {
	if q.failed != nil {
		return nil, q.failed
	}
	rows, err := q.runner.QueryContext(ctx, statement, args...)
	if err != nil {
		return nil, q.remember(err)
	}
	result := &Rows{rows: rows, owner: q}
	q.rows = append(q.rows, result)
	return result, nil
}

func (q *Queries) QueryRowContext(ctx context.Context, statement string, args ...any) *Row {
	rows, err := q.QueryContext(ctx, statement, args...)
	return &Row{rows: rows, err: err}
}

// Row reports a query or scan failure to the enclosing transaction. An empty
// result is available as sql.ErrNoRows for callers to handle.
type Row struct {
	rows *Rows
	err  error
}

func (r *Row) Scan(dest ...any) error {
	if r.err != nil {
		return r.err
	}
	if !r.rows.Next() {
		if err := r.rows.Err(); err != nil {
			return err
		}
		return sql.ErrNoRows
	}
	return errors.Join(r.rows.Scan(dest...), r.rows.Close())
}

// Rows iterates an active result set on the callback's connection.
type Rows struct {
	rows  *sql.Rows
	owner *Queries
}

func (r *Rows) Next() bool {
	next := r.rows.Next()
	if !next {
		_ = r.Err()
	}
	return next
}

func (r *Rows) Scan(dest ...any) error { return r.owner.remember(r.rows.Scan(dest...)) }
func (r *Rows) Err() error             { return r.owner.remember(r.rows.Err()) }
func (r *Rows) Close() error           { return r.owner.remember(errors.Join(r.rows.Close(), r.rows.Err())) }
