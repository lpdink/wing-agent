package wake

import (
	"context"
	"errors"
	"maps"
	"sync/atomic"
	"time"
)

const (
	minTick          = 10 * time.Millisecond
	implicitShutdown = 15 * time.Second
)

type observed struct {
	source, kind, envelope string
	requestID              string
	willRunAgain           bool
	sequence               uint64
}

type worker struct {
	ctx        context.Context
	cancel     context.CancelFunc
	done       chan struct{}
	err        error          // published by closing done
	stopping   bool           // guarded by Service.mu
	queue      []observed     // guarded by Service.mu
	queuedDone map[string]int // guarded by Service.mu
}

// Start starts recovery and live dispatch before app publishes events.
func (s *Service) Start(root context.Context) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.run != nil || root.Err() != nil {
		return
	}
	ctx, cancel := context.WithCancel(context.WithoutCancel(root))
	w := &worker{ctx: ctx, cancel: cancel, done: make(chan struct{}), queuedDone: make(map[string]int)}
	s.run = w
	s.lastStopErr = nil
	startedAt := s.clock().UnixMilli()
	stopRoot := context.AfterFunc(root, func() {
		s.drain(w)
		timer := time.NewTimer(implicitShutdown)
		defer timer.Stop()
		select {
		case <-w.done:
		case <-timer.C:
			w.cancel()
		}
	})
	go func() {
		defer stopRoot()
		s.runWorker(w, startedAt)
	}()
}

// Stop closes observation admission, stops scheduling new timers, and drains
// accepted live events while the session and SQLite ports remain available.
// When ctx expires it cancels outstanding Post calls. Call Stop again to join
// their settlement before closing dependencies after a timeout.
func (s *Service) Stop(ctx context.Context) error {
	s.mu.Lock()
	w, lastErr := s.run, s.lastStopErr
	s.mu.Unlock()
	if w == nil {
		return lastErr
	}
	s.drain(w)
	select {
	case <-w.done:
		return w.err
	case <-ctx.Done():
		w.cancel()
		return ctx.Err()
	}
}

func (s *Service) drain(w *worker) {
	s.mu.Lock()
	defer s.mu.Unlock()
	w.stopping = true
	s.notify()
}

func (s *Service) draining(w *worker) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return w.stopping
}

// ObserveTurnResult accepts live turn_result facts after run-state publication.
// False indicates admission is closed.
func (s *Service) ObserveTurnResult(e TurnResult) bool {
	return s.observe(observed{source: e.SessionID, kind: Done, envelope: doneEnvelope(e), willRunAgain: e.WillRunAgain, requestID: e.RequestID})
}

// ObserveAsk accepts live asks. Settlement and replay bypass observation.
// False indicates admission is closed.
func (s *Service) ObserveAsk(e Ask) bool {
	return s.observe(observed{source: e.SessionID, kind: "ask", envelope: askEnvelope(e)})
}

func (s *Service) observe(events ...observed) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	w := s.run
	if w == nil || w.stopping || w.ctx.Err() != nil {
		return false
	}
	for _, e := range events {
		if e.source == "" {
			continue
		}
		e.sequence = s.sequence.Add(1)
		w.queue = append(w.queue, e)
		if e.kind == Done && !e.willRunAgain {
			w.queuedDone[e.source]++
		}
	}
	s.notify()
	return true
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
		decrementPending(w.queuedDone, e.source)
	}
	w.queue[0] = observed{}
	w.queue = w.queue[1:]
	if len(w.queue) == 0 {
		w.queue = nil
	}
	return e, true
}

func decrementPending(counts map[string]int, source string) {
	if counts[source] <= 1 {
		delete(counts, source)
	} else {
		counts[source]--
	}
}

func (s *Service) stalledSnapshot() map[int64]struct{} {
	s.writesMu.Lock()
	defer s.writesMu.Unlock()
	return maps.Clone(s.stalled)
}

type attempt struct {
	id, cutoff      int64
	target          string
	requestID       string
	accepted        *atomic.Bool
	timer, recovery bool
	event           observed
}

type completion struct {
	attempt        attempt
	acceptedTarget string
	unsettled      error
}

type deferredDone struct {
	event           observed
	upstreamTargets map[string]bool
}

// dispatchQueue belongs to the coordinator. Busy IDs serialize each trigger
// and a busy fact keeps its subscription fanout in the original ID order.
type dispatchQueue struct {
	pending     []attempt
	busyIDs     map[int64]attempt
	busyFacts   map[uint64]bool
	timers      map[int64]struct{}
	pendingDone map[string]int
	deferred    map[string]deferredDone
	completed   chan completion
}

func newDispatchQueue() *dispatchQueue {
	return &dispatchQueue{
		busyIDs: make(map[int64]attempt), busyFacts: make(map[uint64]bool), timers: make(map[int64]struct{}),
		pendingDone: make(map[string]int), deferred: make(map[string]deferredDone), completed: make(chan completion),
	}
}

func (d *dispatchQueue) add(a attempt) {
	d.pending = append(d.pending, a)
	if a.timer {
		d.timers[a.id] = struct{}{}
	} else if a.event.kind == Done {
		d.pendingDone[a.event.source]++
	}
}

func (d *dispatchQueue) launch(s *Service, w *worker, stopping bool) {
	remaining := d.pending[:0]
	blockedIDs := make(map[int64]bool)
	blockedFacts := make(map[uint64]bool)
	for _, a := range d.pending {
		if stopping && a.timer {
			delete(d.timers, a.id)
			continue
		}
		_, busy := d.busyIDs[a.id]
		if busy || blockedIDs[a.id] || d.busyFacts[a.event.sequence] || blockedFacts[a.event.sequence] {
			blockedIDs[a.id] = true
			if !a.timer {
				blockedFacts[a.event.sequence] = true
			}
			remaining = append(remaining, a)
			continue
		}
		a.requestID = newRequestID()
		a.accepted = new(atomic.Bool)
		d.busyIDs[a.id] = a
		if !a.timer {
			d.busyFacts[a.event.sequence] = true
		}
		go func() {
			d.completed <- s.execute(w.ctx, a)
		}()
	}
	clear(d.pending[len(remaining):])
	d.pending = remaining
}

func (d *dispatchQueue) finish(c completion) {
	a := c.attempt
	delete(d.busyIDs, a.id)
	delete(d.busyFacts, a.event.sequence)
	if a.timer {
		delete(d.timers, a.id)
	} else if a.event.kind == Done {
		decrementPending(d.pendingDone, a.event.source)
	}
	if c.acceptedTarget != "" {
		for source, held := range d.deferred {
			if held.upstreamTargets[c.acceptedTarget] && held.event.requestID != a.requestID {
				// Acceptance will drive the held branch to another settle.
				delete(d.deferred, source)
			}
		}
	}
}

func (s *Service) runWorker(w *worker, startedAt int64) {
	defer func() {
		s.mu.Lock()
		defer s.mu.Unlock()
		w.cancel()
		s.run = nil
		s.lastStopErr = w.err
		close(w.done)
	}()
	if !s.readyWorker(w) {
		s.mu.Lock()
		queued := len(w.queue)
		s.mu.Unlock()
		if queued > 0 {
			w.err = ErrUnsettled
			s.log.Warn("wake: shutdown before storage became ready", "observations", queued)
		}
		return
	}
	d := newDispatchQueue()
	var recovering = true
	timerDirty := true
	var deadline *int64
	var retryAt time.Time
	for w.ctx.Err() == nil {
		select {
		case c := <-d.completed:
			d.finish(c)
			s.noteSettlement(w, c)
			timerDirty = true
		default:
		}
		stopping := s.draining(w)
		if !stopping && timerDirty && !time.Now().Before(retryAt) {
			var err error
			deadline, err = s.scheduleTimers(w.ctx, d, startedAt, recovering)
			if err != nil {
				if w.ctx.Err() == nil {
					s.counters.dispatchFailed.Add(1)
					s.log.Warn("wake: could not read timers", "error", err)
				}
				retryAt = time.Now().Add(time.Second)
			} else {
				timerDirty = recovering
				recovering = false
				retryAt = time.Time{}
			}
		}
		event, hasEvent := s.pop(w)
		if hasEvent {
			s.planEvent(w, d, event)
		}
		s.reconsiderDeferred(w, d)
		d.launch(s, w, stopping)
		if hasEvent || (!stopping && timerDirty && retryAt.IsZero()) {
			continue
		}
		if stopping && len(d.busyIDs) == 0 && len(d.pending) == 0 {
			return
		}
		var delay time.Duration
		if !stopping {
			switch {
			case !retryAt.IsZero():
				delay = max(minTick, time.Until(retryAt))
			case deadline != nil:
				delay = max(minTick, time.UnixMilli(*deadline).Sub(s.clock()))
			}
		}
		if c, ok := s.wait(w.ctx, d.completed, delay); ok {
			d.finish(c)
			s.noteSettlement(w, c)
		}
		timerDirty = true
	}
	s.mu.Lock()
	queued := len(w.queue)
	s.mu.Unlock()
	if queued+len(d.pending)+len(d.deferred) > 0 {
		s.log.Warn("wake: shutdown expired with unprocessed live observations or dispatches", "observations", queued, "dispatches", len(d.pending), "deferred", len(d.deferred))
		w.err = errors.Join(w.err, w.ctx.Err())
	}
	for len(d.busyIDs) > 0 {
		c := <-d.completed
		d.finish(c)
		s.noteSettlement(w, c)
	}
}

func (s *Service) noteSettlement(w *worker, c completion) {
	if c.unsettled != nil && (w.ctx.Err() != nil || s.draining(w)) {
		w.err = errors.Join(w.err, ErrUnsettled, c.unsettled)
	}
}

func (s *Service) readyWorker(w *worker) bool {
	for w.ctx.Err() == nil {
		if err := s.prepareStore(w.ctx); err == nil {
			s.log.Info("wake service installed")
			return true
		} else if w.ctx.Err() == nil {
			s.log.Error("wake disabled: wing.db unavailable", "error", err)
		}
		if s.store.db == nil || s.draining(w) {
			return false
		}
		s.wait(w.ctx, nil, time.Second)
	}
	return false
}

func (s *Service) scheduleTimers(ctx context.Context, d *dispatchQueue, startedAt int64, recovering bool) (*int64, error) {
	cutoff := s.clock().UnixMilli()
	if recovering {
		cutoff = startedAt
	}
	excluded := s.stalledSnapshot()
	maps.Copy(excluded, d.timers)
	ids, next, err := s.store.timerSchedule(ctx, cutoff, excluded)
	if err != nil {
		return nil, err
	}
	for _, id := range ids {
		d.add(attempt{id: id, cutoff: cutoff, timer: true, recovery: recovering})
	}
	return next, nil
}

func (s *Service) wait(ctx context.Context, done <-chan completion, delay time.Duration) (completion, bool) {
	var elapsed <-chan time.Time
	if delay != 0 {
		timer := time.NewTimer(delay)
		defer timer.Stop()
		elapsed = timer.C
	}
	select {
	case c := <-done:
		return c, true
	case <-s.signal:
	case <-elapsed:
	case <-ctx.Done():
	}
	return completion{}, false
}
