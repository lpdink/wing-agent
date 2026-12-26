package app

import (
	"bytes"
	"encoding/json"
	"errors"
	"net/http"
	"time"

	"github.com/lpdink/wing-agent/gateway/internal/commands"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

// Serializing before transport authentication ensures a request queued during
// keyless repair observes the authorization policy committed by an earlier save.
func (a *App) serializeSettings(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodGet && (r.URL.Path == "/api/settings/get" || r.URL.Path == "/api/settings/status"):
		case r.Method == http.MethodPost && (r.URL.Path == "/api/settings/set" || r.URL.Path == "/api/system/reload"):
			controller := http.NewResponseController(w)
			_ = controller.SetReadDeadline(time.Now().Add(15 * time.Second))
			defer controller.SetReadDeadline(time.Time{})
		default:
			next.ServeHTTP(w, r)
			return
		}
		a.changes.Lock()
		defer a.changes.Unlock()
		next.ServeHTTP(w, r)
	})
}

func (a *App) register(router *httpapi.Router) {
	router.HandleFunc(http.MethodGet, "/api/settings/schema", a.schema)
	router.HandleFunc(http.MethodGet, "/api/settings/get", a.getSettings)
	router.HandleFunc(http.MethodGet, "/api/settings/status", a.settingsStatus)
	router.HandleFunc(http.MethodPost, "/api/settings/set", a.saveSettings)
	router.HandleFunc(http.MethodPost, "/api/system/reload", a.reloadSettings)
	router.HandleFunc(http.MethodGet, "/api/commands", a.listCommands)
	router.HandleFunc(http.MethodGet, "/api/models", a.listModels)
	router.HandleFunc(http.MethodGet, "/api/agents", a.listAgents)
	router.HandleFunc(http.MethodPost, "/api/agent/resolve", a.resolveAgent)
	router.HandleFunc(http.MethodGet, "/api/tools", a.listTools)
}

func (a *App) schema(w http.ResponseWriter, _ *http.Request) {
	httpapi.WriteJSON(w, http.StatusOK, settings.DescribeSchema(a.version, a.path))
}

func (a *App) readSettings() (settings.Document, bool) {
	current := a.state.Load()
	doc, err := a.docs.ReadDocument()
	if err != nil {
		doc = settings.Document{
			Values: map[string]any{}, Secrets: map[string]settings.SecretState{},
			Fingerprint: settings.AbsentFingerprint, ConfigPath: a.path,
			Problems: []settings.Problem{{Kind: settings.InvalidValue, Message: err.Error()}},
		}
	}
	doc.Problems = settings.MergeProblems(doc.Problems, current.problems)
	return doc, current.policy.Setup
}

func (a *App) getSettings(w http.ResponseWriter, _ *http.Request) {
	doc, setup := a.readSettings()
	httpapi.WriteJSON(w, http.StatusOK, struct {
		settings.Document
		Setup bool `json:"setup_mode"`
	}{doc, setup})
}

func (a *App) settingsStatus(w http.ResponseWriter, _ *http.Request) {
	current := a.state.Load()
	fingerprint, problems, err := a.docs.Status()
	if err != nil {
		problems = []settings.Problem{{Kind: settings.InvalidValue, Message: err.Error()}}
	}
	problems = settings.MergeProblems(problems, current.problems)
	setup := current.policy.Setup
	httpapi.WriteJSON(w, http.StatusOK, struct {
		Valid       bool               `json:"valid"`
		Setup       bool               `json:"setup_mode"`
		Problems    []settings.Problem `json:"problems"`
		Fingerprint string             `json:"fingerprint"`
	}{!setup && len(problems) == 0, setup, problems, fingerprint})
}

func (a *App) saveSettings(w http.ResponseWriter, r *http.Request) {
	var req struct {
		Document json.RawMessage `json:"document"`
		Base     *string         `json:"base"`
	}
	if err := httpapi.DecodeJSON(w, r, &req); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	decoder := json.NewDecoder(bytes.NewReader(req.Document))
	decoder.UseNumber()
	var document map[string]any
	if err := decoder.Decode(&document); err != nil || document == nil {
		httpapi.WriteError(w, &httpapi.Error{Status: 422, Detail: "document must be an object"})
		return
	}

	saved, err := a.docs.Save(document, req.Base)
	if err != nil {
		var conflict *settings.ConflictError
		if errors.As(err, &conflict) {
			httpapi.WriteError(w, &httpapi.Error{Status: 409, Code: "conflict", Detail: conflict.Error()})
		} else {
			httpapi.WriteError(w, &httpapi.Error{Status: 500, Detail: "failed to write config.yaml: " + err.Error()})
		}
		return
	}
	receipt := struct {
		settings.SaveResult
		Reload *reloadResult `json:"reload"`
		Exited bool          `json:"setup_mode_exited"`
	}{SaveResult: saved}
	if saved.OK {
		var outcome reloadResult
		if a.state.Load().policy.Setup {
			outcome = a.enterOperational(saved.Config)
			receipt.Exited = outcome.OK
			if !outcome.OK {
				a.setSetup([]settings.Problem{setupFailure(outcome)})
			}
		} else {
			outcome = a.reload(a.ctx, saved.Config)
		}
		receipt.Reload = &outcome
		a.broadcastSettingsChange(saved, receipt.Exited)
	}
	httpapi.WriteJSON(w, http.StatusOK, receipt)
}

func (a *App) broadcastSettingsChange(saved settings.SaveResult, exited bool) {
	const kind = "settings_changed"
	a.wire.Broadcast(httpapi.Event{Type: kind, Value: map[string]any{
		"type": kind, "timestamp": time.Now().Format("2006-01-02T15:04:05.999999"),
		"changed": saved.Changed, "restart_required": saved.RestartRequired,
		"setup_mode_exited": exited, "fingerprint": saved.Fingerprint,
		"target": map[string]any{"scope": "global", "client_ids": []string{}},
	}})
}

func (a *App) reloadSettings(w http.ResponseWriter, _ *http.Request) {
	httpapi.WriteJSON(w, http.StatusOK, a.reload(a.ctx, nil))
}

func (a *App) listCommands(w http.ResponseWriter, _ *http.Request) {
	httpapi.WriteJSON(w, http.StatusOK, struct {
		Commands []commands.Command `json:"commands"`
	}{a.state.Load().commands.List()})
}

func (a *App) listTools(w http.ResponseWriter, _ *http.Request) {
	httpapi.WriteJSON(w, http.StatusOK, struct {
		Tools []tools.Entry `json:"tools"`
	}{a.tools.List()})
}

func (a *App) listAgents(w http.ResponseWriter, _ *http.Request) {
	config := a.state.Load().config
	agents := config.Values().Agents
	names := make([]string, 0, len(agents))
	for _, agent := range agents {
		names = append(names, agent.Name)
	}
	httpapi.WriteJSON(w, http.StatusOK, struct {
		Agents  []string `json:"agents"`
		Default string   `json:"default_agent"`
	}{names, config.DefaultAgent().Name})
}

func (a *App) listModels(w http.ResponseWriter, _ *http.Request) {
	type providerModels struct {
		Provider string               `json:"provider"`
		Models   []settings.ModelSpec `json:"models"`
	}
	providers := []providerModels{}
	for _, group := range a.state.Load().config.ModelGroups() {
		models := make([]settings.ModelSpec, 0, len(group.Models))
		for _, ref := range group.Models {
			model := ref.Spec
			model.ID = &ref.ID
			models = append(models, model)
		}
		providers = append(providers, providerModels{group.Provider, models})
	}
	httpapi.WriteJSON(w, http.StatusOK, struct {
		Providers []providerModels `json:"providers"`
	}{providers})
}
