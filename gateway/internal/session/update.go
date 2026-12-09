package session

import (
	"context"
	"fmt"
	"os"
	"time"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/settings/resourcepath"
)

// UpdateOptions carries the fields supported by a live session update.
type UpdateOptions struct {
	ModelID         *string   `json:"model_id"`
	Agent           *string   `json:"agent"`
	Title           *string   `json:"title"`
	Thinking        *bool     `json:"thinking"`
	ReasoningEffort *string   `json:"reasoning_effort"`
	Yolo            *bool     `json:"yolo"`
	Workspace       *string   `json:"workspace"`
	Tools           *[]string `json:"tools"`
}

func (s *Service) Update(ctx context.Context, id string, update UpdateOptions) (Snapshot, error) {
	if update == (UpdateOptions{}) {
		return Snapshot{}, invalidf("at least one update field is required")
	}
	owner, err := s.hot(id)
	if err != nil {
		return Snapshot{}, err
	}
	cfg, err := s.config()
	if err != nil {
		return Snapshot{}, err
	}
	if err := s.validateUpdate(cfg, &update); err != nil {
		return Snapshot{}, err
	}
	if update.Agent != nil {
		if err := owner.beginReplacement(ctx); err != nil {
			return Snapshot{}, err
		}
		defer func() {
			_ = change(context.Background(), owner, func(st *state) error { st.replacing = false; return nil })
		}()
	}
	return invoke(ctx, owner, func(st *state) (Snapshot, error) {
		if st.closing {
			return Snapshot{}, ErrClosed
		}
		if st.replacing && update.Agent == nil {
			return Snapshot{}, ErrBusy
		}
		return st.applyUpdate(cfg, update)
	})
}

func (s *Service) validateUpdate(cfg *settings.Config, update *UpdateOptions) error {
	for _, field := range []struct {
		name  string
		value *string
	}{{"model_id", update.ModelID}, {"agent", update.Agent}, {"title", update.Title}, {"reasoning_effort", update.ReasoningEffort}, {"workspace", update.Workspace}} {
		if field.value != nil && !utf8.ValidString(*field.value) {
			return invalidf("%s must be UTF-8 encodable (lone surrogates are not valid UTF-8)", field.name)
		}
	}
	if update.Agent != nil {
		if _, ok := cfg.LookupAgent(*update.Agent); !ok {
			return fmt.Errorf("%w: template %q not found", ErrNotFound, *update.Agent)
		}
	}
	if update.ModelID != nil {
		if _, err := cfg.RequireModel(*update.ModelID); err != nil {
			return invalidf("%s", err)
		}
	}
	if update.Tools != nil {
		if err := (&binding{}).bindTools(s.options.Tools, update.Tools, false); err != nil {
			return err
		}
	}
	if update.Workspace != nil {
		path, err := resourcepath.ExpandUser(*update.Workspace)
		if err != nil {
			return invalidf("%s", err)
		}
		path = runtimeWorkspace(path)
		info, err := os.Stat(path)
		if os.IsNotExist(err) {
			return invalidf("workspace path does not exist: %s", path)
		}
		if err != nil {
			return err
		}
		if !info.IsDir() {
			return invalidf("workspace path is not a directory: %s", path)
		}
		update.Workspace = &path
	}
	return nil
}

func (s *Session) beginReplacement(ctx context.Context) error {
	settled, err := invoke(ctx, s, func(st *state) (<-chan struct{}, error) {
		if st.closing || st.replacing {
			return nil, ErrBusy
		}
		st.replacing = true
		st.cancelBackground()
		ids := st.inbox.discardQueue()
		if st.active != nil {
			st.interrupted = append(st.interrupted, ids)
			st.interruptQuestions()
			st.clearUncommitted()
			st.active.cancel()
			return st.active.settled, nil
		}
		if st.compact != nil {
			st.compact.cancel()
			return st.compact.done, nil
		}
		return nil, nil
	})
	if err != nil || settled == nil {
		return err
	}
	wait := time.NewTimer(s.interruptWait())
	defer wait.Stop()
	select {
	case <-settled:
		return nil
	case <-ctx.Done():
		err = ctx.Err()
	case <-wait.C:
		err = fmt.Errorf("%w: previous execution is still settling", ErrBusy)
	}
	_ = change(context.Background(), s, func(st *state) error { st.replacing = false; return nil })
	return err
}

func (st *state) applyUpdate(cfg *settings.Config, update UpdateOptions) (Snapshot, error) {
	m := st.managed
	meta, b := cloneMetadata(m.metadata), m.binding
	if update.Agent != nil {
		meta.SystemPrompt, meta.Tools, meta.Thinking, meta.ReasoningEffort, meta.Yolo, meta.MaxTurns = nil, nil, nil, nil, nil, nil
		meta.ModelID, meta.ModelName, meta.ProviderName = nil, nil, nil
		var err error
		b, err = m.service.initialBinding(cfg, &meta, update.Agent, Override{}, false)
		if err != nil {
			return Snapshot{}, err
		}
		meta.ModelID, meta.ModelName, meta.ProviderName = nonempty(b.model.ID), ptr(b.model.Name), ptr(b.model.ProviderName)
	}
	if err := b.applyOverride(cfg, &meta, Override{ModelID: update.ModelID, Tools: update.Tools, Effort: update.ReasoningEffort, Yolo: update.Yolo}); err != nil {
		return Snapshot{}, err
	}
	if update.Title != nil {
		meta.SessionName = copyPtr(update.Title)
	}
	if update.Thinking != nil {
		meta.Thinking = copyPtr(update.Thinking)
	}
	if update.Workspace != nil {
		meta.Workspace, b.workspace = copyPtr(update.Workspace), *update.Workspace
	}
	if update.Tools != nil {
		if err := st.changeTools(&b, meta.Tools); err != nil {
			return Snapshot{}, err
		}
	}
	if err := st.saveMetadata(meta); err != nil {
		return Snapshot{}, err
	}
	m.binding = b
	if update.Agent != nil {
		st.clearPending()
	}
	fields := map[string]any{}
	if update.ModelID != nil || update.Agent != nil {
		fields["model"], fields["model_id"], fields["provider_name"], fields["model_display_name"] = b.model.Name, nonempty(b.model.ID), b.model.ProviderName, b.model.Spec.DisplayName
	}
	snapshot := st.snapshot(m.id)
	if update.Thinking != nil || update.Agent != nil {
		fields["thinking"] = snapshot.Execution.EffectiveThinking
	}
	if update.ReasoningEffort != nil || update.Agent != nil {
		fields["reasoning_effort"] = snapshot.Execution.EffectiveEffort
	}
	if update.Yolo != nil || update.Agent != nil {
		fields["yolo"] = b.yolo
	}
	if update.Title != nil {
		fields["title"] = meta.SessionName
	}
	if update.Agent != nil {
		fields["agent"] = b.template.Name
	}
	st.publish(Event{Type: "session_state_changed", SessionID: m.id, Data: fields})
	st.changed()
	return snapshot, nil
}

// SetYolo changes only the permission state of the loaded agent. A session
// update is the explicit route for persisting the permission override.
func (t *Turn) SetYolo(ctx context.Context, yolo bool) error {
	return t.update(ctx, func(st *state) error {
		if st.managed == nil {
			return ErrUnsupported
		}
		st.managed.binding.yolo = yolo
		st.publish(t.event("session_state_changed", map[string]any{"yolo": yolo}))
		return nil
	})
}

// ReloadResources reloads the patterns bound to each loaded template, using the
// session's current workspace as the base of relative paths.
func (s *Service) ReloadResources(ctx context.Context) error {
	for _, owner := range s.owners() {
		if err := change(ctx, owner, func(st *state) error {
			st.managed.binding.loadResources(value(st.managed.metadata.Workspace))
			return nil
		}); err != nil && err != ErrClosed {
			return err
		}
	}
	return nil
}

func (st *state) recordToolChange(b *binding, declarations conversation.Declarations, reminder *conversation.Message) error {
	if reminder != nil {
		plan, err := st.chain.PlanAppend([]conversation.Node{{Message: reminder}}, messageID, stamp(time.Now()))
		if err != nil {
			return err
		}
		if err := st.record(plan); err != nil {
			return err
		}
	}
	b.declarations = declarations
	return nil
}
