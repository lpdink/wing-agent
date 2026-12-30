package session

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"slices"
	"syscall"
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

func BranchTargetsEvent(id string, targets []conversation.BranchTarget) Event {
	return Event{Type: "branch_targets", SessionID: id, Data: map[string]any{"targets": targets}}
}

type rewindSyncSnapshot Snapshot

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
		if target != "current" && (st.willRunAgain() || st.replacing != nil || st.writeDone != nil) {
			return nil, busyf("wait or interrupt before rewinding")
		}
		plan, err := st.chain.PlanRewind(target, messageID(), stamp(time.Now()))
		if err != nil {
			resolved, scanErr := st.resolveAbsentBranchTarget(target, err)
			if scanErr != nil {
				return nil, scanErr
			}
			return nil, invalidf("%s", resolved)
		}
		if target != "current" {
			if err := st.chain.PreserveToolReminder(&plan, target, messageID(), stamp(time.Now())); err != nil {
				return nil, err
			}
			st.invalidateDream()
			if err := st.recordReplacement(plan.HistoryPlan); err != nil {
				if errors.Is(err, ErrUncertainHistory) {
					st.refreshHistory("")
				}
				return nil, err
			}
			if !conversation.HasToolContext(st.chain.Window()) {
				st.syncDeclarations()
			}
			st.resetDreamProgress()
			st.compactDecision(nil)
		}
		snap := st.snapshot(owner.id)
		snap.Draft = plan.Draft
		targets := st.chain.BranchTargets()
		st.publish(Event{Type: "context_stats", SessionID: owner.id, Data: snap},
			Event{Type: "sync_session", SessionID: owner.id, Data: rewindSyncSnapshot(snap)},
			BranchTargetsEvent(owner.id, targets))
		return plan.Draft, nil
	})
}

type ForkResult struct {
	Session Snapshot
	Draft   string
}

type forkStager interface {
	StageFork(context.Context, storage.ForkContent) (storage.ForkStage, error)
}

type forkSource struct {
	window   toolWindow
	conflict string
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
		source, err = invoke(ctx, owner, func(st *state) (forkSource, error) { return st.forkSnapshot(ctx, target) })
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
	return s.installFork(ctx, source)
}

func (st *state) forkSnapshot(ctx context.Context, target string) (forkSource, error) {
	if err := ctx.Err(); err != nil {
		return forkSource{}, err
	}
	if st.closing {
		return forkSource{}, ErrClosed
	}
	if target != "current" && st.compact != nil {
		return forkSource{}, busyf("session is compacting; wait for it to finish before forking at a message")
	}
	if st.writeDone != nil {
		return forkSource{wait: st.writeDone}, nil
	}
	m := st.managed
	// Fork reads durable history and publishes a new binding. Do not propagate
	// a cached binding when its source snapshot needs repair.
	if m.store.Durable() {
		meta, err := m.store.LoadMetadata(m.id)
		if err != nil {
			return forkSource{}, err
		}
		if meta != nil && meta.ToolSnapshot != "" {
			if _, err := meta.ReadTools(m.log); err != nil {
				return forkSource{}, err
			}
		}
	}
	plan, err := st.chain.PlanFork(func(yield func(json.RawMessage) bool) error {
		if m.log == nil {
			return nil
		}
		if err := m.log.Scan(func(line json.RawMessage) bool {
			return ctx.Err() == nil && yield(line)
		}); err != nil {
			return err
		}
		return ctx.Err()
	}, target, messageID)
	if err != nil {
		resolved, scanErr := st.resolveAbsentBranchTarget(target, err)
		if scanErr != nil {
			return forkSource{}, scanErr
		}
		err = resolved
	}
	if errors.Is(err, conversation.ErrOutsideWindow) {
		return forkSource{}, invalidf("%s", err)
	}
	if err != nil {
		return forkSource{}, err
	}
	if err := st.refreshTools(); err != nil {
		return forkSource{}, err
	}
	binding := m.binding.execution(m)
	selected := slices.Clone(m.binding.window.Selected)
	if selected == nil {
		selected = []string{}
	}
	meta := storage.Metadata{
		Workspace: m.metadata.Workspace, ForkedFrom: ptr(m.id), TemplateName: ptr(m.binding.template.Name),
		ModelID: nonempty(binding.Model.ID), ModelName: ptr(binding.Model.Name), ProviderName: ptr(binding.Model.ProviderName),
		SystemPrompt: ptr(binding.System.Base), AppendSystemPrompt: nonempty(binding.System.Append), Tools: ptr(selected),
		Thinking: binding.Thinking, ReasoningEffort: binding.Effort, Yolo: ptr(binding.Yolo),
		LastInteraction: ptr(stamp(time.Now())),
	}
	meta.InheritMaxTurns(m.metadata, binding.MaxTurns)
	objects := make(map[string][]byte, len(plan.MediaIDs))
	for _, id := range plan.MediaIDs {
		if err := ctx.Err(); err != nil {
			return forkSource{}, err
		}
		data, err := m.store.ReadMedia(m.id, id)
		if err != nil || len(data) == 0 {
			m.service.options.Logger.Warn("Fork source media is unavailable", "session_id", m.id, "media_id", id, "error", err)
			continue
		}
		objects[id] = data
	}
	return forkSource{
		window: m.binding.window, conflict: m.binding.restoreConflict,
		plan: plan, metadata: meta, backend: m.store, media: objects,
	}, nil
}

func (s *Service) installFork(ctx context.Context, source forkSource) (ForkResult, error) {
	store, ok := source.backend.(forkStager)
	if !ok {
		return ForkResult{}, fmt.Errorf("%w: backend %q cannot publish a fork", ErrUnsupported, source.backend.Name())
	}
	cfg, err := s.config()
	if err != nil {
		return ForkResult{}, err
	}
	id := generatedID()
	binding, err := s.initialBinding(cfg, &source.metadata, nil, Override{}, true, id)
	if err != nil {
		return ForkResult{}, err
	}
	source.metadata.Creation = &storage.SessionCreation{CreatedAt: value(source.metadata.LastInteraction),
		Workspace: source.metadata.Workspace, TemplateName: source.metadata.TemplateName, ModelID: source.metadata.ModelID}
	content := storage.ForkContent{Metadata: source.metadata, Media: source.media}
	nodes := make([]conversation.Node, 0, len(source.plan.Records))
	for _, record := range source.plan.Records {
		if err := ctx.Err(); err != nil {
			return ForkResult{}, err
		}
		line, err := conversation.EncodeRecord(record)
		if err != nil {
			return ForkResult{}, err
		}
		// The storage writer drops the line delimiter. EncodeRecord already
		// compacts nested JSON, so decode the same bytes that will be hydrated.
		encoded, err := conversation.ParseRecord(line)
		if err != nil {
			return ForkResult{}, err
		}
		node, err := conversation.DecodeNode(encoded)
		if err != nil {
			return ForkResult{}, err
		}
		content.Records = append(content.Records, line)
		nodes = append(nodes, node)
	}
	chain, err := source.plan.Child(nodes)
	if err != nil {
		return ForkResult{}, invalidf("%s", err)
	}
	binding.window = source.window
	binding.window.Root = chain.ToolWindowRoot()
	binding.declarations = source.window.declarations()
	binding.restoreConflict = source.conflict
	if !conversation.HasToolContext(chain.Window()) {
		binding.window.refreshBuiltins(s.options.Tools)
		binding.resetDeclarations()
	}
	if binding.restoreConflict == "" {
		content.ToolSnapshot, err = binding.stageTools(nil, &source.metadata)
		if err != nil {
			return ForkResult{}, err
		}
		content.Metadata = source.metadata
	}
	reservation, err := s.reserveKey(ctx, reservationKey(id))
	if err != nil {
		return ForkResult{}, err
	}
	defer reservation.release()
	if err := s.checkForkID(id, source.backend); err != nil {
		return ForkResult{}, err
	}
	stage, err := store.StageFork(ctx, content)
	if err != nil {
		return ForkResult{}, err
	}
	defer stage.Discard()

	// An admitted fork may finish while Close waits for its reservation.
	// Once published, its receipt comes from the prepared state, even if
	// Close has already stopped admitting new hot owners.
	initial := state{inbox: newInbox(), chain: chain, managed: &managedSession{
		service: s, store: source.backend, id: id, metadata: source.metadata,
		binding: binding,
	}}
	created := initial.snapshot(id)
	if s.isClosing() || s.root.Err() != nil {
		return ForkResult{}, ErrClosed
	}
	log, err := stage.Publish(ctx, id)
	if err != nil {
		return ForkResult{}, err
	}
	if _, err := reservation.publish(id, source.backend, log, source.metadata, binding, chain); err != nil {
		// Close already owns teardown. The complete cold child is committed.
		log.Seal()
	}
	if s.options.OnCreate != nil {
		s.options.OnCreate(id, cloneMetadata(source.metadata))
	}
	s.notifyChange(id)
	return ForkResult{Session: created, Draft: source.plan.Draft}, nil
}

// checkForkID runs with the canonical key reserved. The stage itself claims
// the ID exclusively in its backend.
func (s *Service) checkForkID(id string, target Backend) error {
	collision := fmt.Errorf("publish fork %q: %w", id, fs.ErrExist)
	if s.owner(id) != nil {
		return collision
	}
	var other Backend = s.memory
	if target == s.memory {
		// Match live resolution when an inaccessible file root is a symlink loop.
		other = s.options.File
		if archive, ok := other.(fileArchive); ok {
			key, err := archive.ResolveArchivedID(id)
			if err != nil && !errors.Is(err, syscall.ELOOP) {
				return err
			}
			if key != "" {
				return collision
			}
		}
	}
	if other != nil {
		key, err := other.ResolveID(id)
		if err != nil && !errors.Is(err, syscall.ELOOP) {
			return err
		}
		if key != "" {
			return collision
		}
	}
	return nil
}
