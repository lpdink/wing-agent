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

// reserveSession serializes mutations for a canonical key. The registry lock
// only protects admission and the reservation table. Storage probes and work
// using the reservation run without it. Waiting clients can abandon the key.
func (s *Service) reserveSession(ctx context.Context, id string) (string, func(), error) {
	if storage.ValidateSessionID(id) != nil {
		return "", nil, notFound(id)
	}
	for {
		if err := ctx.Err(); err != nil {
			return "", nil, err
		}
		if s.isClosing() {
			return "", nil, ErrClosed
		}
		key, err := s.keyOnDisk(id)
		if err != nil {
			return "", nil, err
		}
		release, err := s.reserveKey(ctx, key)
		if err != nil {
			return "", nil, err
		}
		// A directory may have been claimed or restored while we were waiting.
		current, err := s.keyOnDisk(id)
		if err == nil && key == current && ctx.Err() == nil {
			return key, release, nil
		}
		release()
		if err != nil {
			return "", nil, err
		}
	}
}

func (s *Service) reserveKey(ctx context.Context, key string) (func(), error) {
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
			return func() {
				s.mu.Lock()
				delete(s.reservations, key)
				close(done)
				s.mu.Unlock()
			}, nil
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

// publishSession installs prepared state while the caller holds its key
// reservation. The caller retains cleanup responsibility if publication fails.
func (s *Service) publishSession(id string, store Backend, log storage.MessageLog, meta storage.Metadata, cfg binding, chain *conversation.Chain, materialized, generated bool) (*Session, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closing {
		return nil, ErrClosed
	}
	return s.install(id, store, log, meta, cfg, chain, materialized, generated), nil
}

func (s *Service) isClosing() bool {
	select {
	case <-s.admissionClosed:
		return true
	default:
		return false
	}
}
