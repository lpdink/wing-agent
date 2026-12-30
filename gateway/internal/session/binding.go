package session

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"maps"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/lpdink/wing-agent/gateway/internal/conversation"
	"github.com/lpdink/wing-agent/gateway/internal/settings"
	"github.com/lpdink/wing-agent/gateway/internal/storage"
	"github.com/lpdink/wing-agent/gateway/internal/tools"
)

// Override contains explicit session options. Resume uses model, effort and tools.
type Override struct {
	ModelID            *string   `json:"model_id"`
	SystemPrompt       *string   `json:"system_prompt"`
	AppendSystemPrompt *string   `json:"append_system_prompt"`
	Tools              *[]string `json:"tools"`
	MaxTurns           *int      `json:"max_turns"`
	Effort             *string   `json:"effort"`
	Yolo               *bool     `json:"yolo"`
}

func (o Override) resume() Override {
	return Override{ModelID: o.ModelID, Tools: o.Tools, Effort: o.Effort}
}

// Execution is the model and tool binding captured at one session commit point.
// Use a fresh value for each model request or tool batch after a runtime update.
type Execution struct {
	Model             settings.ModelRef
	System            conversation.SystemPrompt
	SystemCache       []conversation.SystemCachePart
	Tools             tools.Snapshot
	toolWarning       string
	Declarations      []conversation.ToolDeclaration
	Workspace         string
	WorkDir           string
	Thinking          *bool
	Effort            *string
	Yolo              bool
	MaxTurns          *int
	Steer             bool
	Media             MediaAccess
	Limits            *conversation.CompactLimits
	EffectiveThinking bool
	EffectiveEffort   *string
	ProviderURL       string
}

type binding struct {
	pendingPublication   *pendingToolPublication
	recoveredPublication bool
	template             settings.AgentConfig
	model                settings.ModelRef
	limits               *conversation.CompactLimits
	resources            conversation.Resources
	tools                tools.Snapshot
	toolWarning          string
	executable           []conversation.ToolDeclaration
	declarations         conversation.Declarations
	workspace            string
	yolo                 bool
	steer                bool
}

func (s *Service) initialBinding(cfg *settings.Config, meta *storage.Metadata, templateName *string, override Override, restore bool) (binding, error) {
	if err := validateOverride(override); err != nil {
		return binding{}, err
	}
	if meta.Workspace != nil && !utf8.ValidString(*meta.Workspace) {
		return binding{}, invalidf("workspace must be UTF-8 encodable")
	}
	if restore {
		templateName = meta.TemplateName
	}
	var template settings.AgentConfig
	var err error
	missingTemplate := false
	if restore && templateName != nil {
		template, err = cfg.RequireAgent(templateName)
		if err != nil {
			// An explicit recorded template name missing from config binds only
			// recorded metadata; an absent name keeps the default-template path.
			// Deleted prompt, resources and max_turns are not reconstructed.
			template = settings.AgentConfig{Name: *templateName}
			missingTemplate = true
		}
	} else {
		template, err = cfg.RequireAgent(templateName)
		if err != nil {
			return binding{}, invalidf("%s", err)
		}
	}
	if !restore && override.Tools != nil {
		if err := s.validateTemplateTools(template); err != nil {
			return binding{}, err
		}
	}
	meta.TemplateName = ptr(template.Name)
	model, _ := cfg.LookupModel(template.Model)
	yolo := cfg.Values().Yolo
	if missingTemplate {
		yolo = false
	}
	b := binding{template: template, model: model, limits: modelLimits(model), workspace: runtimeWorkspace(value(meta.Workspace)), yolo: yolo}
	if template.Yolo != nil {
		b.yolo = *template.Yolo
	}
	if meta.Yolo != nil {
		b.yolo = *meta.Yolo
	}
	if ref, ok := recordedModel(cfg, *meta); ok {
		b.setModel(ref)
	}
	if err := b.applyOverride(cfg, meta, override); err != nil {
		return binding{}, err
	}
	var restoreLogger *slog.Logger
	if restore && override.Tools == nil {
		restoreLogger = s.options.Logger
	}
	if err := b.bindTools(s.options.Tools, meta.Tools, restoreLogger); err != nil {
		return binding{}, err
	}
	b.declarations = conversation.SyncDeclarations(b.executable)
	b.loadResources(value(meta.Workspace))
	return b, nil
}

func (s *Service) validateTemplateTools(template settings.AgentConfig) error {
	bindings, _ := s.options.Tools.ResolveRefs(template.Tools)
	if _, err := tools.Bind(bindings); err != nil {
		return invalidf("%s", err)
	}
	return nil
}

func (b *binding) loadResources(workspace string) {
	if workspace != "" {
		workspace = b.workspace
	}
	b.resources, _ = conversation.LoadResources(conversation.ResourcePatterns{
		Workspace: workspace, Rules: b.template.Rules, Skills: b.template.Skills,
	})
}

func validateOverride(o Override) error {
	for _, str := range []*string{o.ModelID, o.SystemPrompt, o.AppendSystemPrompt, o.Effort} {
		if str != nil && !utf8.ValidString(*str) {
			return invalidf("agent override must be UTF-8 encodable")
		}
	}
	return nil
}

func (b *binding) applyOverride(cfg *settings.Config, meta *storage.Metadata, o Override) error {
	if err := validateOverride(o); err != nil {
		return err
	}
	if o.ModelID != nil {
		ref, err := cfg.RequireModel(*o.ModelID)
		if err != nil {
			return invalidf("%s", err)
		}
		b.setModel(ref)
		meta.ModelID, meta.ModelName, meta.ProviderName = ptr(ref.ID), ptr(ref.Name), ptr(ref.ProviderName)
	}
	if o.SystemPrompt != nil {
		meta.SystemPrompt = copyPtr(o.SystemPrompt)
	}
	if o.AppendSystemPrompt != nil {
		if combined := conversation.AppendSystemPrompt(value(meta.AppendSystemPrompt), *o.AppendSystemPrompt); combined != "" {
			meta.AppendSystemPrompt = &combined
		}
	}
	if o.Tools != nil {
		meta.Tools = ptr(slices.Clone(*o.Tools))
	}
	if o.MaxTurns != nil {
		meta.MaxTurns = copyPtr(o.MaxTurns)
	}
	if o.Effort != nil {
		meta.ReasoningEffort = copyPtr(o.Effort)
	}
	if o.Yolo != nil {
		meta.Yolo = copyPtr(o.Yolo)
		b.yolo = *o.Yolo
	}
	b.steer = cfg.Values().Steer
	return nil
}

func (b *binding) setModel(ref settings.ModelRef) {
	b.model = ref
	if limits := modelLimits(ref); limits != nil {
		b.limits = limits
	}
}

func modelLimits(ref settings.ModelRef) *conversation.CompactLimits {
	if ref.Spec.ContextWindowTokens <= 0 {
		return nil
	}
	return &conversation.CompactLimits{WindowTokens: int64(ref.Spec.ContextWindowTokens), KeepRecentTokens: int64(ref.Spec.KeepRecentTokens)}
}

func recordedModel(cfg *settings.Config, meta storage.Metadata) (settings.ModelRef, bool) {
	if ref, ok := recordedTopLevelModel(cfg, meta); ok {
		return ref, true
	}
	if meta.Creation == nil {
		return settings.ModelRef{}, false
	}
	id := strings.TrimSpace(value(meta.Creation.ModelID))
	if id == "" {
		return settings.ModelRef{}, false
	}
	if ref, ok := cfg.LookupModel(id); ok {
		return ref, true
	}
	// Keep the recorded id visible instead of falling back to another template's model.
	return settings.ModelRef{Name: id}, true
}

// recordedTopLevelModel resolves explicit updates without consulting creation.
func recordedTopLevelModel(cfg *settings.Config, meta storage.Metadata) (settings.ModelRef, bool) {
	id := strings.TrimSpace(value(meta.ModelID))
	name := value(meta.ModelName)
	providerName := value(meta.ProviderName)
	if id == "" && name == "" {
		return settings.ModelRef{}, false
	}
	if id != "" {
		if ref, ok := cfg.LookupModel(id); ok {
			return ref, true
		}
		if name == "" {
			name = id
		}
	}
	if name != "" && providerName != "" {
		if provider, ok := cfg.LookupProvider(providerName); ok {
			spec, declared := provider.LookupModel(name)
			modelID := ""
			if declared {
				modelID = spec.EffectiveID()
			}
			return settings.ModelRef{ID: modelID, Name: name, ProviderName: providerName, Spec: spec}, true
		}
	}
	// Preserve recorded model facts when their declaration was removed.
	return settings.ModelRef{Name: name, ProviderName: providerName}, true
}

// templateModel is the display-only fallback for metadata without recorded model facts.
func templateModel(config *settings.Config, templateName *string) settings.ModelRef {
	if templateName == nil {
		model, _ := config.LookupModel(config.DefaultAgent().Model)
		return model
	}
	template, ok := config.LookupAgent(*templateName)
	if !ok {
		return settings.ModelRef{}
	}
	model, _ := config.LookupModel(template.Model)
	return model
}

// Scoped tools have no registry namespace and never enter the session binding.
func projectToolDeclarations(snapshot tools.Snapshot, namespaces map[string]string) ([]conversation.ToolDeclaration, error) {
	ordered := snapshot.Declarations()
	declarations := make([]conversation.ToolDeclaration, 0, len(ordered))
	for _, declaration := range ordered {
		schema, err := json.Marshal(struct {
			Type     string            `json:"type"`
			Function tools.Declaration `json:"function"`
		}{"function", declaration})
		if err != nil {
			return nil, err
		}
		declarations = append(declarations, conversation.ToolDeclaration{
			Namespace: namespaces[declaration.Name], Name: declaration.Name, OpenAI: schema,
		})
	}
	return declarations, nil
}

func (b *binding) bindTools(registry *tools.Registry, refs *[]string, restoreLogger *slog.Logger) error {
	requested := b.template.Tools
	if refs != nil {
		requested = *refs
	}
	bindings, missing := registry.ResolveRefs(requested)
	if restoreLogger == nil && refs != nil && len(missing) != 0 {
		return invalidf("cannot resolve tool reference: '%s'", missing[0])
	}
	snapshot, err := tools.Bind(bindings)
	var warning string
	// A recorded list caps permissions, even when none of its tools remain available.
	if restoreLogger != nil && refs != nil {
		if len(missing) != 0 {
			restoreLogger.Warn("Skipping unresolved recorded tools", "template", b.template.Name, "refs", missing)
			warning = fmt.Sprintf("Unavailable saved tools: %d (first: %.100q). Tools enabled: %d. Set a new tool list if needed.", len(missing), missing[0], len(bindings))
		}
		if err != nil {
			restoreLogger.Warn("Disabling conflicting recorded tools", "template", b.template.Name, "refs", requested, "error", err)
			warning = "Saved tool names conflict. No tools enabled. Set a new tool list to restore access."
			bindings = nil
			snapshot, err = tools.Bind(nil)
		}
	}
	if err != nil {
		return invalidf("%s", err)
	}
	namespaces := make(map[string]string, len(bindings))
	for _, tool := range bindings {
		entry := tool.Entry()
		namespaces[entry.LLMName] = entry.Namespace
	}
	declarations, err := projectToolDeclarations(snapshot, namespaces)
	if err != nil {
		return err
	}
	b.tools, b.executable, b.toolWarning = snapshot, declarations, warning
	return nil
}

func (b binding) execution(m *managedSession) Execution {
	effectiveThinking := true
	effort := copyPtr(m.metadata.ReasoningEffort)
	providerURL := ""
	model := b.model
	model.Spec.DisplayName = nil
	model.Spec.Capabilities.Vision = false
	if cfg, err := m.service.config(); err == nil {
		if provider, ok := cfg.LookupProvider(model.ProviderName); ok {
			spec, declared := provider.LookupModel(model.Name)
			model.Spec.DisplayName = spec.VisibleDisplayName()
			model.Spec.Capabilities.Vision = declared && spec.Capabilities.Vision
			providerURL = provider.APIURL()
			effectiveThinking = provider.ConfiguredThinking()
			if effort == nil {
				effort = provider.ReasoningEffort
			}
		}
	}
	if m.metadata.Thinking != nil {
		effectiveThinking = *m.metadata.Thinking
	}
	base := b.template.SystemPrompt
	if m.metadata.SystemPrompt != nil {
		base = *m.metadata.SystemPrompt
	}
	appendText := value(m.metadata.AppendSystemPrompt)
	maxTurns := b.template.MaxTurns
	if m.metadata.MaxTurns != nil {
		maxTurns = m.metadata.MaxTurns
	}
	workDir := ""
	if value(m.metadata.Workspace) != "" {
		workDir = b.workspace
	}
	return Execution{
		Model: model, System: b.resources.SystemPrompt(base, appendText), SystemCache: b.resources.CacheParts(base, appendText),
		Tools: b.tools, Declarations: b.declarations.Tools(), toolWarning: b.toolWarning,
		Workspace: b.workspace, WorkDir: workDir, Thinking: copyPtr(m.metadata.Thinking),
		Effort: copyPtr(m.metadata.ReasoningEffort), Yolo: b.yolo, MaxTurns: copyPtr(maxTurns), Steer: b.steer,
		Media: MediaAccess{store: m.store, id: m.id}, Limits: copyPtr(b.limits),
		EffectiveThinking: effectiveThinking, EffectiveEffort: effort, ProviderURL: providerURL,
	}
}

func (t *Turn) Execution(ctx context.Context) (Execution, error) {
	return invoke(ctx, t.session, func(st *state) (Execution, error) {
		if st.active != t {
			return Execution{}, ErrStaleTurn
		}
		if st.managed.binding.pendingPublication != nil {
			return Execution{}, errors.Join(ErrUncertainHistory, storage.ErrBindingUnconfirmed)
		}
		execution := st.managed.binding.execution(st.managed)
		if scope := t.scopedTools(); scope != nil {
			if err := scope.apply(st.managed, &execution); err != nil {
				return Execution{}, err
			}
		}
		return execution, nil
	})
}

func (s *Session) updateBinding(ctx context.Context, override Override, addTags []string) (Snapshot, error) {
	return invoke(ctx, s, func(st *state) (Snapshot, error) {
		noUpdate := override.ModelID == nil && override.Tools == nil && override.Effort == nil && len(addTags) == 0
		if noUpdate && st.managed.binding.pendingPublication == nil {
			return st.snapshot(s.id), nil
		}
		if st.closing {
			return Snapshot{}, ErrClosed
		}
		if st.replacing != nil {
			return Snapshot{}, ErrBusy
		}
		if err := st.confirmToolPublication(); err != nil {
			return Snapshot{}, err
		}
		if noUpdate {
			return st.snapshot(s.id), nil
		}
		cfg, err := st.managed.service.config()
		if err != nil {
			return Snapshot{}, err
		}
		meta, b := cloneMetadata(st.managed.metadata), st.managed.binding
		if _, _, err := applyTags(&meta, addTags, nil, time.Now()); err != nil {
			return Snapshot{}, err
		}
		if err := b.applyOverride(cfg, &meta, override); err != nil {
			return Snapshot{}, err
		}
		if err := st.commitBinding(meta, b, override.Tools != nil); err != nil {
			return Snapshot{}, err
		}
		st.changed()
		return st.snapshot(s.id), nil
	})
}

type pendingToolPublication struct {
	confirm func() error
	plan    conversation.HistoryPlan
	meta    storage.Metadata
	next    binding
}

func (st *state) confirmToolPublication() error {
	m := st.managed
	pending := m.binding.pendingPublication
	if pending == nil {
		return nil
	}
	if st.writeDone != nil {
		return ErrBusy
	}
	if err := pending.confirm(); err != nil {
		return errors.Join(ErrUncertainHistory, err)
	}
	if err := st.chain.Apply(pending.plan); err != nil {
		return err
	}
	// Accounting can advance in memory while an existing turn is unwinding.
	pending.meta.Usage = m.metadata.Usage
	pending.meta.LastTurnEnd = m.metadata.LastTurnEnd
	pending.meta.LastTurnSubtype = m.metadata.LastTurnSubtype
	pending.next.recoveredPublication = true
	m.metadata, m.binding = pending.meta, pending.next
	st.refreshHistory("")
	st.changed()
	return nil
}

func (st *state) commitBinding(meta storage.Metadata, next binding, changeTools bool) error {
	if changeTools {
		if err := st.commitToolChange(meta, &next); err != nil {
			return err
		}
	} else if err := st.saveMetadata(meta); err != nil {
		return err
	}
	st.managed.binding = next
	return nil
}

func (st *state) commitToolChange(meta storage.Metadata, next *binding) error {
	if st.writeDone != nil {
		return ErrBusy
	}
	m := st.managed
	if err := next.bindTools(m.service.options.Tools, meta.Tools, nil); err != nil {
		return err
	}
	// A retry can arrive after the original reminder has just been confirmed.
	if m.binding.recoveredPublication && next.template.Name == m.binding.template.Name &&
		slices.EqualFunc(next.executable, m.binding.executable, func(a, b conversation.ToolDeclaration) bool {
			return a.Namespace == b.Namespace && a.Name == b.Name && bytes.Equal(a.OpenAI, b.OpenAI)
		}) {
		next.declarations = m.binding.declarations
		next.recoveredPublication = true
		if reflect.DeepEqual(meta, m.metadata) {
			return nil
		}
		return st.saveMetadata(meta)
	}
	next.recoveredPublication = false
	declarations, reminder, err := next.declarations.PlanToolChange(st.chain.Window(), next.executable)
	if err != nil {
		return err
	}
	next.declarations = declarations
	if reminder == nil {
		return st.saveMetadata(meta)
	}
	plan, err := st.chain.PlanAppend([]conversation.Node{{Message: reminder}}, messageID, stamp(time.Now()))
	if err != nil {
		return err
	}
	committer, ok := m.log.(interface {
		CommitBinding(storage.Metadata, []json.RawMessage) (storage.WriteResult, error)
	})
	if !ok {
		return fmt.Errorf("commit tool binding: %w", ErrUnsupported)
	}
	records, err := plan.Records()
	if err != nil {
		return err
	}
	lines, err := encodeHistoryRecords(records)
	if err != nil {
		return err
	}
	result, err := committer.CommitBinding(meta, lines)
	if result == storage.Indeterminate && errors.Is(err, storage.ErrBindingUnconfirmed) {
		if confirmer, ok := m.log.(interface{ ConfirmBinding() error }); ok {
			m.binding.pendingPublication = &pendingToolPublication{confirm: confirmer.ConfirmBinding, plan: plan, meta: meta, next: *next}
		}
	}
	if err := historyWriteError(result, err); err != nil {
		return err
	}
	if err := st.chain.Apply(plan); err != nil {
		return err
	}
	m.metadata = meta
	return nil
}

func runtimeWorkspace(workspace string) string {
	if cwd, err := filepath.Abs(workspace); err == nil {
		if resolved, err := filepath.EvalSymlinks(cwd); err == nil {
			return resolved
		}
		return cwd
	}
	cwd, _ := os.Getwd()
	return cwd
}

func ptr[T any](v T) *T { return &v }
func value[T any](v *T) (zero T) {
	if v != nil {
		return *v
	}
	return zero
}
func copyPtr[T any](v *T) *T {
	if v != nil {
		return ptr(*v)
	}
	return nil
}

func cloneMetadata(meta storage.Metadata) storage.Metadata {
	// The owner replaces scalar pointers and uses copy-on-write on collections.
	meta.Tags = slices.Clone(meta.Tags)
	meta.TagMeta = maps.Clone(meta.TagMeta)
	return meta
}

// skillsInfo renders the loaded resource snapshot, using the patterns bound
// when this agent was installed and any resources loaded since then.
func (b binding) skillsInfo() string {
	return b.resources.Info(conversation.ResourcePatterns{Rules: b.template.Rules, Skills: b.template.Skills})
}
