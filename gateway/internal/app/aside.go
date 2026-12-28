package app

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net/http"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/observability/metrics"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/turn"
)

const btwPrompt = `## This is a side question. It is NOT part of the main task and must not change it.
## Answer directly from the conversation above. Do NOT call any tools.
## The tool definitions in this request are visible only because the request shares
## the main conversation's prompt prefix (prompt cache); they are disabled.
## Any tool call you emit is ignored.

<aside-question>
`

func (s *sessionTransport) aside(w http.ResponseWriter, r *http.Request) {
	var body struct {
		SessionID *string `json:"session_id"`
		Content   *string `json:"content"`
		RequestID *string `json:"request_id"`
	}
	if err := httpapi.DecodeJSON(w, r, &body); err != nil {
		var problem *httpapi.Error
		if errors.As(err, &problem) && problem.Status == 400 && strings.HasPrefix(problem.Detail, "content must be UTF-8") {
			problem.Detail = "aside question must be UTF-8 encodable (lone surrogates are not valid UTF-8)"
		}
		httpapi.WriteError(w, err)
		return
	}
	if body.SessionID == nil || body.Content == nil {
		httpapi.WriteError(w, &httpapi.Error{Status: 422, Detail: "session_id and content are required"})
		return
	}
	if _, err := s.service.ResolveSession(r.Context(), *body.SessionID); err != nil {
		httpapi.WriteError(w, sessionError(err))
		return
	}
	question := strings.TrimSpace(*body.Content)
	if question == "" {
		httpapi.WriteError(w, &httpapi.Error{Status: 400, Detail: "aside question must not be empty"})
		return
	}
	var id string
	if body.RequestID != nil {
		id = *body.RequestID
	} else {
		var bytes [16]byte
		rand.Read(bytes[:])
		id = hex.EncodeToString(bytes[:])
	}
	tail := btwPrompt + question + "\n</aside-question>"
	result, err := s.service.Aside(r.Context(), *body.SessionID, id, "btw", conversation.Message{Role: conversation.RoleUser, Content: &tail})
	if err != nil {
		var problem *httpapi.Error
		if translated := sessionError(err); errors.As(translated, &problem) {
			httpapi.WriteError(w, translated)
		} else {
			httpapi.WriteError(w, &httpapi.Error{Status: 500, Detail: "aside failed: " + err.Error()})
		}
		return
	}
	httpapi.WriteJSON(w, 200, map[string]any{
		"ok": true, "request_id": id, "content": result.Content, "stop_reason": result.StopReason,
		"tools_ignored": result.ToolsIgnored, "cache_expected_tokens": result.CacheExpected,
		"cache_verdict": result.CacheVerdict, "duration_ms": result.DurationMS,
		"usage": map[string]json.Number{"prompt_tokens": result.Usage.PromptTokenCount(),
			"completion_tokens": result.Usage.CompletionTokenCount(), "cached_tokens": result.Usage.CachedTokenCount()},
	})
}

func (d Dependencies) bindAside(runner *turn.Runner) session.RunAside {
	return d.Metrics.runAside(func(ctx context.Context, request session.AsideRequest, delta func(string, string)) (session.AsideResult, error) {
		return runner.Aside(ctx, request, d.turnBinding(request.SessionID, request.Execution), delta)
	})
}

func (m *gatewayMetrics) runAside(run session.RunAside) session.RunAside {
	m.registry.Add(metrics.DreamStarted, 0)
	for _, purpose := range []string{"btw", "dream", "other"} {
		m.registry.Add(metrics.AsideStarted, 0, purpose)
		for _, outcome := range []string{"success", "error", "cancelled"} {
			m.registry.Add(metrics.AsideFinished, 0, purpose, outcome)
		}
	}
	return func(ctx context.Context, request session.AsideRequest, delta func(string, string)) (session.AsideResult, error) {
		purpose := request.Purpose
		if purpose != "btw" && purpose != "dream" {
			purpose = "other"
		}
		m.registry.Add(metrics.AsideStarted, 1, purpose)
		result, err := run(metricsCorrelation(ctx, request.SessionID, request.RequestID), request, delta)
		outcome := "success"
		if errors.Is(err, session.ErrAsideInterrupted) {
			outcome = "cancelled"
		} else if err != nil {
			outcome = "error"
		}
		m.registry.Add(metrics.AsideFinished, 1, purpose, outcome)
		return result, err
	}
}
