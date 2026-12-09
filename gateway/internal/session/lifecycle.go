package session

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

// ReleaseResult describes a request to remove only the loaded owner.
type ReleaseResult struct {
	Released bool   `json:"released"`
	Detail   string `json:"detail"`
}

// ArchiveResult describes the actual state after an archive or restore request.
type ArchiveResult struct {
	Archived bool   `json:"archived"`
	Changed  bool   `json:"changed"`
	Detail   string `json:"detail"`
}

type archiveBackend interface {
	Backend
	fileArchive
	Archive(string, time.Time) error
	Unarchive(string) error
	ListArchived() ([]storage.ArchiveEntry, error)
	RequiresRecovery(string) (bool, error)
}

func (s *Service) Release(ctx context.Context, id string) (ReleaseResult, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	key, _, err := s.resolveLocked(id)
	if err != nil {
		return ReleaseResult{}, err
	}
	if owner := s.loaded[key]; owner != nil {
		if err := s.evictLocked(ctx, key, owner, "released", time.Time{}); err != nil {
			return ReleaseResult{}, err
		}
		return ReleaseResult{true, "released"}, nil
	}
	return ReleaseResult{false, "not loaded"}, nil
}

func (s *Service) evictLocked(ctx context.Context, id string, owner *Session, action string, inactiveBefore time.Time) error {
	err := change(ctx, owner, func(st *state) error {
		if !inactiveBefore.IsZero() && !st.lastActive.Before(inactiveBefore) {
			return ErrBusy
		}
		if reason := st.blocker(); reason != "" {
			return fmt.Errorf("%w: session cannot be %s: %s", ErrBusy, action, reason)
		}
		st.close()
		return nil
	})
	if err != nil && !errors.Is(err, ErrClosed) {
		return err
	}
	// Once the owner accepted close, wait for its final metadata flush and seal
	// before permitting an operation on the canonical storage key.
	<-owner.done
	delete(s.loaded, id)
	s.notifyChange(id)
	return nil
}

func (st *state) blocker() string {
	switch {
	case len(st.questions) > 0:
		return "status=waiting"
	case st.active != nil || st.replacing:
		return "status=working"
	case st.compact != nil:
		return "compacting"
	case len(st.inbox.queued) > 0:
		return "pending input"
	case !st.managed.store.Durable():
		return fmt.Sprintf("non-durable store '%s'", st.managed.store.Name())
	case len(st.watchers) > 0:
		return "subscribed"
	}
	return ""
}

func (s *Service) Archive(ctx context.Context, id string, archived bool) (ArchiveResult, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if archived {
		return s.archiveLocked(ctx, id, false)
	}
	return s.restoreLocked(id)
}

func (s *Service) archiveLocked(ctx context.Context, id string, automatic bool) (ArchiveResult, error) {
	key, store, err := s.resolveLocked(id)
	if errors.Is(err, ErrArchived) {
		return ArchiveResult{true, false, "already archived"}, nil
	}
	if err != nil {
		return ArchiveResult{}, err
	}
	if !store.Durable() {
		return ArchiveResult{}, fmt.Errorf("%w: store '%s' does not support archiving", ErrBusy, store.Name())
	}
	backend, ok := store.(archiveBackend)
	if !ok {
		return ArchiveResult{}, ErrUnsupported
	}
	listed, err := backend.IsListedSession(key)
	if err != nil {
		return ArchiveResult{}, err
	}
	if !listed {
		return ArchiveResult{false, false, "nothing to archive"}, nil
	}
	other, err := backend.ResolveArchivedID(key)
	if err != nil {
		return ArchiveResult{}, err
	}
	if other != "" {
		return ArchiveResult{}, fmt.Errorf("%w: session '%s' exists in both live and archive dirs", ErrBusy, key)
	}
	if pending, err := backend.RequiresRecovery(key); err != nil || pending {
		return ArchiveResult{}, fmt.Errorf("%w: %w", ErrBusy, errors.Join(storage.ErrRecoveryRequired, err))
	}
	if owner := s.loaded[key]; owner != nil {
		if automatic {
			return ArchiveResult{false, false, "loaded"}, nil
		}
		if err := s.evictLocked(ctx, key, owner, "archived", time.Time{}); err != nil {
			return ArchiveResult{}, err
		}
	}
	if err := backend.Archive(key, time.Now()); err != nil {
		return ArchiveResult{}, fmt.Errorf("%w: session '%s' could not be moved to the archive: %w", ErrBusy, key, err)
	}
	s.notifyChange(key)
	if s.options.OnArchive != nil {
		s.options.OnArchive(key)
	}
	if s.options.OnArchiveChanged != nil {
		s.options.OnArchiveChanged()
	}
	return ArchiveResult{true, true, "archived"}, nil
}

func (s *Service) restoreLocked(id string) (ArchiveResult, error) {
	if storage.ValidateSessionID(id) != nil {
		return ArchiveResult{}, notFound(id)
	}
	backend, ok := s.options.File.(archiveBackend)
	if !ok {
		return ArchiveResult{}, ErrUnsupported
	}
	archiveKey, err := backend.ResolveArchivedID(id)
	if err != nil {
		return ArchiveResult{}, err
	}
	live, _, err := s.resolveLocked(id)
	if err != nil && !errors.Is(err, ErrNotFound) && !errors.Is(err, ErrArchived) {
		return ArchiveResult{}, err
	}
	if live != "" {
		if archiveKey != "" {
			return ArchiveResult{}, fmt.Errorf("%w: session %q exists in both live and archive dirs", ErrBusy, id)
		}
		return ArchiveResult{false, false, "not archived"}, nil
	}
	if archiveKey == "" {
		return ArchiveResult{}, notFound(id)
	}
	if err := backend.Unarchive(archiveKey); err != nil {
		return ArchiveResult{}, fmt.Errorf("%w: session '%s' could not be moved back from the archive: %w", ErrBusy, archiveKey, err)
	}
	meta, err := backend.LoadMetadata(archiveKey)
	if err == nil {
		if meta == nil {
			meta = &storage.Metadata{}
		}
		meta.LastInteraction = ptr(stamp(time.Now()))
		err = backend.SaveMetadata(archiveKey, *meta)
	}
	if err != nil {
		slog.Warn("Restored session could not refresh its last interaction", "session_id", archiveKey, "error", err)
	}
	s.notifyChange(archiveKey)
	if s.options.OnArchiveChanged != nil {
		s.options.OnArchiveChanged()
	}
	return ArchiveResult{false, true, "restored"}, nil
}

func (s *Service) ListArchived(_ context.Context) ([]storage.ArchiveEntry, error) {
	if backend, ok := s.options.File.(archiveBackend); ok {
		return backend.ListArchived()
	}
	return []storage.ArchiveEntry{}, nil
}

// EvictIdle applies the reaper's cutoff to the currently loaded sessions.
func (s *Service) EvictIdle(ctx context.Context, ttl time.Duration) []string {
	cutoff := time.Now().Add(-ttl)
	var evicted []string
	for _, owner := range s.owners() {
		if ctx.Err() != nil {
			break
		}
		s.mu.Lock()
		if s.loaded[owner.id] == owner && s.evictLocked(ctx, owner.id, owner, "released", cutoff) == nil {
			evicted = append(evicted, owner.id)
		}
		s.mu.Unlock()
	}
	return evicted
}

// ArchiveIdle moves old cold sessions after checking their current metadata.
func (s *Service) ArchiveIdle(ctx context.Context, idle time.Duration) ([]string, error) {
	if idle <= 0 {
		return nil, nil
	}
	summaries, err := s.options.File.ListSummaries()
	if err != nil {
		return nil, err
	}
	cutoff := time.Now().Add(-idle)
	var archived []string
	for _, summary := range summaries {
		if ctx.Err() != nil {
			return archived, ctx.Err()
		}
		if !archiveEligible(summary.ID, summary.Metadata, cutoff) {
			continue
		}
		s.mu.Lock()
		if s.loaded[summary.ID] == nil {
			meta, err := s.options.File.LoadMetadata(summary.ID)
			if err == nil && archiveEligible(summary.ID, value(meta), cutoff) {
				result, err := s.archiveLocked(ctx, summary.ID, true)
				if result.Changed {
					archived = append(archived, summary.ID)
				}
				if err != nil && !errors.Is(err, ErrNotFound) {
					slog.Warn("Could not auto-archive session", "session_id", summary.ID, "error", err)
				}
			}
		}
		s.mu.Unlock()
	}
	return archived, nil
}

func (s *Service) notifyChange(id string) {
	if s.options.OnChange != nil {
		s.options.OnChange(id)
	}
}
