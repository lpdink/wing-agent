package session

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"sync/atomic"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

// CompactRequest captures the immutable context for one summarizer call.
// The summarizer uses Work.Request with the composed system prompt.
type CompactRequest struct {
	SessionID   string
	RequestID   string
	Mode        string
	Execution   Execution
	Work        conversation.CompactWork
	Instruction string
}

type Summary struct {
	Text       string
	Usage      conversation.Usage
	DurationMS int64
}

type Summarize func(context.Context, CompactRequest) (Summary, error)

type CompactResult struct {
	OriginalTokens   json.Number `json:"original_tokens"`
	CompressedTokens json.Number `json:"compressed_tokens"`
}

func (result CompactResult) Event(id, model string) Event {
	return Event{Type: "compact_done", SessionID: id, Data: map[string]any{
		"original_tokens": result.OriginalTokens, "compressed_tokens": result.CompressedTokens, "model": model,
	}}
}

type compactOperation struct {
	cancel  context.CancelFunc
	done    chan struct{}
	revoked bool // owned by the session actor
	commit  atomic.Uint32
}

type compactOutcome struct {
	result CompactResult
	err    error
}

const compactTimeout = 20 * time.Minute

const (
	compactUndecided = iota
	compactAuthorized
	compactCanceled
)

func (s *Service) Compact(ctx context.Context, id, instruction string) (CompactResult, error) {
	ctx, cancel := context.WithTimeout(ctx, compactTimeout)
	defer cancel()
	op, result, err := s.admitManualCompact(ctx, id, instruction)
	if err != nil {
		return CompactResult{}, err
	}
	select {
	case outcome := <-result:
		return outcome.result, outcome.err
	case <-ctx.Done():
		// The caller may abandon an uncommitted summary. An authorized disk
		// operation uses its actual outcome, including an indeterminate write.
		if op.commit.CompareAndSwap(compactUndecided, compactCanceled) {
			return CompactResult{}, ctx.Err()
		}
		outcome := <-result
		return outcome.result, outcome.err
	}
}

func (s *Service) admitManualCompact(ctx context.Context, id, instruction string) (*compactOperation, <-chan compactOutcome, error) {
	reservation, err := s.reserveSession(ctx, id)
	if err != nil {
		return nil, nil, err
	}
	defer reservation.release()
	owner, err := reservation.hot()
	if err != nil {
		return nil, nil, err
	}
	workCtx, stop := context.WithCancel(ctx)
	op := &compactOperation{cancel: stop, done: make(chan struct{})}
	result := make(chan compactOutcome, 1)
	err = change(ctx, owner, func(st *state) error {
		switch {
		case st.compact != nil:
			return busyf("compaction already in progress")
		case st.closing || st.replacing != nil || owner.root.Err() != nil:
			return busyf("session is shutting down")
		case st.active != nil:
			return busyf("session is not idle; interrupt the running turn before compacting")
		case len(st.inbox.queued) != 0:
			return busyf("session has queued input; wait for it to be accepted")
		case s.options.Summarize == nil || st.managed.binding.limits == nil:
			return invalidf("compactor not configured")
		}
		if err := st.refreshTools(); err != nil {
			return err
		}
		st.cancelBackground()
		if err := st.discardPending(); err != nil {
			return busyf("could not confirm pending compaction discard; retry")
		}
		st.pauseDreamIdle()
		st.compact = op
		request := st.compactRequest("manual", "", st.chain.PlanManualCompact(), instruction)
		go owner.runManualCompact(workCtx, op, request, result)
		return nil
	})
	if err != nil {
		stop()
		return nil, nil, err
	}
	return op, result, nil
}

func (st *state) compactRequest(mode, requestID string, work conversation.CompactWork, instruction string) CompactRequest {
	return CompactRequest{st.managed.id, requestID, mode, st.managed.binding.execution(st.managed), work, instruction}
}

func (s *Session) runManualCompact(ctx context.Context, op *compactOperation, request CompactRequest, result chan<- compactOutcome) {
	defer op.cancel()
	summary, err := s.managed.service.options.Summarize(ctx, request)
	outcome, closeErr := invoke(context.Background(), s, func(st *state) (compactOutcome, error) {
		return st.settleManualCompact(ctx, op, request, summary, err), nil
	})
	if closeErr != nil {
		outcome.err = closeErr
	}
	result <- outcome
}

func (st *state) settleManualCompact(ctx context.Context, op *compactOperation, request CompactRequest, summary Summary, workErr error) compactOutcome {
	defer func() {
		st.compact = nil
		if !st.dream.idleSince.IsZero() {
			st.dream.idleSince = time.Now()
		}
		close(op.done)
		st.changed()
	}()
	if ctx.Err() != nil || st.closing {
		st.compactionOutcome("manual", "cancelled")
		if errors.Is(ctx.Err(), context.DeadlineExceeded) {
			return compactOutcome{err: context.DeadlineExceeded}
		}
		return compactOutcome{err: busyf("compaction interrupted")}
	}
	if workErr != nil {
		st.compactionOutcome("manual", "failed")
		return compactOutcome{err: workErr}
	}
	content, err := request.Work.Render(summary.Text)
	if err != nil {
		st.compactionOutcome("manual", "failed")
		return compactOutcome{err: invalidf("%s", err)}
	}
	plan, err := st.chain.PlanManualCommit(request.Work, content, messageID(), stamp(time.Now()))
	if errors.Is(err, conversation.ErrCompactionAborted) {
		st.compactionOutcome("manual", "discarded")
		return compactOutcome{err: fmt.Errorf("%w: %w", ErrBusy, err)}
	}
	if err == nil {
		if ctx.Err() != nil || !op.commit.CompareAndSwap(compactUndecided, compactAuthorized) {
			st.compactionOutcome("manual", "cancelled")
			return compactOutcome{err: busyf("compaction interrupted")}
		}
	}
	if err == nil {
		err = st.recordReplacement(plan)
	}
	if err != nil {
		if errors.Is(err, ErrUncertainHistory) {
			st.refreshHistory("")
		}
		st.compactionOutcome("manual", "failed")
		return compactOutcome{err: err}
	}
	st.compactionOutcome("manual", "applied")
	result := CompactResult{summary.Usage.PromptTokenCount(), summary.Usage.CompletionTokenCount()}
	st.syncDeclarations()
	st.publish(result.Event(st.managed.id, st.managed.binding.model.Name))
	st.publish(Event{Type: "context_stats", SessionID: st.managed.id, Data: st.contextStatsFields()})
	return compactOutcome{result: result}
}

// PrepareContext applies ready work and freezes a possible summary request.
// The runner starts it only when the main provider accepts the request.
func (t *Turn) PrepareContext(ctx context.Context) error {
	return t.update(ctx, func(st *state) error {
		t.preparedCompact = nil
		if st.managed == nil || st.managed.service.options.Summarize == nil {
			return nil
		}
		if err := t.compactionContextError(ctx, st); err != nil {
			return err
		}
		if t.compactionApplied {
			t.compactionApplied = false
			return nil
		}
		decision := st.compactDecision(nil)
		if decision.ApplyPending {
			pending := *st.pendingCompact
			plan, err := st.chain.PlanPendingCompact(pending, nil, messageID, stamp(time.Now()))
			if err != nil {
				return err
			}
			if err := st.recordReplacement(plan); err != nil {
				return err
			}
			st.appliedPending(t.RequestID)
		}
		if decision.Start != nil {
			if err := st.refreshTools(); err != nil {
				return err
			}
			request := st.compactRequest("auto", t.RequestID, *decision.Start, "")
			t.preparedCompact = &request
		}
		return nil
	})
}

// StartPreparedCompaction consumes the summary plan after the main provider
// returns successful response headers. Repeated notifications are harmless.
func (t *Turn) StartPreparedCompaction(ctx context.Context) error {
	return t.update(ctx, func(st *state) error {
		request := t.preparedCompact
		t.preparedCompact = nil
		if err := t.compactionContextError(ctx, st); err != nil {
			return err
		}
		if request != nil && st.background == nil && st.pendingCompact == nil {
			t.startBackground(st, *request)
		}
		return nil
	})
}

func (t *Turn) compactionContextError(ctx context.Context, st *state) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := t.context.Err(); err != nil {
		return err
	}
	if st.closing || st.replacing != nil {
		return ErrClosed
	}
	return nil
}

func (st *state) compactDecision(next *conversation.Message) conversation.CompactDecision {
	decision := st.chain.DecideCompaction(st.managed.binding.limits, st.pendingCompact, st.background != nil, next)
	if decision.DiscardPending {
		if err := st.discardPending(); err != nil {
			st.reportCompactFailure("", "discard_pending", compactStorageKind(err))
			return conversation.CompactDecision{}
		}
	}
	return decision
}

func (t *Turn) startBackground(st *state, request CompactRequest) {
	owner := t.session
	workCtx, cancel := context.WithTimeout(owner.root, compactTimeout)
	op := &compactOperation{cancel: cancel}
	st.background = op
	go func() {
		defer cancel()
		summary, err := owner.managed.service.options.Summarize(workCtx, request)
		_ = change(context.Background(), owner, func(st *state) error {
			if st.background != op {
				return nil
			}
			st.background = nil
			if workCtx.Err() != nil {
				st.compactionOutcome("auto", "cancelled")
				return nil
			}
			if op.revoked || st.closing {
				st.compactionOutcome("auto", "discarded")
				return nil
			}
			if err != nil {
				st.compactionOutcome("auto", "failed")
				st.noticeCompactFailure(request.RequestID)
				return nil
			}
			pending, err := request.Work.Pending(summary.Text, &summary.Usage, stamp(time.Now()))
			if err != nil {
				st.compactionOutcome("auto", "failed")
				st.reportCompactFailure(request.RequestID, "build_pending", "invalid_summary")
				return nil
			}
			if st.chain.DecideCompaction(nil, &pending, false, nil).DiscardPending {
				st.compactionOutcome("auto", "discarded")
				return nil
			}
			data, err := conversation.EncodePendingCompact(pending)
			if err == nil {
				err = st.managed.log.WriteAux(conversation.PendingCompactKey, data)
			}
			if err != nil {
				st.logCompactFailure("Could not save pending compaction", "save_pending", compactStorageKind(err))
			}
			st.pendingCompact = &pending
			st.compactionFailureNoticed = false
			return nil
		})
	}()
}

type pendingAction uint8

const (
	pendingNone pendingAction = iota
	pendingWait
	pendingClear
	pendingDiscard
)

type pendingPlan struct {
	action      pendingAction
	pending     conversation.PendingCompact
	failureKind string
}

// preparePending resolves the pending aux entry without holding Service.mu.
// Waiting candidates are recognized in the active window; only a candidate
// whose endpoints are no longer selectable checks the durable log.
func (s *Service) preparePending(id string, log storage.MessageLog, chain *conversation.Chain) (pendingPlan, error) {
	if log == nil || chain == nil {
		return pendingPlan{}, nil
	}
	data, err := log.ReadAux(conversation.PendingCompactKey)
	if err == nil && len(data) == 0 {
		return pendingPlan{}, nil
	}
	if err != nil {
		return pendingPlan{action: pendingClear, failureKind: compactStorageKind(err)}, nil
	}
	pending, err := conversation.DecodePendingCompact(data)
	if errors.Is(err, conversation.ErrCompactionDiscarded) {
		return pendingPlan{action: pendingClear}, nil
	}
	if err != nil {
		return pendingPlan{action: pendingClear, failureKind: "invalid_pending"}, nil
	}
	if chain.HasUUID(pending.NodeID()) {
		return pendingPlan{action: pendingClear}, nil
	}
	if chain.CanApplyPending(pending) {
		return pendingPlan{action: pendingWait, pending: pending}, nil
	}
	kind, scanErr := scanBranchTarget(log, pending.NodeID())
	if scanErr != nil {
		s.options.Logger.Warn("Could not load pending compaction", "session_id", id, "operation", "load_pending", "kind", compactStorageKind(scanErr))
		return pendingPlan{}, fmt.Errorf("load pending compaction: %w", scanErr)
	}
	if kind != branchTargetAbsent {
		return pendingPlan{action: pendingClear}, nil
	}
	return pendingPlan{action: pendingDiscard, pending: pending}, nil
}

func (st *state) applyPendingPlan(plan pendingPlan) {
	if plan.failureKind != "" {
		st.logCompactFailure("Could not load pending compaction", "load_pending", plan.failureKind)
	}
	switch plan.action {
	case pendingWait:
		pending := plan.pending
		st.pendingCompact = &pending
	case pendingClear:
		st.clearPending()
	case pendingDiscard:
		pending := plan.pending
		st.pendingCompact = &pending
		if err := st.discardPending(); err != nil {
			st.reportCompactFailure("", "discard_pending", compactStorageKind(err))
		}
	}
}

func (st *state) clearPending() {
	st.pendingCompact = nil
	if st.managed.log == nil {
		return
	}
	if err := st.managed.log.DeleteAux(conversation.PendingCompactKey); err != nil {
		st.logCompactFailure("Could not discard pending compaction", "delete_pending", compactStorageKind(err))
	}
}

func (st *state) cancelBackground() {
	if st.background != nil {
		// A canceled summarizer still owns its provider and storage dependencies.
		// Only its actual return can retire the operation from the actor.
		st.background.revoked = true
		st.background.cancel()
	}
}

func (st *state) discardPending() error {
	pending := st.pendingCompact
	if pending == nil {
		return nil
	}
	log := st.managed.log
	if err := log.DeleteAux(conversation.PendingCompactKey); err != nil {
		tombstone, _ := json.Marshal(map[string]string{"discarded": pending.NodeID()})
		if writeErr := log.WriteAux(conversation.PendingCompactKey, tombstone); writeErr != nil {
			return errors.Join(err, writeErr)
		}
	}
	st.pendingCompact = nil
	st.compactionOutcome("auto", "discarded")
	return nil
}

func compactStorageKind(err error) string {
	switch {
	case errors.Is(err, fs.ErrPermission):
		return "permission_denied"
	case errors.Is(err, storage.ErrSealed):
		return "sealed"
	case errors.Is(err, storage.ErrRecoveryRequired):
		return "recovery_required"
	default:
		return "storage_error"
	}
}

func (st *state) logCompactFailure(message, operation, kind string) {
	st.managed.service.options.Logger.Warn(message, "session_id", st.managed.id, "operation", operation, "kind", kind)
}

func (st *state) reportCompactFailure(requestID, operation, kind string) {
	st.logCompactFailure("Background compact failed", operation, kind)
	st.noticeCompactFailure(requestID)
}

func (st *state) noticeCompactFailure(requestID string) {
	if st.compactionFailureNoticed {
		return
	}
	st.compactionFailureNoticed = true
	st.publish(Event{Type: "notice", SessionID: st.managed.id, RequestID: requestID, Data: map[string]any{
		"level": "warning", "message": "后台上下文压缩失败，当前上下文已保留。",
	}})
}

func (st *state) compactionOutcome(mode, outcome string) {
	if report := st.managed.service.options.OnCompactionOutcome; report != nil {
		report(mode, outcome)
	}
}

func (st *state) appliedPending(requestID string) {
	st.clearPending()
	st.compactionOutcome("auto", "applied")
	st.syncDeclarations()
	st.refreshHistory(requestID)
}

func (st *state) recordReplacement(plan conversation.HistoryPlan) error {
	if handled, err := st.commitBuiltinUpgrade(plan); handled || err != nil {
		return err
	}
	return st.record(plan)
}

// Only replacement plans install into a fresh chain. When builtin schemas
// change, commit their snapshot and the new root under one publication fence.
func (st *state) commitBuiltinUpgrade(plan conversation.HistoryPlan) (bool, error) {
	m := st.managed
	if m.binding.pendingPublication != nil {
		return false, errors.Join(ErrUncertainHistory, storage.ErrBindingUnconfirmed)
	}
	next := m.binding
	if !next.window.refreshBuiltins(m.service.options.Tools) {
		return false, nil
	}
	chain, err := st.chain.Install(plan)
	if err != nil {
		return false, err
	}
	root := chain.ToolWindowRoot()
	if root == next.window.Root && conversation.HasToolContext(chain.Window()) {
		return false, nil
	}
	next.window.Root = root
	next.resetDeclarations()
	meta := m.metadata
	if _, err := next.stageTools(m.log, &meta); err != nil {
		return false, err
	}
	return true, st.commitBindingHistory(meta, next, plan)
}

func (st *state) syncDeclarations() {
	b := &st.managed.binding
	b.window.Root = st.chain.ToolWindowRoot()
	b.resetDeclarations()
}

func (st *state) refreshHistory(requestID string) {
	snap := st.snapshot(st.managed.id)
	st.publish(Event{Type: "session_history_refreshed", SessionID: snap.ID, RequestID: requestID, Data: snap})
}
