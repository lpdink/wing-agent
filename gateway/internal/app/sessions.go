package app

import (
	"context"
	"errors"
	"net/http"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/provider"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
)

type sessionTransport struct {
	remote          *remoteTools
	ctx             context.Context
	service         *session.Service
	config          func() *settings.Config
	providerOptions func(string) (provider.Options, bool)
}

func (s *sessionTransport) CheckMessageSession(ctx context.Context, id string) error {
	_, err := s.service.ResolveSession(ctx, id)
	return sessionError(err)
}

func (s *sessionTransport) Post(ctx context.Context, message httpapi.Message) error {
	input := session.Input{Content: message.Content, RequestID: message.RequestID, Media: message.Media,
		Directed: message.ToolCallID != nil, OriginProvided: message.OriginSessionID != nil}
	if message.OriginSessionID != nil {
		input.OriginSessionID = *message.OriginSessionID
	}
	if message.ToolCallID != nil {
		input.ToolCallID = *message.ToolCallID
	}
	if len(message.ScopedTools) > 0 {
		if err := s.remote.scope(message, &input); err != nil {
			return &httpapi.Error{Status: http.StatusBadRequest, Detail: err.Error()}
		}
	}
	err := s.service.Post(ctx, message.SessionID, input)
	if errors.Is(err, session.ErrInactiveAsk) {
		return feedbackError(message.Client)
	}
	return sessionError(err)
}

func (s *sessionTransport) Subscribe(ctx context.Context, client *httpapi.Client, id string, replay bool, kinds []string) error {
	if client.Context().Err() != nil || s.ctx.Err() != nil {
		return &httpapi.Error{Status: 400, Detail: "client not connected"}
	}
	key := client.WatcherKey(true)
	err := s.service.Subscribe(ctx, client.Context(), id, key, replay, kinds, func(events ...session.Event) bool {
		batch := make([]httpapi.Event, 0, len(events))
		for _, event := range events {
			batch = append(batch, httpapi.Event{Type: event.Type, Value: event.Wire()})
		}
		return client.Enqueue(batch...)
	})
	if err != nil && client.Context().Err() != nil {
		return &httpapi.Error{Status: 400, Detail: "client not connected"}
	}
	return sessionError(err)
}

func (s *sessionTransport) Unsubscribe(ctx context.Context, client *httpapi.Client, id string) {
	if key := client.WatcherKey(false); key != "" && client.Context().Err() == nil {
		s.service.Unsubscribe(ctx, id, key)
	}
}

func (s *sessionTransport) register(router *httpapi.Router) {
	router.HandleFunc(http.MethodGet, "/api/session/status", s.status)
	router.HandleFunc(http.MethodPost, "/api/session/create", s.create)
	router.HandleFunc(http.MethodPost, "/api/session/resume", s.resume)
	router.HandleFunc(http.MethodPost, "/api/session/fork", s.fork)
	router.HandleFunc(http.MethodPost, "/api/session/update", s.update)
	router.HandleFunc(http.MethodPost, "/api/session/tag", s.tag)
	router.HandleFunc(http.MethodPost, "/api/session/compact", s.compact)
	router.HandleFunc(http.MethodPost, "/api/session/aside", s.aside)
	router.HandleFunc(http.MethodPost, "/api/session/interrupt", s.interrupt)
	router.HandleFunc(http.MethodPost, "/api/session/release", s.release)
	router.HandleFunc(http.MethodPost, "/api/session/rewind", s.rewind)
	router.HandleFunc(http.MethodPost, "/api/session/archive", s.archive)
	router.HandleFunc(http.MethodGet, "/api/session/list", s.list)
	router.HandleFunc(http.MethodGet, "/api/session/get", s.get)
	router.HandleFunc(http.MethodGet, "/api/session/info", s.info)
	router.HandleFunc(http.MethodGet, "/api/session/branches", s.branches)
	router.HandleFunc(http.MethodGet, "/api/session/archive", s.listArchived)
}

func (s *sessionTransport) create(w http.ResponseWriter, r *http.Request) {
	var body struct {
		ID              *string          `json:"session_id"`
		ParentSessionID *string          `json:"parent_session_id"`
		Template        *string          `json:"template_name"`
		Workspace       *string          `json:"workspace"`
		Backend         *string          `json:"backend"`
		Title           *string          `json:"title"`
		Thinking        *bool            `json:"thinking"`
		Tags            []string         `json:"tags"`
		Override        session.Override `json:"agent"`
	}
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	snap, err := s.service.Create(r.Context(), session.CreateOptions{
		ID: body.ID, ParentSessionID: body.ParentSessionID, Template: body.Template,
		Workspace: body.Workspace, Backend: body.Backend, Tags: body.Tags, Override: body.Override,
		Title: body.Title, Thinking: body.Thinking,
	})
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	template := ""
	if snap.Metadata.TemplateName != nil {
		template = *snap.Metadata.TemplateName
	}
	httpapi.WriteJSON(w, 200, struct {
		ID        string  `json:"session_id"`
		Template  string  `json:"template_name"`
		Workspace *string `json:"workspace"`
		Backend   string  `json:"backend"`
		ParentID  *string `json:"parent_session_id"`
		Title     *string `json:"title"`
	}{snap.ID, template, snap.Metadata.Workspace, snap.Backend, snap.Metadata.ParentSessionID, snap.Metadata.SessionName})
}

func (s *sessionTransport) resume(w http.ResponseWriter, r *http.Request) {
	var body struct {
		ID       *string          `json:"session_id"`
		Override session.Override `json:"agent"`
	}
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	if body.ID == nil {
		httpapi.WriteError(w, &httpapi.Error{Status: 422, Detail: "Field required: session_id"})
		return
	}
	snap, err := s.service.Resume(r.Context(), *body.ID, body.Override)
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	httpapi.WriteJSON(w, 200, struct {
		ID        string  `json:"session_id"`
		Template  *string `json:"template_name"`
		Workspace *string `json:"workspace"`
	}{snap.ID, snap.Metadata.TemplateName, snap.Metadata.Workspace})
}

func (s *sessionTransport) get(w http.ResponseWriter, r *http.Request) {
	id := httpapi.LastQueryValue(httpapi.ParseQuery(r.URL.RawQuery), "session_id")
	if id == nil {
		httpapi.WriteError(w, &httpapi.Error{Status: 422, Detail: "Field required: session_id"})
		return
	}
	snap, err := s.service.Get(r.Context(), *id)
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	httpapi.WriteJSON(w, 200, struct {
		ID        string                       `json:"session_id"`
		Name      *string                      `json:"name"`
		Template  *string                      `json:"template_name"`
		Workspace *string                      `json:"workspace"`
		Status    string                       `json:"status"`
		Messages  []conversation.ReplayMessage `json:"messages"`
		Agent     map[string]any               `json:"agent"`
	}{snap.ID, snap.Metadata.SessionName, snap.Metadata.TemplateName, snap.Metadata.Workspace, snap.Status, snap.Replay, snap.AgentInfo()})
}

func (s *sessionTransport) status(w http.ResponseWriter, r *http.Request) {
	id := httpapi.LastQueryValue(httpapi.ParseQuery(r.URL.RawQuery), "session_id")
	if id == nil {
		httpapi.WriteError(w, requiredSessionField("session_id"))
		return
	}
	status, err := s.service.Status(r.Context(), *id)
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	httpapi.WriteJSON(w, http.StatusOK, status)
}

func (s *sessionTransport) info(w http.ResponseWriter, r *http.Request) {
	id := httpapi.LastQueryValue(httpapi.ParseQuery(r.URL.RawQuery), "session_id")
	if id == nil {
		httpapi.WriteError(w, &httpapi.Error{Status: 422, Detail: "Field required: session_id"})
		return
	}
	snap, err := s.service.Get(r.Context(), *id)
	if err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	exec, meta := snap.Execution, snap.Metadata
	if s.providerOptions != nil {
		if active, ok := s.providerOptions(exec.Model.ProviderName); ok {
			exec.ProviderURL = active.APIURL
			if exec.Thinking == nil {
				exec.EffectiveThinking = active.Thinking
			}
			if exec.Effort == nil {
				exec.EffectiveEffort = nonemptyString(active.ReasoningEffort)
			}
		}
	}
	var window, keepRecent int64
	if exec.Limits != nil {
		window, keepRecent = exec.Limits.WindowTokens, exec.Limits.KeepRecentTokens
	}
	usage := storage.SessionUsage{}
	if meta.Usage != nil {
		usage = *meta.Usage
	}
	tagMeta := meta.TagMeta
	if tagMeta == nil {
		tagMeta = map[string]storage.TagMeta{}
	}
	httpapi.WriteJSON(w, 200, map[string]any{
		"model": exec.Model.Name, "model_id": nonemptyString(exec.Model.ID), "provider_name": nonemptyString(exec.Model.ProviderName),
		"model_display_name": exec.Model.Spec.DisplayName, "api_url": exec.ProviderURL, "tools": snap.AgentInfo()["tools"],
		"total_tokens": snap.Stats.Tokens, "context_window_tokens": window,
		"thinking": exec.EffectiveThinking, "reasoning_effort": exec.EffectiveEffort, "yolo": exec.Yolo,
		"session_name": meta.SessionName, "workdir": meta.Workspace, "parent_session_id": meta.ParentSessionID,
		"last_turn_end": meta.LastTurnEnd, "last_turn_subtype": meta.LastTurnSubtype, "status": snap.Status,
		"context_stats": map[string]any{"message_count": snap.Stats.MessageCount, "total_tokens": snap.Stats.Tokens},
		"template_name": meta.TemplateName, "keep_recent_tokens": keepRecent,
		"system_prompt": exec.System.Compose().Text(), "skills_info": snap.SkillsInfo, "skills": snap.Skills, "rules": snap.Rules,
		"tags":     append([]string{}, meta.Tags...),
		"tag_meta": tagMeta, "usage": usage,
	})
}

func (s *sessionTransport) interrupt(w http.ResponseWriter, r *http.Request) {
	var body struct {
		ID *string `json:"session_id"`
	}
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	if body.ID == nil {
		httpapi.WriteError(w, &httpapi.Error{Status: 422, Detail: "Field required: session_id"})
		return
	}
	if err := s.service.Interrupt(r.Context(), *body.ID); err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	httpapi.WriteJSON(w, 200, httpapi.OK{OK: true})
}

func (s *sessionTransport) workspace(ctx context.Context, id string) (string, error) {
	workspace, err := s.service.ReadWorkspace(ctx, id)
	if err != nil {
		return "", sessionError(err)
	}
	if workspace == nil {
		return "", nil
	}
	return *workspace, nil
}

func feedbackError(client *httpapi.Client) error {
	rejection := &httpapi.Error{Status: 400, Detail: session.ErrInactiveAsk.Error()}
	if client != nil {
		rejection.Code = "feedback_waiter_inactive"
	}
	return rejection
}

func sessionError(err error) error {
	if err == nil {
		return nil
	}
	switch {
	case errors.Is(err, storage.ErrMetadataUnavailable):
		return &httpapi.Error{Status: http.StatusInternalServerError, Detail: "Cannot read session metadata.json. Check file permissions and repair or restore the file before retrying."}
	case errors.Is(err, session.ErrArchived):
		detail := err.Error()
		if !strings.Contains(detail, "restore") {
			detail = strings.TrimSuffix(detail, ": "+session.ErrArchived.Error()) + "; restore it before use"
		}
		return &httpapi.Error{Status: 404, Code: "session_archived", Detail: detail}
	case errors.Is(err, session.ErrNotFound):
		return &httpapi.Error{Status: 404, Detail: "session not found"}
	case errors.Is(err, session.ErrBusy), errors.Is(err, session.ErrUncertainHistory), errors.Is(err, session.ErrAsideInterrupted):
		return &httpapi.Error{Status: 409, Code: "conflict", Detail: err.Error()}
	case errors.Is(err, session.ErrInvalidInput), errors.Is(err, session.ErrEmptyInput),
		errors.Is(err, session.ErrInactiveAsk), errors.Is(err, session.ErrUnsupported), errors.Is(err, session.ErrDuplicateRequest):
		return &httpapi.Error{Status: 400, Detail: err.Error()}
	default:
		return err
	}
}
