package session

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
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
	SelectedTools     []string
	toolConflict      string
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
	selected             []string
	toolConflict         string
	restoreConflict      bool
	executable           []conversation.ToolDeclaration
	declarations         conversation.Declarations
	workspace            string
	yolo                 bool
	steer                bool
}

func (s *Service) initialBinding(cfg *settings.Config, meta *storage.Metadata, templateName *string, override Override, restore bool, sessionID string) (binding, error) {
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
			s.options.Logger.Warn("Recorded session template is missing; keeping recorded binding",
				"session_id", sessionID, "template", *templateName)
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
	} else if missingTemplate {
		if ref, ok := creationModel(cfg, *meta); ok {
			b.setModel(ref)
		}
	}
	if err := b.applyOverride(cfg, meta, override); err != nil {
		return binding{}, err
	}
	if err := b.bindTools(s.options.Tools, meta.Tools, restore && override.Tools == nil); err != nil {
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
	if ref, ok := cfg.LookupModel(value(meta.ModelID)); ok {
		return ref, true
	}
	if meta.ModelName != nil && meta.ProviderName != nil {
		if provider, ok := cfg.LookupProvider(*meta.ProviderName); ok {
			spec, declared := provider.LookupModel(*meta.ModelName)
			id := ""
			if declared {
				id = spec.EffectiveID()
			}
			return settings.ModelRef{ID: id, Name: *meta.ModelName, ProviderName: *meta.ProviderName, Spec: spec}, true
		}
	}
	return settings.ModelRef{}, false
}

// creationModel is the fallback only when the recorded template is gone.
func creationModel(cfg *settings.Config, meta storage.Metadata) (settings.ModelRef, bool) {
	if meta.Creation == nil {
		return settings.ModelRef{}, false
	}
	id := strings.TrimSpace(value(meta.Creation.ModelID))
	if id == "" {
		return settings.ModelRef{}, false
	}
	ref, ok := cfg.LookupModel(id)
	return ref, ok
}

// displayModel mirrors binding resolution for cold list and archive rows.
func displayModel(config *settings.Config, meta storage.Metadata) settings.ModelRef {
	if model, ok := recordedModel(config, meta); ok {
		return model
	}
	if meta.TemplateName == nil {
		model, _ := config.LookupModel(config.DefaultAgent().Model)
		return model
	}
	if template, ok := config.LookupAgent(*meta.TemplateName); ok {
		model, _ := config.LookupModel(template.Model)
		return model
	}
	if model, ok := creationModel(config, meta); ok {
		return model
	}
	return settings.ModelRef{}
}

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

func (b *binding) bindTools(registry *tools.Registry, refs *[]string, restore bool) error {
	return b.bindToolsWith(registry, refs, false, restore)
}

func (b *binding) bindToolsWith(registry *tools.Registry, refs *[]string, allowMissing, restore bool) error {
	requested := b.template.Tools
	if refs != nil {
		requested = *refs
	}
	b.selected = slices.Clone(requested)
	bindingEntries, missing := registry.ResolveRefs(requested)
	if !restore && !allowMissing && refs != nil && len(missing) != 0 {
		return invalidf("cannot resolve tool reference: '%s'", missing[0])
	}
	b.restoreConflict = false
	// A recorded list caps permissions: unresolved refs are skipped and a name conflict disables every tool.
	snapshot, err := tools.Bind(bindingEntries)
	if restore && refs != nil && err != nil {
		b.restoreConflict = true
		bindingEntries = nil
		snapshot, err = tools.Bind(nil)
	}
	if err != nil {
		return invalidf("%s", err)
	}
	namespaces := make(map[string]string, len(bindingEntries))
	for _, tool := range bindingEntries {
		entry := tool.Entry()
		namespaces[entry.LLMName] = entry.Namespace
	}
	declarations, err := projectToolDeclarations(snapshot, namespaces)
	if err != nil {
		return err
	}
	b.tools, b.executable = snapshot, declarations
	b.toolConflict = ""
	return nil
}

type toolResolution struct {
	snapshot     tools.Snapshot
	declarations []conversation.ToolDeclaration
	conflicts    []string
}

func conflictWarning(conflicts []string) string {
	if len(conflicts) == 0 {
		return ""
	}
	return "LLM name collision: " + strings.Join(conflicts, "; ") +
		". Conflicting tools were disabled; other selected tools remain available."
}

func (b binding) resolveTools(registry *tools.Registry) (toolResolution, error) {
	if registry == nil {
		return toolResolution{snapshot: b.tools, declarations: slices.Clone(b.executable)}, nil
	}
	if b.restoreConflict {
		empty, err := tools.Bind(nil)
		if err != nil {
			return toolResolution{}, err
		}
		declarations, err := projectToolDeclarations(empty, map[string]string{})
		if err != nil {
			return toolResolution{}, err
		}
		return toolResolution{snapshot: empty, declarations: declarations}, nil
	}
	bindingEntries, _ := registry.ResolveRefs(b.selected)
	kept := make([]tools.Binding, 0, len(bindingEntries))
	owners := make(map[string]int, len(bindingEntries))
	var conflicts []string
	for _, bindingEntry := range bindingEntries {
		entry := bindingEntry.Entry()
		if index, ok := owners[entry.LLMName]; ok {
			previous := kept[index].Entry()
			conflicts = append(conflicts, fmt.Sprintf("'%s' is claimed by both %s and %s", entry.LLMName, previous.Ref, entry.Ref))
			// A runtime remote rename cannot shadow a selected built-in tool.
			if previous.Namespace != tools.DefaultNamespace && entry.Namespace == tools.DefaultNamespace {
				kept[index] = bindingEntry
			}
			continue
		}
		owners[entry.LLMName] = len(kept)
		kept = append(kept, bindingEntry)
	}
	snapshot, err := tools.Bind(kept)
	if err != nil {
		return toolResolution{}, err
	}
	namespaces := make(map[string]string, len(kept))
	for _, tool := range kept {
		entry := tool.Entry()
		namespaces[entry.LLMName] = entry.Namespace
	}
	declarations, err := projectToolDeclarations(snapshot, namespaces)
	if err != nil {
		return toolResolution{}, err
	}
	return toolResolution{snapshot: snapshot, declarations: declarations, conflicts: conflicts}, nil
}

// refreshTools re-resolves stable selection against live availability and
// refreshes the session declaration baseline without rewriting selected refs.
func (b *binding) refreshTools(registry *tools.Registry) (string, error) {
	if registry == nil {
		return "", nil
	}
	resolved, err := b.resolveTools(registry)
	if err != nil {
		return "", err
	}
	changed := !sameExecutable(b.executable, resolved.declarations)
	b.tools = resolved.snapshot
	if changed {
		b.executable = resolved.declarations
		b.declarations = conversation.SyncDeclarations(resolved.declarations)
	}
	warning := conflictWarning(resolved.conflicts)
	notice := ""
	if warning != b.toolConflict {
		b.toolConflict = warning
		if warning != "" {
			notice = warning
		}
	}
	return notice, nil
}

func sameExecutable(previous, next []conversation.ToolDeclaration) bool {
	if len(previous) != len(next) {
		return false
	}
	for i := range previous {
		if previous[i].Namespace != next[i].Namespace || previous[i].Name != next[i].Name ||
			!bytes.Equal(previous[i].OpenAI, next[i].OpenAI) {
			return false
		}
	}
	return true
}

// remoteOnlyToolChange reports a semantic declaration change that only touches
// non-default (remote) namespaces. Schema changes count even with the same name.
func remoteOnlyToolChange(previous, next []conversation.ToolDeclaration) (changed, remoteOnly bool) {
	type identity struct{ namespace, name string }
	old := make(map[identity]json.RawMessage, len(previous))
	current := make(map[identity]json.RawMessage, len(next))
	for _, tool := range previous {
		old[identity{tool.Namespace, tool.Name}] = tool.OpenAI
	}
	for _, tool := range next {
		current[identity{tool.Namespace, tool.Name}] = tool.OpenAI
	}
	check := func(entries map[identity]json.RawMessage, other map[identity]json.RawMessage) {
		for key, schema := range entries {
			otherSchema, ok := other[key]
			if ok && bytes.Equal(schema, otherSchema) {
				continue
			}
			changed = true
			if key.namespace == tools.DefaultNamespace {
				remoteOnly = false
			}
		}
	}
	remoteOnly = true
	check(old, current)
	check(current, old)
	return changed, remoteOnly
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
	resolved, err := b.resolveTools(m.service.options.Tools)
	conflict := ""
	declarations := b.declarations.Tools()
	if err == nil {
		conflict = conflictWarning(resolved.conflicts)
		if !sameExecutable(b.executable, resolved.declarations) {
			declarations = resolved.declarations
		}
	} else {
		resolved = toolResolution{snapshot: b.tools, declarations: slices.Clone(b.executable)}
	}
	selected := slices.Clone(b.selected)
	if selected == nil {
		selected = []string{}
	}
	return Execution{
		Model: model, System: b.resources.SystemPrompt(base, appendText), SystemCache: b.resources.CacheParts(base, appendText),
		Tools: resolved.snapshot, SelectedTools: selected, Declarations: declarations,
		toolConflict: conflict,
		Workspace:    b.workspace, WorkDir: workDir, Thinking: copyPtr(m.metadata.Thinking),
		Effort: copyPtr(m.metadata.ReasoningEffort), Yolo: b.yolo, MaxTurns: copyPtr(maxTurns), Steer: b.steer,
		Media: MediaAccess{store: m.store, id: m.id}, Limits: copyPtr(b.limits),
		EffectiveThinking: effectiveThinking, EffectiveEffort: effort, ProviderURL: providerURL,
	}
}

func (st *state) refreshTools() error {
	if st.managed == nil {
		return nil
	}
	notice, err := st.managed.binding.refreshTools(st.managed.service.options.Tools)
	if err != nil {
		return invalidf("%s", err)
	}
	if notice != "" {
		st.publish(Event{Type: "notice", SessionID: st.managed.id, Data: map[string]any{
			"level": "warning", "message": notice,
		}})
	}
	return nil
}

func (t *Turn) Execution(ctx context.Context) (Execution, error) {
	return invoke(ctx, t.session, func(st *state) (Execution, error) {
		if st.active != t {
			return Execution{}, ErrStaleTurn
		}
		if st.managed.binding.pendingPublication != nil {
			return Execution{}, errors.Join(ErrUncertainHistory, storage.ErrBindingUnconfirmed)
		}
		if err := st.refreshTools(); err != nil {
			return Execution{}, err
		}
		return st.managed.binding.execution(st.managed), nil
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
		if err := st.refreshTools(); err != nil {
			return Snapshot{}, err
		}
		meta, b := cloneMetadata(st.managed.metadata), st.managed.binding
		if _, _, err := applyTags(&meta, addTags, nil, time.Now()); err != nil {
			return Snapshot{}, err
		}
		if err := b.applyOverride(cfg, &meta, override); err != nil {
			return Snapshot{}, err
		}
		if err := st.commitBinding(meta, b, override.Tools != nil, false); err != nil {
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
	if err := st.installHistory(pending.plan); err != nil {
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

func (st *state) commitBinding(meta storage.Metadata, next binding, changeTools, allowMissing bool) error {
	if changeTools {
		if err := st.commitToolChange(meta, &next, allowMissing); err != nil {
			return err
		}
	} else if err := st.saveMetadata(meta); err != nil {
		return err
	}
	st.managed.binding = next
	return nil
}

func (st *state) commitToolChange(meta storage.Metadata, next *binding, allowMissing bool) error {
	if st.writeDone != nil {
		return ErrBusy
	}
	m := st.managed
	if err := next.bindToolsWith(m.service.options.Tools, meta.Tools, allowMissing, false); err != nil {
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
	if changed, remoteOnly := remoteOnlyToolChange(m.binding.executable, next.executable); changed && remoteOnly {
		next.declarations = conversation.SyncDeclarations(next.executable)
		return st.saveMetadata(meta)
	}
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
	if err := st.installHistory(plan); err != nil {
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
