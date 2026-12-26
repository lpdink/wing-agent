package session

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"maps"
	"slices"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

var (
	ErrNotFound     = errors.New("session not found")
	ErrArchived     = storage.ErrArchived
	ErrInvalidInput = errors.New("invalid session input")
	ErrBusy         = errors.New("session is busy")
	ErrUnsupported  = errors.New("session operation unsupported")
)

// Backend is the existing file or memory store, with operations scoped by ID.
type Backend interface {
	Name() string
	Durable() bool
	ResolveID(string) (string, error)
	ClaimID(string) (string, error)
	Exists(string) (bool, error)
	OpenLog(string) (storage.MessageLog, error)
	LoadMetadata(string) (*storage.Metadata, error)
	SaveMetadata(string, storage.Metadata) error
	ListSummaries() ([]storage.Summary, error)
	IsListedSession(string) (bool, error)
	WriteMedia(string, string, []byte) error
	ReadMedia(string, string) ([]byte, error)
	MediaExists(string, string) (bool, error)
	MediaPath(string, string) (string, error)
	WriteFile(string, string, []byte) (storage.FileRef, error)
}

// Options supplies process-scoped dependencies. Callbacks run at the owner’s
// commit point and must enqueue their work without reentering the service.
type Options struct {
	File                Backend
	Logger              *slog.Logger
	Config              func() *settings.Config
	Tools               *tools.Registry
	Run                 RunTurn
	ExpandInput         func(string) (string, error)
	OnEvent             func(Event)
	OnMaterialize       func(string, storage.Metadata)
	OnChange            func(string)
	OnArchive           func(string)
	OnArchiveChanged    func()
	Summarize           Summarize
	OnCompact           func(CompactRequest, Summary)
	OnCompactionOutcome func(mode, outcome string)
	OnWorkerStall       func(string)
	OnEvict             func(id, reason string)
	OnEventFanout       func(eventType string, elapsed time.Duration)
	InterruptWait       time.Duration
}

// Service owns the registry of loaded sessions and its memory backend.
type Service struct {
	root    context.Context
	options Options
	memory  *storage.MemoryStore

	mu              sync.Mutex
	loaded          map[string]*Session
	reservations    map[string]chan struct{}
	admissionClosed chan struct{}
	closing         bool
}

// CreateOptions carries the initial session options and explicit overrides.
// A nil ID is a generated draft, while a supplied ID is create-or-adopt.
type CreateOptions struct {
	ID              *string  `json:"session_id"`
	ParentSessionID *string  `json:"parent_session_id"`
	Template        *string  `json:"template_name"`
	Workspace       *string  `json:"workspace"`
	Backend         *string  `json:"backend"`
	Tags            []string `json:"tags"`
	Override        Override `json:"agent"`
}

type fileArchive interface {
	ResolveArchivedID(string) (string, error)
}

type managedSession struct {
	service      *Service
	store        Backend
	log          storage.MessageLog
	id           string
	metadata     storage.Metadata
	materialized bool
	generated    bool
	binding      binding
}

func NewService(ctx context.Context, opts Options) *Service {
	if opts.Logger == nil {
		opts.Logger = slog.Default()
	}
	if opts.Tools == nil {
		opts.Tools = tools.NewRegistry()
	}
	return &Service{root: ctx, options: opts, memory: storage.NewMemory(), loaded: make(map[string]*Session), reservations: make(map[string]chan struct{}), admissionClosed: make(chan struct{})}
}

func (s *Service) Create(ctx context.Context, req CreateOptions) (Snapshot, error) {
	if req.ID != nil {
		if err := validateID(*req.ID, "session id"); err != nil {
			return Snapshot{}, err
		}
	}
	if req.ParentSessionID != nil {
		if err := validateID(*req.ParentSessionID, "parent session id"); err != nil {
			return Snapshot{}, err
		}
		if req.ID != nil && *req.ID == *req.ParentSessionID {
			return Snapshot{}, invalidf("parent session id must differ from session id (self-reference: %q)", *req.ID)
		}
	}
	tags, err := normalizeTags(req.Tags)
	if err != nil {
		return Snapshot{}, err
	}
	id := value(req.ID)
	if req.ID == nil {
		id = generatedID()
	}
	for {
		reservation, err := s.reserveSession(ctx, id)
		if err != nil {
			return Snapshot{}, err
		}
		owner, adopted, retry, err := s.createReserved(ctx, req, tags, id, reservation)
		if err != nil {
			reservation.release()
			return Snapshot{}, err
		}
		if retry != "" {
			reservation.release()
			id = retry
			continue
		}
		defer reservation.release()
		if adopted {
			if req.ParentSessionID != nil {
				s.options.Logger.WarnContext(ctx, fmt.Sprintf("Session %s: create-or-adopt ignores parent session id %q (lineage is written once, at creation)", owner.id, *req.ParentSessionID), "session_id", owner.id)
			}
			return owner.updateBinding(ctx, req.Override.resume(), tags)
		}
		return owner.Snapshot(ctx)
	}
}

// createReserved returns the canonical spelling for a fresh reservation if the
// atomic filesystem claim resolved a previously unknown alias.
func (s *Service) createReserved(ctx context.Context, req CreateOptions, tags []string, requested string, reservation *sessionReservation) (*Session, bool, string, error) {
	id := reservation.target.id
	if req.ID != nil {
		owner, err := reservation.ensure(reservation.target)
		if !errors.Is(err, ErrNotFound) {
			return owner, true, "", err
		}
	} else {
		err := reservation.target.err
		if err == nil || errors.Is(err, ErrArchived) {
			return nil, false, generatedID(), nil
		}
		if !errors.Is(err, ErrNotFound) {
			return nil, false, "", err
		}
		if id != requested {
			return nil, false, generatedID(), nil
		}
	}
	store := s.options.File
	if req.Backend != nil {
		switch *req.Backend {
		case "memory":
			store = s.memory
		case "file":
		default:
			return nil, false, "", invalidf("Unknown storage backend '%s'. Available: ['file', 'memory']", *req.Backend)
		}
	}
	config, err := s.config()
	if err != nil {
		return nil, false, "", err
	}
	meta := storage.Metadata{Workspace: copyPtr(req.Workspace), ParentSessionID: copyPtr(req.ParentSessionID)}
	if _, _, err := applyTags(&meta, tags, nil, time.Now()); err != nil {
		return nil, false, "", err
	}
	cfg, err := s.initialBinding(config, &meta, req.Template, req.Override, false)
	if err != nil {
		return nil, false, "", err
	}
	if req.ID != nil {
		canonical, err := s.claimDraft(ctx, store, id)
		if err != nil {
			return nil, false, "", err
		}
		if reservationKey(canonical) != reservation.key {
			return nil, false, canonical, nil
		}
		id = canonical
		if owner := s.owner(id); owner != nil {
			return owner, true, "", nil
		}
	}
	log, err := store.OpenLog(id)
	// Let an unusable draft path report its filesystem error on the first write.
	if err != nil && !errors.Is(err, syscall.ELOOP) {
		return nil, false, "", err
	}
	owner, err := reservation.publish(id, store, log, meta, cfg, conversation.NewChain(nil), false, req.ID == nil)
	if err != nil && log != nil {
		log.Seal()
	}
	return owner, false, "", err
}

func (s *Service) claimDraft(ctx context.Context, store Backend, id string) (string, error) {
	key, err := store.ClaimID(id)
	if errors.Is(err, syscall.ELOOP) {
		s.options.Logger.WarnContext(ctx, "Could not claim session directory", "session_id", id, "error", err)
		return id, nil
	}
	return key, err
}

func (s *Service) config() (*settings.Config, error) {
	if s.options.Config != nil {
		if cfg := s.options.Config(); cfg != nil {
			return cfg, nil
		}
	}
	return nil, errors.New("session configuration is unavailable")
}

func generatedID() string {
	return time.Now().Local().Format("20060102-150405-") + messageID()[:8]
}

// resolve returns an existing live key and backend without hydration.
func (s *Service) resolve(id string) (string, Backend, error) {
	target := s.lookupSession(id, "")
	if target.err != nil {
		return "", nil, target.err
	}
	return target.id, target.store, nil
}

// lookupSession identifies the live or archived directory. A mutation can
// use its result only if the resolved identity matches the reservation.
func (s *Service) lookupSession(id, heldKey string) sessionLookup {
	if storage.ValidateSessionID(id) != nil {
		return sessionLookup{err: notFound(id)}
	}
	matches := func(key string) bool { return heldKey == "" || reservationKey(key) == heldKey }
	if owner := s.owner(id); owner != nil {
		if !matches(id) {
			return sessionLookup{id: id, err: errSessionKeyChanged}
		}
		return sessionLookup{id: id, store: owner.managed.store}
	}
	claimed := id
	for _, store := range []Backend{s.options.File, s.memory} {
		key, err := store.ResolveID(id)
		if errors.Is(err, syscall.ELOOP) {
			continue
		}
		if err != nil {
			return sessionLookup{err: err}
		}
		if key == "" {
			continue
		}
		claimed = key
		if owner := s.owner(key); owner != nil {
			if !matches(key) {
				return sessionLookup{id: key, err: errSessionKeyChanged}
			}
			s.logAlias(id, key)
			return sessionLookup{id: key, store: owner.managed.store}
		}
		exists, err := store.Exists(key)
		if err != nil {
			return sessionLookup{err: err}
		}
		if exists {
			if !matches(key) {
				return sessionLookup{id: key, err: errSessionKeyChanged}
			}
			s.logAlias(id, key)
			return sessionLookup{id: key, store: store}
		}
	}
	if archive, ok := s.options.File.(fileArchive); ok {
		key, err := archive.ResolveArchivedID(id)
		if err != nil && !errors.Is(err, syscall.ELOOP) {
			return sessionLookup{err: err}
		}
		if key != "" {
			if !matches(key) {
				return sessionLookup{id: key, err: errSessionKeyChanged}
			}
			return sessionLookup{id: key, err: fmt.Errorf("Session %q is archived: %w", key, ErrArchived)}
		}
	}
	if !matches(claimed) {
		return sessionLookup{id: claimed, err: errSessionKeyChanged}
	}
	return sessionLookup{id: claimed, err: notFound(id)}
}

func notFound(id string) error { return fmt.Errorf("%w: %q", ErrNotFound, id) }

type serviceError struct {
	kind   error
	detail string
}

func (e serviceError) Error() string { return e.detail }
func (e serviceError) Unwrap() error { return e.kind }

func invalidf(format string, args ...any) error {
	return serviceError{ErrInvalidInput, fmt.Sprintf(format, args...)}
}

func busyf(format string, args ...any) error {
	return serviceError{ErrBusy, fmt.Sprintf(format, args...)}
}

func validateID(id, field string) error {
	if storage.ValidateSessionID(id) != nil {
		return invalidf("invalid %s: %q (expect non-empty UTF-8 encodable id, ≤ 128 bytes, no path separator / '..' / control char / leading '.')", field, id)
	}
	return nil
}

func (s *Service) logAlias(requested, canonical string) {
	if requested != canonical {
		s.options.Logger.Warn(fmt.Sprintf("session id %q resolves to existing session %q on this filesystem (case / Unicode-normalization insensitive); using the on-disk id", requested, canonical))
	}
}

// ensure hydrates the resolved target while its reservation is held.
func (r *sessionReservation) ensure(target sessionLookup) (*Session, error) {
	if target.err != nil {
		return nil, target.err
	}
	if reservationKey(target.id) != r.key {
		return nil, errSessionKeyChanged
	}
	s := r.service
	if owner := s.owner(target.id); owner != nil {
		return owner, nil
	}
	log, meta, cfg, chain, err := s.readSession(target.id, target.store)
	if err != nil {
		return nil, err
	}
	owner, err := r.publish(target.id, target.store, log, meta, cfg, chain, true, false)
	if err != nil {
		log.Seal()
		return nil, err
	}
	s.notifyChange(target.id)
	return owner, nil
}

func (s *Service) readSession(id string, store Backend) (storage.MessageLog, storage.Metadata, binding, *conversation.Chain, error) {
	config, err := s.config()
	if err != nil {
		return nil, storage.Metadata{}, binding{}, nil, err
	}
	meta, err := store.LoadMetadata(id)
	if err != nil {
		return nil, storage.Metadata{}, binding{}, nil, err
	}
	if meta == nil {
		meta = &storage.Metadata{}
	}
	cfg, err := s.initialBinding(config, meta, nil, Override{}, true)
	if err != nil {
		return nil, storage.Metadata{}, binding{}, nil, err
	}
	log, err := store.OpenLog(id)
	if err != nil {
		return nil, storage.Metadata{}, binding{}, nil, err
	}
	chain, err := loadChain(log, s.options.Logger, id)
	if err != nil {
		log.Seal()
		return nil, storage.Metadata{}, binding{}, nil, err
	}
	metadataChanged := reconcileTurnMetadata(meta, chain)
	if ref, ok := recordedModel(config, *meta); ok && ref.ID != "" &&
		(ref.ID != value(meta.ModelID) || ref.Name != value(meta.ModelName) || ref.ProviderName != value(meta.ProviderName)) {
		meta.ModelID, meta.ModelName, meta.ProviderName = ptr(ref.ID), ptr(ref.Name), ptr(ref.ProviderName)
		metadataChanged = true
	}
	if metadataChanged {
		if err := store.SaveMetadata(id, *meta); err != nil {
			s.options.Logger.Warn("Could not align persisted session metadata", "session_id", id, "error", err)
		}
	}
	return log, *meta, cfg, chain, nil
}

func (s *Service) ensure(ctx context.Context, id string) (*Session, error) {
	reservation, err := s.reserveSession(ctx, id)
	if err != nil {
		return nil, err
	}
	defer reservation.release()
	return reservation.ensure(reservation.target)
}

func (s *Service) hot(id string) (*Session, error) {
	if s.isClosing() {
		return nil, ErrClosed
	}
	return s.findLoaded(id)
}

func (s *Service) findLoaded(id string) (*Session, error) {
	key, _, err := s.resolve(id)
	if err != nil {
		return nil, err
	}
	if owner := s.owner(key); owner != nil {
		return owner, nil
	}
	return nil, notFound(id)
}

func (s *Service) Resume(ctx context.Context, id string, override Override) (Snapshot, error) {
	reservation, err := s.reserveSession(ctx, id)
	if err != nil {
		return Snapshot{}, err
	}
	defer reservation.release()
	owner, err := reservation.ensure(reservation.target)
	if err != nil {
		return Snapshot{}, err
	}
	return owner.updateBinding(ctx, override.resume(), nil)
}

func (s *Service) Get(ctx context.Context, id string) (Snapshot, error) {
	owner, err := s.findLoaded(id)
	if err != nil {
		return Snapshot{}, err
	}
	return owner.Snapshot(ctx)
}

func (s *Service) ResolveSession(_ context.Context, id string) (string, error) {
	key, _, err := s.resolve(id)
	return key, err
}

func (s *Service) Post(ctx context.Context, id string, input Input) error {
	if err := validateInput(input); err != nil {
		return err
	}
	reservation, err := s.reserveSession(ctx, id)
	if err != nil {
		return err
	}
	defer reservation.release()
	owner, err := reservation.ensure(reservation.target)
	if err != nil {
		return err
	}
	owner, err = reservation.writableOwner(ctx, owner)
	if err != nil {
		return err
	}
	return owner.Post(ctx, input)
}

// writableOwner resolves a generated draft to its physical owner before a
// first write. The caller holds the requested ID's reservation throughout.
func (r *sessionReservation) writableOwner(ctx context.Context, owner *Session) (*Session, error) {
	if !owner.managed.generated || !owner.managed.store.Durable() {
		return owner, nil
	}
	canonical, err := owner.managed.store.ResolveID(owner.id)
	if err != nil && !errors.Is(err, syscall.ELOOP) {
		return nil, err
	}
	if canonical != "" && canonical != owner.id {
		return r.convergeDraft(ctx, owner, canonical)
	}
	return owner, nil
}

// A generated draft and an explicit spelling can coexist before either writes.
// Once both paths resolve to one directory, move the draft's subscribers to
// the registered canonical owner before admitting the first write.
func (r *sessionReservation) convergeDraft(ctx context.Context, draft *Session, canonical string) (*Session, error) {
	s := r.service
	owner, err := r.ensure(s.lookupSession(canonical, r.key))
	if err != nil {
		return nil, err
	}
	watchers, err := invoke(ctx, draft, func(st *state) (map[string]Send, error) {
		if st.closing {
			return nil, ErrClosed
		}
		if st.managed.materialized || st.willRunAgain() {
			return nil, ErrBusy
		}
		watchers := st.watchers
		st.watchers = nil
		st.close()
		return watchers, nil
	})
	if err != nil {
		return nil, err
	}
	<-draft.done
	s.removeOwner(draft)
	err = change(context.WithoutCancel(ctx), owner, func(st *state) error {
		if st.closing {
			return ErrClosed
		}
		for key, send := range watchers {
			st.aliasWatchers[key] = struct{}{}
			st.watchers[key] = func(events ...Event) bool {
				projected := slices.Clone(events)
				for index := range projected {
					e := &projected[index]
					e.SessionID = draft.id
					if e.wire != nil {
						e.wire = maps.Clone(e.wire)
						e.wire["session_id"], _ = json.Marshal(draft.id)
					}
				}
				return send(projected...)
			}
		}
		return nil
	})
	return owner, err
}

func subscriptionKey(client, id string) string { return client + "\x00" + id }

func (s *Service) Subscribe(ctx context.Context, id, key string, replay bool, send Send) error {
	owner, err := s.ensure(ctx, id)
	if err != nil {
		return err
	}
	return owner.Attach(ctx, subscriptionKey(key, id), func(snapshot Snapshot) bool {
		events := make([]Event, 0, 3)
		if replay {
			events = append(events, Event{Type: "sync_session", SessionID: owner.id, Data: snapshot})
		}
		events = append(events, Event{Type: "session_init", SessionID: owner.id, Data: snapshot},
			Event{Type: "context_stats", SessionID: owner.id, Data: snapshot})
		for i := range events {
			events[i] = stampEvent(events[i])
		}
		return send(events...)
	}, send)
}

func (s *Service) Unsubscribe(ctx context.Context, id, key string) {
	if owner, err := s.findLoaded(id); err == nil {
		_ = owner.Detach(ctx, subscriptionKey(key, id))
	}
}

func (s *Service) owners() []*Session {
	s.mu.Lock()
	defer s.mu.Unlock()
	return slices.Collect(maps.Values(s.loaded))
}

func (s *Service) Disconnect(ctx context.Context, key string) {
	prefix := key + "\x00"
	for _, owner := range s.owners() {
		_ = change(ctx, owner, func(st *state) error {
			for key := range st.watchers {
				if strings.HasPrefix(key, prefix) {
					delete(st.watchers, key)
					delete(st.aliasWatchers, key)
					st.lastActive = time.Now()
				}
			}
			return nil
		})
	}
}

func (s *Service) EnsureDurable(ctx context.Context, id string) error {
	reservation, err := s.reserveSession(ctx, id)
	if err != nil {
		return err
	}
	defer reservation.release()
	if reservation.target.err != nil {
		return reservation.target.err
	}
	owner := s.owner(reservation.target.id)
	if owner == nil {
		return nil
	}
	owner, err = reservation.writableOwner(ctx, owner)
	if err != nil {
		return err
	}
	return change(ctx, owner, func(st *state) error {
		if st.closing {
			return ErrClosed
		}
		return st.materialize(false)
	})
}

func (s *Service) SessionWillRunAgain(ctx context.Context, id string) (bool, error) {
	owner, err := s.findLoaded(id)
	if errors.Is(err, ErrNotFound) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	return invoke(ctx, owner, func(st *state) (bool, error) { return st.willRunAgain(), nil })
}

func (s *Service) Interrupt(ctx context.Context, id string) error {
	reservation, err := s.reserveSession(ctx, id)
	if err != nil {
		return err
	}
	owner, err := reservation.hot()
	if err == nil {
		owner, err = reservation.writableOwner(ctx, owner)
	}
	if err != nil {
		reservation.release()
		return err
	}
	settled, err := owner.beginInterrupt(ctx)
	reservation.release()
	if err != nil {
		return err
	}
	return owner.waitInterrupt(ctx, settled)
}

func (s *Service) Close(ctx context.Context) error {
	s.mu.Lock()
	if !s.closing {
		s.closing = true
		close(s.admissionClosed)
	}
	owners := slices.Collect(maps.Values(s.loaded))
	operations := slices.Collect(maps.Values(s.reservations))
	s.mu.Unlock()
	var results []error
	settled := make(chan error, len(owners))
	for _, owner := range owners {
		go func() { settled <- owner.Close(ctx) }()
	}
	for range owners {
		if err := <-settled; err != nil {
			results = append(results, err)
		}
	}
	for _, pending := range operations {
		select {
		case <-pending:
		case <-ctx.Done():
			return errors.Join(append(results, ctx.Err())...)
		}
	}
	return errors.Join(results...)
}

func (st *state) willRunAgain() bool { return st.active != nil || len(st.inbox.queued) > 0 }

func (st *state) materialize(touch bool, content ...string) error {
	m := st.managed
	if m.materialized && !touch {
		return nil
	}
	if err := m.openLog(); err != nil {
		return err
	}
	meta := m.metadata
	if touch {
		if meta.SessionName == nil && len(content) != 0 && content[0] != "" {
			title := []rune(content[0])
			meta.SessionName = ptr(string(title[:min(100, len(title))]))
		}
		meta.LastInteraction = ptr(stamp(time.Now()))
	}
	if err := m.store.SaveMetadata(m.id, meta); err != nil {
		return err
	}
	fresh := !m.materialized
	m.metadata, m.materialized = meta, true
	if fresh && m.service.options.OnMaterialize != nil {
		m.service.options.OnMaterialize(m.id, cloneMetadata(meta))
	}
	st.changed()
	return nil
}

func (st *state) changed() {
	if st.managed != nil && st.managed.materialized {
		st.managed.service.notifyChange(st.managed.id)
	}
}

func (st *state) saveMetadata(meta storage.Metadata) error {
	m := st.managed
	if m.materialized {
		if err := m.store.SaveMetadata(m.id, meta); err != nil {
			return err
		}
	}
	m.metadata = meta
	return nil
}

func (st *state) flush() {
	if m := st.managed; m != nil && m.materialized && st.usageDirty {
		st.lastUsageFlush = time.Now()
		if err := m.store.SaveMetadata(m.id, m.metadata); err != nil {
			m.service.options.Logger.Warn("Could not flush session metadata", "session_id", m.id, "error", err)
		} else {
			st.usageDirty = false
		}
	}
}

func (m *managedSession) openLog() error {
	if m.log != nil {
		return nil
	}
	log, err := m.store.OpenLog(m.id)
	if err != nil {
		return err
	}
	m.log = log
	return nil
}
