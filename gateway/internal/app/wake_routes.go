package app

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/wake"
)

// newWakeSessionService wires committed session facts and archive notifications
// before either service starts. The caller starts and stops the wake worker and
// owns the session service and shared database.
func newWakeSessionService(ctx context.Context, deps Dependencies, options session.Options) (*session.Service, wakeRoutes) {
	ports := &wakeSessions{files: deps.Storage}
	var db wake.DB
	if deps.DB != nil {
		db = deps.DB
	}
	logger := deps.Logger
	if logger == nil {
		logger = slog.Default()
	}
	wakes := wakeRoutes{wake.New(db, ports, wake.Options{Logger: logger})}
	onEvent, onArchive := options.OnEvent, options.OnArchive
	options.OnEvent = func(event session.Event) {
		wakes.observe(event, logger)
		if onEvent != nil {
			onEvent(event)
		}
	}
	options.OnArchive = func(id string, automatic bool) {
		wakes.CancelForSession(ctx, id)
		if onArchive != nil {
			onArchive(id, automatic)
		}
	}
	ports.service = session.NewService(ctx, options)
	return ports.service, wakes
}

type wakeSessions struct {
	service *session.Service
	files   *storage.FileStore
}

var _ wake.SessionPorts = (*wakeSessions)(nil)

func (s *wakeSessions) ResolveSession(ctx context.Context, id string) (string, error) {
	key, err := s.service.ResolveSession(ctx, id)
	if errors.Is(err, session.ErrArchived) && s.files != nil && key == "" {
		archived, lookupErr := s.files.ResolveArchivedID(id)
		if lookupErr != nil {
			return "", lookupErr
		}
		key = archived
	}
	return key, wakeSessionError(err)
}

func (s *wakeSessions) SessionWillRunAgain(ctx context.Context, id string) (bool, error) {
	pending, err := s.service.SessionWillRunAgain(ctx, id)
	return pending, wakeSessionError(err)
}

func (s *wakeSessions) Post(ctx context.Context, id, content, requestID, originID string) error {
	if ctx.Err() != nil {
		return wake.ErrClosing
	}
	return wakeSessionError(s.service.Post(ctx, id, session.Input{
		Content: content, RequestID: requestID, OriginSessionID: originID, Sender: conversation.SenderWake,
	}))
}

func wakeSessionError(err error) error {
	switch {
	case errors.Is(err, session.ErrNotFound):
		return wake.ErrNotFound
	case errors.Is(err, session.ErrArchived):
		return wake.ErrArchived
	default:
		return err
	}
}

type wakeRoutes struct{ *wake.Service }

func (s wakeRoutes) observe(event session.Event, logger *slog.Logger) {
	switch data := event.Data.(type) {
	case session.Result:
		if event.Type != "turn_result" {
			return
		}
		subtype := data.Subtype
		if subtype == "" {
			subtype = "success"
			if data.Err != nil {
				subtype = "error_during_execution"
			}
		}
		s.ObserveTurnResult(wake.TurnResult{
			SessionID: event.SessionID, RequestID: event.RequestID, Subtype: subtype, NumTurns: data.Rounds,
			DurationMS: data.DurationMS, Result: data.Text, WillRunAgain: event.WillRunAgain,
		})
	case session.Question:
		if event.Type != "ask" {
			return
		}
		var questions []wake.Question
		if err := json.Unmarshal(data.Questions, &questions); err != nil {
			logger.Warn("decode live wake questions", "session_id", event.SessionID, "tool_call_id", data.ToolCallID, "error", err)
			return
		}
		s.ObserveAsk(wake.Ask{SessionID: event.SessionID, ToolCallID: data.ToolCallID, Questions: questions})
	}
}

func (s wakeRoutes) register(router *httpapi.Router) {
	router.HandleFunc(http.MethodPost, "/api/wake/create", s.create)
	router.HandleFunc(http.MethodGet, "/api/wake/list", s.list)
	router.HandleFunc(http.MethodPost, "/api/wake/cancel", s.cancel)
}

func (s wakeRoutes) create(w http.ResponseWriter, r *http.Request) {
	var body wake.CreateRequest
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	registration, err := body.Registration()
	if err != nil {
		httpapi.WriteError(w, wakeAPIError(err))
		return
	}
	created, err := s.Create(r.Context(), registration, "gateway")
	if err != nil {
		httpapi.WriteError(w, wakeAPIError(err))
		return
	}
	httpapi.WriteJSON(w, http.StatusOK, wake.CreateResponse{
		Wake: wake.Project(created.Trigger, time.Local), Created: created.Created,
	})
}

func (s wakeRoutes) list(w http.ResponseWriter, r *http.Request) {
	all, err := parseWakeAll(r.URL.RawQuery)
	if err != nil {
		httpapi.WriteError(w, &httpapi.Error{
			Status: http.StatusUnprocessableEntity,
			Detail: "Input should be a valid boolean, unable to interpret input",
		})
		return
	}
	httpapi.WriteJSON(w, http.StatusOK, wake.ProjectList(s.List(r.Context(), all), time.Local))
}

func parseWakeAll(query string) (bool, error) {
	// The Python route uses the last value, including malformed values that
	// url.ParseQuery discards. Only ampersands separate its query parameters.
	last := "false"
	for field := range strings.SplitSeq(query, "&") {
		name, value, _ := strings.Cut(field, "=")
		if name, err := url.QueryUnescape(name); err == nil && name == "all" {
			last = value
		}
	}
	value, err := url.QueryUnescape(last)
	if err != nil {
		return false, err
	}
	return wake.ParseAll(value)
}

func (s wakeRoutes) cancel(w http.ResponseWriter, r *http.Request) {
	var body wake.CancelRequest
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	if body.ID == nil {
		httpapi.WriteError(w, &httpapi.Error{Status: http.StatusUnprocessableEntity, Detail: "Field required: id"})
		return
	}
	canceled, err := s.Cancel(r.Context(), *body.ID)
	if err != nil {
		httpapi.WriteError(w, wakeAPIError(err))
		return
	}
	httpapi.WriteJSON(w, http.StatusOK, wake.CancelResponse{OK: true, Canceled: canceled})
}

func wakeAPIError(err error) error {
	var status int
	switch {
	case errors.Is(err, wake.ErrValidation):
		status = http.StatusUnprocessableEntity
	case errors.Is(err, wake.ErrCycle):
		return &httpapi.Error{Status: http.StatusConflict, Code: "wake_cycle", Detail: err.Error()}
	case errors.Is(err, wake.ErrInvalid):
		status = http.StatusBadRequest
	case errors.Is(err, wake.ErrNotFound), errors.Is(err, wake.ErrArchived):
		status = http.StatusNotFound
	case errors.Is(err, wake.ErrUnavailable):
		status = http.StatusServiceUnavailable
	default:
		return err
	}
	return &httpapi.Error{Status: status, Detail: err.Error()}
}
