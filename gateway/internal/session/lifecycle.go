package session

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

// ReleaseResult describes a request to remove only the loaded owner.
type ReleaseResult struct {
	Released bool   `json:"released"`
	Detail   string `json:"detail"`
}

// ArchiveResult describes the actual state after an archive or restore request.
type ArchiveResult struct {
	Archived  bool   `json:"archived"`
	Changed   bool   `json:"changed"`
	Detail    string `json:"detail"`
	changedID string
	evicted   bool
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
	reservation, err := s.reserveSession(ctx, id)
	if err != nil {
		return ReleaseResult{}, err
	}
	defer reservation.release()
	key, err := reservation.target.id, reservation.target.err
	owner := s.owner(key)
	if err == nil && owner != nil {
		err = s.evict(ctx, owner, "released", time.Time{})
	}
	if err != nil {
		return ReleaseResult{}, err
	}
	if owner == nil {
		return ReleaseResult{false, "not loaded"}, nil
	}
	s.notifyEvict(key, "released")
	s.notifyChange(key)
	return ReleaseResult{true, "released"}, nil
}

func (s *Service) evict(ctx context.Context, owner *Session, action string, inactiveBefore time.Time) error {
	err := change(ctx, owner, func(st *state) error {
		if !inactiveBefore.IsZero() && !st.lastActive.Before(inactiveBefore) {
			return ErrBusy
		}
		if reason := st.blocker(); reason != "" {
			return busyf("session cannot be %s: %s", action, reason)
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
	s.removeOwner(owner)
	return nil
}

func (st *state) blocker() string {
	switch {
	case len(st.asides) > 0 || st.dream.flight != nil && st.dream.flight.requestID != "":
		return "aside in flight"
	case len(st.questions) > 0:
		return "status=waiting"
	case st.active != nil || st.replacing != nil:
		return "status=working"
	case st.compact != nil:
		return "compacting"
	case len(st.inbox.queued) > 0:
		return "pending input"
	case !st.managed.store.Durable():
		return fmt.Sprintf("non-durable store '%s'", st.managed.store.Name())
	}
	for key, entry := range st.watchers {
		select {
		case <-entry.done:
			st.removeWatcher(key)
		default:
			return "subscribed"
		}
	}
	return ""
}

func (s *Service) Archive(ctx context.Context, id string, archived bool) (ArchiveResult, error) {
	// Keep this key reserved through notifications so a restore cannot
	// overtake the archive callback. Read-only callbacks can resolve IDs.
	reservation, err := s.reserveSession(ctx, id)
	if err != nil {
		return ArchiveResult{}, err
	}
	defer reservation.release()
	var result ArchiveResult
	if archived {
		result, err = s.archiveReserved(ctx, reservation.target, false)
	} else {
		result, err = s.restoreReserved(id, reservation.target)
	}
	s.notifyArchive(result, false)
	return result, err
}

func (s *Service) notifyArchive(result ArchiveResult, automatic bool) {
	if result.evicted {
		s.notifyEvict(result.changedID, "archived")
	}
	if result.changedID != "" {
		s.notifyChange(result.changedID)
	}
	if !result.Changed {
		return
	}
	if result.Archived && s.options.OnArchive != nil {
		s.options.OnArchive(result.changedID, automatic)
	}
	if s.options.OnArchiveChanged != nil {
		s.options.OnArchiveChanged()
	}
}

func (s *Service) reportArchiveRecovery(pending bool, err error) {
	if report := s.options.OnArchiveRecovery; report != nil && storage.ArchiveRecoveryBlocked(pending, err) {
		report()
	}
}

func (s *Service) archiveReserved(ctx context.Context, target sessionLookup, automatic bool) (ArchiveResult, error) {
	key, store, err := target.id, target.store, target.err
	if errors.Is(err, ErrArchived) {
		return ArchiveResult{Archived: true, Detail: "already archived"}, nil
	}
	if err != nil {
		s.reportArchiveRecovery(false, err)
		return ArchiveResult{}, err
	}
	if !store.Durable() {
		return ArchiveResult{}, busyf("store '%s' does not support archiving", store.Name())
	}
	backend, ok := store.(archiveBackend)
	if !ok {
		return ArchiveResult{}, ErrUnsupported
	}
	listed, err := backend.IsListedSession(key)
	if err != nil {
		s.reportArchiveRecovery(false, err)
		return ArchiveResult{}, err
	}
	if !listed {
		return ArchiveResult{Detail: "nothing to archive"}, nil
	}
	other, err := backend.ResolveArchivedID(key)
	if err != nil {
		return ArchiveResult{}, err
	}
	if other != "" {
		return ArchiveResult{}, busyf("session '%s' exists in both live and archive dirs", key)
	}
	if pending, err := backend.RequiresRecovery(key); err != nil || pending {
		s.reportArchiveRecovery(pending, err)
		return ArchiveResult{}, fmt.Errorf("%w: %w", ErrBusy, errors.Join(storage.ErrRecoveryRequired, err))
	}
	evictedID := ""
	if owner := s.owner(key); owner != nil {
		if automatic {
			return ArchiveResult{Detail: "loaded"}, nil
		}
		if err := s.evict(ctx, owner, "archived", time.Time{}); err != nil {
			return ArchiveResult{}, err
		}
		evictedID = key
	}
	if err := backend.Archive(key, time.Now()); err != nil {
		result := ArchiveResult{changedID: evictedID, evicted: evictedID != ""}
		if errors.Is(err, storage.ErrMetadataUnavailable) {
			return result, err
		}
		return result, busyf("session '%s' could not be moved to the archive: %s", key, err)
	}
	return ArchiveResult{Archived: true, Changed: true, Detail: "archived", changedID: key, evicted: evictedID != ""}, nil
}

func (s *Service) restoreReserved(id string, target sessionLookup) (ArchiveResult, error) {
	backend, ok := s.options.File.(archiveBackend)
	if !ok {
		return ArchiveResult{}, ErrUnsupported
	}
	switch {
	case target.err == nil:
		archiveKey, err := backend.ResolveArchivedID(id)
		if err != nil {
			return ArchiveResult{}, err
		}
		if archiveKey != "" {
			return ArchiveResult{}, busyf("session %q exists in both live and archive dirs", id)
		}
		return ArchiveResult{Detail: "not archived"}, nil
	case !errors.Is(target.err, ErrArchived):
		return ArchiveResult{}, target.err
	}
	archiveKey := target.id
	if err := backend.Unarchive(archiveKey); err != nil {
		if errors.Is(err, storage.ErrMetadataUnavailable) {
			return ArchiveResult{}, err
		}
		return ArchiveResult{}, busyf("session '%s' could not be moved back from the archive: %s", archiveKey, err)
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
		s.options.Logger.Warn("Restored session could not refresh its last interaction", "session_id", archiveKey, "error", err)
	}
	return ArchiveResult{Changed: true, Detail: "restored", changedID: archiveKey}, nil
}

func (s *Service) ListArchived(_ context.Context) ([]storage.ArchiveEntry, error) {
	if backend, ok := s.options.File.(archiveBackend); ok {
		return backend.ListArchived()
	}
	return []storage.ArchiveEntry{}, nil
}

// ArchivedModel resolves a frozen index entry against the current configuration.
func ArchivedModel(config *settings.Config, entry storage.ArchiveEntry) settings.ModelRef {
	if model, ok := recordedModel(config, storage.Metadata{
		ModelID: entry.ModelID, ModelName: entry.ModelName, ProviderName: entry.ProviderName,
	}); ok {
		return model
	}
	template, err := config.RequireAgent(entry.TemplateName)
	if err != nil {
		template = config.DefaultAgent()
	}
	model, _ := config.LookupModel(template.Model)
	return model
}

// EvictIdle applies the reaper's cutoff to the currently loaded sessions.
func (s *Service) EvictIdle(ctx context.Context, ttl time.Duration) []string {
	cutoff := time.Now().Add(-ttl)
	var evicted []string
	for _, owner := range s.owners() {
		if ctx.Err() != nil {
			break
		}
		reservation, err := s.reserveSession(ctx, owner.id)
		if err != nil {
			break
		}
		isEvicted := s.owner(owner.id) == owner && s.evict(ctx, owner, "released", cutoff) == nil
		if isEvicted {
			evicted = append(evicted, owner.id)
			s.notifyEvict(owner.id, "idle")
			s.notifyChange(owner.id)
		}
		reservation.release()
	}
	return evicted
}

// ArchiveIdle moves old cold sessions after checking their current metadata.
func (s *Service) ArchiveIdle(ctx context.Context, idle time.Duration) ([]string, error) {
	if s.isClosing() {
		return nil, ErrClosed
	}
	if idle <= 0 {
		return nil, nil
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	summaries, err := s.options.File.ReadSummaries(ctx, nil)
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
		changed, err := s.archiveIdleOne(ctx, summary.ID, cutoff)
		if errors.Is(err, ErrClosed) {
			return archived, err
		}
		if changed {
			archived = append(archived, summary.ID)
		}
		if err != nil {
			message := fmt.Sprintf("Archive sweep: skipping '%s': %s", summary.ID, err)
			if errors.Is(err, ErrBusy) || errors.Is(err, ErrNotFound) || errors.Is(err, ErrArchived) {
				s.options.Logger.WarnContext(ctx, message, "session_id", summary.ID)
			} else {
				s.options.Logger.ErrorContext(ctx, fmt.Sprintf("Archive sweep: '%s' failed: %s", summary.ID, err), "session_id", summary.ID)
			}
		}
	}
	return archived, ctx.Err()
}

func (s *Service) archiveIdleOne(ctx context.Context, id string, cutoff time.Time) (bool, error) {
	if s.owner(id) != nil {
		return false, nil
	}
	reservation, err := s.reserveSession(ctx, id)
	if err != nil {
		return false, err
	}
	defer reservation.release()
	target := reservation.target
	if target.err != nil {
		return false, target.err
	}
	if s.owner(target.id) != nil {
		return false, nil
	}
	meta, err := target.store.LoadMetadata(target.id)
	var result ArchiveResult
	if err == nil && archiveEligible(target.id, value(meta), cutoff) {
		result, err = s.archiveReserved(ctx, target, true)
	}
	s.notifyArchive(result, true)
	return result.Changed, err
}

func (s *Service) notifyChange(id string) {
	if s.options.OnChange != nil {
		s.options.OnChange(id)
	}
}

func (s *Service) notifyEvict(id, reason string) {
	if s.options.OnEvict != nil {
		s.options.OnEvict(id, reason)
	}
}
