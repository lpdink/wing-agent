// Package observability records audit and catalog facts and produces usage reports.
package observability

import (
	"context"
	"errors"
	"log/slog"
	"sync/atomic"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/sqlite"
)

// Ledger borrows the gateway database. A nil database disables persistence.
// Its optional audit writer owns a separate connection to the same database.
type Ledger struct {
	db        *sqlite.DB
	log       *slog.Logger
	now       func() time.Time
	dbFailure func(kind string)
	warned    atomic.Bool
	writer    *auditWriter
}

type LedgerOptions struct {
	Logger *slog.Logger
	Now    func() time.Time
	// AsyncAudit moves diagnostic event writes off the producer and requires CloseAudit.
	AsyncAudit bool
	// DatabaseFailure observes operational SQLite failures as busy or write_failed.
	// The callback must be concurrency-safe. Startup degradation belongs to the database owner.
	DatabaseFailure func(kind string)
}

func NewLedger(db *sqlite.DB, options LedgerOptions) *Ledger {
	if options.Now == nil {
		options.Now = time.Now
	}
	if options.Logger == nil {
		options.Logger = slog.New(slog.DiscardHandler)
	}
	ledger := &Ledger{db: db, log: options.Logger, now: options.Now, dbFailure: options.DatabaseFailure}
	if options.AsyncAudit && db != nil {
		ledger.writer = newAuditWriter(ledger)
	}
	return ledger
}

// Attribution identifies the event independently of the context used to write it.
// A nil ID is stored as SQL NULL. At is the event occurrence time.
type Attribution struct {
	At        time.Time
	SessionID *string
	RequestID *string
}

type LLMCall struct {
	Attribution
	Model            string
	Provider         *string
	PromptTokens     int64
	CompletionTokens int64
	CachedTokens     int64
	FirstChunkRTMS   *float64
	TokensPerSecond  *float64
	DurationMS       *int64
	StopReason       *string
}

type ToolCall struct {
	Attribution
	Name       string
	CallID     *string
	Success    bool
	DurationMS *int64
}

type Compaction struct {
	At               time.Time
	SessionID        string
	Model            *string
	OriginalTokens   *int64
	CompressedTokens *int64
}

type UserMessage struct {
	At              time.Time
	SessionID       string
	OriginSessionID *string
	SenderKind      *string
	ToolCallID      *string
}

// RecordLLMCall appends a live llm_call_metrics fact.
func (l *Ledger) RecordLLMCall(ctx context.Context, call LLMCall) {
	ms, ts := timestamp(call.At.Local())
	l.recordAudit(ctx, "llm_call_metrics", `INSERT INTO audit_llm_call (
		ts_ms, ts, session_id, request_id, model, provider, prompt_tokens, completion_tokens,
		cached_tokens, first_chunk_rt_ms, tokens_per_sec, duration_ms, stop_reason
	) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
		[]any{ms, ts, sqlValue(call.SessionID), sqlValue(call.RequestID), call.Model, sqlValue(call.Provider), call.PromptTokens,
			call.CompletionTokens, call.CachedTokens, sqlValue(call.FirstChunkRTMS), sqlValue(call.TokensPerSecond), sqlValue(call.DurationMS), sqlValue(call.StopReason)},
		upsertRollupLLM, ts, sqlValue(call.SessionID), sqlValue(call.Provider), call.Model, call.PromptTokens, call.CompletionTokens,
		call.CachedTokens, sqlValue(call.DurationMS))
}

// RecordToolCall skips a synthetic result that has no execution time.
func (l *Ledger) RecordToolCall(ctx context.Context, call ToolCall) {
	if call.DurationMS == nil {
		return
	}
	ms, ts := timestamp(call.At.Local())
	l.recordAudit(ctx, "tool_call_result", `INSERT INTO audit_tool_call (
		ts_ms, ts, session_id, request_id, tool_name, tool_call_id, success, duration_ms
	) VALUES (?, ?, ?, ?, ?, ?, ?, ?)`,
		[]any{ms, ts, sqlValue(call.SessionID), sqlValue(call.RequestID), call.Name, sqlValue(call.CallID), call.Success, *call.DurationMS},
		upsertRollupTool, ts, sqlValue(call.SessionID), call.Name, !call.Success, *call.DurationMS)
}

func (l *Ledger) RecordCompaction(ctx context.Context, event Compaction) {
	if event.SessionID == "" {
		return
	}
	ms, ts := timestamp(event.At.Local())
	l.recordAudit(ctx, "compact_done", `INSERT INTO audit_compaction (
		ts_ms, ts, session_id, model, original_tokens, compressed_tokens
	) VALUES (?, ?, ?, ?, ?, ?)`, []any{ms, ts, event.SessionID, sqlValue(event.Model), sqlValue(event.OriginalTokens), sqlValue(event.CompressedTokens)}, "")
}

func (l *Ledger) RecordUserMessage(ctx context.Context, event UserMessage) {
	if event.SessionID == "" {
		return
	}
	ms, ts := timestamp(event.At.Local())
	const insert = `INSERT INTO audit_user_message (ts_ms, ts, session_id, origin_session_id, sender_kind, tool_call_id)
		VALUES (?, ?, ?, ?, ?, ?)`
	args := []any{ms, ts, event.SessionID, sqlValue(event.OriginSessionID), sqlValue(event.SenderKind), sqlValue(event.ToolCallID)}
	if event.ToolCallID != nil {
		l.recordAudit(ctx, "record directed Ask reply", insert, args, "")
		return
	}
	l.recordAudit(ctx, "user_message_accepted", insert, args, upsertRollupMessage,
		ts, event.SessionID, event.SenderKind != nil && *event.SenderKind == "user")
}

const diagnosticWriteBudget = 500 * time.Millisecond

func (l *Ledger) writeDiagnostic(ctx context.Context, operation, query string, args ...any) {
	l.diagnosticWrite(ctx, operation, func(ctx context.Context) error {
		return l.db.WithConn(ctx, sqlite.DiagnosticBusyTimeout, func(q *sqlite.Queries) error {
			_, err := q.ExecContext(ctx, query, args...)
			return err
		})
	})
}

// Copy optional event fields while the producer owns them.
func sqlValue[T any](value *T) any {
	if value == nil {
		return nil
	}
	return *value
}

func (l *Ledger) recordAudit(ctx context.Context, operation, insert string, args []any, rollup string, rollupArgs ...any) {
	row := auditRow{operation: operation, insert: insert, args: args, rollup: rollup, rollupArgs: rollupArgs}
	if l.writer != nil {
		l.writer.submit(ctx, row)
		return
	}
	l.diagnosticWrite(ctx, operation, func(ctx context.Context) error {
		return l.writeAuditBatch(ctx, l.db, sqlite.DiagnosticBusyTimeout, []auditRow{row})
	})
}

// The diagnostic budget covers both the connection lease and its SQLite work.
func (l *Ledger) diagnosticWrite(ctx context.Context, operation string, write func(context.Context) error) {
	if l.db == nil || ctx.Err() != nil {
		return
	}
	writeCtx, cancel := context.WithTimeout(ctx, diagnosticWriteBudget)
	defer cancel()
	err := write(writeCtx)
	if err == nil || ctx.Err() != nil {
		return
	}
	if errors.Is(err, context.DeadlineExceeded) || errors.Is(writeCtx.Err(), context.DeadlineExceeded) {
		l.reportDatabaseFailure(ctx, operation, "busy", err)
		return
	}
	l.recordDatabaseFailure(ctx, operation, err)
}

func (l *Ledger) recordDatabaseFailure(ctx context.Context, operation string, err error) {
	if errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
		return
	}
	kind := "write_failed"
	if sqlite.IsBusy(err) {
		kind = "busy"
	}
	l.reportDatabaseFailure(ctx, operation, kind, err)
}

func (l *Ledger) reportDatabaseFailure(ctx context.Context, operation, kind string, err error) {
	if l.dbFailure != nil {
		l.dbFailure(kind)
	}
	if l.warned.CompareAndSwap(false, true) {
		l.log.WarnContext(ctx, "wing.db write failed", "operation", operation, "error", err)
	}
}

// timestamp follows datetime.isoformat's optional six-digit microsecond field.
func timestamp(at time.Time) (int64, string) {
	at = at.Truncate(time.Microsecond)
	layout := "2006-01-02T15:04:05"
	if at.Nanosecond() != 0 {
		layout += ".000000"
	}
	return at.UnixMicro() / 1000, at.Format(layout)
}
