package session

import (
	"container/list"
	"context"
	"sync"
)

// dreamSlot serializes only Dream batches. Cancellation removes a waiter;
// an admitted batch holds the slot until its provider and writes settle.
type dreamSlot struct {
	mu         sync.Mutex
	waiting    list.List
	occupied   bool
	draining   bool
	drainEpoch uint64
	changed    chan struct{}
}

func (s *dreamSlot) acquire(ctx context.Context, notify func(bool)) bool {
	s.mu.Lock()
	entry := s.waiting.PushBack(struct{}{})
	seen := s.drainEpoch
	if s.draining {
		seen--
	}
	paused := false
	for ctx.Err() == nil {
		if paused && (!s.draining || seen < s.drainEpoch) {
			paused = false
			s.mu.Unlock()
			notify(false)
			s.mu.Lock()
			continue
		}
		if seen < s.drainEpoch {
			seen++
			paused = true
			s.mu.Unlock()
			notify(true)
			s.mu.Lock()
			continue
		}
		if !s.occupied && s.waiting.Front() == entry {
			s.waiting.Remove(entry)
			s.occupied = true
			s.mu.Unlock()
			return true
		}
		if s.changed == nil {
			s.changed = make(chan struct{})
		}
		changed := s.changed
		s.mu.Unlock()
		select {
		case <-changed:
		case <-ctx.Done():
		}
		s.mu.Lock()
	}
	s.waiting.Remove(entry)
	s.signal()
	s.mu.Unlock()
	return false
}

func (s *dreamSlot) setDraining(value bool) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.draining != value {
		s.draining = value
		if value {
			s.drainEpoch++
		}
		s.signal()
	}
}

func (s *dreamSlot) release() {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.occupied = false
	s.draining = false
	s.signal()
}

func (s *dreamSlot) signal() {
	if s.changed != nil {
		close(s.changed)
		s.changed = nil
	}
}
