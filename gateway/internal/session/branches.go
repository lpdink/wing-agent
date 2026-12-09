package session

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

func (s *Service) Branches(ctx context.Context, id string) ([]conversation.BranchTarget, error) {
	owner, err := s.hot(id)
	if err != nil {
		return nil, err
	}
	return invoke(ctx, owner, func(st *state) ([]conversation.BranchTarget, error) {
		return st.chain.BranchTargets(), nil
	})
}

func (s *Service) Rewind(ctx context.Context, id, target string) (*string, error) {
	owner, err := s.hot(id)
	if err != nil {
		return nil, err
	}
	return invoke(ctx, owner, func(st *state) (*string, error) {
		if st.closing {
			return nil, ErrClosed
		}
		if st.compact != nil {
			return nil, busyf("session is compacting; wait for it to finish before rewinding")
		}
		if target != "current" && (st.willRunAgain() || st.replacing || st.writing) {
			return nil, busyf("wait or interrupt before rewinding")
		}
		if target != "current" {
			node, ok := st.chain.Find(target)
			if !ok {
				return nil, invalidf("UUID '%s' not found in history", target)
			}
			if node.Event != nil {
				return nil, invalidf("UUID '%s' is not a message node", target)
			}
		}
		plan, err := st.chain.PlanRewind(target, messageID(), stamp(time.Now()))
		if err != nil {
			return nil, invalidf("%s", err)
		}
		if target != "current" {
			if err := st.record(plan.HistoryPlan); err != nil {
				if errors.Is(err, ErrUncertainHistory) {
					st.refreshHistory("")
				}
				return nil, err
			}
			st.compactDecision(nil)
		}
		snap := st.snapshot(owner.id)
		snap.Draft = plan.Draft
		st.publish(Event{Type: "context_stats", SessionID: owner.id, Data: snap},
			Event{Type: "sync_session", SessionID: owner.id, Data: snap},
			Event{Type: "branch_targets", SessionID: owner.id, Data: map[string]any{"targets": snap.Targets}})
		return plan.Draft, nil
	})
}

type ForkResult struct {
	Session Snapshot
	Draft   string
}

type forkSource struct {
	plan     conversation.ForkPlan
	metadata storage.Metadata
	backend  Backend
	media    map[string][]byte
	wait     <-chan struct{}
}

func (s *Service) Fork(ctx context.Context, id, target string) (ForkResult, error) {
	owner, err := s.hot(id)
	if err != nil {
		return ForkResult{}, err
	}
	var source forkSource
	for {
		source, err = invoke(ctx, owner, func(st *state) (forkSource, error) { return st.forkSnapshot(target) })
		if err != nil {
			return ForkResult{}, err
		}
		if source.wait == nil {
			break
		}
		select {
		case <-source.wait:
		case <-ctx.Done():
			return ForkResult{}, ctx.Err()
		}
	}
	owner, err = s.installFork(source)
	if err != nil {
		return ForkResult{}, err
	}
	created, err := owner.Snapshot(ctx)
	return ForkResult{Session: created, Draft: source.plan.Draft}, err
}

func (st *state) forkSnapshot(target string) (forkSource, error) {
	if st.closing {
		return forkSource{}, ErrClosed
	}
	if st.writeDone != nil {
		return forkSource{wait: st.writeDone}, nil
	}
	m := st.managed
	var scanErr error
	plan, err := conversation.PlanFork(func(yield func(json.RawMessage) bool) error {
		if m.log == nil {
			return nil
		}
		scanErr = m.log.Scan(yield)
		return scanErr
	}, target, messageID)
	if scanErr != nil {
		return forkSource{}, scanErr
	}
	if err != nil {
		return forkSource{}, fmt.Errorf("%w: %s", ErrNotFound, err)
	}
	binding := m.binding.execution(m)
	meta := storage.Metadata{
		Workspace: m.metadata.Workspace, ForkedFrom: ptr(m.id), TemplateName: ptr(m.binding.template.Name),
		ModelID: nonempty(binding.Model.ID), ModelName: ptr(binding.Model.Name), ProviderName: ptr(binding.Model.ProviderName),
		SystemPrompt: ptr(binding.System.Base), AppendSystemPrompt: nonempty(binding.System.Append), Tools: ptr(binding.Tools.Refs()),
		Thinking: binding.Thinking, ReasoningEffort: binding.Effort, Yolo: ptr(binding.Yolo), MaxTurns: binding.MaxTurns,
		LastInteraction: ptr(stamp(time.Now())),
	}
	objects := make(map[string][]byte, len(plan.MediaIDs))
	for _, id := range plan.MediaIDs {
		data, err := m.store.ReadMedia(m.id, id)
		if err != nil || len(data) == 0 {
			m.service.options.Logger.Warn("Fork source media is unavailable", "session_id", m.id, "media_id", id, "error", err)
			continue
		}
		objects[id] = data
	}
	return forkSource{plan: plan, metadata: meta, backend: m.store, media: objects}, nil
}

func (s *Service) installFork(source forkSource) (*Session, error) {
	cfg, err := s.config()
	if err != nil {
		return nil, err
	}
	binding, err := s.initialBinding(cfg, &source.metadata, nil, Override{}, true)
	if err != nil {
		return nil, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closing {
		return nil, ErrClosed
	}
	id := generatedID()
	// The new ID is private until the metadata and log can both be hydrated.
	// Backends may implement atomic installation to also cover interrupted writes.
	log, err := source.backend.OpenLog(id)
	if err != nil {
		return nil, err
	}
	if err := appendRecords(log, source.plan.Records); err != nil {
		log.Seal()
		return nil, err
	}
	for mediaID, data := range source.media {
		if err := source.backend.WriteMedia(id, mediaID, data); err != nil {
			s.options.Logger.Warn("Could not copy fork media", "session_id", id, "media_id", mediaID, "error", err)
		}
	}
	chain, err := loadChain(log, s.options.Logger, id)
	if err == nil {
		err = source.backend.SaveMetadata(id, source.metadata)
	}
	if err != nil {
		log.Seal()
		return nil, err
	}
	owner := s.install(id, source.backend, log, source.metadata, binding, chain, true, false)
	if s.options.OnMaterialize != nil {
		s.options.OnMaterialize(id, cloneMetadata(source.metadata))
	}
	s.notifyChange(id)
	return owner, nil
}
