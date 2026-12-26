package observability

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

const (
	auditCapacity     = 4096
	auditBatchSize    = 128
	auditBatchDelay   = 50 * time.Millisecond
	auditFlushTimeout = 5 * time.Second
)

var ErrAuditUnavailable = errors.New("audit unavailable")

type auditRow struct {
	operation  string
	insert     string
	args       []any
	rollup     string
	rollupArgs []any
}

type queuedAudit struct {
	row auditRow
	at  time.Time
}

// auditWriter owns the diagnostic FIFO and its SQLite connection. The capacity
// counts accepted rows until their transaction or recovery has finished.
type auditWriter struct {
	ledger *Ledger
	mu     sync.Mutex
	queue  [auditCapacity]queuedAudit
	wake   chan struct{}
	done   chan struct{}

	accepted, dequeued, finished uint64
	flushTo, dropped             uint64
	progress                     chan struct{}
	closing, stopped             bool
	closeErr                     error
}

func newAuditWriter(ledger *Ledger) *auditWriter {
	w := &auditWriter{ledger: ledger, wake: make(chan struct{}, 1), done: make(chan struct{}), progress: make(chan struct{})}
	go w.run()
	return w
}

func (w *auditWriter) notify() {
	select {
	case w.wake <- struct{}{}:
	default:
	}
}

func (w *auditWriter) submit(ctx context.Context, row auditRow) {
	w.mu.Lock()
	if !w.closing && w.accepted-w.finished < auditCapacity {
		w.queue[w.accepted%auditCapacity] = queuedAudit{row: row, at: time.Now()}
		w.accepted++
		n := w.accepted - w.dequeued
		w.mu.Unlock()
		if n == 1 || n == auditBatchSize {
			w.notify()
		}
		return
	}
	w.dropped++
	firstDrop := w.dropped == 1
	w.mu.Unlock()
	if w.ledger.dbFailure != nil {
		w.ledger.dbFailure("audit_dropped")
	}
	if firstDrop {
		w.ledger.log.WarnContext(ctx, "audit: queue unavailable, dropping rows (usage may be incomplete)")
	}
}

func (w *auditWriter) flush(ctx context.Context) error {
	w.mu.Lock()
	target := w.accepted
	if w.finished < target && !w.stopped {
		w.flushTo = max(w.flushTo, target)
		w.notify()
	}
	for {
		if w.stopped {
			w.mu.Unlock()
			return usageError{kind: ErrAuditUnavailable, detail: "audit writer stopped"}
		}
		if w.finished >= target {
			w.mu.Unlock()
			return nil
		}
		if err := ctx.Err(); err != nil {
			w.mu.Unlock()
			return err
		}
		progress := w.progress
		w.mu.Unlock()
		select {
		case <-progress:
		case <-ctx.Done():
		}
		w.mu.Lock()
	}
}

func (l *Ledger) flushAudit(ctx context.Context) error {
	if l.writer == nil {
		return nil
	}
	barrier, cancel := context.WithTimeout(ctx, auditFlushTimeout)
	defer cancel()
	err := l.writer.flush(barrier)
	if err == nil {
		return nil
	}
	if ctx.Err() != nil {
		return ctx.Err()
	}
	if l.dbFailure != nil {
		l.dbFailure("audit_unavailable")
	}
	if errors.Is(err, context.DeadlineExceeded) {
		return usageError{kind: ErrAuditUnavailable, detail: "audit flush timed out"}
	}
	return err
}

// CloseAudit stops admission and waits for all accepted writes and connection close.
// A caller with an expired context can join the same drain again.
func (l *Ledger) CloseAudit(ctx context.Context) error {
	w := l.writer
	if w == nil {
		return nil
	}
	w.mu.Lock()
	w.closing = true
	w.mu.Unlock()
	w.notify()
	select {
	case <-w.done:
		return w.closeErr
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (w *auditWriter) run() {
	defer func() {
		w.mu.Lock()
		w.closing, w.stopped = true, true
		close(w.progress)
		w.mu.Unlock()
		close(w.done)
	}()
	db, err := w.ledger.db.OpenAuditWriter()
	if err != nil {
		w.closeErr = err
		w.ledger.log.Error("audit: cannot open writer", "error", err)
		return
	}
	defer func() { w.closeErr = db.Close() }()
	ctx := context.Background()
	batch := make([]auditRow, auditBatchSize)
	for {
		n := w.takeBatch(batch)
		if n == 0 {
			return
		}
		if err := w.ledger.writeAuditBatch(ctx, db, 0, batch[:n]); err != nil {
			w.ledger.recordDatabaseFailure(ctx, batch[0].operation, err)
		}
		clear(batch[:n])
		w.mu.Lock()
		w.finished += uint64(n)
		close(w.progress)
		w.progress = make(chan struct{})
		var dropped uint64
		if w.accepted-w.finished <= auditCapacity/2 {
			dropped, w.dropped = w.dropped, 0
		}
		w.mu.Unlock()
		if dropped != 0 {
			w.ledger.log.Warn(fmt.Sprintf("audit: queue recovered, dropped %d rows", dropped))
		}
	}
}

func (w *auditWriter) takeBatch(batch []auditRow) int {
	for {
		w.mu.Lock()
		pending := w.accepted - w.dequeued
		if pending == 0 {
			closing := w.closing
			w.mu.Unlock()
			if closing {
				return 0
			}
			<-w.wake
			continue
		}
		wait := time.Until(w.queue[w.dequeued%auditCapacity].at.Add(auditBatchDelay))
		if wait <= 0 || w.closing || w.flushTo > w.finished || pending >= auditBatchSize {
			n := int(min(pending, auditBatchSize))
			for i := range n {
				entry := &w.queue[w.dequeued%auditCapacity]
				batch[i], *entry = entry.row, queuedAudit{}
				w.dequeued++
			}
			w.mu.Unlock()
			return n
		}
		w.mu.Unlock()
		timer := time.NewTimer(wait)
		select {
		case <-w.wake:
		case <-timer.C:
		}
		timer.Stop()
	}
}

func (l *Ledger) writeAuditBatch(ctx context.Context, db *sqlite.DB, busy time.Duration, rows []auditRow) error {
	var failed *auditRow
	err := db.WithTx(ctx, busy, func(q *sqlite.Queries) error {
		for i := range rows {
			row := &rows[i]
			_, err := q.ExecContext(ctx, row.insert, row.args...)
			if err == nil && row.rollup != "" {
				_, err = q.ExecContext(ctx, row.rollup, row.rollupArgs...)
			}
			if err != nil {
				failed = row
				return err
			}
		}
		return nil
	})
	// An unconfirmed commit must never cause a second insert of the same fact.
	if failed == nil || ctx.Err() != nil {
		return err
	}
	l.recordDatabaseFailure(ctx, failed.operation, err)
	if len(rows) > 1 {
		for i, row := range rows {
			if err := l.writeAuditBatch(ctx, db, busy, rows[i:i+1]); err != nil {
				l.recordDatabaseFailure(ctx, row.operation, err)
			}
		}
		return nil
	}
	// Preserve the fact and invalidate its projection in the same transaction.
	return db.WithTx(ctx, busy, func(q *sqlite.Queries) error {
		if failed.rollup != "" {
			if _, err := q.ExecContext(ctx, `UPDATE usage_rollup_meta SET built = 0 WHERE id = 1 AND built <> 0`); err != nil {
				return err
			}
		}
		_, err := q.ExecContext(ctx, failed.insert, failed.args...)
		return err
	})
}
