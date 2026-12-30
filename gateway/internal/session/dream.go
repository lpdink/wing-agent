package session

import (
	"context"
	"errors"
	"strings"
	"sync"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/memory"
)

const dreamPurpose = "dream"
const dreamGenerationTimeout = 120 * time.Second

type DreamRequest struct {
	SessionID, RequestID, Workspace, MessageUUID string
	Count                                        int64
}

type DreamGenerate func(context.Context, string) (AsideResult, error)
type RunDream func(context.Context, DreamRequest, DreamGenerate, func(level, message string)) string

type dreamState struct {
	memory.DreamProgress
	idleSince time.Time
	timer     *time.Timer
	flight    *dreamFlight
}

type dreamFlight struct {
	cancel    context.CancelFunc
	done      chan struct{}
	requestID string // assigned by the owner at admission
}

// SetDreamIdle sets the restart-scoped idle threshold before serving requests.
func (s *Service) SetDreamIdle(delay time.Duration) { s.dreamIdle.Store(int64(delay)) }

// StopDreaming cancels queued and active batches before the rest of shutdown.
// Closing the owners joins transport settlement before the memory store closes.
func (s *Service) StopDreaming(ctx context.Context) {
	if s.dreamIdle.Swap(0) == 0 {
		return
	}
	for _, owner := range s.owners() {
		_ = change(ctx, owner, func(st *state) error { st.invalidateDream(); return nil })
	}
}

// MainCallCommitted runs after the authoritative assistant/tool append.
func (t *Turn) MainCallCommitted(ctx context.Context) error {
	m := t.session.managed
	if m == nil || m.service.dreamIdle.Load() == 0 || !m.store.Durable() {
		return nil
	}
	return t.update(ctx, func(st *state) error {
		if ctx.Err() == nil && st.dreamDelay() > 0 {
			st.dream.Confirmed++
		}
		return nil
	})
}

func (st *state) dreamDelay() time.Duration {
	if st.managed == nil || st.managed.service.options.RunDream == nil ||
		st.managed.service.options.RunAside == nil || !st.managed.store.Durable() {
		return 0
	}
	return time.Duration(st.managed.service.dreamIdle.Load())
}

func (st *state) dreamEligible() bool {
	return st.dreamDelay() > 0 && !st.dream.idleSince.IsZero() && st.dream.Eligible() &&
		!st.closing && st.replacing == nil && st.active == nil && st.compact == nil && st.writeDone == nil &&
		len(st.inbox.queued) == 0 && st.managed.binding.pendingPublication == nil
}

func (st *state) dreamTick() <-chan time.Time {
	if st.dream.timer != nil {
		return st.dream.timer.C
	}
	return nil
}

func (st *state) stopDreamTimer() {
	if st.dream.timer != nil {
		st.dream.timer.Stop()
		st.dream.timer = nil
	}
}

func (st *state) scheduleDream() {
	if st.dream.flight != nil || !st.dreamEligible() {
		return
	}
	if st.dream.timer == nil {
		st.dream.timer = time.NewTimer(time.Until(st.dream.idleSince.Add(st.dreamDelay())))
	}
}

func (st *state) leaveDreamIdle() {
	st.dream.idleSince = time.Time{}
	st.pauseDreamIdle()
}

func (st *state) pauseDreamIdle() {
	st.stopDreamTimer()
	if flight := st.dream.flight; flight != nil && flight.requestID == "" {
		flight.cancel()
	}
}

func (st *state) invalidateDream() <-chan struct{} {
	st.leaveDreamIdle()
	if flight := st.dream.flight; flight != nil {
		flight.cancel()
		return flight.done
	}
	return nil
}

func (s *Session) startDream(st *state) {
	st.stopDreamTimer()
	if st.dream.flight != nil || !st.dreamEligible() {
		return
	}
	ctx, cancel := context.WithCancel(s.root)
	flight := &dreamFlight{cancel: cancel, done: make(chan struct{})}
	st.dream.flight = flight
	go s.runDream(ctx, flight)
}

func (s *Session) runDream(ctx context.Context, flight *dreamFlight) {
	svc := s.managed.service
	var through int64
	var outcome string
	defer func() {
		_ = change(context.Background(), s, func(st *state) error {
			defer close(flight.done)
			if st.dream.flight == flight {
				if ctx.Err() == nil {
					st.dream.Finish(through, outcome)
				}
				st.dream.flight = nil
			}
			return nil
		})
		flight.cancel()
	}()
	if !svc.dreamSlot.acquire(ctx, func(paused bool) {
		_ = change(ctx, s, func(st *state) error {
			if ctx.Err() != nil || st.dream.flight != flight || !st.dreamEligible() {
				return nil
			}
			level, message := "info", "前一批旁路已退出，记忆整理队列已恢复。"
			if paused {
				level, message = "warning", "记忆整理队列已暂停，正在等待前一批旁路退出。"
			}
			st.publish(Event{Type: "notice", SessionID: s.id, Data: map[string]any{"level": level, "message": message}})
			return nil
		})
	}) {
		return
	}
	defer svc.dreamSlot.release()

	var request DreamRequest
	prefix, err := invoke(ctx, s, func(st *state) (AsideRequest, error) {
		if ctx.Err() != nil || st.dream.flight != flight || !st.dreamEligible() || s.root.Err() != nil {
			return AsideRequest{}, ErrBusy
		}
		flight.requestID = strings.ReplaceAll(messageID(), "-", "")
		if err := st.refreshTools(); err != nil {
			return AsideRequest{}, err
		}
		var count int64
		through, count = st.dream.Admit()
		prefix := st.asideRequest(flight.requestID, dreamPurpose, conversation.Message{})
		request = DreamRequest{SessionID: s.id, RequestID: flight.requestID, Workspace: prefix.Execution.WorkDir, Count: count}
		if n := len(prefix.History); n != 0 {
			request.MessageUUID = prefix.History[n-1].UUID
		}
		return prefix, nil
	})
	if err != nil {
		return
	}
	if svc.options.OnDreamStarted != nil {
		svc.options.OnDreamStarted()
	}
	var finished sync.Once
	report := func(outcome string) {
		if svc.options.OnDreamFinished != nil {
			finished.Do(func() { svc.options.OnDreamFinished(outcome) })
		}
	}
	events := asideEvents{owner: s, requestID: request.RequestID, purpose: dreamPurpose}
	notice := func(level, message string) {
		_ = change(context.Background(), s, func(st *state) error {
			if st.dream.flight == flight && !st.closing {
				st.publish(Event{Type: "notice", SessionID: s.id, RequestID: request.RequestID, Data: map[string]any{"level": level, "message": message}})
			}
			return nil
		})
	}
	outcome = svc.options.RunDream(ctx, request, func(ctx context.Context, prompt string) (AsideResult, error) {
		prefix.Tail = conversation.Message{Role: conversation.RoleUser, Content: &prompt}
		return s.generateDream(ctx, flight, events, prefix, notice, func() { report("timeout") }, dreamGenerationTimeout)
	}, notice)
	report(outcome)
}

func (s *Session) generateDream(ctx context.Context, flight *dreamFlight, events asideEvents, request AsideRequest, notice func(string, string), reportTimeout func(), timeout time.Duration) (AsideResult, error) {
	if err := change(ctx, s, func(st *state) error {
		if ctx.Err() != nil || st.dream.flight != flight || st.closing {
			return ErrAsideInterrupted
		}
		st.publish(events.wire().Started())
		return nil
	}); err != nil {
		return AsideResult{}, err
	}

	work, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	svc := s.managed.service
	reported := make(chan struct{})
	warnTimeout := func() {
		notice("warning", "记忆整理超时，未保存记录。")
		svc.options.Logger.Warn("Memory Dream generation timed out", "session_id", s.id, "request_id", events.requestID)
		reportTimeout()
	}
	stop := context.AfterFunc(work, func() {
		defer close(reported)
		svc.dreamSlot.setDraining(true)
		if errors.Is(work.Err(), context.DeadlineExceeded) {
			warnTimeout()
		}
	})
	result, err := svc.options.RunAside(work, request, events.delta(work))
	completed := time.Now()
	stopped := stop()
	if !stopped {
		<-reported
	}
	svc.dreamSlot.setDraining(false)
	deadline, _ := work.Deadline()
	timedOut := errors.Is(work.Err(), context.DeadlineExceeded) || ctx.Err() == nil && !completed.Before(deadline)
	if timedOut && stopped {
		warnTimeout()
	}
	settleErr := change(context.Background(), s, func(st *state) error {
		if st.dream.flight != flight || ctx.Err() != nil || st.closing || timedOut {
			err = ErrAsideInterrupted
		}
		st.publish(events.wire().Terminal(result, err))
		return nil
	})
	if timedOut {
		return AsideResult{}, memory.ErrDreamTimeout
	}
	if err != nil || settleErr != nil {
		return AsideResult{}, errors.Join(err, settleErr)
	}
	return result, nil
}

func (st *state) resetDreamProgress() { st.dream.DreamProgress = memory.DreamProgress{} }
