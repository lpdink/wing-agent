package session

import (
	"context"
	"errors"
	"regexp"
	"strings"
	"syscall"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

var generatedIDPattern = regexp.MustCompile(`^[0-9]{8}-[0-9]{6}-[0-9a-fA-F]{8}$`)

// A generated draft has no directory spelling until first write. Its ID is
// ASCII, so its case variants can share a reservation even before disk lookup
// can distinguish a real alias from a separate case-sensitive directory.
func reservationKey(id string) string {
	if generatedIDPattern.MatchString(id) {
		return strings.ToLower(id)
	}
	return id
}

var errSessionKeyChanged = errors.New("session identity changed during reservation")

type sessionLookup struct {
	id    string
	store Backend
	err   error
}

type sessionReservation struct {
	service *Service
	key     string
	done    chan struct{}
	target  sessionLookup
}

// reserveSession binds the lookup used by the operation to its reservation.
// Directory probes are outside the registry lock. An identity learned during
// lookup sends the caller to that key before hydration or any business write.
func (s *Service) reserveSession(ctx context.Context, id string) (*sessionReservation, error) {
	if storage.ValidateSessionID(id) != nil {
		return nil, notFound(id)
	}
	if s.isClosing() {
		return nil, ErrClosed
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	key, err := s.keyOnDisk(id)
	if err != nil {
		return nil, err
	}
	for {
		reservation, err := s.reserveKey(ctx, key)
		if err != nil {
			return nil, err
		}
		target := s.lookupSession(id, key)
		if errors.Is(target.err, ErrNotFound) && ctx.Err() == nil {
			// An absent lookup can overlap the first directory claim. Use a
			// fresh, guarded lookup before returning absence or creating it.
			target = s.lookupSession(id, key)
		}
		if err := ctx.Err(); err != nil {
			reservation.release()
			return nil, err
		}
		if errors.Is(target.err, errSessionKeyChanged) {
			reservation.release()
			key = reservationKey(target.id)
			continue
		}
		reservation.target = target
		return reservation, nil
	}
}

func (s *Service) reserveKey(ctx context.Context, key string) (*sessionReservation, error) {
	for {
		s.mu.Lock()
		if s.closing {
			s.mu.Unlock()
			return nil, ErrClosed
		}
		if err := ctx.Err(); err != nil {
			s.mu.Unlock()
			return nil, err
		}
		pending := s.reservations[key]
		if pending == nil {
			done := make(chan struct{})
			s.reservations[key] = done
			s.mu.Unlock()
			return &sessionReservation{service: s, key: key, done: done}, nil
		}
		s.mu.Unlock()
		select {
		case <-pending:
		case <-s.admissionClosed:
			return nil, ErrClosed
		case <-ctx.Done():
			return nil, ctx.Err()
		}
	}
}

func (r *sessionReservation) release() {
	s := r.service
	s.mu.Lock()
	defer s.mu.Unlock()
	delete(s.reservations, r.key)
	close(r.done)
}

func (r *sessionReservation) hot() (*Session, error) {
	if r.target.err != nil {
		return nil, r.target.err
	}
	if owner := r.service.owner(r.target.id); owner != nil {
		return owner, nil
	}
	return nil, notFound(r.target.id)
}

func (s *Service) keyOnDisk(id string) (string, error) {
	// Generated IDs use the same reservation before and after the first claim.
	if generatedIDPattern.MatchString(id) || s.owner(id) != nil {
		return reservationKey(id), nil
	}
	key, err := s.options.File.ResolveID(id)
	if err != nil && !errors.Is(err, syscall.ELOOP) {
		return "", err
	}
	if key != "" {
		return reservationKey(key), nil
	}
	if archive, ok := s.options.File.(fileArchive); ok {
		key, err := archive.ResolveArchivedID(id)
		if err != nil && !errors.Is(err, syscall.ELOOP) {
			return "", err
		}
		if key != "" {
			return reservationKey(key), nil
		}
	}
	return reservationKey(id), nil
}

func (s *Service) owner(id string) *Session {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.loaded[id]
}

func (s *Service) removeOwner(owner *Session) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.loaded[owner.id] == owner {
		delete(s.loaded, owner.id)
	}
}

// publish verifies the caller's reservation and never replaces a registered
// owner. A failed publication leaves log cleanup with the caller.
func (r *sessionReservation) publish(id string, store Backend, log storage.MessageLog, meta storage.Metadata, cfg binding, chain *conversation.Chain, materialized, generated bool) (*Session, error) {
	s := r.service
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closing {
		return nil, ErrClosed
	}
	if reservationKey(id) != r.key || s.reservations[r.key] != r.done {
		return nil, errSessionKeyChanged
	}
	if s.loaded[id] != nil {
		return nil, busyf("session %q already has an owner", id)
	}
	entry := &managedSession{s, store, log, id, meta, materialized, generated, cfg}
	owner := startOwner(s.root, id, nil, chain, s.options.Run, entry)
	s.loaded[id] = owner
	return owner, nil
}

func (s *Service) isClosing() bool {
	select {
	case <-s.admissionClosed:
		return true
	default:
		return false
	}
}
