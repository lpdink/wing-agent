package app

import (
	"fmt"
	"net/http"
	"path/filepath"
	"slices"
	"strings"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/httpapi"
	"github.com/lpdink/wing-agent/gateway/internal/session"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

type resolveAgentRequest struct {
	Template  *string          `json:"template"`
	Agent     session.Override `json:"agent"`
	Thinking  *bool            `json:"thinking"`
	Workspace *string          `json:"workspace"`
}

type resolvedAgent struct {
	TemplateName        string   `json:"template_name"`
	Model               string   `json:"model"`
	ModelID             *string  `json:"model_id"`
	ProviderName        *string  `json:"provider_name"`
	ModelDisplayName    *string  `json:"model_display_name"`
	APIURL              string   `json:"api_url"`
	Thinking            bool     `json:"thinking"`
	ReasoningEffort     *string  `json:"reasoning_effort"`
	Yolo                bool     `json:"yolo"`
	Tools               []string `json:"tools"`
	ContextWindowTokens int      `json:"context_window_tokens"`
	KeepRecentTokens    int      `json:"keep_recent_tokens"`
	SystemPrompt        string   `json:"system_prompt"`
	SkillsInfo          string   `json:"skills_info"`
	Skills              []string `json:"skills"`
	Rules               []string `json:"rules"`
}

func (a *App) resolveAgent(w http.ResponseWriter, r *http.Request) {
	var req resolveAgentRequest
	if err := httpapi.DecodeJSON(w, r, &req); err != nil {
		httpapi.WriteError(w, err)
		return
	}
	preview, err := a.previewAgent(a.state.Load().config, req)
	if err != nil {
		httpapi.WriteError(w, &httpapi.Error{Status: http.StatusBadRequest, Detail: err.Error()})
		return
	}
	httpapi.WriteJSON(w, http.StatusOK, preview)
}

func (a *App) previewAgent(cfg *settings.Config, req resolveAgentRequest) (resolvedAgent, error) {
	template, err := cfg.RequireAgent(req.Template)
	if err != nil {
		return resolvedAgent{}, err
	}
	const efforts = "low|medium|high|xhigh|max"
	if effort := req.Agent.Effort; effort != nil && !slices.Contains(strings.Split(efforts, "|"), *effort) {
		return resolvedAgent{}, fmt.Errorf("invalid effort '%s', expected: %s", *effort, efforts)
	}
	modelID := template.Model
	if req.Agent.ModelID != nil {
		modelID = *req.Agent.ModelID
	}
	model, err := cfg.RequireModel(modelID)
	if err != nil {
		return resolvedAgent{}, err
	}
	toolNames, err := previewTools(a.tools, template.Tools, req.Agent.Tools)
	if err != nil {
		return resolvedAgent{}, err
	}
	declared, _ := cfg.LookupProvider(model.ProviderName)
	apiURL, thinking, effort := declared.APIURL(), declared.ConfiguredThinking(), declared.ReasoningEffort
	if active, ok := a.pool.Peek(model.ProviderName); ok {
		apiURL, thinking = active.APIURL, active.Thinking
		effort = nil
		if active.ReasoningEffort != "" {
			effort = &active.ReasoningEffort
		}
	}
	if req.Thinking != nil {
		thinking = *req.Thinking
	}
	if req.Agent.Effort != nil {
		effort = req.Agent.Effort
	}
	yolo := cfg.Yolo()
	if template.Yolo != nil {
		yolo = *template.Yolo
	}
	if req.Agent.Yolo != nil {
		yolo = *req.Agent.Yolo
	}
	patterns := conversation.ResourcePatterns{Rules: template.Rules, Skills: template.Skills}
	if req.Workspace != nil && *req.Workspace != "" {
		patterns.Workspace = *req.Workspace
		if !filepath.IsAbs(patterns.Workspace) {
			patterns.Workspace = filepath.Join(a.cwd, patterns.Workspace)
		}
		if path, err := filepath.EvalSymlinks(patterns.Workspace); err == nil {
			patterns.Workspace = path
		}
	}
	resources, _ := conversation.LoadResources(patterns)
	base := template.SystemPrompt
	if req.Agent.SystemPrompt != nil {
		base = *req.Agent.SystemPrompt
	}
	appendText := ""
	if req.Agent.AppendSystemPrompt != nil {
		appendText = conversation.AppendSystemPrompt("", *req.Agent.AppendSystemPrompt)
	}
	skills := make([]string, 0, len(resources.Skills))
	for _, skill := range resources.Skills {
		skills = append(skills, skill.Name)
	}
	rules := make([]string, 0, len(resources.Rules))
	for _, rule := range resources.Rules {
		rules = append(rules, rule.Source.Path)
	}
	return resolvedAgent{
		TemplateName: template.Name, Model: model.Name, ModelID: &model.ID, ProviderName: &model.ProviderName,
		ModelDisplayName: model.Spec.VisibleDisplayName(), APIURL: apiURL, Thinking: thinking,
		ReasoningEffort: effort, Yolo: yolo, Tools: toolNames,
		ContextWindowTokens: model.Spec.ContextWindowTokens, KeepRecentTokens: model.Spec.KeepRecentTokens,
		SystemPrompt: resources.SystemPrompt(base, appendText).Compose().Text(),
		SkillsInfo:   resources.Info(patterns), Skills: skills, Rules: rules,
	}, nil
}

func previewTools(registry *tools.Registry, refs []string, override *[]string) ([]string, error) {
	var selected []tools.Binding
	if override != nil {
		var missing []string
		selected, missing = registry.ResolveRefs(*override)
		if len(missing) != 0 {
			return nil, fmt.Errorf("cannot resolve tool reference: '%s'", missing[0])
		}
	}
	baseline, _ := registry.ResolveRefs(refs)
	bound, err := tools.Bind(baseline)
	if err != nil {
		return nil, err
	}
	if override != nil {
		bound, err = tools.Bind(selected)
		if err != nil {
			return nil, err
		}
	}
	declarations := bound.Declarations()
	names := make([]string, 0, len(declarations))
	for _, tool := range declarations {
		names = append(names, tool.Name)
	}
	return names, nil
}
