package wake

import (
	"context"
	"database/sql"
	"errors"
	"log/slog"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

// Service coordinates observation, scheduling, and persistence for one gateway.
// The app owns the database and session ports for the service's lifetime.
type Service struct {
	store store
	ports SessionPorts
	clock func() time.Time
	log   *slog.Logger

	// mutations orders trigger registration, cancellation, and delivery claims.
	// No session port is called under this lock.
	mutations    mutationGate
	archive      atomic.Uint64
	sequence     atomic.Uint64
	aliasesReady atomic.Bool

	writesMu  sync.Mutex
	stalled   map[int64]struct{}
	activated map[int64]uint64
	inFlight  map[int64]*flight
	counters  counters

	mu          sync.Mutex
	run         *worker
	lastStopErr error
	signal      chan struct{}
}

func New(db DB, ports SessionPorts, options Options) *Service {
	if options.Clock == nil {
		options.Clock = time.Now
	}
	if options.Logger == nil {
		options.Logger = slog.Default()
	}
	return &Service{
		store: store{db}, ports: ports, clock: options.Clock, log: options.Logger,
		mutations: make(mutationGate, 1), stalled: make(map[int64]struct{}),
		activated: make(map[int64]uint64), inFlight: make(map[int64]*flight), signal: make(chan struct{}, 1),
	}
}

// Create validates wake semantics, materializes live drafts, and persists or
// refreshes the trigger. The caller supplies the creation provenance.
func (s *Service) Create(ctx context.Context, req Registration, createdBy string) (Registered, error) {
	if req.Kind != Session && req.Kind != Timer {
		return Registered{}, errorf(ErrInvalid, "unknown wake kind %q (expected session|timer)", req.Kind)
	}
	if err := s.prepareStore(ctx); err != nil {
		if ctx.Err() != nil {
			return Registered{}, ctx.Err()
		}
		s.log.Warn("wake: wing.db unavailable", "error", err)
		return Registered{}, errorf(ErrUnavailable, "wake unavailable: wing.db not usable")
	}

	revision := s.archive.Load()
	t, err := s.validate(ctx, req, createdBy)
	if err != nil {
		return Registered{}, err
	}
	if err := s.materialize(ctx, t.TargetSessionID, "target_session_id"); err != nil {
		return Registered{}, err
	}
	if t.SourceSessionID != nil {
		if err := s.materialize(ctx, *t.SourceSessionID, "source_session_id"); err != nil {
			return Registered{}, err
		}
	}
	return s.register(ctx, t, req.Times, revision)
}

func (s *Service) validate(ctx context.Context, req Registration, createdBy string) (Trigger, error) {
	now := s.clock()
	t := Trigger{Kind: req.Kind, OnEvents: defaultEvents, CreatedAtMS: now.UnixMilli(), CreatedBy: &createdBy}
	var err error
	t.TargetSessionID, err = s.requireSession(ctx, req.TargetSessionID, "target_session_id")
	if err != nil {
		return Trigger{}, err
	}
	if req.OnEvents != nil {
		t.OnEvents, err = parseEvents(*req.OnEvents)
		if err != nil {
			return Trigger{}, err
		}
	}
	if strings.TrimSpace(value(req.Prompt)) != "" {
		t.Prompt = req.Prompt
	}
	t.RemainingDone = req.Times
	if req.Kind == Session {
		source := strings.TrimSpace(value(req.SourceSessionID))
		switch {
		case source == "":
			return Trigger{}, errorf(ErrInvalid, "session wake requires source_session_id")
		case value(req.Spec) != "":
			return Trigger{}, errorf(ErrInvalid, "spec only applies to timer wakes")
		case source == strings.TrimSpace(req.TargetSessionID):
			return Trigger{}, selfWakeError()
		}
		source, err = s.requireSession(ctx, source, "source_session_id")
		if err != nil {
			return Trigger{}, err
		}
		if source == t.TargetSessionID {
			return Trigger{}, selfWakeError()
		}
		t.SourceSessionID = &source
		if req.Times == nil {
			t.RemainingDone = new(int64(1))
		}
	} else if err := s.validateTimer(req, &t, now); err != nil {
		return Trigger{}, err
	}
	if req.Times != nil && *req.Times <= 0 {
		return Trigger{}, errorf(ErrInvalid, "times must be >= 1, got %d", *req.Times)
	}
	return t, nil
}

func (s *Service) validateTimer(req Registration, t *Trigger, now time.Time) error {
	if value(req.SourceSessionID) != "" {
		return errorf(ErrInvalid, "timer wake does not take source_session_id")
	}
	if strings.TrimSpace(value(req.Spec)) == "" {
		return errorf(ErrInvalid, "timer wake requires a spec (in/at/every/daily)")
	}
	spec, err := parseSpec(*req.Spec, now.Location())
	if err != nil {
		return err
	}
	if t.Prompt == nil {
		return errorf(ErrInvalid, "timer wake requires a prompt")
	}
	if spec.oneShot() {
		if req.Times != nil {
			return errorf(ErrInvalid, "times only applies to recurring specs (every/daily); %s fires once", spec.kind)
		}
		t.RemainingDone = new(int64(1))
	}
	next, err := spec.first(now)
	if err != nil {
		return err
	}
	t.NextFireAtMS, t.Spec = &next, &spec.text
	return nil
}

func parseEvents(text string) (string, error) {
	var done, ask bool
	for part := range strings.SplitSeq(text, ",") {
		switch event := strings.ToLower(strings.TrimSpace(part)); event {
		case Done:
			done = true
		case "ask":
			ask = true
		case "":
		default:
			return "", errorf(ErrInvalid, "unknown on_events value %q (expected a comma list of: done,ask)", event)
		}
	}
	switch {
	case done && ask:
		return defaultEvents, nil
	case done:
		return Done, nil
	case ask:
		return "ask", nil
	default:
		return "", errorf(ErrInvalid, "on_events must not be empty (expected a comma list of: done,ask)")
	}
}

func selfWakeError() error {
	return errorf(ErrInvalid, "source_session_id and target_session_id must differ（唤醒自己会立刻再触发一轮，不做防环）")
}

func (s *Service) requireSession(ctx context.Context, id, field string) (string, error) {
	id = strings.TrimSpace(id)
	if id == "" {
		return "", errorf(ErrInvalid, "%s is required", field)
	}
	canonical, err := s.ports.ResolveSession(ctx, id)
	return canonical, sessionError(err, field, id)
}

func (s *Service) materialize(ctx context.Context, id, field string) error {
	return sessionError(s.ports.EnsureDurable(ctx, id), field, id)
}

func sessionError(err error, field, id string) error {
	switch {
	case errors.Is(err, ErrArchived):
		return errorf(ErrNotFound, "%s '%s' is archived", field, id)
	case errors.Is(err, ErrNotFound):
		return errorf(ErrNotFound, "%s '%s' not found", field, id)
	default:
		return err
	}
}

func (s *Service) register(ctx context.Context, t Trigger, times *int64, revision uint64) (Registered, error) {
	for ctx.Err() == nil {
		if err := s.mutations.lock(ctx); err != nil {
			return Registered{}, err
		}
		current := s.archive.Load()
		if current == revision {
			saved, created, err := s.store.register(ctx, t, times)
			if err == nil {
				s.writesMu.Lock()
				delete(s.stalled, saved.ID)
				if created || times != nil || t.Prompt != nil {
					s.activated[saved.ID] = s.sequence.Add(1)
					if f := s.inFlight[saved.ID]; f != nil {
						f.replaced = true
					}
				}
				s.writesMu.Unlock()
			}
			s.mutations.unlock()
			if err != nil {
				s.log.Warn("wake: failed to persist trigger", "error", err)
				return Registered{}, errorf(ErrUnavailable, "wake unavailable: failed to persist trigger")
			}
			action := "wake: refreshed trigger"
			if created {
				action = "wake: created trigger"
			}
			s.log.Info(action, "id", saved.ID, "kind", saved.Kind, "target_session_id", saved.TargetSessionID)
			s.notify()
			return Registered{Trigger: saved, Created: created}, nil
		}
		// An archive callback crossed validation/materialization. Recheck the
		// live endpoints outside the lock before committing against this epoch.
		s.mutations.unlock()
		revision = current
		if _, err := s.requireSession(ctx, t.TargetSessionID, "target_session_id"); err != nil {
			return Registered{}, err
		}
		if t.SourceSessionID != nil {
			if _, err := s.requireSession(ctx, *t.SourceSessionID, "source_session_id"); err != nil {
				return Registered{}, err
			}
		}
	}
	return Registered{}, ctx.Err()
}

func (s *Service) List(ctx context.Context, includeFinished bool) []Trigger {
	rows, err := s.store.list(ctx, includeFinished)
	if err != nil {
		return nil
	}
	return rows
}

func (s *Service) Cancel(ctx context.Context, id int64) (bool, error) {
	if err := s.mutations.lock(ctx); err != nil {
		return false, err
	}
	canceled, err := s.store.cancel(ctx, id)
	if canceled {
		s.forget(id)
	}
	s.mutations.unlock()
	switch {
	case errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded):
		return false, err
	case errors.Is(err, sql.ErrNoRows):
		return false, errorf(ErrNotFound, "wake trigger not found: %d", id)
	case err != nil:
		s.counters.writeLost.Add(1)
		s.log.Warn("wake: cancel failed", "id", id, "error", err)
		return false, errorf(ErrUnavailable, "wake unavailable: wing.db write lost: cancel of wake #%d", id)
	}
	if canceled {
		s.log.Info("wake: canceled trigger", "id", id)
		s.notify()
	}
	return canceled, nil
}

// CancelForSession is called after an explicit or automatic archive commits.
// It returns the number of committed cancellations and logs storage failures.
func (s *Service) CancelForSession(ctx context.Context, canonicalID string) int64 {
	if err := s.normalizeAliases(ctx); err != nil && ctx.Err() == nil {
		s.log.Warn("wake: could not canonicalize archived triggers", "session_id", canonicalID, "error", err)
	}
	if err := s.mutations.lock(ctx); err != nil {
		s.log.Warn("wake: archive cancellation did not enter SQLite", "session_id", canonicalID, "error", err)
		return 0
	}
	s.archive.Add(1)
	canceled, err := s.store.cancelForSession(ctx, canonicalID)
	s.forget(canceled...)
	s.mutations.unlock()
	if err != nil {
		s.counters.writeLost.Add(1)
		s.log.Warn("wake: failed to cancel triggers for archived session", "session_id", canonicalID, "error", err)
	}
	if len(canceled) > 0 {
		s.log.Info("wake: canceled triggers for archived session", "session_id", canonicalID, "count", len(canceled))
		s.notify()
	}
	return int64(len(canceled))
}

// mutationGate keeps admission cancellable while another DB mutation is in progress.
type mutationGate chan struct{}

func (g mutationGate) lock(ctx context.Context) error {
	select {
	case g <- struct{}{}:
		if err := ctx.Err(); err != nil {
			g.unlock()
			return err
		}
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (g mutationGate) unlock() { <-g }

func (s *Service) forget(ids ...int64) {
	s.writesMu.Lock()
	defer s.writesMu.Unlock()
	for _, id := range ids {
		delete(s.stalled, id)
		delete(s.activated, id)
	}
}
