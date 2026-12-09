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

	archiveMu sync.Mutex
	mu        sync.Mutex
	loaded    map[string]*Session
	loading   map[string]chan struct{}
	closing   bool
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
	return &Service{root: ctx, options: opts, memory: storage.NewMemory(), loaded: make(map[string]*Session), loading: make(map[string]chan struct{})}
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
	s.mu.Lock()
	owner, adopted, err := s.createLocked(ctx, req, tags)
	s.mu.Unlock()
	if err != nil {
		return Snapshot{}, err
	}
	if adopted {
		if req.ParentSessionID != nil {
			s.options.Logger.WarnContext(ctx, fmt.Sprintf("Session %s: create-or-adopt ignores parent session id %q (lineage is written once, at creation)", owner.id, *req.ParentSessionID), "session_id", owner.id)
		}
		return owner.updateBinding(ctx, req.Override.resume(), tags)
	}
	return owner.Snapshot(ctx)
}

func (s *Service) createLocked(ctx context.Context, req CreateOptions, tags []string) (*Session, bool, error) {
	if s.closing {
		return nil, false, ErrClosed
	}
	if req.ID != nil {
		owner, err := s.ensureLocked(ctx, *req.ID)
		if !errors.Is(err, ErrNotFound) {
			return owner, true, err
		}
	}
	store := s.options.File
	if req.Backend != nil {
		switch *req.Backend {
		case "memory":
			store = s.memory
		case "file":
		default:
			return nil, false, invalidf("Unknown storage backend '%s'. Available: ['file', 'memory']", *req.Backend)
		}
	}
	config, err := s.config()
	if err != nil {
		return nil, false, err
	}
	meta := storage.Metadata{Workspace: copyPtr(req.Workspace), ParentSessionID: copyPtr(req.ParentSessionID)}
	if _, _, err := applyTags(&meta, tags, nil, time.Now()); err != nil {
		return nil, false, err
	}
	cfg, err := s.initialBinding(config, &meta, req.Template, req.Override, false)
	if err != nil {
		return nil, false, err
	}
	id := generatedID()
	if req.ID != nil {
		id, err = store.ClaimID(*req.ID)
		if errors.Is(err, syscall.ELOOP) {
			id, err = *req.ID, nil
			s.options.Logger.WarnContext(ctx, "Could not claim session directory", "session_id", id, "error", syscall.ELOOP)
		}
		if err != nil {
			return nil, false, err
		}
		if owner := s.loaded[id]; owner != nil {
			return owner, true, nil
		}
	}
	log, err := store.OpenLog(id)
	// An unusable path can still have an in-memory draft. Its first write
	// retries opening storage and reports any continuing path failure.
	if err != nil && !errors.Is(err, syscall.ELOOP) {
		return nil, false, err
	}
	return s.install(id, store, log, meta, cfg, conversation.NewChain(nil), false, req.ID == nil), false, nil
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

func (s *Service) install(id string, store Backend, log storage.MessageLog, meta storage.Metadata, cfg binding, chain *conversation.Chain, materialized, generated bool) *Session {
	entry := &managedSession{s, store, log, id, meta, materialized, generated, cfg}
	owner := startOwner(s.root, id, nil, chain, s.options.Run, entry)
	s.loaded[id] = owner
	return owner
}

// resolveLocked returns an existing live key and backend without hydration.
func (s *Service) resolveLocked(id string) (string, Backend, error) {
	if storage.ValidateSessionID(id) != nil {
		return "", nil, notFound(id)
	}
	if owner := s.loaded[id]; owner != nil {
		return id, owner.managed.store, nil
	}
	for _, store := range []Backend{s.options.File, s.memory} {
		key, err := store.ResolveID(id)
		if errors.Is(err, syscall.ELOOP) {
			continue
		}
		if err != nil {
			return "", nil, err
		}
		if key == "" {
			continue
		}
		if owner := s.loaded[key]; owner != nil {
			s.logAlias(id, key)
			return key, owner.managed.store, nil
		}
		exists, err := store.Exists(key)
		if err != nil {
			return "", nil, err
		}
		if exists {
			s.logAlias(id, key)
			return key, store, nil
		}
	}
	return "", nil, s.missing(id)
}

func (s *Service) missing(id string) error {
	if archive, ok := s.options.File.(fileArchive); ok {
		key, err := archive.ResolveArchivedID(id)
		if errors.Is(err, syscall.ELOOP) {
			return notFound(id)
		}
		if err != nil {
			return err
		}
		if key != "" {
			return fmt.Errorf("Session %q is archived: %w", key, ErrArchived)
		}
	}
	return notFound(id)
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

func (s *Service) ensureLocked(ctx context.Context, id string) (*Session, error) {
	for {
		if s.closing {
			return nil, ErrClosed
		}
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		key, store, err := s.resolveLocked(id)
		if err != nil {
			return nil, err
		}
		if owner := s.loaded[key]; owner != nil {
			return owner, nil
		}
		if pending := s.loading[key]; pending != nil {
			if err := s.waitForLoadLocked(ctx, pending); err != nil {
				return nil, err
			}
			continue
		}
		return s.loadLocked(key, store)
	}
}

// The reservation remains visible while the potentially large raw log and
// workspace resources are read. A different canonical key can load in parallel.
func (s *Service) loadLocked(id string, store Backend) (*Session, error) {
	pending := make(chan struct{})
	s.loading[id] = pending
	s.mu.Unlock()
	log, meta, cfg, chain, err := s.readSession(id, store)
	s.mu.Lock()
	delete(s.loading, id)
	close(pending)
	if err != nil {
		return nil, err
	}
	if s.closing {
		log.Seal()
		return nil, ErrClosed
	}
	owner := s.install(id, store, log, meta, cfg, chain, true, false)
	s.notifyChange(id)
	return owner, nil
}

func (s *Service) waitForLoadLocked(ctx context.Context, pending <-chan struct{}) error {
	s.mu.Unlock()
	defer s.mu.Lock()
	select {
	case <-pending:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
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
	if ref, ok := recordedModel(config, *meta); ok && ref.ID != "" &&
		(ref.ID != value(meta.ModelID) || ref.Name != value(meta.ModelName) || ref.ProviderName != value(meta.ProviderName)) {
		meta.ModelID, meta.ModelName, meta.ProviderName = ptr(ref.ID), ptr(ref.Name), ptr(ref.ProviderName)
		if err := store.SaveMetadata(id, *meta); err != nil {
			s.options.Logger.Warn("Could not align persisted model record", "session_id", id, "error", err)
		}
	}
	return log, *meta, cfg, chain, nil
}

func (s *Service) ensure(ctx context.Context, id string) (*Session, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.ensureLocked(ctx, id)
}

// resolveMutationLocked waits for a read already reserved for this key before
// applying a store-level mutation. An inactive tag edit and a cold hydration
// cannot race a stale metadata snapshot into the live registry.
func (s *Service) resolveMutationLocked(ctx context.Context, id string) (string, Backend, error) {
	for {
		key, store, err := s.resolveLocked(id)
		if err != nil {
			return "", nil, err
		}
		if pending := s.loading[key]; pending != nil {
			if err := s.waitForLoadLocked(ctx, pending); err != nil {
				return "", nil, err
			}
			continue
		}
		return key, store, nil
	}
}

func (s *Service) hot(id string) (*Session, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	key, _, err := s.resolveLocked(id)
	if err != nil {
		return nil, err
	}
	if owner := s.loaded[key]; owner != nil {
		return owner, nil
	}
	return nil, notFound(id)
}

func (s *Service) Resume(ctx context.Context, id string, override Override) (Snapshot, error) {
	owner, err := s.ensure(ctx, id)
	if err != nil {
		return Snapshot{}, err
	}
	return owner.updateBinding(ctx, override.resume(), nil)
}

func (s *Service) Get(ctx context.Context, id string) (Snapshot, error) {
	owner, err := s.hot(id)
	if err != nil {
		return Snapshot{}, err
	}
	return owner.Snapshot(ctx)
}

func (s *Service) ResolveSession(_ context.Context, id string) (string, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	key, _, err := s.resolveLocked(id)
	return key, err
}

func (s *Service) Post(ctx context.Context, id string, input Input) error {
	if err := validateInput(input); err != nil {
		return err
	}
	s.mu.Lock()
	owner, err := s.ensureLocked(ctx, id)
	if err != nil {
		s.mu.Unlock()
		return err
	}
	return s.withWriteOwnerLocked(ctx, owner, func(owner *Session) error { return owner.Post(ctx, input) })
}

// withWriteOwnerLocked consumes the caller's registry lock. Unclaimed drafts
// retain it through the first write so an explicit spelling cannot take the
// filesystem key between the alias check and metadata materialization.
func (s *Service) withWriteOwnerLocked(ctx context.Context, owner *Session, apply func(*Session) error) error {
	if owner.managed.generated && owner.managed.store.Durable() {
		canonical, err := owner.managed.store.ResolveID(owner.id)
		if err != nil && !errors.Is(err, syscall.ELOOP) {
			s.mu.Unlock()
			return err
		}
		if canonical == "" {
			defer s.mu.Unlock()
			return apply(owner)
		}
		if canonical != owner.id {
			owner, err = s.convergeDraftLocked(ctx, owner, canonical)
			if err != nil {
				s.mu.Unlock()
				return err
			}
		}
	}
	s.mu.Unlock()
	return apply(owner)
}

// A generated draft and an explicit spelling can coexist before either writes.
// Once both paths resolve to one directory, move the draft's subscribers to
// the registered canonical owner before admitting the first write.
func (s *Service) convergeDraftLocked(ctx context.Context, draft *Session, canonical string) (*Session, error) {
	owner, err := s.ensureLocked(ctx, canonical)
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
	delete(s.loaded, draft.id)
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
	if owner, err := s.hot(id); err == nil {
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
	s.mu.Lock()
	key, _, err := s.resolveMutationLocked(ctx, id)
	owner := s.loaded[key]
	if err != nil || owner == nil {
		s.mu.Unlock()
		return err
	}
	return s.withWriteOwnerLocked(ctx, owner, func(owner *Session) error {
		return change(ctx, owner, func(st *state) error {
			if st.closing {
				return ErrClosed
			}
			return st.materialize(false)
		})
	})
}

func (s *Service) SessionWillRunAgain(ctx context.Context, id string) (bool, error) {
	owner, err := s.hot(id)
	if errors.Is(err, ErrNotFound) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	return invoke(ctx, owner, func(st *state) (bool, error) { return st.willRunAgain(), nil })
}

func (s *Service) Interrupt(ctx context.Context, id string) error {
	owner, err := s.hot(id)
	if err != nil {
		return err
	}
	return owner.Interrupt(ctx)
}

func (s *Service) Close(ctx context.Context) error {
	s.mu.Lock()
	s.closing = true
	owners := slices.Collect(maps.Values(s.loaded))
	loads := slices.Collect(maps.Values(s.loading))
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
	for _, pending := range loads {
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
