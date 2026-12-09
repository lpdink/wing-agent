package wake

import (
	"context"
	"crypto/rand"
	"database/sql"
	"errors"
	"fmt"
	"maps"
	"slices"
	"strings"
	"time"
)

const minTick = 10 * time.Millisecond

type observed struct {
	source, kind, envelope string
	willRunAgain           bool
}

type worker struct {
	ctx         context.Context
	cancel      context.CancelFunc
	done        chan struct{}
	queue       []observed     // guarded by Service.mu
	pendingDone map[string]int // guarded by Service.mu
}

// Start starts recovery and live dispatch. Pass the application lifetime
// context and call before accepting requests or publishing live events.
func (s *Service) Start(ctx context.Context) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.run != nil || ctx.Err() != nil {
		return
	}
	ctx, cancel := context.WithCancel(ctx)
	w := &worker{ctx: ctx, cancel: cancel, done: make(chan struct{}), pendingDone: make(map[string]int)}
	s.run = w
	go s.runWorker(w, s.clock().UnixMilli())
}

// Stop cancels outstanding dispatch and waits for the worker. A successful
// acceptance already returned by Post is accounted for before it stops.
func (s *Service) Stop(ctx context.Context) error {
	s.mu.Lock()
	w := s.run
	if w != nil {
		w.cancel()
	}
	s.mu.Unlock()
	if w == nil {
		return nil
	}
	select {
	case <-w.done:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

// ObserveTurnResult accepts only live turn_result facts, including error
// results. The session owner must publish its settled run state first.
func (s *Service) ObserveTurnResult(e TurnResult) {
	s.observe(observed{source: e.SessionID, kind: Done, envelope: doneEnvelope(e), willRunAgain: e.WillRunAgain})
}

// ObserveAsk accepts live ask facts. Ask settlement and historical replay do
// not call either observation method.
func (s *Service) ObserveAsk(e Ask) {
	s.observe(observed{source: e.SessionID, kind: "ask", envelope: askEnvelope(e)})
}

func (s *Service) observe(event observed) {
	if event.source == "" {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if w := s.run; w != nil && w.ctx.Err() == nil {
		w.queue = append(w.queue, event)
		if event.kind == Done && !event.willRunAgain {
			w.pendingDone[event.source]++
		}
		s.notify()
	}
}

func (s *Service) notify() {
	select {
	case s.signal <- struct{}{}:
	default:
	}
}

func (s *Service) pop(w *worker) (observed, bool) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if len(w.queue) == 0 {
		return observed{}, false
	}
	e := w.queue[0]
	if e.kind == Done && !e.willRunAgain {
		if w.pendingDone[e.source] == 1 {
			delete(w.pendingDone, e.source)
		} else {
			w.pendingDone[e.source]--
		}
	}
	w.queue[0] = observed{}
	w.queue = w.queue[1:]
	if len(w.queue) == 0 {
		w.queue = nil
	}
	return e, true
}

func (s *Service) runWorker(w *worker, startedAt int64) {
	defer func() {
		s.mu.Lock()
		defer s.mu.Unlock()
		w.cancel()
		s.run = nil
		close(w.done)
	}()
	ctx := w.ctx
	if err := s.store.ready(ctx); err != nil {
		if ctx.Err() == nil {
			s.log.Error("wake disabled: wing.db unavailable", "error", err)
		}
		return
	}
	s.log.Info("wake service installed")
	for ctx.Err() == nil {
		ids, _, err := s.store.timerSchedule(ctx, startedAt, s.stalledSnapshot())
		if err == nil {
			for _, id := range ids {
				s.fireTimer(ctx, id, startedAt, true)
			}
			break
		}
		if ctx.Err() == nil {
			s.counters.dispatchFailed.Add(1)
			s.log.Error("wake: startup recovery failed", "error", err)
		}
		s.wait(ctx, time.Second)
	}
	for ctx.Err() == nil {
		now := s.clock()
		ids, next, err := s.store.timerSchedule(ctx, now.UnixMilli(), s.stalledSnapshot())
		if err != nil && ctx.Err() == nil {
			s.counters.dispatchFailed.Add(1)
			s.log.Warn("wake: could not read timers", "error", err)
		}
		if err == nil {
			for _, id := range ids {
				s.fireTimer(ctx, id, now.UnixMilli(), false)
			}
		}
		if e, ok := s.pop(w); ok {
			s.dispatch(ctx, e)
			continue
		}
		var delay time.Duration
		switch {
		case err != nil:
			delay = time.Second
		case len(ids) > 0:
			// Firing can introduce a deadline before any of the future rows
			// from the scan. Re-read the schedule before deriving the wait.
			delay = minTick
		case next != nil:
			delay = max(minTick, time.UnixMilli(*next).Sub(s.clock()))
		}
		s.wait(ctx, delay)
	}
}

func (s *Service) wait(ctx context.Context, delay time.Duration) {
	var elapsed <-chan time.Time
	if delay != 0 {
		timer := time.NewTimer(delay)
		defer timer.Stop()
		elapsed = timer.C
	}
	select {
	case <-s.signal:
	case <-elapsed:
	case <-ctx.Done():
	}
}

func (s *Service) stalledSnapshot() map[int64]struct{} {
	s.mutations.Lock()
	defer s.mutations.Unlock()
	return maps.Clone(s.stalled)
}

// claim re-reads the row after previous dispatches or cancellation. There is
// only one firing worker, so the row has at most one in-flight attempt.
func (s *Service) claim(ctx context.Context, id int64) (trigger, bool) {
	s.mutations.Lock()
	defer s.mutations.Unlock()
	if _, stalled := s.stalled[id]; stalled || ctx.Err() != nil {
		return trigger{}, false
	}
	t, err := s.store.get(ctx, id)
	if err != nil && !errors.Is(err, sql.ErrNoRows) && ctx.Err() == nil {
		s.counters.dispatchFailed.Add(1)
		s.log.Warn("wake: could not read trigger", "id", id, "error", err)
	}
	return t, err == nil && t.State == Active
}

func (s *Service) dispatch(ctx context.Context, e observed) {
	if ctx.Err() != nil {
		return
	}
	triggers, err := s.store.query(ctx, `WHERE state = 'active' AND kind = 'session'
 AND source_session_id = ? ORDER BY id`, e.source)
	if err != nil {
		if ctx.Err() == nil {
			s.counters.dispatchFailed.Add(1)
			s.log.Warn("wake: failed to load triggers", "source_session_id", e.source, "error", err)
		}
		return
	}
	stalled := s.stalledSnapshot()
	triggers = slices.DeleteFunc(triggers, func(t trigger) bool {
		_, excluded := stalled[t.ID]
		return excluded || !subscribes(t, e.kind)
	})
	if len(triggers) == 0 {
		return
	}
	var decrement int64
	if e.kind == Done {
		if s.held(ctx, e) {
			s.counters.held.Add(1)
			s.log.Info("wake: held done", "source_session_id", e.source, "triggers", len(triggers))
			return
		}
		decrement = 1
	}
	for _, candidate := range triggers {
		t, ok := s.claim(ctx, candidate.ID)
		if !ok {
			continue
		}
		content := e.envelope
		if prompt := value(t.Prompt); prompt != "" {
			content = prompt
		}
		if s.deliver(ctx, t, content) {
			s.record(ctx, t.ID, s.clock().UnixMilli(), decrement, nil)
		}
	}
}

func subscribes(t trigger, kind string) bool {
	return slices.Contains(strings.Split(t.OnEvents, ","), kind)
}

func (s *Service) held(ctx context.Context, e observed) bool {
	held, err := s.willMoveAgain(ctx, e)
	if err != nil {
		s.log.Warn("wake: failed to judge quiescence; delivering anyway", "source_session_id", e.source, "error", err)
	}
	return held && err == nil
}

func (s *Service) willMoveAgain(ctx context.Context, e observed) (bool, error) {
	if e.willRunAgain {
		return true, nil
	}
	if runs, err := s.ports.SessionWillRunAgain(ctx, e.source); runs || err != nil {
		return runs, err
	}
	upstream, err := s.store.doneSources(ctx, s.stalledSnapshot())
	if err != nil {
		return false, err
	}
	seen := map[string]bool{e.source: true}
	stack := slices.Clone(upstream[e.source])
	for len(stack) > 0 {
		node := stack[len(stack)-1]
		stack = stack[:len(stack)-1]
		if seen[node] {
			continue
		}
		seen[node] = true
		if runs, err := s.ports.SessionWillRunAgain(ctx, node); runs || err != nil {
			return runs, err
		}
		// An upstream turn may have finished while this notification waited
		// in the same queue. Its pending done can still wake this branch.
		if s.hasPendingDone(node) {
			return true, nil
		}
		stack = append(stack, upstream[node]...)
	}
	return false, nil
}

func (s *Service) hasPendingDone(id string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.run != nil && s.run.pendingDone[id] > 0
}

func (s *Service) fireTimer(ctx context.Context, id, cutoff int64, recovery bool) {
	t, ok := s.claim(ctx, id)
	if !ok || t.Kind != Timer || t.NextFireAtMS == nil || *t.NextFireAtMS > cutoff {
		return
	}
	now := s.clock()
	if recovery {
		now = time.UnixMilli(cutoff).In(now.Location())
	}
	spec, err := parseSpec(value(t.Spec), now.Location())
	if err != nil {
		s.fail(ctx, id, "spec failed", err.Error())
		return
	}
	var next *int64
	if !spec.oneShot() {
		ms, err := spec.next(now)
		if err != nil {
			s.fail(ctx, id, "spec failed", err.Error())
			return
		}
		if recovery {
			s.settle(ctx, id, "realign", func(ctx context.Context) (int64, error) {
				return s.store.reschedule(ctx, id, ms)
			})
			return
		}
		next = &ms
	}
	content := fmt.Sprintf("[wing] scheduled wake (%s, #%d)\n\n%s", value(t.Spec), t.FireCount+1, value(t.Prompt))
	if s.deliver(ctx, t, content) {
		s.record(ctx, id, now.UnixMilli(), 1, next)
	}
}

func (s *Service) deliver(ctx context.Context, t trigger, content string) bool {
	var id [16]byte
	_, _ = rand.Read(id[:])
	id[6] = id[6]&0x0f | 0x40
	id[8] = id[8]&0x3f | 0x80
	err := s.ports.Post(ctx, t.TargetSessionID, content, fmt.Sprintf("%x", id))
	counter := &s.counters.session
	if t.Kind == Timer {
		counter = &s.counters.timer
	}
	if err == nil {
		counter.delivered.Add(1)
		return true
	}
	if ctx.Err() != nil && errors.Is(err, ctx.Err()) {
		return false
	}
	counter.failed.Add(1)
	reason := err.Error()
	_, resolveErr := s.ports.ResolveSession(ctx, t.TargetSessionID)
	switch {
	case errors.Is(err, ErrArchived) || errors.Is(resolveErr, ErrArchived):
		reason = fmt.Sprintf("target session %s is archived (restore it to resume wake-ups)", t.TargetSessionID)
	case errors.Is(err, ErrNotFound):
		reason = "LookupError: " + reason
	}
	s.log.Warn("wake: delivery failed", "id", t.ID, "session_id", t.TargetSessionID, "reason", reason)
	s.fail(ctx, t.ID, "record failure", truncate(reason, 500, ""))
	return false
}

func (s *Service) fail(ctx context.Context, id int64, operation, reason string) {
	s.settle(ctx, id, operation, func(ctx context.Context) (int64, error) {
		return s.store.fail(ctx, id, reason)
	})
}

func (s *Service) record(ctx context.Context, id, ms, decrement int64, next *int64) {
	s.settle(ctx, id, "record fire", func(ctx context.Context) (int64, error) {
		return s.store.recordFire(ctx, id, ms, decrement, next)
	})
}

func (s *Service) settle(ctx context.Context, id int64, operation string, write func(context.Context) (int64, error)) {
	// Finish committing an accepted post even if shutdown raced its return.
	ctx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 5*time.Second)
	defer cancel()
	s.mutations.Lock()
	defer s.mutations.Unlock()
	count, err := write(ctx)
	if err == nil && count == 0 {
		current, readErr := s.store.get(ctx, id)
		switch {
		case readErr == nil && current.State == Active:
			err = errors.New("active wake row was not updated")
		case readErr != nil && !errors.Is(readErr, sql.ErrNoRows):
			err = readErr
		}
	}
	if err != nil {
		s.stalled[id] = struct{}{}
		s.counters.writeLost.Add(1)
		s.log.Error("wake: trigger stalled (wing.db write lost)", "id", id, "operation", operation, "error", err)
	}
}
