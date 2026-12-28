package wake

import (
	"context"
	"errors"
)

func (s *Service) prepareStore(ctx context.Context) error {
	if err := s.store.ready(ctx); err != nil {
		return err
	}
	return s.normalizeAliases(ctx)
}

// Python's wake rows stored the request spelling even when the session store
// resolved an alias. Reconcile active rows before matching triggers against
// canonical live events, registration identities, and archive callbacks.
func (s *Service) normalizeAliases(ctx context.Context) error {
	if s.aliasesReady.Load() || s.store.db == nil {
		return nil
	}
	rows, err := s.store.list(ctx, false)
	if err != nil {
		return err
	}
	resolved := make(map[string]string)
	resolve := func(id string) (string, error) {
		if canonical, ok := resolved[id]; ok {
			return canonical, nil
		}
		canonical, err := s.ports.ResolveSession(ctx, id)
		if err != nil && !errors.Is(err, ErrNotFound) && !errors.Is(err, ErrArchived) {
			return "", err
		}
		if canonical == "" {
			canonical = id
		}
		resolved[id] = canonical
		return canonical, nil
	}
	var changes []Trigger
	for _, t := range rows {
		target, err := resolve(t.TargetSessionID)
		if err != nil {
			return err
		}
		var source *string
		if t.SourceSessionID != nil {
			id, err := resolve(*t.SourceSessionID)
			if err != nil {
				return err
			}
			source = &id
		}
		if target != t.TargetSessionID || value(source) != value(t.SourceSessionID) {
			t.TargetSessionID, t.SourceSessionID = target, source
			changes = append(changes, t)
		}
	}
	if err := s.mutations.lock(ctx); err != nil {
		return err
	}
	defer s.mutations.unlock()
	if s.aliasesReady.Load() {
		return nil
	}
	if len(changes) > 0 {
		if err := s.store.normalize(ctx, changes); err != nil {
			return err
		}
	}
	s.aliasesReady.Store(true)
	return nil
}
