package session

import (
	"context"
	"fmt"
	"os"
	"slices"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/settings/resourcepath"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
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
	ToolsAdd        *[]string `json:"tools_add"`
	ToolsRemove     *[]string `json:"tools_remove"`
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
		if err := owner.beginReplacement(ctx, cfg, update); err != nil {
			return Snapshot{}, err
		}
		defer owner.endReplacement()
	}
	return invoke(ctx, owner, func(st *state) (Snapshot, error) {
		if st.closing {
			return Snapshot{}, ErrClosed
		}
		if st.replacing != nil && update.Agent == nil {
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
		template, ok := cfg.LookupAgent(*update.Agent)
		if !ok {
			return fmt.Errorf("%w: template %q not found", ErrNotFound, *update.Agent)
		}
		if err := s.validateTemplateTools(template); err != nil {
			return err
		}
	}
	if update.ModelID != nil {
		if _, err := cfg.RequireModel(*update.ModelID); err != nil {
			return invalidf("%s", err)
		}
	}
	if update.Tools != nil && (update.ToolsAdd != nil || update.ToolsRemove != nil) {
		return invalidf("tools cannot be combined with tools_add or tools_remove")
	}
	if (update.ToolsAdd != nil || update.ToolsRemove != nil) && update.Agent != nil {
		return invalidf("tools_add and tools_remove cannot be combined with agent")
	}
	for _, field := range []struct {
		name string
		refs *[]string
	}{{"tools_add", update.ToolsAdd}, {"tools_remove", update.ToolsRemove}} {
		if field.refs == nil {
			continue
		}
		for _, reference := range *field.refs {
			if strings.TrimSpace(reference) == "" || !utf8.ValidString(reference) {
				return invalidf("%s contains an invalid tool reference", field.name)
			}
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

func (s *Session) beginReplacement(ctx context.Context, cfg *settings.Config, update UpdateOptions) error {
	type admission struct {
		previous <-chan struct{}
		settling <-chan struct{}
	}
	for {
		result, err := invoke(ctx, s, func(st *state) (admission, error) {
			if st.closing {
				return admission{}, ErrClosed
			}
			if st.replacing != nil {
				return admission{previous: st.replacing}, nil
			}
			// Reject invalid batches before interrupting the current turn.
			template, _ := cfg.LookupAgent(*update.Agent)
			requested := template.Tools
			if update.Tools != nil {
				requested = *update.Tools
			}
			hot := conversation.HasToolContext(st.chain.Window())
			if _, err := st.managed.binding.window.withSelection(s.managed.service.options.Tools, requested, update.Tools == nil, hot); err != nil {
				return admission{}, err
			}
			st.replacing = make(chan struct{})
			st.invalidateDream()
			st.cancelBackground()
			ids := st.inbox.discardQueue()
			if st.active != nil {
				st.interrupted = append(st.interrupted, ids)
				st.interruptQuestions()
				st.clearUncommitted()
				st.active.cancel()
				return admission{settling: st.active.settled}, nil
			}
			if st.compact != nil {
				st.compact.cancel()
				// Manual compaction runs while idle. Without dropped inputs,
				// an interrupted event would falsely tell clients a turn was interrupted.
				if len(ids) != 0 {
					st.publish(Event{Type: "interrupted", SessionID: s.id, Data: ids})
				}
				return admission{settling: st.compact.done}, nil
			}
			return admission{}, nil
		})
		if err != nil {
			return err
		}
		if result.previous == nil {
			if err := s.waitReplacement(ctx, result.settling); err != nil {
				s.endReplacement()
				return err
			}
			return nil
		}
		select {
		case <-result.previous:
		case <-ctx.Done():
			return ctx.Err()
		case <-s.done:
			return ErrClosed
		}
	}
}

func (s *Session) waitReplacement(ctx context.Context, settled <-chan struct{}) error {
	if settled == nil {
		return nil
	}
	wait := time.NewTimer(s.interruptWait())
	defer wait.Stop()
	select {
	case <-settled:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	case <-wait.C:
		return fmt.Errorf("%w: previous execution is still settling", ErrBusy)
	}
}

func (s *Session) endReplacement() {
	_ = change(context.Background(), s, func(st *state) error {
		close(st.replacing)
		st.replacing = nil
		return nil
	})
}

func (st *state) applyUpdate(cfg *settings.Config, update UpdateOptions) (Snapshot, error) {
	if err := st.confirmToolPublication(); err != nil {
		return Snapshot{}, err
	}
	m := st.managed
	meta, b := cloneMetadata(m.metadata), m.binding
	if update.Agent != nil {
		meta.SystemPrompt, meta.Tools, meta.Thinking, meta.ReasoningEffort, meta.Yolo, meta.MaxTurns = nil, nil, nil, nil, nil, nil
		meta.ModelID, meta.ModelName, meta.ProviderName = nil, nil, nil
		var err error
		b, err = m.service.initialBinding(cfg, &meta, update.Agent, Override{}, false, m.id)
		if err != nil {
			return Snapshot{}, err
		}
		meta.Tools = ptr(b.template.Tools)
		meta.ModelID, meta.ModelName, meta.ProviderName = nonempty(b.model.ID), ptr(b.model.Name), ptr(b.model.ProviderName)
	}
	if err := b.applyOverride(cfg, &meta, Override{ModelID: update.ModelID, Tools: update.Tools, Effort: update.ReasoningEffort, Yolo: update.Yolo}); err != nil {
		return Snapshot{}, err
	}
	if update.Agent != nil && meta.Creation != nil {
		meta.Creation.TemplateName = copyPtr(meta.TemplateName)
		meta.Creation.ModelID = copyPtr(meta.ModelID)
	}
	if update.ToolsAdd != nil || update.ToolsRemove != nil {
		selected := slices.Clone(b.window.Selected)
		additions := slices.Clone(value(update.ToolsAdd))
		for i, ref := range additions {
			additions[i] = tools.CanonicalRef(ref)
		}
		for _, ref := range value(update.ToolsRemove) {
			ref = tools.CanonicalRef(ref)
			if !slices.Contains(additions, ref) {
				selected = slices.DeleteFunc(selected, func(v string) bool { return v == ref })
			}
		}
		for _, ref := range additions {
			if !slices.Contains(selected, ref) {
				selected = append(selected, ref)
			}
		}
		meta.Tools = ptr(selected)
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
	changedTools := update.Agent != nil || update.Tools != nil || update.ToolsAdd != nil || update.ToolsRemove != nil
	if err := st.commitBinding(meta, b, changedTools, update.Agent != nil && update.Tools == nil); err != nil {
		return Snapshot{}, err
	}
	snapshot := st.snapshot(m.id)
	if update.Agent != nil {
		st.resetDreamProgress()
	}
	st.publish(update.StateEvent(snapshot, b.model, b.template.Name))
	st.changed()
	return snapshot, nil
}

// StateEvent projects only the fields affected by this live update.
func (update UpdateOptions) StateEvent(snapshot Snapshot, model settings.ModelRef, agent string) Event {
	fields := map[string]any{}
	if update.ModelID != nil || update.Agent != nil {
		fields["model"], fields["model_id"], fields["provider_name"], fields["model_display_name"] = model.Name, nonempty(model.ID), model.ProviderName, model.Spec.VisibleDisplayName()
	}
	if update.Thinking != nil || update.Agent != nil {
		fields["thinking"] = snapshot.Execution.EffectiveThinking
	}
	if update.ReasoningEffort != nil || update.Agent != nil {
		fields["reasoning_effort"] = snapshot.Execution.EffectiveEffort
	}
	if update.Yolo != nil || update.Agent != nil {
		fields["yolo"] = snapshot.Execution.Yolo
	}
	if update.Title != nil {
		fields["title"] = snapshot.Metadata.SessionName
	}
	if update.Agent != nil {
		fields["agent"] = agent
	}
	return Event{Type: "session_state_changed", SessionID: snapshot.ID, Data: fields}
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
