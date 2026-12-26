package wake

import (
	"context"
	"crypto/rand"
	"database/sql"
	"errors"
	"fmt"
	"slices"
	"strings"
	"time"
)

var errReplaced = errors.New("wake registration was replaced")

type flight struct {
	replaced bool // guarded by Service.writesMu
}

func (s *Service) eligible(id int64, sequence uint64) bool {
	s.writesMu.Lock()
	defer s.writesMu.Unlock()
	_, stalled := s.stalled[id]
	return !stalled && (sequence == 0 || s.activated[id] <= sequence)
}

func (s *Service) claim(ctx context.Context, a attempt) (Trigger, *flight) {
	if err := s.mutations.lock(ctx); err != nil {
		return Trigger{}, nil
	}
	defer s.mutations.unlock()
	if !s.eligible(a.id, a.event.sequence) {
		return Trigger{}, nil
	}
	t, err := s.store.get(ctx, a.id)
	if err != nil {
		if !errors.Is(err, sql.ErrNoRows) && ctx.Err() == nil {
			s.counters.dispatchFailed.Add(1)
			s.log.Warn("wake: could not read trigger", "id", a.id, "error", err)
		}
		return Trigger{}, nil
	}
	if t.State != Active || (a.timer && (t.Kind != Timer || t.NextFireAtMS == nil || *t.NextFireAtMS > a.cutoff)) {
		return Trigger{}, nil
	}
	f := &flight{}
	s.writesMu.Lock()
	s.inFlight[a.id] = f
	s.writesMu.Unlock()
	return t, f
}

func (s *Service) planEvent(w *worker, d *dispatchQueue, e observed) {
	if e.kind == Done {
		if _, ok := d.deferred[e.source]; ok {
			delete(d.deferred, e.source)
			s.releaseFact(w)
		}
	}
	if !s.plan(w, d, e, false) {
		s.releaseFact(w)
	}
}

func (s *Service) reconsiderDeferred(w *worker, d *dispatchQueue) {
	for source, held := range d.deferred {
		if d.dependencyInFlight(held.upstreamTargets) {
			continue
		}
		if !s.plan(w, d, held.event, true) {
			delete(d.deferred, source)
			s.releaseFact(w)
		} else if d.factAttempts[held.event.sequence] > 0 {
			delete(d.deferred, source)
		}
	}
}

func (s *Service) plan(w *worker, d *dispatchQueue, e observed, alreadyHeld bool) bool {
	if w.ctx.Err() != nil {
		return false
	}
	triggers, err := s.store.activeForSource(w.ctx, e.source)
	if err != nil {
		if w.ctx.Err() == nil {
			s.counters.dispatchFailed.Add(1)
			s.log.Warn("wake: failed to load triggers", "source_session_id", e.source, "error", err)
		}
		return false
	}
	triggers = slices.DeleteFunc(triggers, func(t Trigger) bool {
		return !s.eligible(t.ID, e.sequence) || !slices.Contains(strings.Split(t.OnEvents, ","), e.kind)
	})
	if len(triggers) == 0 {
		return false
	}
	if e.kind == Done {
		moving, pending, err := s.branchState(w, d, e)
		switch {
		case err != nil:
			s.log.Warn("wake: failed to judge quiescence; delivering anyway", "source_session_id", e.source, "error", err)
		case moving || len(pending) > 0:
			if !alreadyHeld {
				s.counters.held.Add(1)
				s.log.Info("wake: held done", "source_session_id", e.source, "triggers", len(triggers))
			}
			if moving {
				return false
			}
			d.deferred[e.source] = deferredDone{event: e, upstreamTargets: pending}
			return true
		}
	}
	for _, t := range triggers {
		d.add(attempt{id: t.ID, target: t.TargetSessionID, event: e})
	}
	return true
}

// branchState reports concrete outstanding work and targets that may still
// receive a pending upstream done. Only the latter require a retained fact.
func (s *Service) branchState(w *worker, d *dispatchQueue, e observed) (bool, map[string]bool, error) {
	if e.willRunAgain {
		return true, nil, nil
	}
	ctx, cancel := context.WithTimeout(w.ctx, 250*time.Millisecond)
	defer cancel()
	if runs, err := s.ports.SessionWillRunAgain(ctx, e.source); runs || err != nil {
		return runs, nil, err
	}
	upstream, err := s.store.doneSources(ctx, s.stalledSnapshot())
	if err != nil {
		return false, nil, err
	}
	seen := map[string]bool{e.source: true}
	stack := []string{e.source}
	pending := make(map[string]bool)
	for len(stack) > 0 {
		target := stack[len(stack)-1]
		stack = stack[:len(stack)-1]
		if d.hasUndecidedPost(target, e.requestID) {
			pending[target] = true
		}
		for _, source := range upstream[target] {
			if source != e.source && s.pendingDone(w, d, source, e.requestID) {
				pending[target] = true
			}
			if seen[source] {
				continue
			}
			seen[source] = true
			if runs, err := s.ports.SessionWillRunAgain(ctx, source); runs || err != nil {
				return runs, nil, err
			}
			stack = append(stack, source)
		}
	}
	return false, pending, nil
}

func (d *dispatchQueue) dependencyInFlight(targets map[string]bool) bool {
	for _, a := range d.busyIDs {
		if a.event.kind == Done && targets[a.target] {
			return true
		}
	}
	return false
}

func (d *dispatchQueue) hasUndecidedPost(target, knownRequest string) bool {
	for _, a := range d.busyIDs {
		if a.event.kind == Done && a.target == target && a.requestID != knownRequest && !a.accepted.Load() {
			return true
		}
	}
	return false
}

func (s *Service) pendingDone(w *worker, d *dispatchQueue, id, knownRequest string) bool {
	count := d.pendingDone[id]
	for _, a := range d.busyIDs {
		if a.event.kind == Done && a.event.source == id && (a.requestID == knownRequest || a.accepted.Load()) {
			count--
		}
	}
	if count > 0 {
		return true
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	return w.queuedDone[id] > 0
}

func (s *Service) execute(ctx context.Context, a attempt) completion {
	done := completion{attempt: a}
	t, f := s.claim(ctx, a)
	if f == nil {
		return done
	}
	defer func() {
		s.writesMu.Lock()
		delete(s.inFlight, t.ID)
		s.writesMu.Unlock()
	}()
	if a.timer {
		return s.fireTimer(ctx, t, f, done)
	}
	content := a.event.envelope
	if prompt := value(t.Prompt); prompt != "" {
		content = prompt
	}
	var decrement int64
	if a.event.kind == Done {
		decrement = 1
	}
	return s.postAndSettle(ctx, t, f, done, content, s.clock(), decrement, nil)
}

func (s *Service) fireTimer(ctx context.Context, t Trigger, f *flight, done completion) completion {
	now := s.clock()
	if done.attempt.recovery {
		now = time.UnixMilli(done.attempt.cutoff).In(now.Location())
	}
	spec, err := parseSpec(value(t.Spec), now.Location())
	if err != nil {
		done.unsettled = s.fail(ctx, t, f, "spec failed", err.Error())
		return done
	}
	var next *int64
	if !spec.oneShot() {
		ms, err := spec.next(now)
		if err != nil {
			done.unsettled = s.fail(ctx, t, f, "spec failed", err.Error())
			return done
		}
		if done.attempt.recovery {
			done.unsettled = s.settle(ctx, t, f, "realign", func(ctx context.Context, _ bool) (int64, bool, error) {
				count, err := s.store.reschedule(ctx, t.ID, ms)
				return count, false, err
			})
			return done
		}
		next = &ms
	}
	content := fmt.Sprintf("[wing] scheduled wake (%s, #%d)\n\n%s", value(t.Spec), t.FireCount+1, value(t.Prompt))
	return s.postAndSettle(ctx, t, f, done, content, now, 1, next)
}

func (s *Service) postAndSettle(ctx context.Context, t Trigger, f *flight, done completion, content string, now time.Time, decrement int64, next *int64) completion {
	if ctx.Err() != nil {
		return done
	}
	counter := &s.counters.session
	if t.Kind == Timer {
		counter = &s.counters.timer
	}
	err := s.ports.Post(ctx, t.TargetSessionID, content, done.attempt.requestID, value(t.SourceSessionID))
	if err == nil {
		done.attempt.accepted.Store(true)
		counter.delivered.Add(1)
		done.acceptedTarget = t.TargetSessionID
		if t.Kind == Session {
			now = s.clock()
		}
		done.unsettled = s.settle(ctx, t, f, "record fire", func(ctx context.Context, replaced bool) (int64, bool, error) {
			if replaced {
				decrement = 0
			}
			count, err := s.store.recordFire(ctx, t.ID, now.UnixMilli(), decrement, next)
			return count, !replaced && t.RemainingDone != nil && *t.RemainingDone <= decrement, err
		})
		return done
	}
	if ctx.Err() != nil || errors.Is(err, ErrClosing) {
		// A closed admission path leaves a timer recoverable, even if the
		// session adapter returns its own shutdown sentinel.
		if ctx.Err() == nil {
			s.writesMu.Lock()
			s.stalled[t.ID] = struct{}{}
			s.writesMu.Unlock()
		}
		if t.Kind == Session {
			done.unsettled = err
		}
		return done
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
	done.unsettled = s.fail(ctx, t, f, "record failure", truncate(reason, 500, ""))
	return done
}

func (s *Service) fail(ctx context.Context, t Trigger, f *flight, operation, reason string) error {
	return s.settle(ctx, t, f, operation, func(ctx context.Context, replaced bool) (int64, bool, error) {
		if replaced {
			return 0, false, errReplaced
		}
		count, err := s.store.fail(ctx, t.ID, reason)
		return count, true, err
	})
}

func (s *Service) settle(ctx context.Context, t Trigger, f *flight, operation string, write func(context.Context, bool) (int64, bool, error)) error {
	base := context.WithoutCancel(ctx)
	wait, cancelWait := context.WithTimeout(base, implicitShutdown)
	err := s.mutations.lock(wait)
	cancelWait()
	if err != nil {
		return s.stall(t.ID, operation, err)
	}
	defer s.mutations.unlock()
	// Give an accepted post a fresh write budget after lock admission.
	ctx, cancel := context.WithTimeout(base, 5*time.Second)
	defer cancel()
	s.writesMu.Lock()
	replaced := f.replaced
	s.writesMu.Unlock()
	count, terminal, err := write(ctx, replaced)
	if errors.Is(err, errReplaced) {
		return nil
	}
	if err == nil && count == 0 {
		current, readErr := s.store.get(ctx, t.ID)
		switch {
		case readErr == nil && current.State == Active:
			err = errors.New("active wake row was not updated")
		case readErr != nil && !errors.Is(readErr, sql.ErrNoRows):
			err = readErr
		}
	}
	if err != nil {
		return s.stall(t.ID, operation, err)
	}
	if terminal {
		s.forget(t.ID)
	}
	return nil
}

func (s *Service) stall(id int64, operation string, err error) error {
	s.writesMu.Lock()
	s.stalled[id] = struct{}{}
	s.writesMu.Unlock()
	s.counters.writeLost.Add(1)
	s.log.Error("wake: trigger stalled (wing.db write lost)", "id", id, "operation", operation, "error", err)
	return fmt.Errorf("wake #%d %s: %w", id, operation, err)
}

func newRequestID() string {
	var id [16]byte
	_, _ = rand.Read(id[:])
	id[6] = id[6]&0x0f | 0x40
	id[8] = id[8]&0x3f | 0x80
	return fmt.Sprintf("%x", id)
}
